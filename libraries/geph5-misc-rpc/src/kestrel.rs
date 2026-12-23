//! Kestrel: per-device credentials for a private, broker-less exit.
//!
//! Each device holds its own ed25519 signing key. On every connection the
//! client signs its fresh X25519 hello together with a timestamp, so a
//! captured credential cannot be replayed: the exit would answer with keys
//! only the original client can derive.

use std::time::{SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use stdcode::StdcodeSerializeExt;

use crate::exit::ClientCryptHello;

/// How far a device clock may drift from the exit's clock.
pub const MAX_CLOCK_SKEW_SECS: u64 = 300;

/// A device's identity, as stored in the client config.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct KestrelDevice {
    /// The device name the exit knows this key by.
    pub name: String,
    /// The 32-byte ed25519 secret key, hex-encoded.
    pub secret: String,
    /// Reach the exit over sosistab3 instead of plain TCP (see [`stealth_cookie`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stealth: bool,
    /// The tunnel's MTU on the system side (the apps use 1450). The engine's
    /// IP stack never sends the system a bigger packet: Apple's packet flow
    /// drops those. None keeps the engine's per-platform default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpn_mtu: Option<u16>,
    /// Tests only: handshake like an app from before the quantum-safe one
    /// (X25519 alone), to prove exits still serve, or refuse, such apps.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub classical_handshake: bool,
    /// All of the owner's exits this device may use. Empty: only the one in
    /// `exit_constraint` (devices set up before there were two).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exits: Vec<KestrelExit>,
    /// One connection per session, as before sessions could outlive their
    /// connections: for tests, and as a way back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub single_connection: bool,
    /// The city of the exit to stay on. None: automatic (the fastest exit at
    /// connect time, and whichever answers if it stops).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_choice: Option<String>,
    /// How to reach the exits: None (automatic: direct, and the disguised
    /// address too when direct doesn't answer), "direct" or "disguised".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// One of the owner's exits, as a device knows it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct KestrelExit {
    /// "host:port"
    pub endpoint: String,
    /// The exit's ed25519 public key, hex-encoded.
    pub pubkey: String,
    /// Shown in the apps, e.g. "Chicago".
    pub city: String,
    /// The exit's disguised address (`wss://host/path`): a WebSocket on the
    /// owner's Cloudflare zone that hands the bytes to this exit, for networks
    /// that block the exit's own address or random-looking traffic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disguise: Option<String>,
    /// The disguised address's IPs ("ip:port"), looked up by the Apple tunnel
    /// before it took over the system's name lookups. Inside the tunnel a
    /// lookup waits for the very link it would open, so the engine falls back
    /// to these. Set by devices only; exits never send it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disguise_addrs: Vec<String>,
}

impl KestrelDevice {
    /// Generates a fresh device identity.
    pub fn generate(name: &str) -> Self {
        let key = SigningKey::from_bytes(&rand_secret());
        Self {
            name: name.to_string(),
            secret: hex::encode(key.to_bytes()),
            stealth: true,
            vpn_mtu: None,
            single_connection: false,
            classical_handshake: false,
            exits: Vec::new(),
            exit_choice: None,
            link: None,
        }
    }

    pub fn signing_key(&self) -> anyhow::Result<SigningKey> {
        let bytes: [u8; 32] = hex::decode(self.secret.trim())?
            .try_into()
            .map_err(|_| anyhow::anyhow!("device secret must be 32 bytes"))?;
        Ok(SigningKey::from_bytes(&bytes))
    }

    pub fn public_key_hex(&self) -> anyhow::Result<String> {
        Ok(hex::encode(self.signing_key()?.verifying_key().as_bytes()))
    }
}

fn rand_secret() -> [u8; 32] {
    let mut out = [0u8; 32];
    getrandom::getrandom(&mut out).expect("system RNG unavailable");
    out
}

/// The credential a device sends in `ClientHello::credentials`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DeviceCredential {
    pub device: String,
    pub timestamp: u64,
    /// Encoded as 64 bytes, as ed25519-dalek 2 did, so devices and exits on
    /// either side of the dalek 3 upgrade still understand each other.
    #[serde(with = "geph5_broker_protocol::signature_bytes")]
    pub signature: Signature,
}

fn signed_message(device: &str, timestamp: u64, crypt_hello: &ClientCryptHello) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key("kestrel device auth v1");
    hasher.update(&(device, timestamp, crypt_hello).stdcode());
    *hasher.finalize().as_bytes()
}

/// The sosistab3 cookie for a stealth link to the exit with this public key.
///
/// Only devices hold the exit's public key (it is never published: there is
/// no broker), so a prober cannot complete the obfuscated handshake and gets
/// nothing back, while the link itself looks like random bytes on the wire.
pub fn stealth_cookie(exit_pubkey: &[u8; 32]) -> String {
    hex::encode(blake3::derive_key("kestrel stealth cookie v1", exit_pubkey))
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

impl DeviceCredential {
    pub fn sign(device: &KestrelDevice, crypt_hello: &ClientCryptHello) -> anyhow::Result<Self> {
        let key = device.signing_key()?;
        let timestamp = now_secs();
        let signature = key.sign(&signed_message(&device.name, timestamp, crypt_hello));
        Ok(Self {
            device: device.name.clone(),
            timestamp,
            signature,
        })
    }

    /// Checks the signature and freshness against the device's public key.
    pub fn verify(
        &self,
        pubkey: &VerifyingKey,
        crypt_hello: &ClientCryptHello,
        now: u64,
    ) -> anyhow::Result<()> {
        if self.timestamp.abs_diff(now) > MAX_CLOCK_SKEW_SECS {
            anyhow::bail!("credential timestamp outside the allowed window");
        }
        self.verify_signature(pubkey, crypt_hello)
    }

    /// Checks only the signature, whatever the time it carries: tells a
    /// device whose clock is off from a stranger.
    pub fn verify_signature(
        &self,
        pubkey: &VerifyingKey,
        crypt_hello: &ClientCryptHello,
    ) -> anyhow::Result<()> {
        pubkey
            .verify(
                &signed_message(&self.device, self.timestamp, crypt_hello),
                &self.signature,
            )
            .map_err(|_| anyhow::anyhow!("bad device signature"))
    }
}

/// Why an exit refused a device it knows. The exit sends it in its signed
/// answer to the device's hello (`ExitHelloInner::Reject`), so it can't be
/// forged or replayed; strangers get no answer at all.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// "revoked" (the device's key was revoked) or "clock_skew" (the
    /// device's clock is too far from the exit's).
    pub reason: String,
    /// The exit's clock when it refused (unix seconds).
    pub exit_time: u64,
    /// The time the device's hello carried (unix seconds).
    pub device_time: u64,
}

const REFUSAL_PREFIX: &str = "kestrel-refusal:";

impl Refusal {
    pub fn revoked(device_time: u64, exit_time: u64) -> Self {
        Self {
            reason: "revoked".into(),
            exit_time,
            device_time,
        }
    }

    pub fn clock_skew(device_time: u64, exit_time: u64) -> Self {
        Self {
            reason: "clock_skew".into(),
            exit_time,
            device_time,
        }
    }

    /// The text for `ExitHelloInner::Reject`.
    pub fn to_reject(&self) -> String {
        format!(
            "{REFUSAL_PREFIX}{}",
            serde_json::to_string(self).expect("a refusal always serializes")
        )
    }

    /// Reads a refusal back from a reject's text (None for other rejects).
    pub fn from_reject(text: &str) -> Option<Self> {
        serde_json::from_str(text.strip_prefix(REFUSAL_PREFIX)?).ok()
    }

    /// For the owner, in plain words.
    pub fn message(&self) -> String {
        match self.reason.as_str() {
            "revoked" => "This device's key was revoked".into(),
            "clock_skew" => {
                let skew = self.device_time as i64 - self.exit_time as i64;
                let dir = if skew >= 0 { "fast" } else { "slow" };
                format!(
                    "This device's clock is {} off ({dir})",
                    human_secs(skew.unsigned_abs())
                )
            }
            other => format!("The exit refused this device ({other})"),
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for Refusal {}

fn human_secs(secs: u64) -> String {
    match secs {
        s if s < 120 => format!("{s} seconds"),
        s if s < 7200 => format!("{} minutes", s / 60),
        s if s < 172_800 => format!("{} hours", s / 3600),
        s => format!("{} days", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello() -> ClientCryptHello {
        ClientCryptHello::X25519(x25519_dalek::PublicKey::from(rand_secret()))
    }

    #[test]
    fn valid_credential_verifies() {
        let dev = KestrelDevice::generate("macbook");
        let h = hello();
        let cred = DeviceCredential::sign(&dev, &h).unwrap();
        let pk = dev.signing_key().unwrap().verifying_key();
        cred.verify(&pk, &h, now_secs()).unwrap();
    }

    #[test]
    fn credential_is_bound_to_the_hello() {
        let dev = KestrelDevice::generate("macbook");
        let cred = DeviceCredential::sign(&dev, &hello()).unwrap();
        let pk = dev.signing_key().unwrap().verifying_key();
        assert!(cred.verify(&pk, &hello(), now_secs()).is_err());
    }

    #[test]
    fn other_device_key_is_rejected() {
        let dev = KestrelDevice::generate("macbook");
        let other = KestrelDevice::generate("macbook");
        let h = hello();
        let cred = DeviceCredential::sign(&dev, &h).unwrap();
        let pk = other.signing_key().unwrap().verifying_key();
        assert!(cred.verify(&pk, &h, now_secs()).is_err());
    }

    #[test]
    fn stealth_cookie_depends_on_the_exit() {
        let a = stealth_cookie(&[1; 32]);
        assert_eq!(a, stealth_cookie(&[1; 32]));
        assert_ne!(a, stealth_cookie(&[2; 32]));
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn old_configs_without_stealth_still_parse() {
        let dev: KestrelDevice =
            serde_json::from_str(r#"{"name":"macbook","secret":"00"}"#).unwrap();
        assert!(!dev.stealth);
        assert!(KestrelDevice::generate("new").stealth);
    }

    #[test]
    fn refusals_round_trip_through_a_reject() {
        let r = Refusal::clock_skew(1_000_000 + 3600, 1_000_000);
        assert_eq!(Refusal::from_reject(&r.to_reject()), Some(r.clone()));
        assert_eq!(r.message(), "This device's clock is 60 minutes off (fast)");
        assert_eq!(
            Refusal::clock_skew(10, 430).message(),
            "This device's clock is 7 minutes off (slow)"
        );
        assert_eq!(Refusal::from_reject("exit rejected for another reason"), None);
        assert_eq!(Refusal::revoked(1, 2).message(), "This device's key was revoked");
    }

    #[test]
    fn a_skewed_credential_still_has_a_good_signature() {
        let dev = KestrelDevice::generate("macbook");
        let h = hello();
        let cred = DeviceCredential::sign(&dev, &h).unwrap();
        let pk = dev.signing_key().unwrap().verifying_key();
        assert!(cred.verify(&pk, &h, now_secs() + 3600).is_err());
        cred.verify_signature(&pk, &h).unwrap();
        let other = KestrelDevice::generate("macbook").signing_key().unwrap().verifying_key();
        assert!(cred.verify_signature(&other, &h).is_err());
    }

    #[test]
    fn credential_signature_is_64_plain_bytes_on_the_wire() {
        // exits and apps from before the ed25519-dalek 3 upgrade read it so
        let dev = KestrelDevice::generate("macbook");
        let cred = DeviceCredential::sign(&dev, &hello()).unwrap();
        let wire = cred.stdcode();
        let head = (&cred.device, cred.timestamp).stdcode();
        assert_eq!(wire.len(), head.len() + 64);
        assert_eq!(&wire[head.len()..], &cred.signature.to_bytes()[..]);
    }

    #[test]
    fn stale_credential_is_rejected() {
        let dev = KestrelDevice::generate("macbook");
        let h = hello();
        let cred = DeviceCredential::sign(&dev, &h).unwrap();
        let pk = dev.signing_key().unwrap().verifying_key();
        assert!(cred.verify(&pk, &h, now_secs() + 3600).is_err());
    }
}
