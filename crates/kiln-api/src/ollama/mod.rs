//! Ollama-compatible HTTP dialect (`/api/*`, R17) split into focused submodules:
//! - [`chat`]: `/api/chat` translation, streaming NDJSON, and tool calls
//! - [`generate`]: `/api/generate` completion & raw/prompt streaming
//! - [`embed`]: `/api/embed` and legacy `/api/embeddings`

pub mod chat;
pub mod embed;
pub mod generate;

pub use chat::{
    api_chat, ollama_chat_to_openai, openai_response_to_ollama_chat, openai_tool_calls_to_ollama,
};
pub use embed::api_embed;
pub use generate::api_generate;

use crate::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kiln_core::config::parse_duration;
use kiln_core::{gguf, Model, Registry};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn ollama_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({"error": msg.into()}))).into_response()
}

pub(super) fn rfc3339_now() -> String {
    format_rfc3339(SystemTime::now())
}

fn format_rfc3339(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    // Civil date from Unix timestamp (Howard Hinnant's algorithm — dependency-free).
    let z = secs.div_euclid(86400) + 719468;
    let era = z.div_euclid(146097);
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let rem = secs.rem_euclid(86400);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

fn model_details(m: &Model) -> Value {
    let meta = m.path.as_deref().and_then(|p| gguf::read_metadata(p).ok());
    let family = meta
        .as_ref()
        .and_then(|g| g.architecture())
        .unwrap_or("llama")
        .to_string();
    let quant = meta
        .as_ref()
        .and_then(|g| g.quantization_label())
        .unwrap_or("GGUF")
        .to_string();
    let param_size = meta
        .as_ref()
        .and_then(|g| g.size_label())
        .map(String::from)
        .unwrap_or_else(|| format!("{:.1}B", (m.size as f64 / 0.6e9).max(0.1)));
    json!({
        "parent_model": "",
        "format": "gguf",
        "family": family,
        "families": [family],
        "parameter_size": param_size,
        "quantization_level": quant,
    })
}

/// `GET /api/tags` — list servable models in Ollama format.
pub async fn api_tags(State(st): State<Arc<AppState>>) -> Json<Value> {
    let fresh = Registry::scan(&st.roots);
    let models: Vec<Value> = fresh
        .models
        .values()
        .filter(|m| m.servable())
        .map(|m| {
            let modified = m.modified.map(format_rfc3339).unwrap_or_else(rfc3339_now);
            json!({
                "name": m.name,
                "model": m.name,
                "modified_at": modified,
                "size": m.size,
                "digest": m.digest,
                "details": model_details(m),
            })
        })
        .collect();
    *st.registry.write().await = fresh;
    Json(json!({"models": models}))
}

/// `GET /api/ps` — list running models in Ollama format.
pub async fn api_ps(State(st): State<Arc<AppState>>) -> Json<Value> {
    let backends = st.sup.status().await;
    let reg = st.registry.read().await;
    let now = SystemTime::now();
    let models: Vec<Value> = backends
        .into_iter()
        .map(|b| {
            let m = reg.resolve(&b.model);
            let details = m
                .map(model_details)
                .unwrap_or_else(|| json!({"format": "gguf"}));
            let digest = m.map(|m| m.digest.as_str()).unwrap_or("");
            let size = b.rss_bytes.unwrap_or(b.profile.est_bytes);
            let expires_at = b
                .expires_in_secs
                .map(|s| format_rfc3339(now + Duration::from_secs(s)))
                .unwrap_or_else(|| "9999-12-31T23:59:59Z".into());
            json!({
                "name": b.model,
                "model": b.model,
                "size": size,
                "digest": digest,
                "details": details,
                "expires_at": expires_at,
                "size_vram": size,
                "context_length": b.profile.total_ctx(),
            })
        })
        .collect();
    Json(json!({"models": models}))
}

/// `POST /api/show` — model metadata, template, and capabilities in Ollama format.
pub async fn api_show(State(st): State<Arc<AppState>>, Json(req): Json<Value>) -> Response {
    let Some(name) = req
        .get("model")
        .or_else(|| req.get("name"))
        .and_then(Value::as_str)
    else {
        return ollama_error(StatusCode::BAD_REQUEST, "missing \"model\"");
    };
    let Some(model) = st.resolve(name).await else {
        return ollama_error(StatusCode::NOT_FOUND, format!("model '{name}' not found"));
    };
    let meta = model
        .path
        .as_deref()
        .and_then(|p| gguf::read_metadata(p).ok());
    let details = model_details(&model);
    let template = meta
        .as_ref()
        .and_then(|g| g.chat_template())
        .map(String::from)
        .or_else(|| {
            model
                .template
                .as_deref()
                .and_then(|p| std::fs::read_to_string(p).ok())
        })
        .unwrap_or_default();
    let system = model
        .system
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    let parameters = model
        .params
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();

    let mut caps = vec![];
    if meta.as_ref().is_some_and(|g| g.is_embedding()) {
        caps.push("embedding");
    } else {
        caps.push("completion");
        caps.push("tools");
        if meta.as_ref().is_some_and(|g| g.supports_thinking()) {
            caps.push("thinking");
        }
        if model.projector.is_some() {
            caps.push("vision");
        }
    }

    let mut model_info = Map::new();
    if let Some(g) = &meta {
        for (k, v) in &g.kv {
            let jv = match v {
                gguf::Value::U64(x) => json!(x),
                gguf::Value::I64(x) => json!(x),
                gguf::Value::F64(x) => json!(x),
                gguf::Value::Bool(x) => json!(x),
                gguf::Value::Str(x) if k != "tokenizer.chat_template" => json!(x),
                _ => continue,
            };
            model_info.insert(k.clone(), jv);
        }
    }

    Json(json!({
        "modelfile": format!("# kiln managed model: {}\nFROM {}\n", model.name, model.path.as_ref().map(|p| p.display().to_string()).unwrap_or_default()),
        "parameters": parameters,
        "template": template,
        "system": system,
        "details": details,
        "model_info": model_info,
        "capabilities": caps,
    }))
    .into_response()
}

/// Parse Ollama `keep_alive` field (number of seconds, string like `"5m"`, or `0` to unload).
pub fn parse_keep_alive(v: &Value) -> Option<Duration> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i < 0 {
                    Some(Duration::MAX)
                } else {
                    Some(Duration::from_secs(i as u64))
                }
            } else {
                n.as_f64().map(|f| {
                    if f < 0.0 {
                        Duration::MAX
                    } else {
                        Duration::from_secs_f64(f)
                    }
                })
            }
        }
        Value::String(s) => parse_duration(s).ok(),
        _ => None,
    }
}

fn apply_ollama_format(fmt: Option<&Value>, out: &mut Map<String, Value>) {
    match fmt {
        Some(Value::String(s)) if s == "json" => {
            out.insert("response_format".into(), json!({"type": "json_object"}));
        }
        Some(obj @ Value::Object(_)) => {
            out.insert(
                "response_format".into(),
                json!({"type": "json_schema", "json_schema": {"name": "ollama_schema", "schema": obj}}),
            );
        }
        _ => {}
    }
}

pub(super) fn apply_ollama_options(opts: Option<&Value>, out: &mut Map<String, Value>) {
    let Some(map) = opts.and_then(Value::as_object) else {
        return;
    };
    let copy = |o: &mut Map<String, Value>, from: &str, to: &str| {
        if let Some(v) = map.get(from) {
            o.insert(to.into(), v.clone());
        }
    };
    copy(out, "temperature", "temperature");
    copy(out, "top_p", "top_p");
    copy(out, "top_k", "top_k");
    copy(out, "min_p", "min_p");
    copy(out, "seed", "seed");
    copy(out, "stop", "stop");
    copy(out, "repeat_penalty", "repeat_penalty");
    copy(out, "presence_penalty", "presence_penalty");
    copy(out, "frequency_penalty", "frequency_penalty");
    copy(out, "mirostat", "mirostat");
    copy(out, "mirostat_tau", "mirostat_tau");
    copy(out, "mirostat_eta", "mirostat_eta");
    if let Some(np) = map.get("num_predict").and_then(Value::as_i64) {
        if np >= 0 {
            out.insert("max_tokens".into(), json!(np));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_ollama_chat_request_with_tools_options_and_think() {
        let req = json!({
            "model": "ornith:35b",
            "messages": [
                {"role": "system", "content": "Be concise."},
                {"role": "user", "content": "Read Cargo.toml"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "c1",
                        "function": {"name": "read_file", "arguments": {"path": "Cargo.toml"}}
                    }]
                },
                {"role": "tool", "tool_call_id": "c1", "content": "[workspace]"}
            ],
            "tools": [{"type": "function", "function": {"name": "read_file"}}],
            "think": false,
            "format": "json",
            "options": {"temperature": 0.2, "num_predict": 256, "top_p": 0.9, "seed": 42}
        });
        let oai = ollama_chat_to_openai(&req, "ornith:35b", false);
        assert_eq!(oai["model"], "ornith:35b");
        assert_eq!(oai["stream"], false);
        assert_eq!(oai["temperature"], 0.2);
        assert_eq!(oai["max_tokens"], 256);
        assert_eq!(oai["seed"], 42);
        assert_eq!(oai["response_format"]["type"], "json_object");
        assert_eq!(oai["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(oai["reasoning_budget"], 0);
        // Tool call arguments translated from object -> JSON string for OpenAI
        assert_eq!(
            oai["messages"][2]["tool_calls"][0]["function"]["arguments"],
            r#"{"path":"Cargo.toml"}"#
        );
    }

    #[test]
    fn translates_openai_tool_calls_back_to_ollama_objects() {
        let oai_resp = json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "I should read Cargo.toml",
                    "tool_calls": [{
                        "id": "call_abc",
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": "{\"path\":\"Cargo.toml\"}"
                        }
                    }]
                }
            }],
            "usage": {"prompt_tokens": 50, "completion_tokens": 12},
            "timings": {"prompt_n": 10, "cache_n": 40, "predicted_n": 12, "prompt_ms": 15.0, "predicted_ms": 200.0}
        });
        let ol = openai_response_to_ollama_chat(
            &oai_resp,
            "ornith:35b",
            Duration::from_millis(250),
            Duration::from_millis(5),
        );
        assert_eq!(ol["done"], true);
        assert_eq!(ol["message"]["thinking"], "I should read Cargo.toml");
        // Ollama shape: arguments MUST be a parsed JSON object!
        assert_eq!(
            ol["message"]["tool_calls"][0]["function"]["name"],
            "read_file"
        );
        assert_eq!(
            ol["message"]["tool_calls"][0]["function"]["arguments"]["path"],
            "Cargo.toml"
        );
        assert_eq!(ol["prompt_eval_count"], 50);
        assert_eq!(ol["eval_count"], 12);
    }

    #[test]
    fn parses_ollama_keep_alive_variants() {
        assert_eq!(parse_keep_alive(&json!(0)), Some(Duration::ZERO));
        assert_eq!(
            parse_keep_alive(&json!(300)),
            Some(Duration::from_secs(300))
        );
        assert_eq!(parse_keep_alive(&json!(-1)), Some(Duration::MAX));
        assert_eq!(
            parse_keep_alive(&json!("5m")),
            Some(Duration::from_secs(300))
        );
    }
}
