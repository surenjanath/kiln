//! Unified dispatch for non-llama.cpp backends:
//! - `BackendKind::OllamaMlx`: Ollama native Apple Silicon MLX per-tensor safetensors models
//!   (e.g. `gemma4:26b-mlx`, `gemma4:31b-mlx`, `qwen3.8:27b-mlx`, `qwen3.6:35b-a3b-mxfp8`)
//!   served via the local Ollama MLX runtime (`http://127.0.0.1:11434/v1`).
//! - `BackendKind::Remote`: Multi-machine LAN / remote OpenAI-compatible workers configured under
//!   `[remotes.<name>]` in `kiln.toml`.
//! - `BackendKind::MlxLm`: Hugging Face MLX model directories served via `mlx_lm.server` when installed.

use crate::{extract_timings, oai_error, traces, AppState};
use axum::body::Body;
use axum::http::{header, StatusCode};
use axum::response::Response;
use kiln_core::{BackendKind, Model};
use serde_json::{json, Value};
use std::time::Instant;

pub fn backend_label(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::LlamaCpp => "llama_cpp",
        BackendKind::OllamaMlx => "ollama_mlx",
        BackendKind::MlxLm => "mlx_lm",
        BackendKind::Remote => "remote",
    }
}

/// Resolve the upstream base URL and optional Bearer API key for a non-llama.cpp model.
pub fn resolve_upstream_target(
    st: &AppState,
    model: &Model,
) -> Result<(String, Option<String>), (StatusCode, String)> {
    match model.backend {
        BackendKind::OllamaMlx => {
            let cfg = st.sup.config_snapshot();
            let base = cfg
                .server
                .ollama_url
                .as_deref()
                .unwrap_or("http://127.0.0.1:11434")
                .trim_end_matches('/');
            Ok((base.to_string(), None))
        }
        BackendKind::Remote => {
            let url = model
                .remote_url
                .as_deref()
                .map(|u| u.trim_end_matches('/'))
                .filter(|u| !u.is_empty())
                .ok_or_else(|| {
                    (
                        StatusCode::BAD_GATEWAY,
                        format!("remote model '{}' missing remote_url", model.name),
                    )
                })?;
            // Strip trailing `/v1` so we can append `/v1/chat/completions` consistently.
            let base = url.strip_suffix("/v1").unwrap_or(url).to_string();
            Ok((base, model.remote_api_key.clone()))
        }
        BackendKind::MlxLm => Err((
            StatusCode::NOT_IMPLEMENTED,
            format!(
                "HF MLX model '{}' requires `mlx-lm` installed (`pip install mlx-lm` or `uv tool install mlx-lm`) or pull the Ollama MLX build.",
                model.name
            ),
        )),
        BackendKind::LlamaCpp => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "llama_cpp handled by Supervisor".into(),
        )),
    }
}

/// Forward a non-streaming JSON request to an `OllamaMlx` or `Remote` OpenAI backend (used by batches).
pub async fn forward_openai_non_stream(
    st: &AppState,
    model: &Model,
    path: &str,
    body: &Value,
) -> Result<reqwest::Response, String> {
    let (base, api_key) = resolve_upstream_target(st, model).map_err(|(_, m)| m)?;
    let url = format!("{base}{path}");
    let mut rb = st
        .client
        .post(&url)
        .header(header::CONTENT_TYPE, "application/json")
        .json(body);
    if let Some(key) = api_key {
        rb = rb.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    rb.send().await.map_err(|e| format!("upstream {url}: {e}"))
}

/// Full OpenAI proxy handler (streaming & non-streaming) for `OllamaMlx` and `Remote` models,
/// recording request metrics and Trace Inspector records seamlessly.
pub async fn proxy_external_openai(
    st: &AppState,
    model: &Model,
    mut req: Value,
    path: &'static str,
    routed_via: Option<String>,
    t0: Instant,
) -> Response {
    let (base, api_key) = match resolve_upstream_target(st, model) {
        Ok(x) => x,
        Err((code, msg)) => return oai_error(code, "backend_error", msg),
    };
    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
    if let Some(obj) = req.as_object_mut() {
        obj.insert("model".into(), json!(model.name));
        // Strip llama.cpp-specific fields that Ollama/remote OpenAI servers may ignore or reject.
        obj.remove("id_slot");
        obj.remove("cache_prompt");
    }
    let (prompt_preview, orig_msgs) = traces::summarize_request_prompt(&req);
    let url = format!("{base}{path}");
    let mut rb = st
        .client
        .post(&url)
        .header(header::CONTENT_TYPE, "application/json")
        .json(&req);
    if let Some(key) = api_key {
        rb = rb.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    let resp = match rb.send().await {
        Ok(r) => r,
        Err(e) => {
            let hint = if model.backend == BackendKind::OllamaMlx {
                format!(
                    "Ollama MLX runtime unreachable at {base} (start Ollama to serve {}): {e}",
                    model.name
                )
            } else {
                format!(
                    "Remote backend unreachable at {base} for {}: {e}",
                    model.name
                )
            };
            return oai_error(StatusCode::BAD_GATEWAY, "upstream_error", hint);
        }
    };

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
    let mut out = Response::builder().status(status);
    for h in [header::CONTENT_TYPE, header::CACHE_CONTROL] {
        if let Some(v) = resp.headers().get(&h) {
            out = out.header(h, v.as_bytes());
        }
    }
    out = out.header("x-kiln-backend", backend_label(model.backend));
    if let Some(ref via) = routed_via {
        out = out
            .header("x-kiln-routed-model", &model.name)
            .header("x-kiln-route-via", via);
    }

    if !stream {
        let bytes = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                return oai_error(
                    StatusCode::BAD_GATEWAY,
                    "server_error",
                    format!("upstream read failed: {e}"),
                )
            }
        };
        if status.is_success() {
            if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                let (pn, cn, en, pms, ems, _, _) = extract_timings(&v);
                let wall_ms = t0.elapsed().as_millis() as u64;
                let eff_ems = if ems > 0.0 { ems } else { wall_ms as f64 };
                st.record_request(&model.name, path, -1, pn, cn, en, eff_ems, wall_ms);
                st.traces.record(
                    &model.name,
                    backend_label(model.backend),
                    path,
                    -1,
                    routed_via,
                    None,
                    pn,
                    cn,
                    en,
                    0,
                    pms as u64,
                    eff_ems as u64,
                    wall_ms,
                    prompt_preview,
                    traces::summarize_response_body(&v),
                    orig_msgs,
                );
            }
        }
        return out
            .body(Body::from(bytes))
            .unwrap_or_else(|_| Response::new(Body::empty()));
    }

    // Streaming passthrough (zero extra buffering).
    let s = resp.bytes_stream();
    out.body(Body::from_stream(s))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}
