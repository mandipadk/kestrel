//! Sessions over real sockets and real time.

use std::{sync::Arc, time::Duration};

use geph5_rt::{block_on, spawn};
use kestrel_braid::{
    Config, Ending, Event, LinkOptions, Role, Session,
    greeting::{self, Reply, SessionId},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, duplex},
    net::{TcpListener, TcpStream},
    time::timeout,
};

async fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (a, b) = tokio::join!(
        TcpStream::connect(listener.local_addr().unwrap()),
        listener.accept()
    );
    (a.unwrap(), b.unwrap().0)
}

fn pair() -> (Arc<Session>, Arc<Session>) {
    (
        Arc::new(Session::new(Role::Client, Config::default())),
        Arc::new(Session::new(Role::Server, Config::default())),
    )
}

async fn echo_server(server: Arc<Session>) {
    while let Ok(stream) = server.accept().await {
        spawn(async move {
            let (mut r, mut w) = tokio::io::split(stream);
            let _ = tokio::io::copy(&mut r, &mut w).await;
            let _ = w.shutdown().await;
        })
        .detach();
    }
}

#[test]
fn streams_outlive_every_connection_they_were_on() {
    block_on(async {
        let (client, server) = pair();
        spawn(echo_server(server.clone())).detach();
        // a new connection every 150 ms, each cut 400 ms after it started
        let (c, s) = (client.clone(), server.clone());
        let churn = spawn(async move {
            loop {
                let (a, b) = tcp_pair().await;
                let id = c.attach(a, LinkOptions::default());
                s.attach(b, LinkOptions::default());
                let c = c.clone();
                spawn(async move {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    c.abandon(id);
                })
                .detach();
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        });
        let mut tasks = vec![];
        for i in 0..20u8 {
            let client = client.clone();
            tasks.push(spawn(async move {
                let stream = client.open(b"echo").await.unwrap();
                let (mut r, mut w) = tokio::io::split(stream);
                let send = async {
                    for round in 0..40u32 {
                        let block = vec![i ^ round as u8; 20_000];
                        w.write_all(&block).await.unwrap();
                        tokio::time::sleep(Duration::from_millis(40)).await;
                    }
                    w.shutdown().await.unwrap();
                };
                let receive = async {
                    let mut all = vec![];
                    r.read_to_end(&mut all).await.unwrap();
                    all
                };
                let (_, all) = tokio::join!(send, receive);
                assert_eq!(all.len(), 800_000);
                for (round, block) in all.chunks(20_000).enumerate() {
                    assert!(block.iter().all(|b| *b == i ^ round as u8));
                }
            }));
        }
        for task in tasks {
            timeout(Duration::from_secs(60), task).await.unwrap();
        }
        churn.cancel().await;
        let mut ended = 0;
        let events = client.events();
        while let Ok(event) = events.try_recv() {
            ended += matches!(event, Event::LinkEnded(..)) as u32;
        }
        assert!(ended >= 8, "only {ended} connections were cut");
    })
}

#[test]
fn a_gigabyte_a_second_or_so() {
    block_on(async {
        let (client, server) = pair();
        let (a, b) = tcp_pair().await;
        client.attach(a, LinkOptions::default());
        server.attach(b, LinkOptions::default());
        let mut up = client.open(b"").await.unwrap();
        let mut down = server.accept().await.unwrap();
        let start = std::time::Instant::now();
        let total = 1usize << 30;
        let sending = spawn(async move {
            let block = vec![3u8; 256 * 1024];
            for _ in 0..total / block.len() {
                up.write_all(&block).await.unwrap();
            }
            up.shutdown().await.unwrap();
            up
        });
        let mut got = 0;
        let mut buf = vec![0; 256 * 1024];
        loop {
            let n = down.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            got += n;
        }
        assert_eq!(got, total);
        println!(
            "{:.0} MB/s over loopback",
            total as f64 / 1e6 / start.elapsed().as_secs_f64()
        );
        drop(sending.await);
    })
}

#[test]
fn packets_go_across_whole() {
    block_on(async {
        let (client, server) = pair();
        let (a, b) = tcp_pair().await;
        client.attach(a, LinkOptions::default());
        server.attach(b, LinkOptions::default());
        let mut near = client.open(b"udp").await.unwrap().into_packets();
        let mut far = server.accept().await.unwrap().into_packets();
        for len in [1usize, 0, 1400, 9000] {
            let mut framed = (len as u16).to_le_bytes().to_vec();
            framed.extend(vec![len as u8; len]);
            // in two halves, as a buffered writer might
            near.write_all(&framed[..1]).await.unwrap();
            near.write_all(&framed[1..]).await.unwrap();
            let mut got = vec![0; framed.len()];
            timeout(Duration::from_secs(5), far.read_exact(&mut got))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(got, framed);
        }
        near.shutdown().await.unwrap();
        drop(near);
        let mut rest = vec![];
        timeout(Duration::from_secs(5), far.read_to_end(&mut rest))
            .await
            .expect("the far end never heard that it ended")
            .unwrap();
        assert!(rest.is_empty());
    })
}

#[test]
fn ending_a_session_ends_it_everywhere() {
    block_on(async {
        let (client, server) = pair();
        let (a, b) = tcp_pair().await;
        client.attach(a, LinkOptions::default());
        server.attach(b, LinkOptions::default());
        let mut near = client.open(b"").await.unwrap();
        near.write_all(b"hi").await.unwrap();
        let mut far = server.accept().await.unwrap();
        server.kill("no longer allowed");
        let mut buf = vec![];
        timeout(Duration::from_secs(3), near.read_to_end(&mut buf))
            .await
            .unwrap()
            .unwrap_err();
        assert!(!client.is_alive());
        assert!(client.open(b"").await.is_err());
        assert!(client.accept().await.is_err());
        assert!(far.write_all(b"x").await.is_err());
        // and the connection itself is closed
        let mut endings = vec![];
        let events = client.events();
        while let Ok(Ok(event)) = timeout(Duration::from_secs(3), events.recv()).await {
            if let Event::LinkEnded(_, ending) = event {
                endings.push(ending);
                break;
            }
        }
        assert_eq!(endings, [Ending::SessionOver]);
    })
}

const HELLO: SessionId = [7; 16];

#[test]
fn both_ends_new() {
    block_on(async {
        {
            let (mut near, far) = duplex(1 << 16);
            greeting::greet(&mut near, HELLO).await.unwrap();
            let (hello, mut far) = greeting::receive(far).await.unwrap();
            assert_eq!(hello, Some(HELLO));
            greeting::welcome(&mut far).await.unwrap();
            let (reply, near) = greeting::read_reply(near).await.unwrap();
            assert_eq!(reply, Reply::Welcome);
            let (client, server) = pair();
            client.attach(near, LinkOptions::default());
            server.attach(far, LinkOptions::default());
            let mut a = client.open(b"meta").await.unwrap();
            a.write_all(b"hello").await.unwrap();
            let mut b = server.accept().await.unwrap();
            assert_eq!(b.metadata(), b"meta");
            let mut got = [0; 5];
            b.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"hello");
        }
    })
}

fn picomux_on(pipe: impl AsyncRead + AsyncWrite + Send + 'static) -> picomux::PicoMux {
    let (r, w) = tokio::io::split(pipe);
    picomux::PicoMux::new(r, w)
}

async fn picomux_works(near: &picomux::PicoMux, far: &picomux::PicoMux) {
    let mut a = near.open(b"meta").await.unwrap();
    a.write_all(b"hello").await.unwrap();
    let mut b = far.accept().await.unwrap();
    assert_eq!(b.metadata(), b"meta");
    let mut got = [0; 5];
    b.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"hello");
}

#[test]
fn a_new_client_and_an_old_exit() {
    block_on(async {
        let (mut near, far) = duplex(1 << 16);
        let far = picomux_on(far);
        greeting::greet(&mut near, HELLO).await.unwrap();
        let (reply, near) = timeout(Duration::from_secs(5), greeting::read_reply(near))
            .await
            .expect("the old exit said nothing")
            .unwrap();
        assert_eq!(reply, Reply::OnlyPicomux);
        let near = picomux_on(near);
        picomux_works(&near, &far).await;
    })
}

#[test]
fn an_old_client_and_a_new_exit() {
    block_on(async {
        let (near, far) = duplex(1 << 16);
        let near = picomux_on(near);
        let opening = spawn(async move {
            let mut a = near.open(b"meta").await.unwrap();
            a.write_all(b"hello").await.unwrap();
            (near, a)
        });
        let (hello, far) = greeting::receive(far).await.unwrap();
        assert_eq!(hello, None);
        let (r, w) = tokio::io::split(far);
        let far = picomux::PicoMux::new(r, w);
        let mut b = far.accept().await.unwrap();
        assert_eq!(b.metadata(), b"meta");
        let mut got = [0; 5];
        b.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello");
        drop(opening.await);
    })
}
