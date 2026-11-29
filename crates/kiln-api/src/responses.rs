//! OpenAI Responses API compatibility (`POST /v1/responses`).
//!
//! Translates OpenAI Responses API payloads (`input`, `instructions`, `tools`, `max_output_tokens`,
//! `reasoning.effort`, `text.format`, `stream`) onto Kiln's slot-pinned, fair-queued `llama-server`
//! backends so modern OpenAI Agents SDK, Codex CLI, and Responses-native clients work drop-in
//! with full KV prefix caching and Custom Gems (`gem:<id>`).

use crate::think::{self, ThinkMode};
use crate::{extract_client_id, extract_timings, oai_error, AppState};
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

fn next_id(prefix: &str) -> String {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros());
    format!("{prefix}_{micros}")
}

/// Convert an OpenAI `/v1/responses` JSON request into an OpenAI `/v1/chat/completions` JSON request.
pub fn responses_to_chat_request(req: &Value, model_name: &str, stream: bool) -> Value {
    let mut out = Map::new();
    out.insert("model".into(), json!(model_name));
    out.insert("stream".into(), json!(stream));
    if stream {
        out.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if let Some(mt) = req
        .get("max_output_tokens")
        .or_else(|| req.get("max_tokens"))
        .and_then(Value::as_u64)
    {
        out.insert("max_tokens".into(), json!(mt));
    }
    for k in ["temperature", "top_p", "seed", "user"] {
        if let Some(v) = req.get(k) {
            out.insert(k.into(), v.clone());
        }
    }
    if let Some(fmt) = req.get("text").and_then(|t| t.get("format")) {
        out.insert("response_format".into(), fmt.clone());
    }

    let mut msgs: Vec<Value> = Vec::new();
    if let Some(inst) = req
        .get("instructions")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        msgs.push(json!({"role": "system", "content": inst}));
    }

    match req.get("input") {
        Some(Value::String(s)) => {
            msgs.push(json!({"role": "user", "content": s}));
        }
        Some(Value::Array(items)) => {
            for item in items {
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
                if kind == "function_call_output" {
                    let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
                    let output = match item.get("output") {
                        Some(Value::String(s)) => s.clone(),
                        Some(v) => v.to_string(),
                        None => String::new(),
                    };
                    msgs.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": output
                    }));
                    continue;
                }
                if kind == "function_call" {
                    let call_id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("call_0");
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let args = match item.get("arguments") {
                        Some(Value::String(s)) => s.clone(),
                        Some(v) => v.to_string(),
                        None => "{}".into(),
                    };
                    msgs.push(json!({
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": call_id,
                            "type": "function",
                            "function": {"name": name, "arguments": args}
                        }]
                    }));
                    continue;
                }
                let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
                let content = match item.get("content") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(parts)) => parts
                        .iter()
                        .filter_map(|p| {
                            p.get("text")
                                .or_else(|| p.get("input_text"))
                                .and_then(Value::as_str)
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                    Some(v) => v.to_string(),
                    None => item
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                };
                msgs.push(json!({"role": role, "content": content}));
            }
        }
        _ => {}
    }
    out.insert("messages".into(), Value::Array(msgs));

    // Support both flat Responses API tools (`{type:"function", name, parameters}`)
    // and nested Chat Completions tools (`{type:"function", function:{name, parameters}}`).
    if let Some(tools) = req.get("tools").and_then(Value::as_array) {
        let mut oai_tools = Vec::new();
        for t in tools {
            if t.get("type").and_then(Value::as_str) != Some("function") {
                continue;
            }
            if t.get("function").is_some() {
                oai_tools.push(t.clone());
            } else if let Some(name) = t.get("name").and_then(Value::as_str) {
                oai_tools.push(json!({
                    "type": "function",
                    "function": {
                        "name": name,
                        "description": t.get("description").and_then(Value::as_str).unwrap_or(""),
                        "parameters": t.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object"}))
                    }
                }));
            }
        }
        if !oai_tools.is_empty() {
            out.insert("tools".into(), Value::Array(oai_tools));
        }
    }

    let think_mode = req
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
        .and_then(|s| match s.to_ascii_lowercase().as_str() {
            "none" | "off" => Some(ThinkMode::Off),
            "low" | "medium" | "high" => Some(ThinkMode::On(Some(s.to_ascii_lowercase()))),
            _ => None,
        });
    think::apply_to_openai_body(&mut out, think_mode);

    Value::Object(out)
}

/// Convert an OpenAI `/v1/chat/completions` JSON response into an OpenAI `/v1/responses` JSON object.
pub fn chat_response_to_responses(resp: &Value, model: &str) -> Value {
    let resp_id = next_id("resp");
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let choice = resp
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let msg = choice.and_then(|c| c.get("message"));
    let text = msg
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut output: Vec<Value> = Vec::new();
    if let Some(thinking) = msg
        .and_then(|m| m.get("reasoning_content").or_else(|| m.get("reasoning")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        output.push(json!({
            "id": next_id("rs"),
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": thinking}]
        }));
    }
    if !text.is_empty() || msg.and_then(|m| m.get("tool_calls")).is_none() {
        output.push(json!({
            "id": next_id("msg"),
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text, "annotations": []}]
        }));
    }
    if let Some(tcs) = msg
        .and_then(|m| m.get("tool_calls"))
        .and_then(Value::as_array)
    {
        for (i, tc) in tcs.iter().enumerate() {
            let call_id = tc
                .get("id")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| format!("call_{i}"));
            let name = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = match tc.get("function").and_then(|f| f.get("arguments")) {
                Some(Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => "{}".into(),
            };
            output.push(json!({
                "id": next_id("fc"),
                "type": "function_call",
                "status": "completed",
                "call_id": call_id,
                "name": name,
                "arguments": args
            }));
        }
    }

    let (pn, cn, en, _, _, _, _) = extract_timings(resp);
    let input_tokens = pn + cn;
    json!({
        "id": resp_id,
        "object": "response",
        "created_at": created_at,
        "status": "completed",
        "model": model,
        "output": output,
        "output_text": text,
        "usage": {
            "input_tokens": input_tokens,
            "input_tokens_details": { "cached_tokens": cn },
            "output_tokens": en,
            "total_tokens": input_tokens + en
        }
    })
}

/// `POST /v1/responses` — OpenAI Responses API handler (streaming & non-streaming).
pub async fn v1_responses(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Response {
    let t0 = Instant::now();
    let Some(name) = req.get("model").and_then(Value::as_str) else {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing \"model\"",
        );
    };
    let Some((model, resolved_agent, _)) = st.resolve_with_agent_for_req(name, Some(&req)).await
    else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("model '{name}' not found; see GET /v1/models"),
        );
    };
    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let mut oai_body = responses_to_chat_request(&req, &model.name, stream);

    #[cfg(feature = "studio")]
    if let Some(agent) = &resolved_agent {
        crate::agents_api::apply_agent_to_openai_req(&mut oai_body, agent, &model.name);
        crate::agents_api::inject_kb_context_for_agent(&st.kb, &mut oai_body, agent);
    }
    #[cfg(not(feature = "studio"))]
    let _ = &resolved_agent;

    let lease = match st.sup.acquire(&model).await {
        Ok(l) => l,
        Err(e) => {
            return oai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                format!("{e:#}"),
            )
        }
    };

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
            return oai_error(
                StatusCode::BAD_GATEWAY,
                "server_error",
                format!("backend error: {e}"),
            )
        }
    };
    if !resp.status().is_success() {
        let code = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        return oai_error(code, "server_error", resp.text().await.unwrap_or_default());
    }

    if !stream {
        let body: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                return oai_error(
                    StatusCode::BAD_GATEWAY,
                    "server_error",
                    format!("invalid backend JSON: {e}"),
                )
            }
        };
        let (pn, cn, en, _, ems, da, dt) = extract_timings(&body);
        lease.router.telemetry.record(pn, cn, en, ems, da, dt);
        st.record_request(
            &model.name,
            "/v1/responses",
            slot_id,
            pn,
            cn,
            en,
            ems,
            t0.elapsed().as_millis() as u64,
        );
        return Json(chat_response_to_responses(&body, &model.name)).into_response();
    }

    // Streaming Responses API SSE translation
    let resp_id = next_id("resp");
    let msg_id = next_id("msg");
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let model_name = model.name.clone();
    let st_rec = st.clone();

    struct SseState {
        stream: std::pin::Pin<
            Box<dyn futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send>,
        >,
        buf: String,
        started: bool,
        finished: bool,
        full_text: String,
        tool_calls: BTreeMap<u64, (String, String, String)>,
        pn: u64,
        cn: u64,
        en: u64,
        ems: f64,
        da: u64,
        dt: u64,
        resp_id: String,
        msg_id: String,
        created_at: u64,
        model_name: String,
        t0: Instant,
        slot_id: i64,
        st: Arc<AppState>,
        lease: kiln_core::Lease,
        _slot: Option<kiln_core::SlotGuard>,
    }

    let state = SseState {
        stream: Box::pin(resp.bytes_stream()),
        buf: String::new(),
        started: false,
        finished: false,
        full_text: String::new(),
        tool_calls: BTreeMap::new(),
        pn: 0,
        cn: 0,
        en: 0,
        ems: 0.0,
        da: 0,
        dt: 0,
        resp_id,
        msg_id,
        created_at,
        model_name,
        t0,
        slot_id,
        st: st_rec,
        lease,
        _slot: slot_guard,
    };

    let sse = futures_util::stream::unfold(state, |mut s| async move {
        let emit =
            |event: &str, data: Value| -> String { format!("event: {event}\ndata: {data}\n\n") };

        if !s.started {
            s.started = true;
            let mut out = emit(
                "response.created",
                json!({
                    "type": "response.created",
                    "response": {
                        "id": s.resp_id,
                        "object": "response",
                        "created_at": s.created_at,
                        "status": "in_progress",
                        "model": s.model_name,
                        "output": []
                    }
                }),
            );
            out.push_str(&emit(
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": {
                        "id": s.msg_id,
                        "type": "message",
                        "status": "in_progress",
                        "role": "assistant",
                        "content": []
                    }
                }),
            ));
            return Some((Ok::<Bytes, std::io::Error>(Bytes::from(out)), s));
        }

        if s.finished {
            return None;
        }

        loop {
            match s.stream.next().await {
                Some(Ok(bytes)) => {
                    s.buf.push_str(&String::from_utf8_lossy(&bytes));
                    let mut out = String::new();
                    while let Some(nl) = s.buf.find('\n') {
                        let line = s.buf[..nl].trim().to_string();
                        s.buf.drain(..=nl);
                        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                            continue;
                        };
                        if data == "[DONE]" {
                            continue;
                        }
                        let Ok(v) = serde_json::from_str::<Value>(data) else {
                            continue;
                        };
                        if v.get("timings").is_some() || v.get("usage").is_some() {
                            let (pn, cn, en, _, ems, da, dt) = extract_timings(&v);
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
                        }
                        if let Some(delta) = v
                            .get("choices")
                            .and_then(Value::as_array)
                            .and_then(|a| a.first())
                            .and_then(|c| c.get("delta"))
                        {
                            if let Some(txt) = delta
                                .get("content")
                                .and_then(Value::as_str)
                                .filter(|x| !x.is_empty())
                            {
                                s.full_text.push_str(txt);
                                out.push_str(&emit(
                                    "response.output_text.delta",
                                    json!({
                                        "type": "response.output_text.delta",
                                        "item_id": s.msg_id,
                                        "output_index": 0,
                                        "content_index": 0,
                                        "delta": txt
                                    }),
                                ));
                            }
                            if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                                for tc in tcs {
                                    let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0);
                                    let entry = s.tool_calls.entry(idx).or_insert_with(|| {
                                        (format!("call_{idx}"), String::new(), String::new())
                                    });
                                    if let Some(id) = tc.get("id").and_then(Value::as_str) {
                                        if !id.is_empty() {
                                            entry.0 = id.to_string();
                                        }
                                    }
                                    if let Some(f) = tc.get("function") {
                                        if let Some(n) = f.get("name").and_then(Value::as_str) {
                                            entry.1.push_str(n);
                                        }
                                        if let Some(a) = f.get("arguments").and_then(Value::as_str)
                                        {
                                            entry.2.push_str(a);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !out.is_empty() {
                        return Some((Ok(Bytes::from(out)), s));
                    }
                }
                Some(Err(e)) => {
                    s.finished = true;
                    return Some((Err(std::io::Error::other(e)), s));
                }
                None => {
                    s.finished = true;
                    s.lease
                        .router
                        .telemetry
                        .record(s.pn, s.cn, s.en, s.ems, s.da, s.dt);
                    s.st.record_request(
                        &s.model_name,
                        "/v1/responses",
                        s.slot_id,
                        s.pn,
                        s.cn,
                        s.en,
                        s.ems,
                        s.t0.elapsed().as_millis() as u64,
                    );
                    let mut output = vec![json!({
                        "id": s.msg_id,
                        "type": "message",
                        "status": "completed",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": s.full_text, "annotations": []}]
                    })];
                    for (cid, fname, fargs) in s.tool_calls.values() {
                        output.push(json!({
                            "id": next_id("fc"),
                            "type": "function_call",
                            "status": "completed",
                            "call_id": cid,
                            "name": fname,
                            "arguments": fargs
                        }));
                    }
                    let input_tokens = s.pn + s.cn;
                    let mut out = emit(
                        "response.output_text.done",
                        json!({
                            "type": "response.output_text.done",
                            "item_id": s.msg_id,
                            "output_index": 0,
                            "content_index": 0,
                            "text": s.full_text
                        }),
                    );
                    out.push_str(&emit(
                        "response.completed",
                        json!({
                            "type": "response.completed",
                            "response": {
                                "id": s.resp_id,
                                "object": "response",
                                "created_at": s.created_at,
                                "status": "completed",
                                "model": s.model_name,
                                "output": output,
                                "output_text": s.full_text,
                                "usage": {
                                    "input_tokens": input_tokens,
                                    "input_tokens_details": { "cached_tokens": s.cn },
                                    "output_tokens": s.en,
                                    "total_tokens": input_tokens + s.en
                                }
                            }
                        }),
                    ));
                    return Some((Ok(Bytes::from(out)), s));
                }
            }
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(sse))
        .unwrap_or_else(|e| {
            oai_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                e.to_string(),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_responses_request_with_instructions_tools_and_reasoning() {
        let req = json!({
            "model": "ornith:35b",
            "instructions": "Be concise.",
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "Read Cargo.toml"}]},
                {"type": "function_call", "call_id": "call_1", "name": "read_file", "arguments": "{\"path\":\"Cargo.toml\"}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "version = \"0.15.0\""}
            ],
            "tools": [{
                "type": "function",
                "name": "read_file",
                "description": "Read a file",
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
            }],
            "max_output_tokens": 256,
            "reasoning": {"effort": "low"}
        });
        let chat = responses_to_chat_request(&req, "ornith:35b", false);
        assert_eq!(chat["max_tokens"], 256);
        assert_eq!(chat["reasoning_effort"], "low");
        let msgs = chat["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["content"], "Read Cargo.toml");
        assert_eq!(msgs[2]["tool_calls"][0]["function"]["name"], "read_file");
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "call_1");
        assert_eq!(chat["tools"][0]["function"]["name"], "read_file");
    }

    #[test]
    fn translates_chat_response_to_responses_with_cached_tokens_and_tool_call() {
        let oai = json!({
            "choices": [{
                "message": {
                    "content": "Checking file.",
                    "tool_calls": [{
                        "id": "call_42",
                        "type": "function",
                        "function": {"name": "read_file", "arguments": "{\"path\":\"README.md\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "timings": {"prompt_n": 100, "cache_n": 400, "predicted_n": 25}
        });
        let resp = chat_response_to_responses(&oai, "ornith:35b");
        assert_eq!(resp["object"], "response");
        assert_eq!(resp["status"], "completed");
        assert_eq!(resp["output_text"], "Checking file.");
        assert_eq!(resp["usage"]["input_tokens"], 500);
        assert_eq!(resp["usage"]["input_tokens_details"]["cached_tokens"], 400);
        assert_eq!(resp["usage"]["output_tokens"], 25);
        assert_eq!(resp["output"][1]["type"], "function_call");
        assert_eq!(resp["output"][1]["call_id"], "call_42");
        assert_eq!(resp["output"][1]["name"], "read_file");
    }
}
