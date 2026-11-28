//! Integration tests for Kiln HTTP security controls & Prometheus `/metrics`:
//! - Token auth required on `/kiln/*` and `/mcp` (401 without token, 200 with Bearer token)
//! - No wildcard `Access-Control-Allow-Origin: *`
//! - Foreign `Host` blocked with 403 (DNS rebinding protection)
//! - Foreign `Origin` blocked on OPTIONS and mutating requests with 403
//! - Sandbox shell execution returns 403 by default (opt-in)
//! - `/metrics` exposes standard Prometheus exposition format

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use kiln_api::{router, AppState};
use kiln_core::{Config, LlamaServer, Roots, Supervisor};
use tower::ServiceExt;

fn test_state() -> (std::sync::Arc<AppState>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config {
        server: kiln_core::config::ServerConfig {
            cache_dir: Some(dir.path().to_path_buf()),
            allow_shell_exec: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let sup = Supervisor::new(LlamaServer::stub_for_test(), cfg);
    let roots = Roots {
        ollama: None,
        hf_cache: None,
        folders: vec![],
    };
    (AppState::new(sup, roots), dir)
}

#[tokio::test]
async fn enforces_token_origin_host_cors_and_optin_shell() {
    let (st, _dir) = test_state();
    let tok = st.auth_token.clone();
    let app = router(st);

    // 1. /kiln/status without token -> 401 Unauthorized
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/kiln/status")
                .header(header::HOST, "127.0.0.1:11435")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    assert!(res
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());

    // 2. /kiln/status WITH Bearer token -> 200 OK, NO wildcard CORS
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/kiln/status")
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::ORIGIN, "http://127.0.0.1:11435")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("http://127.0.0.1:11435")
    );

    // 3. DNS rebinding via foreign Host header -> 403 Forbidden
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .header(header::HOST, "evil.example:11435")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // 4. Cross-origin mutating request -> 403 Forbidden
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::ORIGIN, "https://attacker.example")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // 5. Cross-origin preflight OPTIONS -> 403 Forbidden
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/kiln/status")
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::ORIGIN, "https://attacker.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // 6. Prometheus /metrics returns 200 text/plain with kiln_up 1
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(header::HOST, "127.0.0.1:11435")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 65536).await.unwrap();
    let txt = String::from_utf8_lossy(&body);
    assert!(txt.contains("kiln_up 1"));
    assert!(txt.contains("kiln_memory_budget_bytes"));

    // 7. Studio-gated tests: /mcp without token -> 401; sandbox exec disabled by default -> 403
    #[cfg(feature = "studio")]
    {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mcp")
                    .header(header::HOST, "127.0.0.1:11435")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/kiln/sandbox/test-sb-1/exec")
                    .header(header::HOST, "127.0.0.1:11435")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"command":"echo hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }
}
