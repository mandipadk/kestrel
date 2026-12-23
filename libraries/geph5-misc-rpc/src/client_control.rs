use std::{net::SocketAddr, time::SystemTime};

use async_trait::async_trait;
use geph5_broker_protocol::{AccountLevel, BwConsumptionInfo, ExitDescriptor, NetStatus};
use nanorpc::nanorpc_derive;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "state")]
pub enum ConnInfo {
    Disconnected,
    Connecting {
        /// Kestrel: why an exit last refused this device, in words for the
        /// owner ("This device's key was revoked"), until a connection
        /// succeeds. Absent otherwise, so the old `{"state": "Connecting"}`
        /// still reads.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Kestrel: the same refusal in detail: `{reason, exit, exit_time,
        /// device_time, message, at}`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_refusal: Option<Value>,
    },
    Connected { sessions: Vec<ConnectedInfo> },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ConnectedInfo {
    pub protocol: String,
    pub exit: ExitDescriptor,
    pub bridge: Option<SocketAddr>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ControlUserInfo {
    pub user_id: u64,
    pub level: AccountLevel,

    pub recurring: bool,
    pub expiry: Option<u64>,

    pub bw_consumption: Option<BwConsumptionInfo>,
}

#[nanorpc_derive]
#[async_trait]
pub trait ControlProtocol {
    async fn ab_test(&self, key: String, secret: String) -> Result<bool, String>;
    async fn conn_info(&self) -> ConnInfo;
    async fn stat_num(&self, stat: String) -> f64;
    async fn start_time(&self) -> SystemTime;
    async fn stop(&self);

    async fn recent_logs(&self) -> Vec<String>;

    // broker-proxying stuff
    async fn broker_rpc(&self, method: String, params: Vec<Value>) -> Result<Value, String>;

    async fn start_registration(&self) -> Result<usize, String>;
    async fn poll_registration(&self, idx: usize) -> Result<RegistrationProgress, String>;
    async fn stat_history(&self, stat: String) -> Result<Vec<f64>, String>;

    async fn net_status(&self) -> Result<NetStatus, String>;
    async fn latest_news(&self, lang: String) -> Result<Vec<NewsItem>, String>;

    async fn get_update_manifest(&self) -> Result<(serde_json::Value, String), String>;

    /// Kestrel: asks the exit about this device through the tunnel.
    /// `request` is "status", "shield-pause" or "shield-resume".
    async fn kestrel_exit(&self, request: String) -> Result<serde_json::Value, String>;

    /// Kestrel: the connections that carry each session at the moment (kind,
    /// age, bytes, round trip, whether it's working), how many there have
    /// been, and what the network was found to do to them.
    async fn kestrel_links(&self) -> Vec<serde_json::Value>;
    /// Kestrel: for the apps on wake and when the network changes. Takes
    /// `{"reason": "wake" | "network-change" | "retry" | ..., "disguise_addrs":
    /// {"<city>": ["ip:port", ...]}, "disguise_urls": {"<city>": "wss://..."}}`
    /// (all optional): replaces each named exit's looked-up disguised
    /// addresses with the ones given (the tunnel looks them up outside its
    /// own resolver; `disguise_urls` names what each city's were looked up
    /// for, and stale ones are refused), dials again without waiting out the
    /// retry backoff, and rechecks which exit is fastest. "wake" checks every
    /// session answers and closes the ones that don't; any other reason
    /// closes every session that is a single connection. A session that
    /// outlives its connections makes new ones, and stays. Answers `{"closed_sessions": n,
    /// "disguise_addrs_set": [city], "errors": [text], "disguises":
    /// {"<city>": "wss://..."}}`.
    async fn kestrel_network_changed(
        &self,
        change: serde_json::Value,
    ) -> Result<serde_json::Value, String>;
}

#[derive(Serialize, Deserialize, Clone)]
pub struct RegistrationProgress {
    pub progress: f64,
    pub secret: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NewsItem {
    pub title: String,
    pub date_unix: u64,
    pub contents: String,
    pub important: bool,
}
