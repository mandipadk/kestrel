use std::{
    fmt::Debug,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    str::FromStr,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use anyhow::Context;
use bytes::Bytes;

use globset::{Glob, GlobSet};
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use simple_dns::{CLASS, Name, Packet, PacketFlag, QCLASS, QTYPE, Question, TYPE, rdata::RData};
use tokio::sync::Semaphore;

mod udp;

const DNS_MAX_CONNECTIONS: usize = 1000;
const DNS_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
static DNS_REQUEST_SLOTS: Semaphore = Semaphore::const_new(DNS_MAX_CONNECTIONS);

#[derive(Serialize, Deserialize, Clone, Debug, Copy, Default)]
pub struct FilterOptions {
    #[serde(default)]
    pub nsfw: bool,
    #[serde(default)]
    pub ads: bool,
}

impl FilterOptions {
    pub async fn check_host(&self, name: &str) -> anyhow::Result<()> {
        tracing::trace!(filter = debug(self), name, "checking against filter");
        static NSFW_LIST: LazyLock<Cache<(), Arc<GlobSet>>> = LazyLock::new(|| {
            Cache::builder()
                .time_to_live(Duration::from_secs(86400))
                .build()
        });
        static ADS_LIST: LazyLock<Cache<(), Arc<GlobSet>>> = LazyLock::new(|| {
            Cache::builder()
                .time_to_live(Duration::from_secs(86400))
                .build()
        });

        if self.nsfw
            && NSFW_LIST
                .try_get_with((), async move {
                    anyhow::Ok(Arc::new(
                        parse_oisd("https://nsfw.oisd.nl/domainswild").await?,
                    ))
                })
                .await
                .map_err(|e| anyhow::anyhow!(e))?
                .is_match(name)
        {
            anyhow::bail!("blocking NSFW domain")
        }
        if self.ads
            && ADS_LIST
                .try_get_with((), async move {
                    anyhow::Ok(Arc::new(
                        parse_oisd("https://small.oisd.nl/domainswild").await?,
                    ))
                })
                .await
                .map_err(|e| anyhow::anyhow!(e))?
                .is_match(name)
        {
            anyhow::bail!("blocking ads domain")
        }
        Ok(())
    }
}

async fn parse_oisd(url: &str) -> anyhow::Result<GlobSet> {
    let raw = reqwest::get(url).await?.bytes().await?;
    tracing::info!(url, "STARTING TO BUILD an oisd blocklist");

    let mut builder = GlobSet::builder();
    let mut count = 0;
    for line in String::from_utf8_lossy(&raw)
        .lines()
        .filter(|s| !s.contains("#"))
    {
        builder.add(Glob::from_str(line)?);
        builder.add(Glob::from_str(&line.replace("*.", ""))?);
        count += 1;
        if fastrand::f32() < 0.01 {
            tracing::info!(url, count, "LOADING an oisd blocklist");
            tokio::task::yield_now().await;
        }
    }
    tracing::info!(url, count, "LOADED an oisd blocklist");
    Ok(builder.build()?)
}

pub async fn raw_dns_respond(req: Bytes, filter: FilterOptions) -> anyhow::Result<Bytes> {
    if let Ok(packet) = Packet::parse(&req) {
        for q in packet.questions.iter() {
            use std::fmt::Write;
            let mut qname_str = String::new();
            write!(&mut qname_str, "{}", q.qname)?;
            filter.check_host(&qname_str).await?;
        }
    }

    if let Some(server) = crate::CONFIG_FILE
        .get()
        .map(|c| c.dns_udp_server())
        .transpose()?
        .flatten()
    {
        return tokio::time::timeout(DNS_REQUEST_TIMEOUT, async {
            let _slot = DNS_REQUEST_SLOTS.acquire().await?;
            udp::respond(server, req).await
        })
        .await
        .context("UDP DNS request timed out")?;
    }

    // The idle pool setting does not cap active HTTP/1.1 requests. Hold a
    // permit through the response, sharing the timeout with queueing.
    let _slot = tokio::time::timeout(DNS_REQUEST_TIMEOUT, DNS_REQUEST_SLOTS.acquire())
        .await
        .context("DNS connection pool wait timed out")?
        .context("DNS connection pool closed")?;
    let start = preferred_upstream();
    // the whole chain gets a bound too, so a lookup never holds its slot
    // for every upstream's timeout in turn
    let (answered_by, resp) = tokio::time::timeout(
        DNS_CHAIN_TIMEOUT,
        first_answer(UPSTREAMS.len(), start, |i| {
            let req = req.clone();
            async move {
                tokio::time::timeout(UPSTREAM_TIMEOUT, ask_upstream(i, req))
                    .await
                    .with_context(|| format!("{} timed out", UPSTREAMS[i].name()))?
                    .with_context(|| format!("{} failed", UPSTREAMS[i].name()))
            }
        }),
    )
    .await
    .context("no DNS upstream answered in time")??;
    if answered_by != start {
        tracing::warn!(
            upstream = UPSTREAMS[answered_by].name(),
            "DNS answered by a fallback upstream"
        );
    }
    remember_upstream(start, answered_by);
    Ok(resp)
}

/// Where the exit asks, in order, when no UDP server is configured.
#[derive(Clone, Copy)]
enum Upstream {
    /// DNS over HTTPS to `host`, pinned to `ip`
    Doh { host: &'static str, ip: [u8; 4] },
    /// The box's own resolver (first nameserver in /etc/resolv.conf)
    Local,
}

impl Upstream {
    fn name(&self) -> String {
        match self {
            Upstream::Doh { host, ip } => format!("{host} ({})", Ipv4Addr::from(*ip)),
            Upstream::Local => "the local resolver".into(),
        }
    }
}

const UPSTREAMS: [Upstream; 4] = [
    Upstream::Doh {
        host: "cloudflare-dns.com",
        ip: [1, 1, 1, 1],
    },
    Upstream::Doh {
        host: "cloudflare-dns.com",
        ip: [1, 0, 0, 1],
    },
    Upstream::Doh {
        host: "dns.quad9.net",
        ip: [9, 9, 9, 9],
    },
    Upstream::Local,
];

/// How long one upstream gets before the next is asked...
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(2);
/// ...and all of them together.
const DNS_CHAIN_TIMEOUT: Duration = Duration::from_secs(6);
/// After a fallback answered, how long before the first upstream is tried
/// first again.
const RETRY_FIRST_AFTER: Duration = Duration::from_secs(300);

/// Which upstream answered last, and when: the next lookup starts there, so
/// an outage costs one timeout, not one per lookup.
static LAST_ANSWERED: LazyLock<std::sync::Mutex<(usize, Instant)>> =
    LazyLock::new(|| std::sync::Mutex::new((0, Instant::now())));

fn preferred_upstream() -> usize {
    let (idx, at) = *LAST_ANSWERED.lock().unwrap();
    if idx != 0 && at.elapsed() >= RETRY_FIRST_AFTER {
        0
    } else {
        idx
    }
}

/// Notes who answered a lookup that started at `started`. The clock restarts
/// whenever a lookup had to fall back, so the first upstream is retried only
/// after `RETRY_FIRST_AFTER` without a fallback.
fn remember_upstream(started: usize, answered: usize) {
    let mut last = LAST_ANSWERED.lock().unwrap();
    if last.0 != answered || started != answered {
        *last = (answered, Instant::now());
    }
}

/// Asks `count` upstreams in turn, starting at `start`, and returns the first
/// answer with the index that gave it.
async fn first_answer<F, Fut>(count: usize, start: usize, mut attempt: F) -> anyhow::Result<(usize, Bytes)>
where
    F: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Bytes>>,
{
    let mut errors = Vec::new();
    for k in 0..count {
        let i = (start + k) % count;
        match attempt(i).await {
            Ok(resp) => return Ok((i, resp)),
            Err(err) => errors.push(format!("{err:#}")),
        }
    }
    anyhow::bail!("every DNS upstream failed: {}", errors.join("; "))
}

async fn ask_upstream(idx: usize, req: Bytes) -> anyhow::Result<Bytes> {
    static CLIENTS: LazyLock<Vec<Option<reqwest::Client>>> = LazyLock::new(|| {
        UPSTREAMS
            .iter()
            .map(|u| match u {
                Upstream::Doh { host, ip } => {
                    let builder = reqwest::Client::builder()
                        .timeout(UPSTREAM_TIMEOUT)
                        .resolve(host, SocketAddr::from((*ip, 0)))
                        .pool_max_idle_per_host(DNS_MAX_CONNECTIONS)
                        .pool_idle_timeout(Duration::from_secs(1));
                    // Cloudflare as before; Quad9 answers HTTP/1.1 with 505
                    let builder = if host.starts_with("cloudflare") {
                        builder.http1_only()
                    } else {
                        builder
                    };
                    Some(builder.build().unwrap())
                }
                Upstream::Local => None,
            })
            .collect()
    });
    match (UPSTREAMS[idx], &CLIENTS[idx]) {
        (Upstream::Doh { host, .. }, Some(client)) => doh_query(client, host, req).await,
        _ => udp::respond(local_resolver(), req).await,
    }
}

/// The box's resolver: the first nameserver in /etc/resolv.conf.
fn local_resolver() -> SocketAddr {
    static LOCAL: LazyLock<SocketAddr> = LazyLock::new(|| {
        std::fs::read_to_string("/etc/resolv.conf")
            .ok()
            .and_then(|conf| {
                conf.lines()
                    .filter_map(|l| l.trim().strip_prefix("nameserver"))
                    .find_map(|ip| ip.trim().parse::<IpAddr>().ok())
            })
            .map(|ip| SocketAddr::new(ip, 53))
            .unwrap_or_else(|| "127.0.0.53:53".parse().unwrap())
    });
    *LOCAL
}

async fn doh_query(client: &reqwest::Client, host: &str, req: Bytes) -> anyhow::Result<Bytes> {
    let start = Instant::now();
    let resp = client
        .post(format!("https://{host}/dns-query"))
        .body(req)
        .header("content-type", "application/dns-message")
        .send()
        .await
        .with_context(|| {
            format!(
                "DNS-over-HTTPS response headers failed after {:?}",
                start.elapsed()
            )
        })?;
    let retry_after = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("absent");
    resp.error_for_status_ref().with_context(|| {
        format!(
            "DNS-over-HTTPS HTTP response after {:?}, Retry-After: {retry_after}",
            start.elapsed()
        )
    })?;
    tracing::trace!(elapsed = debug(start.elapsed()), "dns-over-https completed");

    resp.bytes().await.with_context(|| {
        format!(
            "DNS-over-HTTPS response body failed after {:?}",
            start.elapsed()
        )
    })
}

/// Puts the A and AAAA answers together. A failed AAAA lookup (common: some
/// names have none, some servers fumble them) doesn't sink the A answer;
/// only both failing is an error.
fn merge_lookups(
    a: anyhow::Result<Vec<SocketAddr>>,
    aaaa: anyhow::Result<Vec<SocketAddr>>,
) -> anyhow::Result<Vec<SocketAddr>> {
    match (a, aaaa) {
        (Ok(a), Ok(aaaa)) => Ok(aaaa.into_iter().chain(a).collect()),
        (Ok(a), Err(err)) => {
            tracing::debug!(err = %format_args!("{err:#}"), "AAAA lookup failed; using A");
            Ok(a)
        }
        (Err(err), Ok(aaaa)) if aaaa.is_empty() => Err(err),
        (Err(err), Ok(aaaa)) => {
            tracing::debug!(err = %format_args!("{err:#}"), "A lookup failed; using AAAA");
            Ok(aaaa)
        }
        (Err(err), Err(_)) => Err(err),
    }
}

pub async fn dns_resolve(name: &str, filter: FilterOptions) -> anyhow::Result<Vec<SocketAddr>> {
    static CACHE: LazyLock<Cache<String, Vec<SocketAddr>>> = LazyLock::new(|| {
        Cache::builder()
            .time_to_live(Duration::from_secs(240))
            .max_capacity(100_000)
            .build()
    });

    // If 'name' is already an IP:port, just parse and return it
    if let Ok(addr) = SocketAddr::from_str(name) {
        return Ok(vec![addr]);
    }

    // Split "host:port"
    let (host, port_str) = name
        .rsplit_once(':')
        .context("could not split into host:port")?;
    let port: u16 = port_str.parse()?;

    // Check filters
    filter.check_host(host).await?;

    // Use the cache to avoid repetitive lookups
    let addrs = CACHE
        .try_get_with(name.to_string(), async move {
            // Kick off both DNS queries in parallel (A and AAAA)
            let (res_a, res_aaaa) = futures_util::future::join(
                async {
                    let packet = build_dns_query(host, false)?;
                    let resp = raw_dns_respond(packet, filter).await?;
                    parse_dns_response(&resp, port)
                },
                async {
                    let packet = build_dns_query(host, true)?;
                    let resp = raw_dns_respond(packet, filter).await?;
                    parse_dns_response(&resp, port)
                },
            )
            .await;

            // Merge the results
            let ips = merge_lookups(res_a, res_aaaa)?;

            tracing::debug!(name, ?ips, "ips received!");
            anyhow::Ok(ips)
        })
        .await
        // Moka returns Arc<anyhow::Error>, which does not preserve the source
        // chain when passed directly to anyhow!. Keep the full chain for both
        // server logs and rich tunnel failure responses.
        .map_err(|e| anyhow::anyhow!("{e:#}"))?;

    if addrs.is_empty() {
        anyhow::bail!("no addrs")
    }

    Ok(addrs)
}

/// Build a simple DNS query packet for both A and AAAA:
fn build_dns_query(host: &str, aaaa: bool) -> anyhow::Result<Bytes> {
    let mut packet = Packet::new_query(rand::random());
    packet.set_flags(PacketFlag::RECURSION_DESIRED);

    // Ask for AAAA
    if aaaa {
        packet.questions.push(Question::new(
            Name::new_unchecked(host),
            QTYPE::TYPE(TYPE::AAAA),
            QCLASS::CLASS(CLASS::IN),
            false,
        ));
    } else {
        packet.questions.push(Question::new(
            Name::new_unchecked(host),
            QTYPE::TYPE(TYPE::A),
            QCLASS::CLASS(CLASS::IN),
            false,
        ));
    }

    let bytes = packet.build_bytes_vec()?;
    Ok(bytes.into())
}

/// Parse a raw DNS response to gather all A/AAAA records.
fn parse_dns_response(packet_data: &[u8], port: u16) -> anyhow::Result<Vec<SocketAddr>> {
    let packet = Packet::parse(packet_data)?;

    let mut addrs = Vec::new();

    for answer in packet.answers.iter() {
        match &answer.rdata {
            RData::A(ipv4) => addrs.push(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::from_bits(ipv4.address)),
                port,
            )),
            RData::AAAA(ipv6) => addrs.push(SocketAddr::new(
                IpAddr::V6(Ipv6Addr::from_bits(ipv6.address)),
                port,
            )),
            _ => {}
        }
    }

    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_aaaa_lookup_keeps_the_a_answer() {
        let v4: SocketAddr = "192.0.2.1:443".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::1]:443".parse().unwrap();
        let fail = || Err(anyhow::anyhow!("SERVFAIL"));
        assert_eq!(merge_lookups(Ok(vec![v4]), fail()).unwrap(), vec![v4]);
        assert_eq!(merge_lookups(Ok(vec![v4]), Ok(vec![v6])).unwrap(), vec![v6, v4]);
        assert_eq!(merge_lookups(fail(), Ok(vec![v6])).unwrap(), vec![v6]);
        assert!(merge_lookups(fail(), Ok(vec![])).is_err());
        assert!(merge_lookups(fail(), fail()).is_err());
    }

    #[test]
    fn dns_falls_back_through_the_upstreams_in_order() {
        geph5_rt::block_on(async {
            let asked = std::sync::Mutex::new(Vec::new());
            // the first two are down, the third answers
            let (by, resp) = first_answer(4, 0, |i| {
                asked.lock().unwrap().push(i);
                async move {
                    if i < 2 {
                        anyhow::bail!("down")
                    }
                    Ok(Bytes::from_static(b"answer"))
                }
            })
            .await
            .unwrap();
            assert_eq!((by, &resp[..]), (2, &b"answer"[..]));
            assert_eq!(*asked.lock().unwrap(), vec![0, 1, 2]);

            // starting from the last one that answered, wrapping around
            asked.lock().unwrap().clear();
            let (by, _) = first_answer(4, 3, |i| {
                asked.lock().unwrap().push(i);
                async move {
                    if i == 3 {
                        anyhow::bail!("down")
                    }
                    Ok(Bytes::new())
                }
            })
            .await
            .unwrap();
            assert_eq!(by, 0);
            assert_eq!(*asked.lock().unwrap(), vec![3, 0]);

            // all down: one error naming them all
            let err = first_answer(2, 0, |_| async { anyhow::bail!("down") })
                .await
                .unwrap_err();
            assert_eq!(err.to_string().matches("down").count(), 2);
        })
    }

    #[test]
    fn every_doh_fallback_answers() {
        // live: each upstream on its own resolves a real name
        geph5_rt::block_on(async {
            let q = build_dns_query("example.com", false).unwrap();
            for i in 0..UPSTREAMS.len() {
                let resp = ask_upstream(i, q.clone()).await.unwrap_or_else(|e| {
                    panic!("{} did not answer: {e:#}", UPSTREAMS[i].name())
                });
                assert!(!parse_dns_response(&resp, 443).unwrap().is_empty(), "{}", UPSTREAMS[i].name());
            }
        })
    }

    #[test]
    fn resolve_google() {
        geph5_rt::block_on(async move {
            let res = dns_resolve(
                "google.com:443",
                super::FilterOptions {
                    nsfw: false,
                    ads: false,
                },
            )
            .await
            .unwrap();
            eprintln!("{:?}", res);
        });
    }
}
