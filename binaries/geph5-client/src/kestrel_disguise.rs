//! Kestrel: the disguised link. On networks that block the exits' addresses
//! or random-looking traffic, the device reaches its exit inside an ordinary
//! HTTPS WebSocket to a site on the owner's Cloudflare zone, which hands the
//! bytes to the exit. Inside runs the same stealth link and handshake as
//! always, so the site and Cloudflare see only ciphertext, and the exit still
//! checks the device key.
//!
//! The WebSocket sends a ping every 20 seconds: Cloudflare closes WebSockets
//! that stay quiet for 100.

use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use sillad::{Pipe, dialer::Dialer};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio_rustls::rustls::{self, pki_types::ServerName};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest, http::HeaderValue};

trait Duplex: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Duplex for T {}

const PING_EVERY: Duration = Duration::from_secs(20);
/// Bytes buffered between the engine and the WebSocket in each direction.
const BUFFER: usize = 256 * 1024;
/// How long a name lookup may take before the addresses looked up earlier
/// are used instead. Inside the Apple tunnel a lookup goes through the tunnel
/// it is trying to open, so it never answers until the link is up.
const LOOKUP: Duration = Duration::from_secs(3);
/// How long one address may take to accept the TCP connection.
const CONNECT: Duration = Duration::from_secs(5);

/// Dials `wss://host[:port]/path` (or `ws://127.0.0.1:port/path`, for tests).
pub struct DisguiseDialer {
    pub url: String,
    /// The host's addresses as looked up before the tunnel took over lookups
    /// (empty if there are none): used when this lookup fails or hangs.
    pub addrs: Vec<SocketAddr>,
}

/// How long each new address waits for the ones already trying before it
/// joins them (a dead address doesn't hold up a live one).
const STAGGER: Duration = Duration::from_millis(250);

/// Connects to the first of the host's addresses to answer. The addresses
/// looked up earlier start at once, beginning at a different one each time
/// (a dead one doesn't always go first); the lookup runs alongside, and what
/// it finds goes to the front of the queue. A new address starts every
/// `STAGGER` while the others are still trying. The TLS name is the host
/// either way, so any of them reaches only the real edge.
async fn connect_first(
    host: &str,
    port: u16,
    earlier: &[SocketAddr],
) -> io::Result<(tokio::net::TcpStream, SocketAddr)> {
    use futures_util::stream::FuturesUnordered;
    use rand::Rng;

    let mut queue: std::collections::VecDeque<SocketAddr> = {
        let mut v = earlier.to_vec();
        if v.len() > 1 {
            let start = rand::rng().random_range(0..v.len());
            v.rotate_left(start);
        }
        v.into()
    };
    let lookup = tokio::time::timeout(LOOKUP, tokio::net::lookup_host((host.to_string(), port)));
    tokio::pin!(lookup);
    let mut lookup_note: Option<String> = None;
    let mut tried: Vec<SocketAddr> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut connecting = FuturesUnordered::new();
    let mut stagger = tokio::time::interval(STAGGER);
    stagger.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        if lookup_note.is_some() && queue.is_empty() && connecting.is_empty() {
            break;
        }
        tokio::select! {
            r = &mut lookup, if lookup_note.is_none() => {
                lookup_note = Some(match r {
                    Ok(Ok(found)) => {
                        let found: Vec<SocketAddr> = found.collect();
                        let n = found.len();
                        for a in found.into_iter().rev() {
                            if !tried.contains(&a) && !queue.contains(&a) {
                                queue.push_front(a);
                            }
                        }
                        format!("found {n}")
                    }
                    Ok(Err(err)) => {
                        tracing::debug!(host, err = debug(&err), "could not look up the disguised address");
                        format!("lookup failed: {err}")
                    }
                    Err(_) => {
                        tracing::debug!(host, "looking up the disguised address took too long");
                        format!("lookup took over {}s", LOOKUP.as_secs())
                    }
                });
            }
            _ = stagger.tick(), if !queue.is_empty() => {
                let a = queue.pop_front().expect("queue is not empty");
                tried.push(a);
                connecting.push(async move { (a, tokio::time::timeout(CONNECT, tokio::net::TcpStream::connect(a)).await) });
            }
            Some((a, r)) = connecting.next(), if !connecting.is_empty() => match r {
                Ok(Ok(tcp)) => {
                    let source = if earlier.contains(&a) { "looked up before the tunnel" } else { "lookup" };
                    tracing::debug!(host, addr = %a, source, "reached the disguised address");
                    return Ok((tcp, a));
                }
                Ok(Err(err)) => errors.push(format!("{a}: {err}")),
                Err(_) => errors.push(format!("{a}: no answer in {}s", CONNECT.as_secs())),
            },
        }
    }
    let note = lookup_note.unwrap_or_default();
    Err(if tried.is_empty() {
        io::Error::new(io::ErrorKind::NotFound, format!("{host} has no address ({note})"))
    } else {
        // timed out everywhere, or refused somewhere
        let kind = if errors.iter().all(|e| e.contains("no answer in")) {
            io::ErrorKind::TimedOut
        } else {
            io::ErrorKind::ConnectionRefused
        };
        io::Error::new(kind, format!("{host}: no address answered ({note}; {})", errors.join(", ")))
    })
}

/// Splits a `wss://` URL into its host, port and path, or None if it is
/// anything else. Plain `ws://` only to this machine's loopback (tests).
pub fn parse_url(url: &str) -> Option<(String, u16, String)> {
    let (rest, tls) = match url.strip_prefix("wss://") {
        Some(rest) => (rest, true),
        None => (url.strip_prefix("ws://127.0.0.1:")?, false),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match (tls, authority.rsplit_once(':')) {
        (true, Some((h, p))) => (h, p.parse().ok()?),
        (true, None) => (authority, 443),
        (false, _) => ("127.0.0.1", authority.parse().ok()?),
    };
    let ok_host = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    let ok_path = path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/-_.~".contains(c));
    (ok_host && ok_path).then(|| (host.to_ascii_lowercase(), port, path.to_string()))
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: std::sync::LazyLock<Arc<rustls::ClientConfig>> =
        std::sync::LazyLock::new(|| {
            let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
            cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
            Arc::new(cfg)
        });
    CONFIG.clone()
}

#[async_trait]
impl Dialer for DisguiseDialer {
    type P = DisguisePipe;

    async fn dial(&self) -> io::Result<DisguisePipe> {
        let bad = |e: String| io::Error::new(io::ErrorKind::InvalidInput, e);
        let (host, port, _) = parse_url(&self.url).ok_or_else(|| bad("not a wss:// address".into()))?;
        // addresses looked up beforehand only ever stand in for a wss:// name
        // (plain ws:// is loopback-only, for tests)
        let earlier: &[SocketAddr] = if self.url.starts_with("wss://") { &self.addrs } else { &[] };
        let (tcp, addr) = connect_first(&host, port, earlier).await?;
        tcp.set_nodelay(true)?;
        let stream: Box<dyn Duplex> = if self.url.starts_with("wss://") {
            let name = ServerName::try_from(host.clone()).map_err(|e| bad(e.to_string()))?;
            Box::new(
                tokio_rustls::TlsConnector::from(tls_config())
                    .connect(name, tcp)
                    .await?,
            )
        } else {
            Box::new(tcp)
        };
        let mut request = self
            .url
            .as_str()
            .into_client_request()
            .map_err(|e| bad(e.to_string()))?;
        request.headers_mut().insert(
            "User-Agent",
            HeaderValue::from_static("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15"),
        );
        let (ws, _) = tokio_tungstenite::client_async(request, stream)
            .await
            .map_err(|e| io::Error::new(io::ErrorKind::ConnectionRefused, e.to_string()))?;
        let (ours, theirs) = tokio::io::duplex(BUFFER);
        tokio::spawn(pump(ws, theirs));
        Ok(DisguisePipe {
            inner: ours,
            remote: addr.to_string(),
        })
    }
}

/// Moves bytes between the engine's end of the pipe and the WebSocket until
/// either side closes.
async fn pump<S>(ws: tokio_tungstenite::WebSocketStream<S>, pipe: DuplexStream)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut sink, mut stream) = ws.split();
    let (mut from_engine, mut to_engine) = tokio::io::split(pipe);
    let mut buf = vec![0u8; 32 * 1024];
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    loop {
        tokio::select! {
            n = from_engine.read(&mut buf) => match n {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sink.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
                        break;
                    }
                }
            },
            msg = stream.next() => match msg {
                Some(Ok(Message::Binary(data))) => {
                    if to_engine.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                // pings are answered by the library; text and pongs mean nothing here
                Some(Ok(_)) => {}
            },
            _ = ping.tick() => {
                if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = sink.close().await;
    let _ = to_engine.shutdown().await;
}

pub struct DisguisePipe {
    inner: DuplexStream,
    remote: String,
}

impl tokio::io::AsyncRead for DisguisePipe {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for DisguisePipe {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl Pipe for DisguisePipe {
    fn protocol(&self) -> &str {
        "kestrel-disguise"
    }

    /// The Cloudflare address it reached (the session code wants an address).
    fn remote_addr(&self) -> Option<&str> {
        Some(&self.remote)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An edge that reads the TLS ClientHello, reports the name it asked
    /// for, and hangs up (the dial then fails at TLS, which is fine here).
    async fn sni_edge() -> (SocketAddr, tokio::sync::oneshot::Receiver<Option<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor =
                tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), tcp);
            if let Ok(start) = acceptor.await {
                let _ = tx.send(start.client_hello().server_name().map(str::to_string));
            }
        });
        (addr, rx)
    }

    #[tokio::test]
    async fn an_address_looked_up_earlier_is_dialled_with_the_real_name() {
        // the name has no address anywhere; only the earlier address leads to
        // the edge, and the TLS name must still be the edge's own
        let (addr, sni) = sni_edge().await;
        let dialer = DisguiseDialer {
            url: "wss://kestrel-test.invalid/k".into(),
            addrs: vec![addr],
        };
        let started = std::time::Instant::now();
        let _ = tokio::time::timeout(Duration::from_secs(10), dialer.dial()).await;
        let name = tokio::time::timeout(Duration::from_secs(5), sni).await.unwrap().unwrap();
        assert_eq!(name.as_deref(), Some("kestrel-test.invalid"));
        // it didn't wait for the lookup to give up first
        assert!(started.elapsed() < LOOKUP, "took {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn a_dead_address_does_not_hold_up_a_live_one() {
        let (addr, sni) = sni_edge().await;
        // 192.0.2.1 (TEST-NET-1) answers nothing; whichever goes first, the
        // live edge must be reached well before the dead one gives up
        let dialer = DisguiseDialer {
            url: "wss://kestrel-test.invalid/k".into(),
            addrs: vec!["192.0.2.1:443".parse().unwrap(), addr],
        };
        let started = std::time::Instant::now();
        let _ = tokio::time::timeout(Duration::from_secs(10), dialer.dial()).await;
        let name = tokio::time::timeout(Duration::from_secs(5), sni).await.unwrap().unwrap();
        assert_eq!(name.as_deref(), Some("kestrel-test.invalid"));
        assert!(started.elapsed() < CONNECT, "took {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn plain_ws_never_uses_addresses_looked_up_earlier() {
        // a plain-text upgrade (with its secret path) must never go to an
        // address from the list: only to the loopback port in the URL
        let (addr, sni) = sni_edge().await;
        let dialer = DisguiseDialer {
            url: "ws://127.0.0.1:9/k/secret".into(),
            addrs: vec![addr],
        };
        assert!(dialer.dial().await.is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(500), sni).await.is_err(),
            "the earlier address was dialled"
        );
    }

    #[tokio::test]
    async fn a_dial_reaches_the_edge_and_a_name_with_no_address_is_an_error() {
        // the edge here is a plain WebSocket on loopback that echoes
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                if msg.is_binary() && ws.send(msg).await.is_err() {
                    break;
                }
            }
        });
        let dialer = DisguiseDialer {
            url: format!("ws://127.0.0.1:{port}/k/test"),
            addrs: vec![],
        };
        // loopback needs no lookup: proves the echo edge works
        let mut pipe = dialer.dial().await.unwrap();
        pipe.write_all(b"hello").await.unwrap();
        let mut back = [0u8; 5];
        pipe.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"hello");
        // and a dialer with nothing to try says so instead of hanging
        let nowhere = DisguiseDialer {
            url: "wss://kestrel-test.invalid/k".into(),
            addrs: vec![],
        };
        let err = nowhere.dial().await.err().expect("no address to dial");
        assert!(err.to_string().contains("kestrel-test.invalid"), "{err}");
    }

    #[test]
    fn only_wss_addresses_with_plain_hosts_and_paths() {
        assert_eq!(
            parse_url("wss://edge.example.dev/k/abc-123"),
            Some(("edge.example.dev".into(), 443, "/k/abc-123".into()))
        );
        assert_eq!(
            parse_url("wss://Edge.example.dev:8443"),
            Some(("edge.example.dev".into(), 8443, "/".into()))
        );
        assert_eq!(
            parse_url("ws://127.0.0.1:8790/k/abc"),
            Some(("127.0.0.1".into(), 8790, "/k/abc".into()))
        );
        for bad in [
            "ws://edge.example.dev/k",
            "ws://localhost:8790/k",
            "ws://127.0.0.1/k",
            "https://edge.example.dev/k",
            "wss:///k",
            "wss://edge.example.dev:x/k",
            "wss://user@edge.example.dev/k",
            "wss://edge.example.dev/k?x=1",
        ] {
            assert!(parse_url(bad).is_none(), "{bad}");
        }
    }
}
