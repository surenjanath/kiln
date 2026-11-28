//! Embedded modular web UI assets (`crates/kiln-api/web/`) compiled cleanly into the single `kiln` binary.

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{header, Extensions, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use std::net::SocketAddr;
use std::sync::Arc;

use crate::AppState;

const INDEX_HTML: &str = include_str!("../web/index.html");
const STYLE_CSS: &str = include_str!("../web/style.css");
const JS_CORE: &str = include_str!("../web/js/core.js");
const JS_CHAT_UI: &str = include_str!("../web/js/chat_ui.js");
const JS_CHAT: &str = include_str!("../web/js/chat.js");
const JS_GEMS: &str = include_str!("../web/js/gems.js");
const JS_SWARM_DIAGRAM: &str = include_str!("../web/js/swarm_diagram.js");
const JS_SWARM_SANDBOX: &str = include_str!("../web/js/swarm_sandbox.js");
const JS_SWARM: &str = include_str!("../web/js/swarm.js");
const JS_ARENA: &str = include_str!("../web/js/arena.js");
const JS_KB: &str = include_str!("../web/js/kb.js");
const JS_DASHBOARD: &str = include_str!("../web/js/dashboard.js");
const FIRE_SVG: &str = include_str!("fire.svg");

fn static_resp(content_type: &'static str, body: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

async fn index_html(
    State(st): State<Arc<AppState>>,
    ext: Extensions,
    headers: HeaderMap,
) -> Response {
    // Only auto-embed the Kiln auth token and session cookie when the request arrives directly
    // from a loopback peer (never over LAN or through a reverse proxy with X-Forwarded-For).
    let forwarded =
        headers.contains_key("x-forwarded-for") || headers.contains_key(header::FORWARDED);
    let host_is_loopback = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_none_or(crate::security::is_loopback_host);
    let peer_is_loopback = match ext.get::<ConnectInfo<SocketAddr>>() {
        Some(ConnectInfo(addr)) => crate::security::is_loopback_ip(addr.ip()),
        // In-memory unit test `oneshot()` calls have no TCP socket; rely on Host check.
        None => host_is_loopback,
    };
    let inject_token = peer_is_loopback && host_is_loopback && !forwarded;

    if inject_token {
        let meta = format!("<meta name=\"kiln-token\" content=\"{}\">", st.auth_token);
        let rendered = INDEX_HTML.replacen("</head>", &format!("{meta}\n</head>"), 1);
        let cookie = format!(
            "kiln_session={}; Path=/; HttpOnly; SameSite=Strict",
            st.auth_token
        );
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::SET_COOKIE, cookie)
            .body(Body::from(rendered))
            .unwrap_or_else(|_| Response::new(Body::empty()))
    } else {
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(INDEX_HTML))
            .unwrap_or_else(|_| Response::new(Body::empty()))
    }
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(index_html))
        .route(
            "/favicon.svg",
            get(|| async { static_resp("image/svg+xml; charset=utf-8", FIRE_SVG) }),
        )
        .route(
            "/fire.svg",
            get(|| async { static_resp("image/svg+xml; charset=utf-8", FIRE_SVG) }),
        )
        .route(
            "/assets/style.css",
            get(|| async { static_resp("text/css; charset=utf-8", STYLE_CSS) }),
        )
        .route(
            "/assets/js/core.js",
            get(|| async { static_resp("application/javascript; charset=utf-8", JS_CORE) }),
        )
        .route(
            "/assets/js/chat_ui.js",
            get(|| async { static_resp("application/javascript; charset=utf-8", JS_CHAT_UI) }),
        )
        .route(
            "/assets/js/chat.js",
            get(|| async { static_resp("application/javascript; charset=utf-8", JS_CHAT) }),
        )
        .route(
            "/assets/js/gems.js",
            get(|| async { static_resp("application/javascript; charset=utf-8", JS_GEMS) }),
        )
        .route(
            "/assets/js/swarm_diagram.js",
            get(|| async {
                static_resp("application/javascript; charset=utf-8", JS_SWARM_DIAGRAM)
            }),
        )
        .route(
            "/assets/js/swarm_sandbox.js",
            get(|| async {
                static_resp("application/javascript; charset=utf-8", JS_SWARM_SANDBOX)
            }),
        )
        .route(
            "/assets/js/swarm.js",
            get(|| async { static_resp("application/javascript; charset=utf-8", JS_SWARM) }),
        )
        .route(
            "/assets/js/arena.js",
            get(|| async { static_resp("application/javascript; charset=utf-8", JS_ARENA) }),
        )
        .route(
            "/assets/js/kb.js",
            get(|| async { static_resp("application/javascript; charset=utf-8", JS_KB) }),
        )
        .route(
            "/assets/js/dashboard.js",
            get(|| async { static_resp("application/javascript; charset=utf-8", JS_DASHBOARD) }),
        )
}
