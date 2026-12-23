//! Sessions that outlive their connections, on the exit's side.
//!
//! A device starts a session with a full handshake (`listen::handle_client`)
//! and adds links to it with tickets. When its last link is gone the session
//! stays for a while: the sites it was talking to are none the wiser, and the
//! device picks up where it was on its next link.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use anyhow::Context as _;
use ed25519_dalek::Signer;
use geph5_misc_rpc::{exit::ClientExitCryptPipe, kestrel::now_secs};
use kestrel_braid::{
    Config, LinkOptions, Role, Session,
    greeting::SessionId,
    ticket::{self, Secret, Ticket},
};
use sillad::Pipe;
use tokio::io::AsyncWriteExt;

use super::{Device, UsagePipe};
use crate::{CONFIG_FILE, SIGNING_SECRET};

/// The most sessions one device may have. An app needs one; restarts and a
/// second app on the same key leave a few behind until they expire.
const SESSIONS_PER_DEVICE: usize = 8;
/// The most links one session may have at once.
const LINKS_PER_SESSION: usize = 48;
/// One that has said nothing for this long may go when another needs its place:
/// a device doesn't have nearly as many that work.
const DEAD_AFTER: Duration = Duration::from_secs(1);

struct Entry {
    session: Arc<Session>,
    secret: Secret,
    device: Device,
    used: Mutex<ticket::Used>,
    /// When it last got a link.
    linked: Mutex<Instant>,
}

static SESSIONS: LazyLock<Mutex<HashMap<SessionId, Arc<Entry>>>> = LazyLock::new(Default::default);

/// Forgets the session when whoever serves it is done.
pub struct Registered {
    id: SessionId,
    pub session: Arc<Session>,
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.session.kill("closed");
        let mut sessions = SESSIONS.lock().unwrap();
        if sessions
            .get(&self.id)
            .is_some_and(|e| Arc::ptr_eq(&e.session, &self.session))
        {
            sessions.remove(&self.id);
        }
    }
}

/// Starts a session on its first link, `pipe`. The caller serves its streams.
pub fn start(device: &Device, id: SessionId, pipe: impl Pipe) -> anyhow::Result<Registered> {
    let secret = Secret::new(pipe.shared_secret().context("no shared secret")?, id);
    let session = Arc::new(Session::new(Role::Server, Config::default()));
    let entry = Arc::new(Entry {
        session: session.clone(),
        secret,
        device: Device {
            name: device.name.clone(),
            pubkey: device.pubkey.clone(),
        },
        used: Mutex::default(),
        linked: Mutex::new(Instant::now()),
    });
    {
        let mut sessions = SESSIONS.lock().unwrap();
        // made by the device at random: the same one twice is no accident
        anyhow::ensure!(!sessions.contains_key(&id), "that session exists");
        make_room(&sessions, device);
        sessions.insert(id, entry);
    }
    session.attach(pipe, LinkOptions::default());
    Ok(Registered { id, session })
}

/// Ends a device's most forgotten session if it has as many as it may.
fn make_room(sessions: &HashMap<SessionId, Arc<Entry>>, device: &Device) {
    let mut theirs: Vec<_> = sessions
        .values()
        .filter(|e| e.device.name == device.name && e.session.is_alive())
        .collect();
    if theirs.len() < SESSIONS_PER_DEVICE {
        return;
    }
    theirs.sort_by_key(|e| (!e.session.links().is_empty(), *e.linked.lock().unwrap()));
    if let Some(oldest) = theirs.first() {
        tracing::info!(
            device = display(&device.name),
            "ending the device's oldest session"
        );
        oldest.session.kill("the device has too many sessions");
    }
}

/// A connection that began with a ticket: adds it to its session, and returns
/// at once (the session looks after it from here).
pub async fn join(
    mut pipe: impl Pipe,
    ticket: Ticket,
    remote_ip: Option<IpAddr>,
) -> anyhow::Result<()> {
    let entry = SESSIONS.lock().unwrap().get(&ticket.session).cloned();
    let Some(entry) = entry.filter(|e| e.session.is_alive()) else {
        // Most likely this exit restarted. Say so, signed, or the device would
        // keep trying; no strike: only a device knows this exit's key, and
        // without it this wasn't taken for a ticket.
        let signature = SIGNING_SECRET.sign(&ticket::gone_message(&ticket));
        let mut out = vec![ticket::GONE];
        out.extend_from_slice(&signature.to_bytes());
        pipe.write_all(&out).await?;
        pipe.flush().await?;
        // let it be read before the connection closes
        tokio::time::sleep(Duration::from_millis(500)).await;
        anyhow::bail!("a ticket for a session that is gone");
    };
    if !entry.secret.made(&ticket) {
        if let Some(ip) = remote_ip {
            super::record_failure(ip);
        }
        anyhow::bail!("a forged ticket");
    }
    anyhow::ensure!(
        entry.used.lock().unwrap().take(ticket.number),
        "a ticket used before"
    );
    if !super::still_allowed(&entry.device) {
        entry.session.kill("the device is no longer allowed");
        anyhow::bail!("the device is no longer allowed");
    }
    let links = entry.session.links();
    if links.len() >= LINKS_PER_SESSION {
        let dead = links
            .iter()
            .filter(|l| l.silent_for > DEAD_AFTER)
            .max_by_key(|l| (l.suspect, l.silent_for));
        entry.session.abandon(dead.context("too many links")?.id);
    }
    let stealth = pipe.protocol() == "sosistab3";
    super::note_link(&entry.device, remote_ip, stealth);
    pipe.write_all(&[ticket::ACCEPTED]).await?;
    pipe.flush().await?;
    // (others may have joined in the meantime)
    anyhow::ensure!(
        entry.session.links().len() < LINKS_PER_SESSION + 4,
        "too many links"
    );
    let keys = entry.secret.link_keys(ticket.number);
    let pipe = ClientExitCryptPipe::new(
        UsagePipe::new(pipe, &entry.device),
        keys.client_to_exit,
        keys.exit_to_client,
    );
    let kind = match remote_ip {
        Some(ip) if ip.is_loopback() => "disguised",
        _ => "direct",
    };
    let options = LinkOptions {
        kind: kind.into(),
        send_limit: (ticket.limit != u64::MAX).then_some(ticket.limit),
        ..Default::default()
    };
    entry.session.attach(pipe, options);
    *entry.linked.lock().unwrap() = Instant::now();
    tracing::debug!(
        device = display(&entry.device.name),
        links = entry.session.links().len(),
        at = now_secs(),
        "a session got another link"
    );
    Ok(())
}

/// Whether devices may start such sessions here.
pub fn enabled() -> bool {
    CONFIG_FILE.wait().kestrel_links
}
