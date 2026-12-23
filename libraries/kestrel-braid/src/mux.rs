use std::{
    pin::Pin,
    task::{Context, Poll},
};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::{Packets, Stream};

/// A stream of either kind of session, so that what is built on streams
/// needn't care which it got.
pub enum MuxStream {
    Pico(picomux::Stream),
    Braid(Stream),
    Packets(Packets),
}

impl std::fmt::Debug for MuxStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "MuxStream({:?})",
            String::from_utf8_lossy(self.metadata())
        )
    }
}

macro_rules! on {
    ($self:expr, $s:ident => $e:expr) => {
        match $self {
            MuxStream::Pico($s) => $e,
            MuxStream::Braid($s) => $e,
            MuxStream::Packets($s) => $e,
        }
    };
}

impl MuxStream {
    pub fn metadata(&self) -> &[u8] {
        match self {
            Self::Pico(s) => s.metadata(),
            Self::Braid(s) => s.metadata(),
            Self::Packets(s) => s.metadata(),
        }
    }

    pub fn set_on_read(&mut self, f: impl Fn(usize) + Send + Sync + 'static) {
        on!(self, s => s.set_on_read(f))
    }

    pub fn set_on_write(&mut self, f: impl Fn(usize) + Send + Sync + 'static) {
        on!(self, s => s.set_on_write(f))
    }

    /// For a stream of `[u16 length][packet]`: lets packets be lost and
    /// overtake each other where the session can do that. Both ends must ask.
    pub fn into_packets(self) -> Self {
        match self {
            Self::Braid(s) => Self::Packets(s.into_packets()),
            other => other,
        }
    }
}

impl From<picomux::Stream> for MuxStream {
    fn from(s: picomux::Stream) -> Self {
        Self::Pico(s)
    }
}

impl From<Stream> for MuxStream {
    fn from(s: Stream) -> Self {
        Self::Braid(s)
    }
}

impl AsyncRead for MuxStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        on!(self.get_mut(), s => Pin::new(s).poll_read(cx, buf))
    }
}

impl AsyncWrite for MuxStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        on!(self.get_mut(), s => Pin::new(s).poll_write(cx, data))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        on!(self.get_mut(), s => Pin::new(s).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        on!(self.get_mut(), s => Pin::new(s).poll_shutdown(cx))
    }
}

impl sillad::Pipe for MuxStream {
    fn protocol(&self) -> &str {
        on!(self, s => sillad::Pipe::protocol(s))
    }

    fn remote_addr(&self) -> Option<&str> {
        on!(self, s => sillad::Pipe::remote_addr(s))
    }
}
