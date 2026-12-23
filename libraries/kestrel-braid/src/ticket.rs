//! Adding a link to a session that exists, in a single message.
//!
//! The first link of a session is made with the full handshake: the device
//! proves who it is, the exit too, and both end up with fresh keys. Every
//! later link rests on that: the client shows it knows the session's secret,
//! and can send data right behind. That matters on a network that lets a
//! connection live only for a few kilobytes, where full handshakes would use
//! most of them up, and it saves a round trip everywhere else.
//!
//! A ticket has a number, and an exit takes each number once, so a recorded
//! one is worthless. Each link has keys of its own, made from the session's
//! secret and the ticket's number: whoever doesn't know the secret can neither
//! make a ticket nor say anything on the link, in either direction.

use crate::greeting::SessionId;

const MAGIC: &[u8; 8] = b"kstrl-t1";
const LEN: usize = 8 + 16 + 8 + 8 + 32;
/// A ticket as it is sent: with a seal that takes the exit's public key, which
/// only devices have. An exit answers a ticket for a session it doesn't have,
/// and must not answer just anyone.
pub const SEALED: usize = LEN + 16;

/// Sent by the exit before anything else on a link made with a ticket.
pub const ACCEPTED: u8 = 1;
/// The session isn't there any more. Followed by a signature over
/// [`gone_message`], so that only the exit can say so.
pub const GONE: u8 = 0;

/// What both ends of a session's first link know and nobody else does.
#[derive(Clone)]
pub struct Secret([u8; 32]);

pub struct LinkKeys {
    pub client_to_exit: [u8; 32],
    pub exit_to_client: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub session: SessionId,
    pub number: u64,
    /// The most the exit may ever send on the link: it has to know before it
    /// sends anything. `u64::MAX`: no limit.
    pub limit: u64,
    mac: [u8; 32],
}

impl Secret {
    /// `shared`: a secret from the first link's handshake.
    pub fn new(shared: &[u8], session: SessionId) -> Self {
        let mut material = session.to_vec();
        material.extend_from_slice(shared);
        Self(blake3::derive_key(
            "kestrel 2026-12 session secret",
            &material,
        ))
    }

    fn mac(&self, session: SessionId, number: u64, limit: u64) -> blake3::Hash {
        let key = blake3::derive_key("kestrel 2026-12 link ticket", &self.0);
        let mut message = session.to_vec();
        message.extend_from_slice(&number.to_le_bytes());
        message.extend_from_slice(&limit.to_le_bytes());
        blake3::keyed_hash(&key, &message)
    }

    pub fn ticket(&self, session: SessionId, number: u64, limit: Option<u64>) -> Ticket {
        let limit = limit.unwrap_or(u64::MAX);
        Ticket {
            session,
            number,
            limit,
            mac: *self.mac(session, number, limit).as_bytes(),
        }
    }

    /// Whether whoever made the ticket knows this secret.
    pub fn made(&self, ticket: &Ticket) -> bool {
        // blake3's comparison takes the same time whatever differs
        self.mac(ticket.session, ticket.number, ticket.limit) == blake3::Hash::from(ticket.mac)
    }

    pub fn link_keys(&self, number: u64) -> LinkKeys {
        let mut material = self.0.to_vec();
        material.extend_from_slice(&number.to_le_bytes());
        LinkKeys {
            client_to_exit: blake3::derive_key("kestrel 2026-12 link client to exit", &material),
            exit_to_client: blake3::derive_key("kestrel 2026-12 link exit to client", &material),
        }
    }
}

impl Ticket {
    pub fn sealed(&self, exit_key: &[u8; 32]) -> [u8; SEALED] {
        let mut out = [0; SEALED];
        let ticket = self.to_bytes();
        out[..LEN].copy_from_slice(&ticket);
        out[LEN..].copy_from_slice(&seal(exit_key, &ticket).as_bytes()[..16]);
        out
    }

    fn to_bytes(self) -> [u8; LEN] {
        let mut out = [0; LEN];
        out[..8].copy_from_slice(MAGIC);
        out[8..24].copy_from_slice(&self.session);
        out[24..32].copy_from_slice(&self.number.to_le_bytes());
        out[32..40].copy_from_slice(&self.limit.to_le_bytes());
        out[40..].copy_from_slice(&self.mac);
        out
    }

    /// None if it's something else (an ordinary hello), or made by someone who
    /// doesn't know this exit's key.
    pub fn open(raw: &[u8], exit_key: &[u8; 32]) -> Option<Self> {
        let raw: &[u8; SEALED] = raw.try_into().ok()?;
        let (ticket, theirs) = raw.split_at(LEN);
        let rest = ticket.strip_prefix(MAGIC.as_slice())?;
        // compared as hashes of both, which takes the same time whatever differs
        let ours = seal(exit_key, ticket);
        if blake3::hash(&ours.as_bytes()[..16]) != blake3::hash(theirs) {
            return None;
        }
        Some(Self {
            session: rest[..16].try_into().ok()?,
            number: u64::from_le_bytes(rest[16..24].try_into().ok()?),
            limit: u64::from_le_bytes(rest[24..32].try_into().ok()?),
            mac: rest[32..].try_into().ok()?,
        })
    }
}

fn seal(exit_key: &[u8; 32], ticket: &[u8]) -> blake3::Hash {
    let key = blake3::derive_key("kestrel 2026-12 ticket seal", exit_key);
    blake3::keyed_hash(&key, ticket)
}

/// What an exit signs to say a ticket's session is gone.
pub fn gone_message(ticket: &Ticket) -> Vec<u8> {
    let mut out = b"kestrel: no such session".to_vec();
    out.extend_from_slice(&ticket.to_bytes());
    out
}

/// The ticket numbers already used. They come nearly in order, so the last
/// [`Self::KEPT`] are enough to know; anything older is refused.
#[derive(Default, Debug)]
pub struct Used {
    highest: u64,
    seen: std::collections::BTreeSet<u64>,
}

impl Used {
    const KEPT: u64 = 1024;

    /// Takes a number, once. Numbers start at 1.
    pub fn take(&mut self, number: u64) -> bool {
        if number == 0
            || number.saturating_add(Self::KEPT) <= self.highest
            || !self.seen.insert(number)
        {
            return false;
        }
        self.highest = self.highest.max(number);
        let oldest = self.highest.saturating_sub(Self::KEPT);
        while self.seen.first().is_some_and(|n| *n <= oldest) {
            self.seen.pop_first();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_secret_makes_a_ticket() {
        let id = [3; 16];
        let secret = Secret::new(b"from the handshake", id);
        let ticket = secret.ticket(id, 7, Some(9000));
        let exit = [9; 32];
        let back = Ticket::open(&ticket.sealed(&exit), &exit).unwrap();
        assert_eq!(back, ticket);
        assert!(secret.made(&back));
        assert!(!Secret::new(b"another handshake", id).made(&back));
        assert!(!Secret::new(b"from the handshake", [4; 16]).made(&back));
        for i in 8..LEN {
            let mut bent = ticket.sealed(&exit);
            bent[i] ^= 1;
            assert!(Ticket::open(&bent, &exit).is_none(), "byte {i}");
            // nor by someone who can seal it again
            let resealed = seal(&exit, &bent[..LEN]);
            bent[LEN..].copy_from_slice(&resealed.as_bytes()[..16]);
            assert!(
                !secret.made(&Ticket::open(&bent, &exit).unwrap()),
                "byte {i}"
            );
        }
        assert!(Ticket::open(&ticket.sealed(&[8; 32]), &exit).is_none());
        assert!(Ticket::open(&ticket.sealed(&exit)[1..], &exit).is_none());
        assert!(Ticket::open(&[0; SEALED], &exit).is_none());
    }

    #[test]
    fn every_link_and_direction_has_its_own_keys() {
        let secret = Secret::new(b"s", [1; 16]);
        let (a, b) = (secret.link_keys(1), secret.link_keys(2));
        let all = [
            a.client_to_exit,
            a.exit_to_client,
            b.client_to_exit,
            b.exit_to_client,
        ];
        for i in 0..4 {
            for j in 0..i {
                assert_ne!(all[i], all[j]);
            }
        }
    }

    #[test]
    fn a_number_works_once() {
        let mut used = Used::default();
        assert!(!used.take(0));
        for n in [1, 3, 2, 10] {
            assert!(used.take(n));
            assert!(!used.take(n));
        }
        assert!(used.take(5000));
        assert!(!used.take(4), "too old to know about");
        assert!(used.take(4999));
        assert!(!used.take(4999));
        assert!(used.seen.len() <= 1025);
        // the largest there is must not wrap around to accept old ones
        assert!(used.take(u64::MAX));
        assert!(!used.take(5001));
    }
}
