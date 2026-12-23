//! How the two ends of a fresh pipe agree to start a session of links on it.
//! (Links after the first come with a [`crate::ticket`] instead.)
//!
//! The pipe might lead to an exit from before links existed, which expects
//! `picomux` on it. So the first thing said is something `picomux` has always
//! ignored, a NOP frame, with the greeting inside; followed by a `picomux`
//! ping. An exit that knows about links answers the greeting. An older one
//! skips it, answers the ping, and can then be spoken to in `picomux` on the
//! same pipe. The other way round, an exit looks at the first frame: if it
//! isn't a greeting, it is handed to `picomux` as if it had never been read.

use std::{
    io::ErrorKind,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

const MAGIC: &[u8; 14] = b"kestrel-braid\x01";
const HEADER: usize = 8;
const NOP: u8 = 3;
const PING: u8 = 0xa0;
const PONG: u8 = 0xa1;
// in the byte after the magic
const WELCOME: u8 = 0;
const PING_FOLLOWS: u8 = 2;

pub type SessionId = [u8; 16];

/// What an exit answered a greeting with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Welcome,
    /// It only knows `picomux`; the pipe is ready for that.
    OnlyPicomux,
}

fn frame(command: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![1, command];
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(body);
    out
}

async fn read_frame(pipe: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Vec<u8>> {
    let mut whole = vec![0; HEADER];
    pipe.read_exact(&mut whole).await?;
    if whole[0] != 1 {
        return Err(std::io::Error::new(ErrorKind::InvalidData, "not a frame"));
    }
    let len = u16::from_le_bytes([whole[2], whole[3]]) as usize;
    whole.resize(HEADER + len, 0);
    pipe.read_exact(&mut whole[HEADER..]).await?;
    Ok(whole)
}

/// The client's half, up to the answer.
pub async fn greet(
    pipe: &mut (impl AsyncWrite + Unpin),
    session: SessionId,
) -> std::io::Result<()> {
    let mut body = MAGIC.to_vec();
    body.push(PING_FOLLOWS);
    body.extend_from_slice(&session);
    let mut out = frame(NOP, &body);
    out.extend_from_slice(&frame(PING, br#"{"next_ping_in_ms":60000}"#));
    pipe.write_all(&out).await?;
    pipe.flush().await
}

/// What the exit makes of the greeting. The pipe comes back ready to be used
/// the way the reply says.
pub async fn read_reply<P: AsyncRead + Unpin>(mut pipe: P) -> std::io::Result<(Reply, Rewound<P>)> {
    // an old exit has things of its own to say, which `picomux` must hear
    let mut before = vec![];
    for _ in 0..16 {
        let whole = read_frame(&mut pipe).await?;
        if whole[1] == PONG {
            let front = Bytes::from(before);
            return Ok((Reply::OnlyPicomux, Rewound { front, pipe }));
        }
        if whole[1] == NOP
            && let Some(rest) = whole[HEADER..].strip_prefix(MAGIC.as_slice())
        {
            if rest != [WELCOME] {
                break;
            }
            let front = Bytes::new();
            return Ok((Reply::Welcome, Rewound { front, pipe }));
        }
        before.extend_from_slice(&whole);
    }
    Err(std::io::Error::new(ErrorKind::InvalidData, "an odd answer"))
}

/// The exit's half: reads the first frame. None if it wasn't a greeting; the
/// pipe then still has it in front.
pub async fn receive<P: AsyncRead + AsyncWrite + Unpin>(
    mut pipe: P,
) -> std::io::Result<(Option<SessionId>, Rewound<P>)> {
    let whole = read_frame(&mut pipe).await?;
    let hello: Option<SessionId> = (whole[1] == NOP)
        .then(|| whole[HEADER..].strip_prefix(MAGIC.as_slice()))
        .flatten()
        .and_then(|rest| rest.get(1..17)?.try_into().ok());
    let front = match hello {
        Some(_) => {
            if whole[HEADER + MAGIC.len()] & PING_FOLLOWS != 0 {
                read_frame(&mut pipe).await?;
            }
            Bytes::new()
        }
        None => Bytes::from(whole),
    };
    Ok((hello, Rewound { front, pipe }))
}

pub async fn welcome(pipe: &mut (impl AsyncWrite + Unpin)) -> std::io::Result<()> {
    let mut body = MAGIC.to_vec();
    body.push(WELCOME);
    pipe.write_all(&frame(NOP, &body)).await?;
    pipe.flush().await
}

/// A pipe with some bytes put back in front of it.
pub struct Rewound<P> {
    front: Bytes,
    pipe: P,
}

impl<P: AsyncRead + Unpin> AsyncRead for Rewound<P> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if !self.front.is_empty() {
            let n = self.front.len().min(buf.remaining());
            buf.put_slice(&self.front.split_to(n));
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.pipe).poll_read(cx, buf)
    }
}

impl<P: AsyncWrite + Unpin> AsyncWrite for Rewound<P> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.pipe).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(cx)
    }
}

impl<P: sillad::Pipe> sillad::Pipe for Rewound<P> {
    fn shared_secret(&self) -> Option<&[u8]> {
        self.pipe.shared_secret()
    }

    fn protocol(&self) -> &str {
        self.pipe.protocol()
    }

    fn remote_addr(&self) -> Option<&str> {
        self.pipe.remote_addr()
    }
}
