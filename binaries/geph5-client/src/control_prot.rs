use std::{
    convert::Infallible,
    sync::LazyLock,
    time::{Duration, SystemTime},
};

use anyctx::AnyCtx;
use arrayref::array_ref;
use async_trait::async_trait;
use geph5_broker_protocol::{NetStatus, puzzle::solve_puzzle};
use time::{Date, macros::format_description};

use geph5_misc_rpc::client_control::{
    ConnInfo, ControlProtocol, ControlService, NewsItem, RegistrationProgress,
};
use nanorpc::{JrpcId, JrpcRequest, JrpcResponse, RpcService, RpcTransport};
use parking_lot::Mutex;

use serde_json::{Value, json};
use slab::Slab;

use crate::{
    Config, broker::get_net_status, broker_client, client::CtxField, logging::get_json_logs,
    session::connected_infos, stats::stat_get_num, traffcount::TRAFF_COUNT,
    updates::get_update_manifest,
};

pub struct ControlProtocolImpl {
    pub ctx: AnyCtx<Config>,
}

static REGISTRATIONS: LazyLock<Mutex<Slab<RegistrationProgress>>> =
    LazyLock::new(|| Mutex::new(Slab::new()));

#[async_trait]
impl ControlProtocol for ControlProtocolImpl {
    async fn ab_test(&self, key: String, secret: String) -> Result<bool, String> {
        let id = blake3::hash(secret.as_bytes());
        let id = u64::from_be_bytes(*array_ref![id.as_bytes(), 0, 8]);
        let res = self
            .broker_rpc("opaque_abtest".into(), vec![json!(key), json!(id)])
            .await?;
        serde_json::from_value(res).map_err(|e| e.to_string())
    }

    async fn conn_info(&self) -> ConnInfo {
        if self.ctx.init().dry_run {
            return ConnInfo::Disconnected;
        }
        let connected_infos = connected_infos(&self.ctx);
        if connected_infos.is_empty() {
            let last_refusal = crate::kestrel_exits::last_refusal(&self.ctx);
            ConnInfo::Connecting {
                reason: last_refusal
                    .as_ref()
                    .and_then(|r| r["message"].as_str())
                    .map(str::to_string),
                last_refusal,
            }
        } else {
            ConnInfo::Connected {
                sessions: connected_infos,
            }
        }
    }

    async fn stat_num(&self, stat: String) -> f64 {
        stat_get_num(&self.ctx, &stat)
    }

    async fn start_time(&self) -> SystemTime {
        static START_TIME: CtxField<SystemTime> = |_| SystemTime::now();
        *self.ctx.get(START_TIME)
    }

    async fn stop(&self) {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            std::process::exit(0);
        });
    }

    async fn recent_logs(&self) -> Vec<String> {
        get_json_logs(&self.ctx)
            .await
            .split("\n")
            .map(|s| s.to_string())
            .collect()
    }

    async fn broker_rpc(&self, method: String, params: Vec<Value>) -> Result<Value, String> {
        let jrpc = JrpcRequest {
            jsonrpc: "2.0".into(),
            method,
            params,
            id: JrpcId::String(format!("req-{}", rand::random::<u128>())),
        };
        let resp = broker_client(&self.ctx)
            .map_err(|e| format!("{:?}", e))?
            .0
            .call_raw(jrpc)
            .await
            .map_err(|e| format!("{:?}", e))?;
        if let Some(err) = resp.error {
            Err(err.message)
        } else {
            Ok(resp.result.unwrap_or(Value::Null))
        }
    }

    async fn start_registration(&self) -> Result<usize, String> {
        let (puzzle, difficulty) = broker_client(&self.ctx)
            .map_err(|e| format!("{:?}", e))?
            .get_puzzle()
            .await
            .map_err(|e| format!("{:?}", e))?;
        tracing::debug!(puzzle, difficulty, "got puzzle");
        let idx = REGISTRATIONS.lock().insert(RegistrationProgress {
            progress: 0.0,
            secret: None,
        });
        let ctx = self.ctx.clone();
        geph5_rt::spawn(async move {
            loop {
                let fallible = async {
                    let solution = {
                        let puzzle = puzzle.clone();
                        geph5_rt::spawn_blocking(move || {
                            solve_puzzle(&puzzle, difficulty, |progress| {
                                REGISTRATIONS.lock()[idx] = RegistrationProgress {
                                    progress,
                                    secret: None,
                                }
                            })
                        })
                        .await
                    };
                    let secret = broker_client(&ctx)?
                        .register_user_secret(puzzle.clone(), solution)
                        .await?
                        .map_err(|e| anyhow::anyhow!(e))?;
                    REGISTRATIONS.lock()[idx] = RegistrationProgress {
                        progress: 1.0,
                        secret: Some(secret.clone()),
                    };
                    anyhow::Ok(secret)
                };
                if let Err(err) = fallible.await {
                    tracing::warn!(err = debug(err), "restarting registration")
                } else {
                    break;
                }
            }
        })
        .detach();
        Ok(idx)
    }

    async fn poll_registration(&self, idx: usize) -> Result<RegistrationProgress, String> {
        tracing::debug!(idx, "polling registration");
        let registers = REGISTRATIONS.lock();
        registers
            .get(idx)
            .cloned()
            .ok_or_else(|| "no such registration".to_string())
    }

    async fn stat_history(&self, stat: String) -> Result<Vec<f64>, String> {
        if stat != "traffic" {
            return Err(format!("bad: {stat}"));
        }
        Ok(self.ctx.get(TRAFF_COUNT).read().unwrap().speed_history())
    }

    async fn net_status(&self) -> Result<NetStatus, String> {
        let resp = get_net_status(&self.ctx)
            .await
            .map_err(|e| format!("{:?}", e))?;
        Ok(resp)
    }

    async fn latest_news(&self, lang: String) -> Result<Vec<NewsItem>, String> {
        let (manifest, _) = get_update_manifest().await.map_err(|e| e.to_string())?;
        let news = manifest["news"]
            .as_array()
            .ok_or_else(|| "No news array".to_string())?;

        let mut out = Vec::new();

        for item in news {
            let important = item["important"].as_bool().unwrap_or_default();
            let date_str = item["date"]
                .as_str()
                .ok_or_else(|| "No or invalid 'date' field in news item".to_string())?;

            let naive_date = Date::parse(date_str, format_description!("[year]-[month]-[day]"))
                .map_err(|_| format!("Invalid date format: {}", date_str))?;

            let date_unix = naive_date.midnight().assume_utc().unix_timestamp() as u64;

            let localized = item[&lang]
                .as_object()
                .ok_or_else(|| format!("No localized data for language '{}'", lang))?;

            let title = localized["title"]
                .as_str()
                .ok_or_else(|| "Missing 'title' in localized news data".to_string())?;
            let contents = localized["contents"]
                .as_str()
                .ok_or_else(|| "Missing 'contents' in localized news data".to_string())?;

            out.push(NewsItem {
                title: title.to_string(),
                date_unix,
                contents: contents.to_string(),
                important,
            });
        }

        Ok(out)
    }

    async fn get_update_manifest(&self) -> Result<(serde_json::Value, String), String> {
        get_update_manifest().await.map_err(|e| format!("{:?}", e))
    }

    async fn kestrel_exit(&self, request: String) -> Result<Value, String> {
        use tokio::io::AsyncReadExt;
        if !kestrel_request_ok(&request) {
            return Err(format!("unknown request {request}"));
        }
        if self.ctx.init().kestrel_device.is_none() {
            return Err("not a Kestrel device".into());
        }
        let host = format!("{request}.kestrel.internal:1");
        let body = async {
            let mut conn = crate::session::open_conn(&self.ctx, "tcp", &host).await?;
            let mut body = Vec::new();
            conn.read_to_end(&mut body).await?;
            anyhow::Ok(body)
        };
        let body = tokio::time::timeout(Duration::from_secs(15), body)
            .await
            .map_err(|_| "the exit did not answer in time".to_string())?
            .map_err(|e| format!("{e:#}"))?;
        let mut report: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        // how this device reached the exit (only the device knows)
        if let Some(obj) = report.as_object_mut() {
            obj.insert("link".into(), crate::kestrel_exits::link(&self.ctx).into());
        }
        // the report came through our own tunnel from our exit: learn its exit list
        if let Some(exits) = report.get("exits") {
            crate::kestrel_exits::learn(&self.ctx, exits);
        }
        Ok(report)
    }

    async fn kestrel_links(&self) -> Vec<Value> {
        crate::session::links_report(&self.ctx)
    }

    async fn kestrel_network_changed(&self, change: Value) -> Result<Value, String> {
        if self.ctx.init().kestrel_device.is_none() {
            return Err("not a Kestrel device".into());
        }
        let reason: String = change["reason"]
            .as_str()
            .unwrap_or("unknown")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(32)
            .collect();
        // whatever is wrong with the addresses, the reconnect still happens:
        // the network changed either way
        // which disguised address each city's addresses were looked up for
        // (optional; older apps don't send it)
        let looked_up = change
            .get("disguise_urls")
            .and_then(|u| {
                serde_json::from_value::<std::collections::BTreeMap<String, String>>(u.clone()).ok()
            })
            .unwrap_or_default();
        let (set, errors) = match change.get("disguise_addrs") {
            None | Some(Value::Null) => (vec![], vec![]),
            Some(addrs) => {
                match serde_json::from_value::<std::collections::BTreeMap<String, Vec<String>>>(
                    addrs.clone(),
                ) {
                    Ok(addrs) => {
                        crate::kestrel_exits::set_disguise_addrs(&self.ctx, &addrs, &looked_up)
                    }
                    Err(e) => (vec![], vec![format!("disguise_addrs: {e}")]),
                }
            }
        };
        let closed = crate::session::reconnect(&self.ctx, &reason);
        Ok(json!({
            "closed_sessions": closed,
            "disguise_addrs_set": set,
            "errors": errors,
            // the exits' disguised addresses as the engine knows them now, so
            // the tunnel's next lookup is for these
            "disguises": crate::kestrel_exits::disguises(&self.ctx),
        }))
    }
}

/// What a device may ask its exit: its report, a Shield pause, or allowing a
/// domain (`shield-allow.<domain>`, `shield-allow-all.<domain>`,
/// `shield-unallow.<domain>`). It becomes a host name, so nothing else gets in.
fn kestrel_request_ok(request: &str) -> bool {
    if matches!(request, "status" | "shield-pause" | "shield-resume") {
        return true;
    }
    let Some((verb, domain)) = request.split_once('.') else {
        return false;
    };
    matches!(verb, "shield-allow" | "shield-allow-all" | "shield-unallow")
        && domain.len() <= 253
        && domain.contains('.')
        && domain.split('.').all(|l| {
            !l.is_empty() && l.len() <= 63 && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

#[cfg(test)]
mod kestrel_tests {
    use super::kestrel_request_ok;

    #[test]
    fn only_known_requests_reach_the_exit() {
        for ok in ["status", "shield-pause", "shield-allow.login.example.com", "shield-unallow.a.b"] {
            assert!(kestrel_request_ok(ok), "{ok}");
        }
        for bad in ["", "statusx", "shield-allow.", "shield-allow.localhost", "shield-allow.a..b",
                    "shield-allow.example.com:443", "shield-allow.x/y.com", "other.example.com"] {
            assert!(!kestrel_request_ok(bad), "{bad}");
        }
    }
}

pub struct DummyControlProtocolTransport(pub ControlService<ControlProtocolImpl>);

#[async_trait]
impl RpcTransport for DummyControlProtocolTransport {
    type Error = Infallible;

    async fn call_raw(&self, req: JrpcRequest) -> Result<JrpcResponse, Self::Error> {
        Ok(self.0.respond_raw(req).await)
    }
}
