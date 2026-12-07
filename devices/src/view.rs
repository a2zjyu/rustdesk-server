use crate::{ingest::canonical, store::Store, unix_now};
use axum::{
    extract::{ConnectInfo, ContentLengthLimit, Extension},
    http::{header, Request, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use ipnetwork::IpNetwork;
use serde::Deserialize;
use std::{net::SocketAddr, sync::Arc};

pub const DEFAULT_ALLOW: &str = "127.0.0.0/8,::1/128,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,fc00::/7";

const PAGE: &str = include_str!("page.html");
const PAGE_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub struct View {
    store: Arc<Store>,
    allow: Vec<IpNetwork>,
    online_secs: i64,
}

impl View {
    pub fn new(store: Arc<Store>, allow: Vec<IpNetwork>, online_secs: i64) -> Arc<Self> {
        Arc::new(Self {
            store,
            allow,
            online_secs,
        })
    }

    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/", get(page))
            .route("/api/devices", get(devices))
            .route("/api/vehicles", post(add_vehicle).delete(remove_vehicle))
            .layer(middleware::from_fn(guard))
            .layer(Extension(self.clone()))
    }
}

pub fn parse_allow(list: &str) -> Result<Vec<IpNetwork>, ipnetwork::IpNetworkError> {
    list.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::parse)
        .collect()
}

// Only the peer address of the TCP connection counts. Forwarding headers are
// ignored because any client can set them.
async fn guard<B>(req: Request<B>, next: Next<B>) -> Response {
    let state = req.extensions().get::<Arc<View>>().cloned();
    let addr = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let (Some(state), Some(addr)) = (state, addr) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let ip = canonical(addr.ip());
    if !state.allow.iter().any(|net| net.contains(ip)) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

async fn page() -> Response {
    (
        [
            (header::CONTENT_SECURITY_POLICY, PAGE_CSP),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Html(PAGE),
    )
        .into_response()
}

#[derive(Deserialize)]
struct VehicleId {
    id: String,
}

impl VehicleId {
    // The RustDesk client shows numeric IDs in groups ("123 456 789").
    fn typed(&self) -> String {
        self.id.split_whitespace().collect()
    }
}

type VehicleBody = ContentLengthLimit<Json<VehicleId>, 1024>;

// The body tells this "no such vehicle" apart from the 404 of a proxy in
// front that does not route the path.
fn changed(what: &str, result: Result<bool, sqlx::Error>) -> Response {
    match result {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "unknown_id" })),
        )
            .into_response(),
        Err(err) => {
            log::error!("{what} failed: {err}");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

// `Json` refuses any content type but application/json. A page on another
// site cannot send that here without a CORS preflight, which is never
// answered, so a form or script elsewhere cannot change the vehicles.
async fn add_vehicle(
    Extension(state): Extension<Arc<View>>,
    ContentLengthLimit(Json(body)): VehicleBody,
) -> Response {
    changed("vehicle add", state.store.add_vehicle(&body.typed()).await)
}

async fn remove_vehicle(
    Extension(state): Extension<Arc<View>>,
    ContentLengthLimit(Json(body)): VehicleBody,
) -> Response {
    changed("vehicle remove", state.store.remove_vehicle(&body.typed()).await)
}

async fn devices(Extension(state): Extension<Arc<View>>) -> Response {
    let now = unix_now();
    match state.store.list(now, state.online_secs).await {
        Ok(devices) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({
                "now": now,
                "online_secs": state.online_secs,
                "devices": devices,
            })),
        )
            .into_response(),
        Err(err) => {
            log::error!("device list failed: {err}");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}
