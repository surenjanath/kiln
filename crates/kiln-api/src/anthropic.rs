//! Anthropic Messages API compatibility (`POST /v1/messages`).
//!
//! Translates Anthropic requests (system blocks, tools with `input_schema`, `tool_use` / `tool_result`,
//! `thinking`, and SSE streaming) onto kiln's slot-pinned `llama-server` backends so Claude-SDK and
//! Anthropic-compatible AI agents work out of the box.

use crate::think::{self, ThinkMode};
use crate::{extract_client_id, extract_timings, AppState};
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use kiln_core::slot_cache;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub fn anthropic_error(status: StatusCode, kind: &str, msg: impl Into<String>) -> Response {
    (
        status,
        Json(json!({"type": "error", "error": {"type": kind, "message": msg.into()}})),
    )
        .into_response()
}

/// Convert an Anthropic `/v1/messages` request body into an OpenAI `/v1/chat/completions` JSON object.
pub fn anthropic_to_openai(req: &Value, model_name: &str, stream: bool) -> Value {
    let mut out = Map::new();
    out.insert("model".into(), json!(model_name));
    out.insert("stream".into(), json!(stream));
    if stream {
        out.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if let Some(mt) = req.get("max_tokens").and_then(Value::as_u64) {
        out.insert("max_tokens".into(), json!(mt));
    }
    for k in ["temperature", "top_p", "top_k"] {
        if let Some(v) = req.get(k) {
            out.insert(k.into(), v.clone());
        }
    }
    if let Some(stop) = req.get("stop_sequences") {
        out.insert("stop".into(), stop.clone());
    }

    let mut msgs: Vec<Value> = vec![];
    // Anthropic top-level `system` can be a string or array of `{type:"text", text:"..."}` blocks.
    if let Some(sys) = req.get("system") {
        let sys_text = match sys {
            Value::String(s) => s.clone(),
            Value::Array(arr) => arr
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        if !sys_text.is_empty() {
            msgs.push(json!({"role": "system", "content": sys_text}));
        }
    }

    if let Some(in_msgs) = req.get("messages").and_then(Value::as_array) {
        for m in in_msgs {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
            match m.get("content") {
                Some(Value::String(s)) => msgs.push(json!({"role": role, "content": s})),
                Some(Value::Array(blocks)) => {
                    let mut texts = vec![];
                    let mut tool_calls = vec![];
                    let mut tool_results = vec![];
                    for b in blocks {
                        match b.get("type").and_then(Value::as_str).unwrap_or("") {
                            "text" => {
                                if let Some(t) = b.get("text").and_then(Value::as_str) {
                                    texts.push(t.to_string());
                                }
                            }
                            "tool_use" => {
                                let id = b.get("id").and_then(Value::as_str).unwrap_or("call_0");
                                let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                                let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                                tool_calls.push(json!({
                                    "id": id,
                                    "type": "function",
                                    "function": {"name": name, "arguments": input.to_string()}
                                }));
                            }
                            "tool_result" => {
                                let id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                                let c = match b.get("content") {
                                    Some(Value::String(s)) => s.clone(),
                                    Some(Value::Array(a)) => a
                                        .iter()
                                        .filter_map(|x| x.get("text").and_then(Value::as_str))
                                        .collect::<Vec<_>>()
                                        .join("\n"),
                                    Some(v) => v.to_string(),
                                    None => String::new(),
                                };
                                tool_results.push(
                                    json!({"role": "tool", "tool_call_id": id, "content": c}),
                                );
                            }
                            _ => {}
                        }
                    }
                    if !tool_results.is_empty() {
                        msgs.extend(tool_results);
                        if !texts.is_empty() {
                            msgs.push(json!({"role": role, "content": texts.join("\n")}));
                        }
                    } else {
                        let mut om = json!({"role": role, "content": texts.join("\n")});
                        if !tool_calls.is_empty() {
                            om["tool_calls"] = Value::Array(tool_calls);
                        }
                        msgs.push(om);
                    }
                }
                _ => msgs.push(json!({"role": role, "content": ""})),
            }
        }
    }
    out.insert("messages".into(), Value::Array(msgs));

    if let Some(tools) = req.get("tools").and_then(Value::as_array) {
        let oai_tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.get("name").and_then(Value::as_str).unwrap_or(""),
                        "description": t.get("description").and_then(Value::as_str).unwrap_or(""),
                        "parameters": t.get("input_schema").cloned().unwrap_or_else(|| json!({"type": "object"}))
                    }
                })
            })
            .collect();
        if !oai_tools.is_empty() {
            out.insert("tools".into(), Value::Array(oai_tools));
        }
    }

    // Anthropic `thinking: {"type": "enabled" | "disabled"}`
    let think_mode = req
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .and_then(|s| match s {
            "enabled" => Some(ThinkMode::On(None)),
            "disabled" => Some(ThinkMode::Off),
            _ => None,
        });
    think::apply_to_openai_body(&mut out, think_mode);

    Value::Object(out)
}

pub fn openai_to_anthropic_message(resp: &Value, model: &str) -> Value {
    let choice = resp
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let msg = choice.and_then(|c| c.get("message"));
    let mut content: Vec<Value> = vec![];

    if let Some(thinking) = msg
        .and_then(|m| m.get("reasoning_content").or_else(|| m.get("reasoning")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        content.push(json!({"type": "thinking", "thinking": thinking}));
    }
    if let Some(text) = msg
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        content.push(json!({"type": "text", "text": text}));
    }
    let mut has_tools = false;
    if let Some(tcs) = msg
        .and_then(|m| m.get("tool_calls"))
        .and_then(Value::as_array)
    {
        for (i, tc) in tcs.iter().enumerate() {
            has_tools = true;
            let id = tc
                .get("id")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| format!("toolu_{i}"));
            let name = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let input = match tc.get("function").and_then(|f| f.get("arguments")) {
                Some(Value::String(s)) => {
                    serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
                }
                Some(v) => v.clone(),
                None => json!({}),
            };
            content.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
        }
    }
    if content.is_empty() {
        content.push(json!({"type": "text", "text": ""}));
    }

    let fr = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .unwrap_or("stop");
    let stop_reason = if has_tools || fr == "tool_calls" {
        "tool_use"
    } else if fr == "length" {
        "max_tokens"
    } else {
        "end_turn"
    };
    let (pn, cn, en, _, _, _, _) = extract_timings(resp);
    let id = format!(
        "msg_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_micros())
    );

    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {
            "input_tokens": pn,
            "cache_read_input_tokens": cn,
            "output_tokens": en
        }
    })
}

pub async fn v1_messages(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Response {
    let t0 = Instant::now();
    let Some(name) = req.get("model").and_then(Value::as_str) else {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing \"model\"",
        );
    };
    let Some((model, resolved_agent, _)) = st.resolve_with_agent_for_req(name, Some(&req)).await
    else {
        return anthropic_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("model '{name}' not found"),
        );
    };
    let lease = match st.sup.acquire(&model).await {
        Ok(l) => l,
        Err(e) => {
            return anthropic_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "overloaded_error",
                format!("{e:#}"),
            )
        }
    };

    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let mut oai_body = anthropic_to_openai(&req, &model.name, stream);
    #[cfg(feature = "studio")]
    if let Some(agent) = &resolved_agent {
        crate::agents_api::apply_agent_to_openai_req(&mut oai_body, agent, &model.name);
        crate::agents_api::inject_kb_context_for_agent(&st.kb, &mut oai_body, agent);
    }
    #[cfg(not(feature = "studio"))]
    let _ = &resolved_agent;

    let client_id = extract_client_id(&headers, &req);
    let slot_guard = if let Some(plan) = slot_cache::plan_from_chat(&oai_body) {
        let g = lease
            .router
            .prepare_for_client(&st.client, &lease.base_url(), &plan, client_id.as_deref())
            .await;
        if let Some(obj) = oai_body.as_object_mut() {
            obj.insert("id_slot".into(), json!(g.id_slot));
            obj.entry("cache_prompt").or_insert(json!(true));
        }
        Some(g)
    } else {
        None
    };
    let slot_id = slot_guard.as_ref().map(|g| g.id_slot as i64).unwrap_or(-1);

    let resp = match st
        .client
        .post(format!("{}/v1/chat/completions", lease.base_url()))
        .json(&oai_body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return anthropic_error(
                StatusCode::BAD_GATEWAY,
                "api_error",
                format!("backend error: {e}"),
            )
        }
    };
    if !resp.status().is_success() {
        let code = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        return anthropic_error(code, "api_error", resp.text().await.unwrap_or_default());
    }

    if !stream {
        let body: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                return anthropic_error(
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    format!("invalid JSON: {e}"),
                )
            }
        };
        let (pn, cn, en, _, ems, da, dt) = extract_timings(&body);
        lease.router.telemetry.record(pn, cn, en, ems, da, dt);
        st.record_request(
            &model.name,
            "/v1/messages",
            slot_id,
            pn,
            cn,
            en,
            ems,
            t0.elapsed().as_millis() as u64,
        );
        return Json(openai_to_anthropic_message(&body, &model.name)).into_response();
    }

    // Stream OpenAI SSE translated into Anthropic SSE events.
    let msg_id = format!(
        "msg_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_micros())
    );
    struct SseState {
        buf: String,
        model: String,
        msg_id: String,
        t0: Instant,
        st_app: Arc<AppState>,
        lease: kiln_core::Lease,
        slot_guard: Option<kiln_core::SlotGuard>,
        started_msg: bool,
        text_open: bool,
        block_idx: usize,
        tool_calls: BTreeMap<u64, (String, String, String)>,
        stop_reason: String,
        pn: u64,
        cn: u64,
        en: u64,
        ems: f64,
        da: u64,
        dt: u64,
        done: bool,
    }

    let state = SseState {
        buf: String::new(),
        model: model.name,
        msg_id,
        t0,
        st_app: st.clone(),
        lease,
        slot_guard,
        started_msg: false,
        text_open: false,
        block_idx: 0,
        tool_calls: BTreeMap::new(),
        stop_reason: "end_turn".into(),
        pn: 0,
        cn: 0,
        en: 0,
        ems: 0.0,
        da: 0,
        dt: 0,
        done: false,
    };

    fn sse(event: &str, data: Value) -> String {
        format!("event: {event}\ndata: {}\n\n", data)
    }

    let upstream = resp.bytes_stream();
    let stream_out = futures_util::stream::unfold(
        (upstream, state),
        |(mut upstream, mut s)| async move {
            loop {
                if !s.started_msg {
                    s.started_msg = true;
                    let init = sse(
                        "message_start",
                        json!({
                            "type": "message_start",
                            "message": {
                                "id": s.msg_id, "type": "message", "role": "assistant", "model": s.model,
                                "content": [], "stop_reason": null, "stop_sequence": null,
                                "usage": {"input_tokens": 0, "output_tokens": 0}
                            }
                        }),
                    );
                    return Some((Ok::<_, std::io::Error>(Bytes::from(init)), (upstream, s)));
                }
                match upstream.next().await {
                    Some(Ok(chunk)) => {
                        s.buf.push_str(&String::from_utf8_lossy(&chunk));
                        let mut out = String::new();
                        while let Some(nl) = s.buf.find('\n') {
                            let line = s.buf[..nl].trim().to_string();
                            s.buf.drain(..=nl);
                            let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                                continue;
                            };
                            if data == "[DONE]" {
                                finish_anthropic(&mut s, &mut out);
                                continue;
                            }
                            let Ok(val) = serde_json::from_str::<Value>(data) else {
                                continue;
                            };
                            let (pn, cn, en, _, ems, da, dt) = extract_timings(&val);
                            if pn + cn > 0 {
                                s.pn = pn;
                                s.cn = cn;
                            }
                            if en > 0 {
                                s.en = en;
                            }
                            if ems > 0.0 {
                                s.ems = ems;
                            }
                            if dt > 0 {
                                s.da = da;
                                s.dt = dt;
                            }
                            if let Some(choice) = val
                                .get("choices")
                                .and_then(Value::as_array)
                                .and_then(|a| a.first())
                            {
                                if let Some(fr) =
                                    choice.get("finish_reason").and_then(Value::as_str)
                                {
                                    s.stop_reason = match fr {
                                        "tool_calls" => "tool_use".into(),
                                        "length" => "max_tokens".into(),
                                        _ => "end_turn".into(),
                                    };
                                }
                                if let Some(delta) = choice.get("delta") {
                                    if let Some(txt) = delta
                                        .get("content")
                                        .and_then(Value::as_str)
                                        .filter(|t| !t.is_empty())
                                    {
                                        if !s.text_open {
                                            s.text_open = true;
                                            out.push_str(&sse(
                                            "content_block_start",
                                            json!({"type": "content_block_start", "index": s.block_idx, "content_block": {"type": "text", "text": ""}}),
                                        ));
                                        }
                                        out.push_str(&sse(
                                        "content_block_delta",
                                        json!({"type": "content_block_delta", "index": s.block_idx, "delta": {"type": "text_delta", "text": txt}}),
                                    ));
                                    }
                                    if let Some(tcs) =
                                        delta.get("tool_calls").and_then(Value::as_array)
                                    {
                                        for tc in tcs {
                                            let idx = tc
                                                .get("index")
                                                .and_then(Value::as_u64)
                                                .unwrap_or(0);
                                            let e = s.tool_calls.entry(idx).or_insert_with(|| {
                                                (String::new(), String::new(), String::new())
                                            });
                                            if let Some(id) = tc.get("id").and_then(Value::as_str) {
                                                e.0 = id.to_string();
                                            }
                                            if let Some(f) = tc.get("function") {
                                                if let Some(n) =
                                                    f.get("name").and_then(Value::as_str)
                                                {
                                                    e.1.push_str(n);
                                                }
                                                if let Some(a) =
                                                    f.get("arguments").and_then(Value::as_str)
                                                {
                                                    e.2.push_str(a);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if !out.is_empty() {
                            return Some((Ok(Bytes::from(out)), (upstream, s)));
                        }
                    }
                    Some(Err(e)) => return Some((Err(std::io::Error::other(e)), (upstream, s))),
                    None => {
                        if !s.done {
                            let mut out = String::new();
                            finish_anthropic(&mut s, &mut out);
                            return Some((Ok(Bytes::from(out)), (upstream, s)));
                        }
                        return None;
                    }
                }
            }
        },
    );

    fn finish_anthropic(s: &mut SseState, out: &mut String) {
        if s.done {
            return;
        }
        s.done = true;
        if s.text_open {
            out.push_str(&sse(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": s.block_idx}),
            ));
            s.block_idx += 1;
            s.text_open = false;
        }
        for (id, name, args) in s.tool_calls.values() {
            let tid = if id.is_empty() {
                format!("toolu_{}", s.block_idx)
            } else {
                id.clone()
            };
            let input = serde_json::from_str::<Value>(args).unwrap_or_else(|_| json!({}));
            out.push_str(&sse(
                "content_block_start",
                json!({"type": "content_block_start", "index": s.block_idx, "content_block": {"type": "tool_use", "id": tid, "name": name, "input": {}}}),
            ));
            out.push_str(&sse(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": s.block_idx, "delta": {"type": "input_json_delta", "partial_json": input.to_string()}}),
            ));
            out.push_str(&sse(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": s.block_idx}),
            ));
            s.block_idx += 1;
            s.stop_reason = "tool_use".into();
        }
        s.lease
            .router
            .telemetry
            .record(s.pn, s.cn, s.en, s.ems, s.da, s.dt);
        let slot_id = s
            .slot_guard
            .as_ref()
            .map(|g| g.id_slot as i64)
            .unwrap_or(-1);
        s.st_app.record_request(
            &s.model,
            "/v1/messages",
            slot_id,
            s.pn,
            s.cn,
            s.en,
            s.ems,
            s.t0.elapsed().as_millis() as u64,
        );
        out.push_str(&sse(
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": s.stop_reason, "stop_sequence": null},
                "usage": {"output_tokens": s.en, "input_tokens": s.pn, "cache_read_input_tokens": s.cn}
            }),
        ));
        out.push_str(&sse("message_stop", json!({"type": "message_stop"})));
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream_out))
        .unwrap_or_else(|e| {
            anthropic_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
                e.to_string(),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_anthropic_request_with_tools_and_system() {
        let req = json!({
            "model": "ornith:35b",
            "max_tokens": 512,
            "system": "You are a Rust agent.",
            "messages": [
                {"role": "user", "content": "Read Cargo.toml"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_1", "name": "read_file", "input": {"path": "Cargo.toml"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_1", "content": "[workspace]"}]}
            ],
            "tools": [{"name": "read_file", "description": "Read file", "input_schema": {"type": "object"}}]
        });
        let oai = anthropic_to_openai(&req, "ornith:35b", false);
        assert_eq!(oai["messages"][0]["role"], "system");
        assert_eq!(
            oai["messages"][2]["tool_calls"][0]["function"]["name"],
            "read_file"
        );
        assert_eq!(oai["messages"][3]["role"], "tool");
        assert_eq!(oai["messages"][3]["tool_call_id"], "tu_1");
        assert_eq!(oai["tools"][0]["function"]["name"], "read_file");
    }

    #[test]
    fn translates_openai_response_to_anthropic_tool_use() {
        let oai = json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": "Checking now.",
                    "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"Cargo.toml\"}"}}]
                }
            }],
            "timings": {"prompt_n": 20, "cache_n": 100, "predicted_n": 15}
        });
        let msg = openai_to_anthropic_message(&oai, "ornith:35b");
        assert_eq!(msg["stop_reason"], "tool_use");
        assert_eq!(msg["content"][0]["type"], "text");
        assert_eq!(msg["content"][1]["type"], "tool_use");
        assert_eq!(msg["content"][1]["input"]["path"], "Cargo.toml");
        assert_eq!(msg["usage"]["cache_read_input_tokens"], 100);
    }
}
