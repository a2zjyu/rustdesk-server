use crate::{
    ingest::canonical,
    store::{Kind, Store},
    unix_now,
};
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
            .route("/api/devices/kind", post(set_kind))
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
struct KindUpdate {
    id: String,
    kind: Option<Kind>,
}

// `Json` refuses any content type but application/json. A page on another
// site cannot send that here without a CORS preflight, which is never
// answered, so a form or script elsewhere cannot change marks.
async fn set_kind(
    Extension(state): Extension<Arc<View>>,
    ContentLengthLimit(Json(update)): ContentLengthLimit<Json<KindUpdate>, 1024>,
) -> StatusCode {
    match state.store.set_kind(&update.id, update.kind).await {
        Ok(true) => StatusCode::NO_CONTENT,
        Ok(false) => StatusCode::NOT_FOUND,
        Err(err) => {
            log::error!("device mark failed: {err}");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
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
