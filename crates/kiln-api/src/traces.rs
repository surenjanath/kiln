//! Local Request Trace Inspector & Replay store (100% local LangSmith/Helicone-style telemetry).
//!
//! Captures the last 128 inference requests with exact KV cache hit ratio, latency waterfall
//! (`load_ms`, `prefill_ms`, `eval_ms`, `wall_ms`), slot/route metadata, and truncated prompt &
//! response previews so users can inspect and 1-click replay any request in Kiln Studio.

use crate::{oai_error, AppState};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_TRACES: usize = 128;
const MAX_PROMPT_PREVIEW: usize = 16_384;
const MAX_RESPONSE_PREVIEW: usize = 8_192;

#[derive(Debug, Clone, Serialize)]
pub struct TraceEntry {
    pub id: u64,
    pub ts: u64,
    pub model: String,
    pub backend: String,
    pub path: String,
    pub slot: i64,
    pub routed_via: Option<String>,
    pub cache_source: Option<String>,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub cache_hit_pct: f64,
    pub load_ms: u64,
    pub prefill_ms: u64,
    pub eval_ms: u64,
    pub wall_ms: u64,
    pub tps: f64,
    pub prompt_preview: String,
    pub response_preview: String,
    /// Original user/system messages snapshot for 1-click replay in Chat.
    pub messages: Option<Value>,
}

pub struct TraceStore {
    next_id: AtomicU64,
    entries: Mutex<VecDeque<TraceEntry>>,
}

impl Default for TraceStore {
    fn default() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            entries: Mutex::new(VecDeque::with_capacity(MAX_TRACES)),
        }
    }
}

fn truncate_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [truncated]", &s[..end])
}

pub fn summarize_request_prompt(req: &Value) -> (String, Option<Value>) {
    if let Some(msgs) = req.get("messages").and_then(Value::as_array) {
        let mut out = String::new();
        for m in msgs {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("?");
            let text = m
                .get("content")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| m.get("content").map(|v| v.to_string()).unwrap_or_default());
            out.push('[');
            out.push_str(role);
            out.push_str("] ");
            out.push_str(&text);
            out.push('\n');
            if out.len() >= MAX_PROMPT_PREVIEW {
                break;
            }
        }
        return (
            truncate_str(&out, MAX_PROMPT_PREVIEW),
            Some(Value::Array(msgs.clone())),
        );
    }
    if let Some(p) = req.get("prompt").and_then(Value::as_str) {
        return (truncate_str(p, MAX_PROMPT_PREVIEW), None);
    }
    if let Some(inp) = req.get("input") {
        let s = inp
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| inp.to_string());
        return (truncate_str(&s, MAX_PROMPT_PREVIEW), None);
    }
    (String::new(), None)
}

pub fn summarize_response_body(resp: &Value) -> String {
    if let Some(c) = resp
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
    {
        return truncate_str(c, MAX_RESPONSE_PREVIEW);
    }
    if let Some(c) = resp.pointer("/choices/0/text").and_then(Value::as_str) {
        return truncate_str(c, MAX_RESPONSE_PREVIEW);
    }
    if let Some(c) = resp.pointer("/message/content").and_then(Value::as_str) {
        return truncate_str(c, MAX_RESPONSE_PREVIEW);
    }
    if let Some(c) = resp.get("output_text").and_then(Value::as_str) {
        return truncate_str(c, MAX_RESPONSE_PREVIEW);
    }
    truncate_str(&resp.to_string(), MAX_RESPONSE_PREVIEW)
}

impl TraceStore {
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        model: &str,
        backend: &str,
        path: &str,
        slot: i64,
        routed_via: Option<String>,
        cache_source: Option<String>,
        prompt_tokens: u64,
        cached_tokens: u64,
        completion_tokens: u64,
        load_ms: u64,
        prefill_ms: u64,
        eval_ms: u64,
        wall_ms: u64,
        prompt_preview: String,
        response_preview: String,
        messages: Option<Value>,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let total_p = prompt_tokens + cached_tokens;
        let cache_hit_pct = if total_p > 0 {
            (cached_tokens as f64 / total_p as f64) * 100.0
        } else {
            0.0
        };
        let tps = if eval_ms > 0 {
            completion_tokens as f64 / (eval_ms as f64 / 1000.0)
        } else {
            0.0
        };
        let entry = TraceEntry {
            id,
            ts,
            model: model.to_string(),
            backend: backend.to_string(),
            path: path.to_string(),
            slot,
            routed_via,
            cache_source,
            prompt_tokens,
            cached_tokens,
            completion_tokens,
            cache_hit_pct,
            load_ms,
            prefill_ms,
            eval_ms,
            wall_ms,
            tps,
            prompt_preview: truncate_str(&prompt_preview, MAX_PROMPT_PREVIEW),
            response_preview: truncate_str(&response_preview, MAX_RESPONSE_PREVIEW),
            messages,
        };
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() == MAX_TRACES {
            guard.pop_front();
        }
        guard.push_back(entry);
        id
    }

    pub fn list(&self) -> Vec<TraceEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .rev()
            .cloned()
            .collect()
    }

    pub fn get(&self, id: u64) -> Option<TraceEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|t| t.id == id)
            .cloned()
    }

    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

pub async fn list_traces(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({ "traces": st.traces.list() }))
}

pub async fn get_trace(State(st): State<Arc<AppState>>, Path(id): Path<u64>) -> Response {
    match st.traces.get(id) {
        Some(t) => Json(json!(t)).into_response(),
        None => oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("trace {id} not found"),
        ),
    }
}

pub async fn clear_traces(State(st): State<Arc<AppState>>) -> Json<Value> {
    st.traces.clear();
    Json(json!({ "cleared": true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_and_retrieves_traces_in_reverse_chronological_order() {
        let store = TraceStore::default();
        let id1 = store.record(
            "qwen2.5:3b",
            "llama_cpp",
            "/v1/chat/completions",
            0,
            None,
            None,
            100,
            400,
            50,
            10,
            40,
            500,
            550,
            "[user] hi".into(),
            "hello!".into(),
            None,
        );
        let id2 = store.record(
            "gemma4:26b-mlx",
            "ollama_mlx",
            "/v1/chat/completions",
            -1,
            Some("auto:smart".into()),
            None,
            50,
            0,
            25,
            0,
            20,
            250,
            270,
            "[user] test".into(),
            "ok".into(),
            None,
        );
        let list = store.list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, id2);
        assert_eq!(list[1].id, id1);
        assert!((list[1].cache_hit_pct - 80.0).abs() < 0.01);
        assert_eq!(store.get(id1).unwrap().model, "qwen2.5:3b");
    }
}
