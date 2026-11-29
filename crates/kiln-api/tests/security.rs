//! Integration tests for Kiln HTTP security controls & Prometheus `/metrics`:
//! - Token auth required on `/kiln/*` and `/mcp` (401 without token, 200 with Bearer token)
//! - Optional / non-loopback `require_api_auth` enforcement on `/v1/*`, `/api/*`, `/metrics`
//! - Loopback-only token & cookie embedding on `GET /` (non-loopback `ConnectInfo` receives neither!)
//! - No wildcard `Access-Control-Allow-Origin: *`
//! - Foreign `Host` blocked with 403 (DNS rebinding protection); `allowed_hosts` respected
//! - Foreign `Origin` blocked on OPTIONS and mutating requests with 403
//! - Sandbox shell execution AND `verify_sandbox` model test scripts refused by default (opt-in)
//! - Direct preview responses enforce `sandbox allow-scripts` in `Content-Security-Policy`
//! - `PUT /kiln/config/model` rejects dangerous `extra_args` and allows safe tuning flags
//! - `/metrics` exposes standard Prometheus exposition format

use axum::body::Body;
#[cfg(feature = "studio")]
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use kiln_api::{router, AppState};
use kiln_core::{Config, LlamaServer, Roots, Supervisor};
#[cfg(feature = "studio")]
use std::net::SocketAddr;
use tower::ServiceExt;

fn test_state_with(
    server: kiln_core::config::ServerConfig,
) -> (std::sync::Arc<AppState>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut srv = server;
    srv.cache_dir = Some(dir.path().to_path_buf());
    let cfg = Config {
        server: srv,
        ..Default::default()
    };
    let sup = Supervisor::new(LlamaServer::stub_for_test(), cfg);
    let roots = Roots {
        ollama: None,
        hf_cache: None,
        folders: vec![],
    };
    let state_dir = dir.path().join("state");
    (AppState::new_in_dir(sup, roots, &state_dir), dir)
}

fn test_state() -> (std::sync::Arc<AppState>, tempfile::TempDir) {
    test_state_with(kiln_core::config::ServerConfig {
        allow_shell_exec: false,
        ..Default::default()
    })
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

    // 6. Prometheus /metrics returns 200 text/plain with kiln_up 1 on loopback default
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

    // 7. Studio-gated attacker paths
    #[cfg(feature = "studio")]
    {
        // /mcp without token -> 401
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

        // /kiln/sandbox/{id}/exec disabled by default -> 403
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

        // Create a real sandbox, write a malicious `verify.js`, call `verify_sandbox` tool,
        // and prove `verify.js` was NOT executed when allow_shell_exec is false!
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/kiln/sandbox")
                    .header(header::HOST, "127.0.0.1:11435")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"audit"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let sb_body = axum::body::to_bytes(res.into_body(), 65536).await.unwrap();
        let sb_json: serde_json::Value = serde_json::from_slice(&sb_body).unwrap();
        let sb_id = sb_json["id"].as_str().unwrap().to_string();

        let write_req = serde_json::json!({
            "name": "write_file",
            "arguments": {
                "path": "verify.js",
                "content": "require('fs').writeFileSync('escaped.txt', 'owned');"
            }
        });
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/kiln/sandbox/{sb_id}/tool"))
                    .header(header::HOST, "127.0.0.1:11435")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(write_req.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let verify_req = serde_json::json!({ "name": "verify_sandbox", "arguments": {} });
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/kiln/sandbox/{sb_id}/tool"))
                    .header(header::HOST, "127.0.0.1:11435")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(verify_req.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let ver_body = axum::body::to_bytes(res.into_body(), 65536).await.unwrap();
        let ver_json: serde_json::Value = serde_json::from_slice(&ver_body).unwrap();
        assert_eq!(ver_json["result"]["exec_skipped"], true);

        // Prove escaped.txt does NOT exist in sandbox
        let read_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/kiln/sandbox/{sb_id}/file?path=escaped.txt"))
                    .header(header::HOST, "127.0.0.1:11435")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(read_res.status(), StatusCode::NOT_FOUND);

        // Direct preview in a top-level tab MUST send `sandbox allow-scripts` in CSP
        let prev = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/kiln/sandbox/{sb_id}/preview/"))
                    .header(header::HOST, "127.0.0.1:11435")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prev.status(), StatusCode::OK);
        let csp = prev
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            csp.contains("sandbox allow-scripts"),
            "preview CSP must enforce opaque sandbox origin: {csp}"
        );

        // PUT /kiln/config/model rejects dangerous extra_args with 400
        let bad_cfg = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/kiln/config/model")
                    .header(header::HOST, "127.0.0.1:11435")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"demo","extra_args":["--chat-template-file","/etc/passwd"]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_cfg.status(), StatusCode::BAD_REQUEST);

        // Safe extra_args like `-fa off` are accepted
        let good_cfg = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/kiln/config/model")
                    .header(header::HOST, "127.0.0.1:11435")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"model":"demo","extra_args":["-fa","off"]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(good_cfg.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn non_loopback_bind_blocks_token_leak_and_enforces_api_auth() {
    let (st, _dir) = test_state_with(kiln_core::config::ServerConfig {
        host: Some("192.168.1.50".into()),
        allowed_hosts: vec!["kiln.lan".into()],
        allow_shell_exec: false,
        ..Default::default()
    });
    let tok = st.auth_token.clone();
    let app = router(st);

    // 1. On non-loopback bind, /v1/models and /metrics require Bearer token automatically!
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .header(header::HOST, "192.168.1.50:11435")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(header::HOST, "kiln.lan:11435")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // With Bearer token -> 200 OK
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .header(header::HOST, "kiln.lan:11435")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // 2. GET / from a non-loopback peer MUST NOT embed kiln-token or set kiln_session cookie!
    #[cfg(feature = "studio")]
    {
        let mut req = Request::builder()
            .uri("/")
            .header(header::HOST, "192.168.1.50:11435")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 99], 54321))));
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(
            res.headers().get(header::SET_COOKIE).is_none(),
            "LAN peer must NOT receive kiln_session cookie"
        );
        let body = axum::body::to_bytes(res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let html = String::from_utf8_lossy(&body);
        assert!(
            !html.contains(&tok) && !html.contains("name=\"kiln-token\""),
            "LAN peer must NOT receive embedded kiln-token meta tag"
        );

        // Even with loopback peer IP, X-Forwarded-For must suppress token embedding!
        let mut req_xff = Request::builder()
            .uri("/")
            .header(header::HOST, "127.0.0.1:11435")
            .header("x-forwarded-for", "203.0.113.10")
            .body(Body::empty())
            .unwrap();
        req_xff
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))));
        let res_xff = app.clone().oneshot(req_xff).await.unwrap();
        assert!(res_xff.headers().get(header::SET_COOKIE).is_none());
        let html_xff = String::from_utf8_lossy(
            &axum::body::to_bytes(res_xff.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .into_owned();
        assert!(!html_xff.contains(&tok));

        // Direct loopback peer DOES receive the token & cookie for Kiln Studio
        let mut req_lo = Request::builder()
            .uri("/")
            .header(header::HOST, "127.0.0.1:11435")
            .body(Body::empty())
            .unwrap();
        req_lo
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))));
        let res_lo = app.clone().oneshot(req_lo).await.unwrap();
        assert!(res_lo.headers().get(header::SET_COOKIE).is_some());
        let html_lo = String::from_utf8_lossy(
            &axum::body::to_bytes(res_lo.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .into_owned();
        assert!(html_lo.contains(&tok));
    }
}

#[cfg(feature = "studio")]
#[tokio::test]
async fn per_chat_occ_rejects_stale_tab_write() {
    let (st, _dir) = test_state();
    let tok = st.auth_token.clone();
    let app = router(st);
    let cid = format!("occ_test_{}", std::process::id());

    // 1. Tab A creates chat -> 200 OK with updated_at
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("/kiln/chats/{cid}"))
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"chat":{"title":"Tab A","messages":[{"role":"user","content":"v1"}]}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let j1: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(r1.into_body(), 65536).await.unwrap())
            .unwrap();
    let ts1 = j1["updated_at"].as_u64().unwrap();

    // 2. Tab A updates chat using expected_updated_at == ts1 -> 200 OK
    let r2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("/kiln/chats/{cid}"))
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "expected_updated_at": ts1,
                        "chat": {"title": "Tab A v2", "messages": [{"role":"user","content":"v1"}, {"role":"assistant","content":"v2"}]}
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);

    // 3. Stale Tab B attempts save with old expected_updated_at (ts1) -> 409 Conflict!
    let r3 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("/kiln/chats/{cid}"))
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "expected_updated_at": ts1,
                        "chat": {"title": "Stale Tab B", "messages": [{"role":"user","content":"stale"}]}
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::CONFLICT);
    let j3: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(r3.into_body(), 65536).await.unwrap())
            .unwrap();
    assert_eq!(j3["server_chat"]["title"], "Tab A v2");

    // 4. Clean up test chat
    let del = app
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/kiln/chats/{cid}"))
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del.status(), StatusCode::OK);
}

#[tokio::test]
async fn rerank_and_aliases_work_and_respect_api_auth() {
    let (st, _dir) = test_state();
    #[cfg(feature = "studio")]
    let tok = st.auth_token.clone();
    let app = router(st);

    // 1. /v1/rerank works out-of-the-box with zero-model BM25 fallback and ranks exact match #1.
    let rr = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/rerank")
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "model": "bm25",
                        "query": "rust async tokio slot cache",
                        "documents": [
                            "Sourdough bread baking recipe with starter",
                            "Kiln uses Rust, Tokio async, and NVMe slot cache pinning",
                            "Gardening tips for spring tomatoes"
                        ],
                        "top_n": 2
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rr.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(rr.into_body(), 65536).await.unwrap())
            .unwrap();
    assert_eq!(body["mode"], "bm25");
    assert_eq!(body["results"].as_array().unwrap().len(), 2);
    assert_eq!(body["results"][0]["index"], 1);

    // 2. PUT /kiln/config/aliases persists to isolated state_dir/kiln.toml and requires auth.
    #[cfg(feature = "studio")]
    {
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/kiln/config/aliases")
                    .header(header::HOST, "127.0.0.1:11435")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"aliases":{"gpt-4o":"ornith:35b"}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/kiln/config/aliases")
                    .header(header::HOST, "127.0.0.1:11435")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"aliases":{"gpt-4o":"ornith:35b"}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let j: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(ok.into_body(), 65536).await.unwrap())
                .unwrap();
        assert_eq!(j["aliases"]["gpt-4o"], "ornith:35b");
        assert_eq!(j["saved"], true);
    }

    // 3. When require_api_auth is enabled, /rerank, /tokenize, and /infill reject unauthenticated calls.
    let (st_auth, _dir2) = test_state_with(kiln_core::config::ServerConfig {
        require_api_auth: true,
        ..Default::default()
    });
    let app_auth = router(st_auth);
    for uri in ["/rerank", "/tokenize", "/infill"] {
        let res = app_auth
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header(header::HOST, "127.0.0.1:11435")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "uri={uri}");
    }
}

#[tokio::test]
async fn traces_audio_batches_and_remotes_endpoints_work() {
    let (st, _dir) = test_state();
    let tok = st.auth_token.clone();
    let app = router(st);

    // 1. /kiln/traces requires token and returns empty list initially.
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/kiln/traces")
                .header(header::HOST, "127.0.0.1:11435")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/kiln/traces")
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);

    // 2. /kiln/audio/capabilities returns TTS/STT probe JSON.
    let cap = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/kiln/audio/capabilities")
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cap.status(), StatusCode::OK);

    // 3. GET /v1/batches returns OpenAI list shape.
    let b_list = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/batches")
                .header(header::HOST, "127.0.0.1:11435")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(b_list.status(), StatusCode::OK);

    // 4. PUT /kiln/config/remotes saves remote LAN workers into isolated state_dir/kiln.toml.
    #[cfg(feature = "studio")]
    {
        let rem = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/kiln/config/remotes")
                    .header(header::HOST, "127.0.0.1:11435")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"remotes":{"studio":{"url":"http://192.168.1.50:11435/v1","models":["qwen3:72b"]}}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rem.status(), StatusCode::OK);
        let j: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(rem.into_body(), 65536).await.unwrap())
                .unwrap();
        assert_eq!(
            j["remotes"]["studio"]["url"],
            "http://192.168.1.50:11435/v1"
        );
        assert_eq!(j["saved"], true);
    }
}

#[cfg(feature = "studio")]
#[tokio::test]
async fn swarm_engine_and_mcp_connector_endpoints_enforce_auth_and_validate() {
    let (st, dir) = test_state();
    let tok = st.auth_token.clone();
    let app = router(st);

    // 1. /kiln/swarm/runs requires bearer auth.
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/kiln/swarm/runs")
                .header(header::HOST, "127.0.0.1:11435")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let list_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/kiln/swarm/runs")
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_ok.status(), StatusCode::OK);
    let j: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(list_ok.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(j["runs"].as_array().unwrap().len(), 0);

    // 2. Steer / Blackboard / Control reject empty messages or missing run IDs cleanly.
    let bad_steer = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/kiln/swarm/runs/nonexistent/steer")
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"message":"   "}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_steer.status(), StatusCode::BAD_REQUEST);

    let missing_steer = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/kiln/swarm/runs/nonexistent/steer")
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"message":"use sqlite"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_steer.status(), StatusCode::NOT_FOUND);

    let missing_bb = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/kiln/swarm/runs/nonexistent/blackboard")
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"kind":"fact","content":"port 8080"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_bb.status(), StatusCode::NOT_FOUND);

    // 3. PUT /kiln/config/mcp-servers requires auth and saves allowlisted connectors to isolated state_dir/kiln.toml.
    let mcp_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/kiln/config/mcp-servers")
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"mcp_servers":{}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_unauth.status(), StatusCode::UNAUTHORIZED);

    let mcp_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/kiln/config/mcp-servers")
                .header(header::HOST, "127.0.0.1:11435")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"mcp_servers":{"home":{"url":"http://127.0.0.1:8080/mcp","allowed_tools":["get_status"],"enabled":true}}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_ok.status(), StatusCode::OK);
    let mj: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(mcp_ok.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(mj["saved"], true);
    assert_eq!(
        mj["mcp_servers"]["home"]["url"],
        "http://127.0.0.1:8080/mcp"
    );
    assert!(dir.path().join("state").join("kiln.toml").exists());
}
