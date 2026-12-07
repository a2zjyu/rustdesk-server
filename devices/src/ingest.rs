use crate::{
    store::{Store, SysInfo},
    unix_now,
};
use axum::{
    body::Bytes,
    extract::{ConnectInfo, ContentLengthLimit, Extension},
    http::{Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

const MAX_BODY_BYTES: u64 = 8 * 1024;
const MAX_ID_BYTES: usize = 100;
const MAX_UUID_BYTES: usize = 64;
const MAX_TRACKED_SOURCES: usize = 100_000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const WARN_INTERVAL_SECS: i64 = 60;
// The vehicle install script sets the client option `preset-note` to this, and
// the client sends that option along with its sysinfo.
const VEHICLE_NOTE: &str = "vehicle";
pub const RATE_WINDOW: Duration = Duration::from_secs(10);

pub struct Ingest {
    store: Arc<Store>,
    max_per_window: u32,
    hits: Mutex<HashMap<IpAddr, u32>>,
    last_warn: AtomicI64,
}

#[derive(Deserialize)]
struct Heartbeat {
    #[serde(default)]
    id: String,
    #[serde(default)]
    uuid: String,
    #[serde(default)]
    ver: i64,
    #[serde(default)]
    conns: Vec<i64>,
}

#[derive(Deserialize)]
struct SysInfoReport {
    #[serde(default)]
    id: String,
    #[serde(default)]
    uuid: String,
    #[serde(default)]
    hostname: String,
    #[serde(default)]
    os: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    cpu: String,
    #[serde(default)]
    memory: String,
    #[serde(default, rename = "preset-note")]
    note: String,
}

impl Ingest {
    pub fn new(store: Arc<Store>, max_per_window: u32) -> Arc<Self> {
        Arc::new(Self {
            store,
            max_per_window,
            hits: Default::default(),
            last_warn: AtomicI64::new(0),
        })
    }

    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/api/heartbeat", post(heartbeat))
            .route("/api/sysinfo", post(sysinfo))
            .layer(middleware::from_fn(limit))
            .layer(Extension(self.clone()))
    }

    pub fn reset_window(&self) {
        self.hits.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn admit(&self, ip: IpAddr) -> bool {
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        let source = rate_key(ip);
        if hits.len() >= MAX_TRACKED_SOURCES && !hits.contains_key(&source) {
            return false;
        }
        let n = hits.entry(source).or_insert(0);
        *n = n.saturating_add(1);
        *n <= self.max_per_window
    }

    /// The guid of the hbbs peer that sent a report: the ID must be registered
    /// in hbbs with the same UUID.
    async fn reporter(&self, id: &str, uuid: &str) -> Option<Vec<u8>> {
        if id.is_empty() || id.len() > MAX_ID_BYTES {
            return None;
        }
        let uuid = base64::decode(uuid).ok()?;
        if uuid.len() > MAX_UUID_BYTES {
            return None;
        }
        match self.store.reporter(id, &uuid).await {
            Ok(guid) => guid,
            Err(err) => {
                self.warn("peer lookup", &err);
                None
            }
        }
    }

    // Anyone on the internet can make these fail, so they must not fill the log.
    fn warn(&self, what: &str, err: &sqlx::Error) {
        let now = unix_now();
        let last = self.last_warn.load(Ordering::Relaxed);
        if now - last >= WARN_INTERVAL_SECS
            && self
                .last_warn
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            log::warn!("{what} failed: {err}");
        }
    }
}

fn rate_key(ip: IpAddr) -> IpAddr {
    match canonical(ip) {
        // One LTE device or one subnet holds a whole /64.
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

pub fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => ip,
        },
        v4 => v4,
    }
}

async fn limit<B>(req: Request<B>, next: Next<B>) -> Response {
    let state = req.extensions().get::<Arc<Ingest>>().cloned();
    let addr = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let (Some(state), Some(addr)) = (state, addr) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if !state.admit(addr.ip()) {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    match tokio::time::timeout(REQUEST_TIMEOUT, next.run(req)).await {
        Ok(response) => response,
        Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
    }
}

async fn heartbeat(
    Extension(state): Extension<Arc<Ingest>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    ContentLengthLimit(body): ContentLengthLimit<Bytes, MAX_BODY_BYTES>,
) -> Response {
    let Ok(report) = serde_json::from_slice::<Heartbeat>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if let Some(guid) = state.reporter(&report.id, &report.uuid).await {
        let ip = canonical(addr.ip()).to_string();
        let conns = report.conns.len() as i64;
        // Kept only if the device is a registered vehicle.
        if let Err(err) = state
            .store
            .record_heartbeat(&guid, &ip, report.ver, conns, unix_now())
            .await
        {
            state.warn("heartbeat write", &err);
        }
    }
    // The client applies "strategy", "disconnect", "sysinfo" and "modified_at"
    // from this reply to itself. This service only observes, so the reply stays
    // empty, and is the same whether or not the report is kept.
    Json(serde_json::json!({})).into_response()
}

async fn sysinfo(
    Extension(state): Extension<Arc<Ingest>>,
    ContentLengthLimit(body): ContentLengthLimit<Bytes, MAX_BODY_BYTES>,
) -> Response {
    let Ok(report) = serde_json::from_slice::<SysInfoReport>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if let Some(guid) = state.reporter(&report.id, &report.uuid).await {
        if report.note.trim() == VEHICLE_NOTE {
            if let Err(err) = state.store.register(&guid).await {
                state.warn("vehicle registration", &err);
            }
        }
        let info = SysInfo {
            hostname: report.hostname,
            os: report.os,
            version: report.version,
            username: report.username,
            cpu: report.cpu,
            memory: report.memory,
        };
        // Kept only if the device is a registered vehicle.
        if let Err(err) = state.store.record_sysinfo(&guid, &info, unix_now()).await {
            state.warn("sysinfo write", &err);
        }
    }
    // "SYSINFO_UPDATED" would switch the client into its Pro-server mode, and
    // "ID_NOT_FOUND" makes it resend every 3 seconds. Any other text leaves the
    // client as it is and has it resend every 2 minutes.
    "OK".into_response()
}
