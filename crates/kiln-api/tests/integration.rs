//! End-to-end HTTP integration tests covering both OpenAI (`/v1/*`) and Ollama (`/api/*`)
//! dialects, streaming NDJSON/SSE, tool-call translation, thinking control, and `/kiln/status`.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use kiln_api::{router, AppState};
use kiln_core::{Config, LlamaServer, Registry, Roots, Supervisor};
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::net::TcpListener;

/// Helper: locate a tiny GGUF on disk (<= 50 MB) for live end-to-end llama-server testing.
fn find_tiny_gguf() -> Option<(Roots, String)> {
    let home = kiln_core::config::home_dir();
    let mut roots = Roots::default_for_home(&home);
    if let Ok(extra) = std::env::var("KILN_E2E_MODEL_DIR") {
        let p = PathBuf::from(extra.trim());
        if p.is_dir() {
            roots.folders.push(p);
        }
    }
    let reg = Registry::scan(&roots);
    reg.models
        .values()
        .filter(|m| m.servable() && m.size > 0 && m.size <= 50_000_000)
        .min_by_key(|m| m.size)
        .map(|m| (roots, m.name.clone()))
}

#[tokio::test]
async fn end_to_end_openai_and_ollama_dialects_live() {
    let require_e2e = std::env::var("KILN_REQUIRE_E2E").is_ok_and(|v| v == "1");
    let llama = match LlamaServer::discover(None) {
        Ok(l) => l,
        Err(e) => {
            if require_e2e {
                panic!("KILN_REQUIRE_E2E=1 but llama-server not installed: {e}");
            }
            eprintln!("skipping live integration test: llama-server not installed");
            return;
        }
    };
    let Some((roots, model_name)) = find_tiny_gguf() else {
        if require_e2e {
            panic!("KILN_REQUIRE_E2E=1 but no tiny GGUF (<=50MB) found");
        }
        eprintln!("skipping live integration test: no tiny GGUF (<=50MB) found");
        return;
    };

    let tmp_cache = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.server.cache_dir = Some(PathBuf::from(tmp_cache.path()));
    let sup = Supervisor::new(llama, cfg);
    let state = AppState::new_in_dir(sup.clone(), roots, &tmp_cache.path().join("state"));
    let auth_token = state.auth_token.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router(state)).await;
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Built-in Fire Web UI + Favicon (when `studio` feature is enabled)
    #[cfg(feature = "studio")]
    {
        let ui_html = client
            .get(format!("{base}/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(ui_html.contains("Kiln"));
        assert!(ui_html.contains("kiln-token"));
        let svg = client
            .get(format!("{base}/favicon.svg"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(svg.contains("<svg"));
    }

    let h: Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h["status"], "ok");

    let km: Value = client
        .get(format!("{base}/kiln/models"))
        .bearer_auth(&auth_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(km["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["name"] == model_name));

    let v1m: Value = client
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(v1m["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["id"] == model_name));

    let tags: Value = client
        .get(format!("{base}/api/tags"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(tags["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["name"] == model_name));

    let show: Value = client
        .post(format!("{base}/api/show"))
        .json(&json!({"model": model_name}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(show["details"]["format"], "gguf");

    // 2. OpenAI /v1/chat/completions (2-turn pinned-slot follow-up to exercise SlotRouter hit!)
    let oai_resp: Value = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": model_name,
            "messages": [{"role": "user", "content": "Once upon a time"}],
            "max_tokens": 12,
            "temperature": 0
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(oai_resp["choices"][0]["message"]["content"]
        .as_str()
        .is_some());

    let oai_turn2: Value = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": model_name,
            "messages": [
                {"role": "user", "content": "Once upon a time"},
                {"role": "assistant", "content": "There was a little fox."},
                {"role": "user", "content": "Continue the story."}
            ],
            "max_tokens": 12,
            "temperature": 0
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(oai_turn2["choices"][0]["message"]["content"]
        .as_str()
        .is_some());

    // 3. Ollama /api/chat (non-streaming)
    let ol_chat: Value = client
        .post(format!("{base}/api/chat"))
        .json(&json!({
            "model": model_name,
            "messages": [{"role": "user", "content": "Once upon a time"}],
            "stream": false,
            "options": {"num_predict": 12, "temperature": 0}
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ol_chat["done"], true);
    assert_eq!(ol_chat["model"], model_name);
    assert!(ol_chat["message"]["content"].as_str().is_some());

    // 4. Ollama /api/chat (NDJSON streaming)
    let stream_text = client
        .post(format!("{base}/api/chat"))
        .json(&json!({
            "model": model_name,
            "messages": [{"role": "user", "content": "Once upon a time"}],
            "stream": true,
            "options": {"num_predict": 12, "temperature": 0}
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let lines: Vec<Value> = stream_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(!lines.is_empty());
    assert_eq!(lines.last().unwrap()["done"], true);

    // 5. Ollama /api/generate (non-streaming)
    let ol_gen: Value = client
        .post(format!("{base}/api/generate"))
        .json(&json!({
            "model": model_name,
            "prompt": "Once upon a time",
            "stream": false,
            "options": {"num_predict": 10, "temperature": 0}
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ol_gen["done"], true);
    assert!(ol_gen["response"].as_str().is_some());

    // 5b. Anthropic /v1/messages (non-streaming)
    let anth: Value = client
        .post(format!("{base}/v1/messages"))
        .json(&json!({
            "model": model_name,
            "max_tokens": 10,
            "messages": [{"role": "user", "content": "Once upon a time"}]
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(anth["type"], "message");
    assert_eq!(anth["role"], "assistant");

    // 5b2. OpenAI Responses API (`/v1/responses`, non-streaming)
    let resp_api: Value = client
        .post(format!("{base}/v1/responses"))
        .header("x-kiln-client", "e2e-agent")
        .json(&json!({
            "model": model_name,
            "instructions": "Be brief.",
            "input": "Once upon a time",
            "max_output_tokens": 10
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resp_api["object"], "response");
    assert_eq!(resp_api["status"], "completed");
    assert!(resp_api["output_text"].as_str().is_some());
    assert!(resp_api["usage"]["input_tokens_details"]["cached_tokens"]
        .as_u64()
        .is_some());

    // 5c. Gems (Custom Agents) API + Built-in Tools (when `studio` feature is enabled)
    #[cfg(feature = "studio")]
    {
        let agents_list: Value = client
            .get(format!("{base}/kiln/agents"))
            .bearer_auth(&auth_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(agents_list["agents"].as_array().unwrap().len() >= 6);

        let tool_res: Value = client
            .post(format!("{base}/kiln/tools/execute"))
            .bearer_auth(&auth_token)
            .json(
                &json!({"name": "calculator", "arguments": {"expression": "(128 * 4096) / 1024"}}),
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(tool_res["output"], "512");
    }

    // 6. /api/ps, /kiln/status & /kiln/metrics show the loaded model + live telemetry
    let ps: Value = client
        .get(format!("{base}/api/ps"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ps["models"].as_array().unwrap().len(), 1);

    let st: Value = client
        .get(format!("{base}/kiln/status"))
        .bearer_auth(&auth_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["loaded"].as_array().unwrap().len(), 1);
    assert!(st["loaded"][0]["requests"].as_u64().unwrap() >= 5);
    assert_eq!(st["loaded"][0]["health_state"], "healthy");
    assert!(
        st["loaded"][0]["telemetry"]["slot_session_hits"]
            .as_u64()
            .unwrap()
            >= 1,
        "2-turn follow-up must record a pinned slot session hit: {st}"
    );

    let metrics: Value = client
        .get(format!("{base}/kiln/metrics"))
        .bearer_auth(&auth_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!metrics["requests"].as_array().unwrap().is_empty());

    // 7. Ollama keep_alive=0 unload idiom
    let unload: Value = client
        .post(format!("{base}/api/generate"))
        .json(&json!({"model": model_name, "keep_alive": 0}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unload["done_reason"], "unload");

    let ps_after: Value = client
        .get(format!("{base}/api/ps"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ps_after["models"].as_array().unwrap().is_empty());

    sup.shutdown().await;
    srv.abort();
}

#[tokio::test]
async fn router_returns_clean_404_for_missing_model() {
    let Ok(llama) = LlamaServer::discover(None) else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let sup = Supervisor::new(llama, Config::default());
    let roots = Roots {
        ollama: None,
        folders: vec![tmp.path().to_path_buf()],
        hf_cache: None,
    };
    let app = router(AppState::new_in_dir(sup, roots, &tmp.path().join("state")));

    use tower::ServiceExt;
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/chat")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"does-not-exist:1b","messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}
