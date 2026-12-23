use anyhow::Context;
use ed25519_dalek::Signer;
use futures_concurrency::future::Race;
use futures_util::TryFutureExt;
use geph5_broker_protocol::AccountLevel;
use geph5_ip_to_asn::ip_to_asn_country;
use geph5_misc_rpc::{
    bridge::{B2eMetadata, ObfsProtocol},
    exit::{ClientCryptHello, ClientExitCryptPipe, ClientHello, ExitHello, ExitHelloInner},
    read_prepend_length, write_prepend_length,
};
use mizaru2::{ClientToken, UnblindedSignature};
use moka::future::Cache;
use kestrel_braid::MuxStream;
use picomux::{LivenessConfig, PicoMux};

use sillad::{EitherPipe, Pipe, listener::Listener, tcp::TcpListener};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use stdcode::StdcodeSerializeExt;

use x25519_dalek::{EphemeralSecret, PublicKey};
mod b2e_process;
mod tls;

use crate::{
    CONFIG_FILE, SIGNING_SECRET,
    auth::verify_user,
    broker::{ACCEPT_FREE, broker_loop},
    bw_accounting::bw_accounting_loop,
    ipv6::{EyeballDialer, configure_ipv6_routing, eyeball_addr_for_session},
    proxy::proxy_stream,
    ratelimit::get_ratelimiter,
    session::SessionKey,
};

pub async fn listen_main() -> anyhow::Result<()> {
    configure_ipv6_routing().await?;
    let c2e = c2e_loop();
    let b2e = b2e_loop();
    let broker = broker_loop();
    if CONFIG_FILE.wait().broker.is_none() {
        // Kestrel private mode: no bridges, no public self-checks.
        let devices = CONFIG_FILE
            .wait()
            .kestrel_devices
            .clone()
            .context("no device file")?;
        let state_dir = devices
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        return (
            private_c2e_loop(),
            crate::kestrel::status_loop(),
            crate::kestrel::revocation_loop(devices.clone()),
            crate::kestrel::shield::shield_loop(state_dir, devices),
        )
            .race()
            .await;
    }
    let google_selfcheck = crate::google_selfcheck::google_selfcheck_loop();
    (c2e, broker, b2e, google_selfcheck).race().await
}

/// Kestrel: plain and stealth devices share the client port.
async fn private_c2e_loop() -> anyhow::Result<()> {
    let cookie = sillad_sosistab3::Cookie::new(&geph5_misc_rpc::kestrel::stealth_cookie(
        SIGNING_SECRET.verifying_key().as_bytes(),
    ));
    let mut listener = crate::kestrel::stealth::KestrelListener::bind(
        CONFIG_FILE.wait().c2e_listen,
        cookie,
        CONFIG_FILE.wait().kestrel_allow_plain,
    )
    .await?;
    loop {
        let c2e_raw = listener.accept().await?;
        geph5_rt::spawn(async move {
            if let Err(err) = handle_client(c2e_raw).await {
                tracing::debug!(err = debug(err), "private session ended");
            }
        })
        .detach();
    }
}

async fn c2e_loop() -> anyhow::Result<()> {
    let listener = TcpListener::bind(CONFIG_FILE.wait().c2e_listen).await?;
    let mut listener = sillad_conntest::ConnTestListener::new(listener);
    loop {
        let c2e_raw = match listener.accept().await {
            Ok(conn) => conn,
            Err(err) => {
                tracing::error!(err = debug(err), "error accepting");
                continue;
            }
        };

        let test_addr = async {
            let remote_addr: SocketAddr = c2e_raw.remote_addr().unwrap().parse()?;
            let (asn, country) = ip_to_asn_country(remote_addr.ip()).await?;
            tracing::trace!(asn, country, remote_addr = display(remote_addr), "got ASN");
            if CONFIG_FILE.wait().country_blacklist.contains(&country) {
                anyhow::bail!(
                    "rejected connection from {remote_addr}/AS{asn} in blacklisted country {country}"
                )
            }
            anyhow::Ok((asn, country))
        };
        let (asn, country) = match test_addr.await {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(err = debug(err), "rejected a direct connection");
                continue;
            }
        };
        geph5_rt::spawn(handle_client(crate::direct_count::DirectCountPipe::new(
            c2e_raw, asn, country,
        )))
        .detach()
    }
}

async fn b2e_loop() -> anyhow::Result<()> {
    let mut listener = TcpListener::bind(CONFIG_FILE.wait().b2e_listen).await?;
    let b2e_table: Cache<ObfsProtocol, Arc<b2e_process::B2eListener>> = Cache::builder()
        .time_to_idle(Duration::from_secs(1200))
        .build();
    loop {
        let b2e_raw = match listener.accept().await {
            Ok(conn) => conn,
            Err(err) => {
                tracing::error!(err = debug(err), "error accepting");
                continue;
            }
        };
        let bridge_addr = b2e_raw
            .remote_addr()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let (read, write) = tokio::io::split(b2e_raw);
        let mut b2e_mux = PicoMux::new(read, write);
        b2e_mux.set_liveness(LivenessConfig {
            ping_interval: Duration::from_secs(3600),
            timeout: Duration::from_secs(3600),
        });
        let b2e_table = b2e_table.clone();
        geph5_rt::spawn(async move {
            loop {
                let lala = b2e_mux.accept().await?;
                let b2e_metadata: B2eMetadata = stdcode::deserialize(lala.metadata())?;
                let protocol = b2e_metadata.protocol;
                tracing::trace!(
                    bridge_addr = display(&bridge_addr),
                    "accepting b2e with metadata"
                );

                let send = b2e_table
                    .get_with(protocol.clone(), async {
                        tracing::debug!(
                            bridge_addr = display(&bridge_addr),
                            table_length = display(b2e_table.entry_count()),
                            "creating new b2e metadata"
                        );
                        Arc::new(b2e_process::B2eListener::new(protocol))
                    })
                    .await
                    .sender();
                send.send(lala).await.ok().context("could not accept")?;
            }
            #[allow(unreachable_code)]
            anyhow::Ok(())
        })
        .detach()
    }
}

async fn handle_client(mut client: impl Pipe) -> anyhow::Result<()> {
    let private = CONFIG_FILE.wait().broker.is_none();
    let remote_ip = client
        .remote_addr()
        .and_then(|a| a.parse::<SocketAddr>().ok())
        .map(|a| a.ip());
    // execute the authentication
    let client_hello: ClientHello = if private {
        // a silent or slow peer gets no more than a few seconds
        match tokio::time::timeout(Duration::from_secs(10), read_prepend_length(&mut client)).await
        {
            // another connection for a session this device already has
            Ok(Ok(raw))
                if let Some(ticket) = kestrel_braid::ticket::Ticket::open(
                    &raw,
                    SIGNING_SECRET.verifying_key().as_bytes(),
                ) =>
            {
                return crate::kestrel::links::join(client, ticket, remote_ip).await;
            }
            Ok(Ok(raw)) => match stdcode::deserialize(&raw) {
                Ok(hello) => hello,
                // junk in a hello counts against the address like a bad key
                Err(err) => {
                    if let Some(ip) = remote_ip {
                        crate::kestrel::record_failure(ip);
                    }
                    return Err(err.into());
                }
            },
            // a device dropping a connection it no longer needs (see kestrel::hung_up)
            Ok(Err(err)) if crate::kestrel::hung_up(&err) => {
                anyhow::bail!("closed before its hello")
            }
            _ => {
                if let Some(ip) = remote_ip {
                    crate::kestrel::record_failure(ip);
                }
                anyhow::bail!("no client hello in time")
            }
        }
    } else {
        stdcode::deserialize(&read_prepend_length(&mut client).await?)?
    };
    let device = if private {
        match crate::kestrel::authorize(&client_hello) {
            Ok(device) => {
                let link = crate::kestrel::Link {
                    stealth: client.protocol() == "sosistab3",
                    quantum_safe: matches!(
                        client_hello.crypt_hello,
                        ClientCryptHello::X25519MlKem768(..)
                    ),
                };
                crate::kestrel::note_connection(
                    &device,
                    remote_ip,
                    link.stealth,
                    link.quantum_safe,
                );
                Some((device, link))
            }
            Err(err) => {
                tracing::warn!(
                    ip = debug(remote_ip),
                    err = display(&err),
                    "rejected a connection without a valid device key"
                );
                let revoked = crate::kestrel::revoked_key_user(&client_hello);
                // A device the owner knows learns why, in an answer signed
                // like any exit hello (so it can't be forged) and bound to
                // its own fresh hello (so it can't be replayed). Strangers
                // still get nothing.
                if let Some(refusal) =
                    crate::kestrel::refusal_for(&client_hello, revoked.is_some())
                {
                    tracing::info!(
                        reason = refusal.reason.as_str(),
                        "telling a known device why it was refused"
                    );
                    let inner = ExitHelloInner::Reject(refusal.to_reject());
                    let refused = ExitHello {
                        signature: SIGNING_SECRET.sign(&(&client_hello, &inner).stdcode()),
                        inner,
                    };
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        write_prepend_length(&refused.stdcode(), &mut client),
                    )
                    .await;
                    if revoked.is_none() {
                        // a good key with its clock off: the owner's device,
                        // so no strike against its address
                        crate::kestrel::refused_known_device();
                        return Err(err);
                    }
                }
                crate::kestrel::refused_handshake(revoked, remote_ip);
                return Err(err);
            }
        }
    } else {
        None
    };

    let keys: Option<([u8; 32], [u8; 32])>;
    let exit_hello_inner: ExitHelloInner = match &client_hello.crypt_hello {
        ClientCryptHello::SharedSecretChallenge(key) => {
            let real_ss = client.shared_secret().context("no shared secret")?;
            let mac = blake3::keyed_hash(key, real_ss);
            keys = None;
            ExitHelloInner::SharedSecretResponse(mac)
        }
        ClientCryptHello::X25519(their_epk) => {
            let my_esk = EphemeralSecret::random();
            let my_epk = PublicKey::from(&my_esk);
            let shared_secret = my_esk.diffie_hellman(their_epk);
            let read_key = blake3::derive_key("c2e", shared_secret.as_bytes());
            let write_key = blake3::derive_key("e2c", shared_secret.as_bytes());
            keys = Some((read_key, write_key));
            ExitHelloInner::X25519(my_epk)
        }
        ClientCryptHello::X25519MlKem768(their_epk, encapsulation_key) => {
            let my_esk = EphemeralSecret::random();
            let my_epk = PublicKey::from(&my_esk);
            let shared_secret = my_esk.diffie_hellman(their_epk);
            let (ciphertext, kem_secret) =
                geph5_misc_rpc::kestrel_pq::exit_encapsulate(encapsulation_key)?;
            let (read_key, write_key) =
                geph5_misc_rpc::kestrel_pq::session_keys(shared_secret.as_bytes(), &kem_secret);
            keys = Some((read_key, write_key));
            ExitHelloInner::X25519MlKem768(my_epk, ciphertext)
        }
    };

    let mut is_free = false;
    let session_key;

    let ratelimit = if CONFIG_FILE.wait().broker.is_some() {
        let (level, token, sig): (AccountLevel, ClientToken, UnblindedSignature) =
            stdcode::deserialize(&client_hello.credentials)
                .context("cannot deserialize credentials")?;
        if level == AccountLevel::Free && !ACCEPT_FREE.load(std::sync::atomic::Ordering::Relaxed) {
            anyhow::bail!("free users rejected here")
        }
        verify_user(level, token, sig).await.inspect_err(|e| {
            tracing::warn!(err = debug(e), "**** BAD BAD bad token received ***")
        })?;
        is_free = level == AccountLevel::Free;
        session_key = SessionKey::new(&(level, token));
        get_ratelimiter(level, token, session_key).await
    } else if let Some((device, _)) = &device {
        session_key = SessionKey::new(&("kestrel", &device.name));
        tracing::info!(device = display(&device.name), "device connected");
        crate::kestrel::device_ratelimiter(device, session_key).await
    } else {
        anyhow::bail!("no broker and no device: refusing")
    };

    let exit_hello = ExitHello {
        inner: exit_hello_inner.clone(),
        signature: SIGNING_SECRET.sign(&(client_hello, exit_hello_inner).stdcode()),
    };
    write_prepend_length(&exit_hello.stdcode(), &mut client).await?;

    let client = match &device {
        Some((device, _)) => EitherPipe::Left(crate::kestrel::UsagePipe::new(client, device)),
        None => EitherPipe::Right(client),
    };
    let client = if let Some((read_key, write_key)) = keys {
        EitherPipe::Left(ClientExitCryptPipe::new(client, read_key, write_key))
    } else {
        EitherPipe::Right(client)
    };

    // Kestrel: a session that may outlive this connection, if the device asks
    let mut links = None;
    let mux = match &device {
        Some((device, _)) if crate::kestrel::links::enabled() => {
            // devices always say something at once
            let (id, mut client) = tokio::time::timeout(
                Duration::from_secs(120),
                kestrel_braid::greeting::receive(client),
            )
            .await
            .context("silent after its handshake")??;
            match id {
                Some(id) => {
                    kestrel_braid::greeting::welcome(&mut client).await?;
                    let started = crate::kestrel::links::start(device, id, client)?;
                    let session = started.session.clone();
                    links = Some(started);
                    Mux::Links(session)
                }
                None => Mux::Pico(pico_mux(client, private)),
            }
        }
        _ => Mux::Pico(pico_mux(client, private)),
    };
    // Kestrel: revoking the device (or replacing its key) ends this session
    let live = device
        .as_ref()
        .map(|(device, _)| crate::kestrel::track_session(device));
    if let Some((device, _)) = &device
        && !crate::kestrel::still_allowed(device)
    {
        anyhow::bail!("the device was revoked as it connected");
    }
    let revoked = async {
        match &live {
            Some(live) => live.cut().await,
            None => std::future::pending().await,
        }
    };

    let serve = async {
        let mut sess_metadata = None;
        let eyeball_addr = eyeball_addr_for_session(session_key);
        let dialer = EyeballDialer::new(eyeball_addr);
        loop {
            let stream: MuxStream = mux.accept().await?;
            let metadata = String::from_utf8_lossy(stream.metadata()).to_string();

            // special metadata forms

            // The first JSON stream sets session metadata. Later JSON streams can be rich tunnel
            // commands and must be forwarded to proxy_stream.
            if sess_metadata.is_none()
                && let Ok(new_sess_metadata) = serde_json::from_str::<serde_json::Value>(&metadata)
            {
                sess_metadata = Some(Arc::new(match &device {
                    Some((device, link)) => {
                        crate::kestrel::tag_metadata(Some(new_sess_metadata), device, *link)
                    }
                    None => new_sess_metadata,
                }));
                continue;
            }

            // the legacy one is "dummy" and does not enforce, due to client  bugs
            if metadata == "!bw-accounting" {
                geph5_rt::spawn(
                    bw_accounting_loop(ratelimit.bw_account(), stream)
                        .inspect_err(|e| tracing::warn!(err = debug(e), "bw_accounting_loop died")),
                )
                .detach();
                continue;
            }
            if metadata == "!bw-accounting-2" {
                ratelimit.enable_bw();
                geph5_rt::spawn(
                    bw_accounting_loop(ratelimit.bw_account(), stream)
                        .inspect_err(|e| tracing::warn!(err = debug(e), "bw_accounting_loop died")),
                )
                .detach();
                continue;
            }

            let sess_metadata = sess_metadata.clone().unwrap_or_else(|| {
                Arc::new(match &device {
                    Some((device, link)) => crate::kestrel::tag_metadata(None, device, *link),
                    None => serde_json::Value::Null,
                })
            });
            let dialer = dialer.clone();
            geph5_rt::spawn(
                proxy_stream(
                    dialer,
                    sess_metadata.clone(),
                    ratelimit.clone(),
                    stream,
                    is_free,
                )
                .map_err(|e| tracing::trace!(err = debug(e), "stream died with")),
            )
            .detach();
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    };
    let cut = async {
        revoked.await;
        mux.kill("the device is no longer allowed");
        anyhow::bail!("the device is no longer allowed")
    };
    let ended = (serve, cut).race().await;
    drop(links);
    ended
}

fn pico_mux(client: impl Pipe, private: bool) -> PicoMux {
    let (client_read, client_write) = tokio::io::split(client);
    let mut mux = PicoMux::new(client_read, client_write);
    if private {
        // Kestrel: a device that vanished (sleep, lost network) is noticed
        // in a few minutes: a ping after each idle minute, three misses
        mux.set_liveness_misses(3);
        mux.set_liveness(LivenessConfig {
            ping_interval: Duration::from_secs(60),
            timeout: Duration::from_secs(30),
        });
    } else {
        mux.set_liveness(LivenessConfig {
            ping_interval: Duration::from_secs(1800),
            timeout: Duration::from_secs(300),
        });
    }
    mux.set_debloat(true);
    mux
}

/// What carries a client's streams.
enum Mux {
    /// One connection, and gone with it.
    Pico(PicoMux),
    /// Kestrel: as many connections as it takes.
    Links(Arc<kestrel_braid::Session>),
}

impl Mux {
    async fn accept(&self) -> std::io::Result<MuxStream> {
        Ok(match self {
            Mux::Pico(mux) => mux.accept().await?.into(),
            Mux::Links(session) => session.accept().await?.into(),
        })
    }

    fn kill(&self, why: &str) {
        match self {
            Mux::Pico(mux) => mux.kill(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                why.to_string(),
            )),
            Mux::Links(session) => session.kill(why),
        }
    }
}
