use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::{Buf, Bytes, BytesMut};
use geph5_rt::{Task, spawn};
use parking_lot::Mutex;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    sync::Notify,
};

use crate::{
    core::{Config, Core, Ending, Event, LinkId, LinkInfo, LinkOptions, Next, Role},
    frame::Frame,
};

pub(crate) struct Shared {
    core: Mutex<Core>,
}

impl Shared {
    fn with<T>(&self, f: impl FnOnce(&mut Core) -> T) -> T {
        let (out, wakers) = {
            let mut core = self.core.lock();
            let out = f(&mut core);
            (out, core.take_wakers())
        };
        for waker in wakers {
            waker.wake();
        }
        out
    }
}

/// One end of a session: many streams, carried by whatever links there are
/// at the moment. Dropping it ends the session.
pub struct Session {
    shared: Arc<Shared>,
    events: async_channel::Receiver<Event>,
    accept_notify: Arc<Notify>,
    over_notify: Arc<Notify>,
    _ticker: Task<()>,
}

impl Session {
    pub fn new(role: Role, cfg: Config) -> Self {
        let (send_event, events) = async_channel::unbounded();
        let core = Core::new(role, cfg, send_event, Instant::now());
        let accept_notify = core.accept_notify.clone();
        let tick_notify = core.tick_notify.clone();
        let over_notify = core.over_notify.clone();
        let shared = Arc::new(Shared {
            core: Mutex::new(core),
        });
        let ticking = shared.clone();
        let ticker = spawn(async move {
            while let Some(next) = ticking.with(|c| c.tick(Instant::now())) {
                tokio::select! {
                    _ = tokio::time::sleep_until(next.into()) => {}
                    _ = tick_notify.notified() => {}
                }
            }
        });
        Self {
            shared,
            events,
            accept_notify,
            over_notify,
            _ticker: ticker,
        }
    }

    /// Adds a connection to the session. It is used until it fails, is
    /// retired, or the session ends; how it went is told by an [`Event`].
    pub fn attach(
        &self,
        pipe: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
        options: LinkOptions,
    ) -> LinkId {
        let (id, notify) = self.shared.with(|c| c.attach(options, Instant::now()));
        spawn(run_link(self.shared.clone(), pipe, id, notify)).detach();
        id
    }

    pub async fn open(&self, metadata: &[u8]) -> std::io::Result<Stream> {
        let id = self.shared.with(|c| c.open(metadata))?;
        Ok(Stream {
            shared: self.shared.clone(),
            id,
            metadata: Bytes::copy_from_slice(metadata),
            on_read: None,
            on_write: None,
        })
    }

    /// The next stream the other end opened.
    pub async fn accept(&self) -> std::io::Result<Stream> {
        loop {
            let notified = self.accept_notify.notified();
            let got = self.shared.with(|c| match c.accepted.pop_front() {
                Some(got) => Ok(Some(got)),
                None => match c.over() {
                    Some(why) => Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        why.to_string(),
                    )),
                    None => Ok(None),
                },
            })?;
            if let Some((id, metadata)) = got {
                return Ok(Stream {
                    shared: self.shared.clone(),
                    id,
                    metadata,
                    on_read: None,
                    on_write: None,
                });
            }
            notified.await;
        }
    }

    /// What happens to the links. Meant for one listener.
    pub fn events(&self) -> async_channel::Receiver<Event> {
        self.events.clone()
    }

    pub fn links(&self) -> Vec<LinkInfo> {
        self.shared.with(|c| c.links(Instant::now()))
    }

    pub fn is_alive(&self) -> bool {
        self.shared.with(|c| c.over().is_none())
    }

    /// Returns once the session has ended, with the reason.
    pub async fn ended(&self) -> String {
        loop {
            let notified = self.over_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(why) = self.over() {
                return why;
            }
            notified.await;
        }
    }

    /// Why the session ended, if it has.
    pub fn over(&self) -> Option<String> {
        self.shared.with(|c| c.over().map(str::to_string))
    }

    pub fn stream_count(&self) -> usize {
        self.shared.with(|c| c.stream_count())
    }

    /// Bytes no link has taken yet, and bytes that had to be sent again.
    pub fn backlog(&self) -> (u64, u64) {
        self.shared.with(|c| (c.backlog(), c.resent))
    }

    /// Bytes sent and received on every link the session ever had.
    pub fn carried(&self) -> (u64, u64) {
        self.shared.with(|c| c.carried)
    }

    pub fn retire(&self, link: LinkId) {
        self.shared.with(|c| c.retire(link, Instant::now()))
    }

    pub fn limit(&self, link: LinkId, send: Option<u64>, receive: Option<u64>) {
        self.shared.with(|c| c.limit(link, send, receive))
    }

    pub fn check_links(&self, silent: Duration) {
        self.shared.with(|c| c.check_links(silent, Instant::now()))
    }

    pub fn abandon(&self, link: LinkId) {
        self.shared.with(|c| c.abandon(link))
    }

    pub fn kill(&self, why: &str) {
        self.shared.with(|c| c.kill(why))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.kill("dropped");
    }
}

async fn run_link(
    shared: Arc<Shared>,
    pipe: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    id: LinkId,
    notify: Arc<Notify>,
) {
    let (mut read, mut write) = tokio::io::split(pipe);
    let reading = async {
        let mut buf = BytesMut::with_capacity(64 * 1024);
        loop {
            buf.reserve(16 * 1024);
            match read.read_buf(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let now = Instant::now();
            let ok = shared.with(|c| {
                loop {
                    match Frame::decode(&mut buf) {
                        Ok(Some((frame, size))) => {
                            if let Err(e) = c.on_frame(id, frame, size, now) {
                                tracing::warn!(link = id, "session broken: {}", e.0);
                                c.kill(e.0);
                                return false;
                            }
                        }
                        Ok(None) => return true,
                        Err(e) => {
                            tracing::warn!(link = id, "unknown frame {}", e.0);
                            return false;
                        }
                    }
                }
            });
            if !ok {
                return;
            }
        }
    };
    let writing = async {
        let mut buf = BytesMut::with_capacity(32 * 1024);
        loop {
            match shared.with(|c| c.next(id, Instant::now(), &mut buf)) {
                Next::Write => {
                    if write.write_all(&buf).await.is_err() || write.flush().await.is_err() {
                        return;
                    }
                }
                Next::Wait(None) => notify.notified().await,
                Next::Wait(Some(until)) => {
                    tokio::select! {
                        _ = notify.notified() => {}
                        _ = tokio::time::sleep_until(until.into()) => {}
                    }
                }
                Next::Close => {
                    if shared.with(|c| c.over().is_some()) {
                        // pipes that encrypt in the background drop what they
                        // still hold: stay until the other end has hung up
                        std::future::pending::<()>().await;
                    }
                    return;
                }
            }
        }
    };
    // a writer stuck on a dead connection must not outlive the decision to
    // give up on it
    let closing = async {
        if let Some(gone) = shared.with(|c| c.gone(id)) {
            while !shared.with(|c| c.closing(id)) {
                gone.notified().await;
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    tokio::select! {
        _ = reading => {}
        _ = writing => {}
        _ = closing => {}
    }
    shared.with(|c| c.detach(id, Ending::Broken, Instant::now()));
    let _ = tokio::time::timeout(Duration::from_secs(1), write.shutdown()).await;
}

type OnBytes = Box<dyn Fn(usize) + Send + Sync + 'static>;

/// One reliable, ordered, two-way stream of a session.
pub struct Stream {
    shared: Arc<Shared>,
    id: u32,
    metadata: Bytes,
    on_read: Option<OnBytes>,
    on_write: Option<OnBytes>,
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Stream({})", self.id)
    }
}

impl Stream {
    pub fn metadata(&self) -> &[u8] {
        &self.metadata
    }

    pub fn set_on_write(&mut self, on_write: impl Fn(usize) + Send + Sync + 'static) {
        self.on_write = Some(Box::new(on_write));
    }

    pub fn set_on_read(&mut self, on_read: impl Fn(usize) + Send + Sync + 'static) {
        self.on_read = Some(Box::new(on_read));
    }

    /// Sends the stream's data as separate packets that may be lost or
    /// overtake each other. See [`Packets`].
    pub fn into_packets(self) -> Packets {
        Packets {
            stream: self,
            incoming: BytesMut::new(),
            outgoing: BytesMut::new(),
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.shared.with(|c| c.drop_stream(self.id));
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let polled = self
            .shared
            .with(|c| c.poll_read(self.id, cx, buf, Instant::now()));
        if let (Poll::Ready(Ok(())), Some(on_read)) = (&polled, &self.on_read) {
            on_read(buf.filled().len() - before);
        }
        polled
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let polled = self.shared.with(|c| c.poll_write(self.id, cx, data));
        if let (Poll::Ready(Ok(n)), Some(on_write)) = (&polled, &self.on_write) {
            on_write(*n);
        }
        polled
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.shared.with(|c| c.finish(self.id));
        Poll::Ready(Ok(()))
    }
}

impl sillad::Pipe for Stream {
    fn protocol(&self) -> &str {
        "kestrel-braid"
    }

    fn remote_addr(&self) -> Option<&str> {
        None
    }
}

/// A stream whose bytes are `[u16 little-endian length][packet]`, over and
/// over, with each packet sent on its own: one that is lost or late holds up
/// none of the others. Both ends of the stream must use it.
pub struct Packets {
    stream: Stream,
    incoming: BytesMut,
    outgoing: BytesMut,
}

impl Packets {
    pub fn metadata(&self) -> &[u8] {
        self.stream.metadata()
    }

    pub fn set_on_read(&mut self, on_read: impl Fn(usize) + Send + Sync + 'static) {
        self.stream.set_on_read(on_read);
    }

    pub fn set_on_write(&mut self, on_write: impl Fn(usize) + Send + Sync + 'static) {
        self.stream.set_on_write(on_write);
    }
}

impl AsyncRead for Packets {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.incoming.is_empty() {
            let this = &*self;
            let polled = this
                .stream
                .shared
                .with(|c| c.poll_packet(this.stream.id, cx));
            match polled {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Ready(Some(packet)) => {
                    self.incoming
                        .extend_from_slice(&(packet.len() as u16).to_le_bytes());
                    self.incoming.extend_from_slice(&packet);
                }
            }
        }
        let n = self.incoming.len().min(buf.remaining());
        buf.put_slice(&self.incoming.split_to(n));
        if let Some(on_read) = &self.stream.on_read {
            on_read(n);
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Packets {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.outgoing.extend_from_slice(data);
        while self.outgoing.len() >= 2 {
            let len = u16::from_le_bytes([self.outgoing[0], self.outgoing[1]]) as usize;
            if self.outgoing.len() < 2 + len {
                break;
            }
            self.outgoing.advance(2);
            let packet = self.outgoing.split_to(len).freeze();
            let id = self.stream.id;
            self.stream
                .shared
                .with(|c| c.send_packet(id, packet, Instant::now()))?;
        }
        if let Some(on_write) = &self.stream.on_write {
            on_write(data.len());
        }
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl sillad::Pipe for Packets {
    fn protocol(&self) -> &str {
        "kestrel-braid-packets"
    }

    fn remote_addr(&self) -> Option<&str> {
        None
    }
}
