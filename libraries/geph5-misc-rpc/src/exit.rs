use std::{
    pin::Pin,
    task::{Context, Poll},
};

use anyhow::Context as _;

use bytes::Bytes;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, aead::Aead};
use geph5_rt::{Task, spawn};
use pin_project::pin_project;
use serde::{Deserialize, Serialize};
use sillad::Pipe;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};

use tap::Tap;

use crate::{read_prepend_length, write_prepend_length};

/// ClientHello represents the initial message sent by the client to
/// the exit node to negotiate the authentication/encryption system
/// to use.
#[derive(Serialize, Deserialize)]
pub struct ClientHello {
    // The client's credentials
    pub credentials: Bytes,
    // The initial cryptographic hello message
    pub crypt_hello: ClientCryptHello,
}

/// ClientCryptHello is an enum representing the possible
/// cryptographic methods available for authentication/encryption.
#[derive(Serialize, Deserialize)]
pub enum ClientCryptHello {
    /// A shared secret challenge to hash the shared secret keyed with the provided key
    SharedSecretChallenge([u8; 32]),
    /// An X25519 public key to be used to add a layer of encryption
    X25519(x25519_dalek::PublicKey),
    /// Kestrel: an X25519 public key and an ML-KEM-768 encapsulation key; the
    /// session keys come from both (see `kestrel_pq`). Added last, so the old
    /// variants keep their wire tags.
    X25519MlKem768(x25519_dalek::PublicKey, Vec<u8>),
}

/// ExitHello represents the response of the exit node to the initial
/// hello message from the client. It includes a signature to verify the
/// authenticity of the response.
#[derive(Serialize, Deserialize)]
pub struct ExitHello {
    /// The inner message of the ExitHello
    pub inner: ExitHelloInner,
    /// A signature to ensure the authenticity of the ExitHello, computed over the stdcode of (responding_to, inner)
    #[serde(with = "geph5_broker_protocol::signature_bytes")]
    pub signature: ed25519_dalek::Signature,
}

/// ExitHelloInner is an enum representing the possible responses
/// the client might receive from the exit node related to the
/// authentication/encryption system being used.
#[derive(Serialize, Deserialize, Clone)]
pub enum ExitHelloInner {
    /// Rejects the authentication/encryption request, with a reason
    Reject(String),
    /// A shared secret response, in the case of shared secret challenge, containing the hash
    SharedSecretResponse(blake3::Hash),
    /// An X25519 public key to be used in the key exchange process
    X25519(x25519_dalek::PublicKey),
    /// Kestrel: the exit's X25519 public key and the ML-KEM-768 ciphertext
    X25519MlKem768(x25519_dalek::PublicKey, Vec<u8>),
}

/// ClientExitCryptPipe is a sillad::Pipe implementation representing an end-to-end encrypted connection between the client and the exit.
#[pin_project]
pub struct ClientExitCryptPipe {
    #[pin]
    read_incoming: DuplexStream,
    _read_task: Task<()>,
    #[pin]
    write_outgoing: DuplexStream,
    _write_task: Task<()>,

    addr: Option<String>,
    secret: [u8; 32],
}

impl AsyncRead for ClientExitCryptPipe {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.project().read_incoming.poll_read(cx, buf)
    }
}

impl AsyncWrite for ClientExitCryptPipe {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.project().write_outgoing.poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.project().write_outgoing.poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.project().write_outgoing.poll_shutdown(cx)
    }
}

/// The most an early message carries: with what is added to it, just under
/// the 2048 bytes the stealth link pads a write of its size to.
const EARLY: usize = 1950;

impl ClientExitCryptPipe {
    /// Creates a new pipe, given read and write keys
    pub fn new(pipe: impl Pipe, read_key: [u8; 32], write_key: [u8; 32]) -> Self {
        let addr = pipe.remote_addr().map(|s| s.to_string());
        // the same at both ends, whose read and write keys are swapped
        let secret = blake3::derive_key(
            "geph5 2026-12 client-exit pipe secret",
            &[read_key.min(write_key), read_key.max(write_key)].concat(),
        );
        let (mut pipe_read, mut pipe_write) = tokio::io::split(pipe);
        let (mut write_incoming, read_incoming) = tokio::io::duplex(32768);
        let (write_outgoing, mut read_outgoing) = tokio::io::duplex(32768);

        let _read_task = spawn(async move {
            let read_aead = ChaCha20Poly1305::new_from_slice(&read_key).unwrap();
            let fallible = async {
                for read_nonce in 0u64.. {
                    let msg = read_prepend_length(&mut pipe_read).await?;
                    let read_nonce = [0; 12]
                        .tap_mut(|nonce| nonce[..8].copy_from_slice(&read_nonce.to_le_bytes()));
                    let plaintext = read_aead
                        .decrypt(&read_nonce.into(), msg.as_slice())
                        .ok()
                        .context("cannot decrypt")?;
                    write_incoming.write_all(&plaintext).await?;
                }
                anyhow::Ok(())
            };
            if let Err(_err) = fallible.await {
                // todo handle error
            }
        });

        let _write_task = spawn(async move {
            let fallible = async {
                let write_aead = ChaCha20Poly1305::new_from_slice(&write_key).unwrap();
                let mut buf = [0; 8192];
                let mut written = 0;
                for write_nonce in 0u64.. {
                    let write_nonce = [0; 12]
                        .tap_mut(|nonce| nonce[..8].copy_from_slice(&write_nonce.to_le_bytes()));
                    // Each message is only any good whole. A connection that
                    // is cut early should have delivered most of what it
                    // carried, so the first ones are small.
                    let most = if written < 48 * 1024 { EARLY } else { buf.len() };
                    let n = read_outgoing.read(&mut buf[..most]).await?;
                    if n == 0 {
                        pipe_write.shutdown().await?;
                        break;
                    }
                    written += n;
                    let ciphertext = write_aead.encrypt(&write_nonce.into(), &buf[..n]).unwrap();
                    write_prepend_length(&ciphertext, &mut pipe_write).await?;
                }
                anyhow::Ok(())
            };
            if let Err(_err) = fallible.await {
                // todo handle error
            }
        });
        Self {
            read_incoming,
            _read_task,
            write_outgoing,
            _write_task,

            addr,
            secret,
        }
    }
}

impl Pipe for ClientExitCryptPipe {
    /// Only the two ends know it: it comes from the keys they agreed on.
    fn shared_secret(&self) -> Option<&[u8]> {
        Some(&self.secret)
    }

    fn protocol(&self) -> &str {
        "plain"
    }

    fn remote_addr(&self) -> Option<&str> {
        self.addr.as_deref()
    }
}
