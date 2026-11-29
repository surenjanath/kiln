//! Ollama `/api/chat` handler, OpenAI dialect translation, and NDJSON SSE streaming.

use super::{
    apply_ollama_format, apply_ollama_options, ollama_error, parse_keep_alive, rfc3339_now,
};
use crate::think;
use crate::{extract_client_id, extract_timings, AppState};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use kiln_core::slot_cache;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Translate an Ollama `/api/chat` request JSON into an OpenAI `/v1/chat/completions` JSON object.
pub fn ollama_chat_to_openai(req: &Value, model_name: &str, stream: bool) -> Value {
    let mut out = Map::new();
    out.insert("model".into(), json!(model_name));
    out.insert("stream".into(), json!(stream));
    if stream {
        out.insert("stream_options".into(), json!({"include_usage": true}));
    }

    // Translate messages (including Ollama tool_calls with object arguments -> OpenAI string arguments,
    // and Ollama base64 images -> OpenAI multimodal content array).
    let mut oai_msgs = vec![];
    if let Some(msgs) = req.get("messages").and_then(Value::as_array) {
        for m in msgs {
            oai_msgs.push(translate_ollama_message(m));
        }
    }
    out.insert("messages".into(), Value::Array(oai_msgs));

    if let Some(tools) = req.get("tools") {
        out.insert("tools".into(), tools.clone());
    }
    if let Some(tc) = req.get("tool_choice") {
        out.insert("tool_choice".into(), tc.clone());
    }
    apply_ollama_format(req.get("format"), &mut out);
    apply_ollama_options(req.get("options"), &mut out);

    // Thinking control (R12)
    let think_mode = req.get("think").and_then(think::parse_think);
    think::apply_to_openai_body(&mut out, think_mode);

    Value::Object(out)
}

fn translate_ollama_message(m: &Value) -> Value {
    let mut out = Map::new();
    let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
    out.insert("role".into(), json!(role));

    // Handle images attached to user messages
    if let Some(imgs) = m
        .get("images")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let mut parts = vec![];
        if let Some(text) = m
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            parts.push(json!({"type": "text", "text": text}));
        }
        for img in imgs {
            if let Some(b64) = img.as_str() {
                let url = if b64.starts_with("data:") {
                    b64.to_string()
                } else {
                    format!("data:image/jpeg;base64,{b64}")
                };
                parts.push(json!({"type": "image_url", "image_url": {"url": url}}));
            }
        }
        out.insert("content".into(), Value::Array(parts));
    } else if let Some(c) = m.get("content") {
        out.insert("content".into(), c.clone());
    } else {
        out.insert("content".into(), json!(""));
    }

    if let Some(id) = m.get("tool_call_id").and_then(Value::as_str) {
        out.insert("tool_call_id".into(), json!(id));
    } else if role == "tool" {
        if let Some(name) = m
            .get("tool_name")
            .or_else(|| m.get("name"))
            .and_then(Value::as_str)
        {
            out.insert("name".into(), json!(name));
        }
    }

    if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
        let oai_tcs: Vec<Value> = tcs
            .iter()
            .enumerate()
            .map(|(i, tc)| {
                let id = tc
                    .get("id")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .unwrap_or_else(|| format!("call_{i}"));
                let func = tc.get("function").cloned().unwrap_or_else(|| json!({}));
                let name = func.get("name").and_then(Value::as_str).unwrap_or("");
                let args = match func.get("arguments") {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) => v.to_string(),
                    None => "{}".into(),
                };
                json!({
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": args}
                })
            })
            .collect();
        out.insert("tool_calls".into(), Value::Array(oai_tcs));
    }

    Value::Object(out)
}

pub fn openai_tool_calls_to_ollama(tcs: &[Value]) -> Vec<Value> {
    tcs.iter()
        .map(|tc| {
            let func = tc.get("function");
            let name = func
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let args_val = match func.and_then(|f| f.get("arguments")) {
                Some(Value::String(s)) => {
                    serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
                }
                Some(v) => v.clone(),
                None => json!({}),
            };
            let mut obj = json!({
                "function": {
                    "name": name,
                    "arguments": args_val
                }
            });
            if let Some(id) = tc.get("id").and_then(Value::as_str) {
                obj["id"] = json!(id);
            }
            obj
        })
        .collect()
}

/// Translate a non-streaming OpenAI chat completion response into an Ollama `/api/chat` response.
pub fn openai_response_to_ollama_chat(
    resp: &Value,
    model: &str,
    total_dur: Duration,
    load_dur: Duration,
) -> Value {
    let choice = resp
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let msg = choice.and_then(|c| c.get("message"));
    let content = msg
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let thinking = msg
        .and_then(|m| m.get("reasoning_content").or_else(|| m.get("reasoning")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let tool_calls = msg
        .and_then(|m| m.get("tool_calls"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .map(|a| openai_tool_calls_to_ollama(a));

    let mut ollama_msg = json!({
        "role": "assistant",
        "content": content,
    });
    if let Some(t) = thinking {
        ollama_msg["thinking"] = json!(t);
    }
    if let Some(tcs) = tool_calls {
        ollama_msg["tool_calls"] = Value::Array(tcs);
    }

    let finish = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .unwrap_or("stop");
    let done_reason = if finish == "length" { "length" } else { "stop" };
    let (prompt_n, cache_n, eval_n, prompt_ms, eval_ms, _, _) = extract_timings(resp);

    json!({
        "model": model,
        "created_at": rfc3339_now(),
        "message": ollama_msg,
        "done": true,
        "done_reason": done_reason,
        "total_duration": total_dur.as_nanos() as u64,
        "load_duration": load_dur.as_nanos() as u64,
        "prompt_eval_count": prompt_n + cache_n,
        "prompt_eval_duration": (prompt_ms * 1_000_000.0) as u64,
        "eval_count": eval_n,
        "eval_duration": (eval_ms * 1_000_000.0) as u64,
    })
}

/// `POST /api/chat` — Ollama chat endpoint (NDJSON stream by default, or single JSON when `stream: false`).
pub async fn api_chat(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Response {
    let t0 = Instant::now();
    let Some(name) = req.get("model").and_then(Value::as_str) else {
        return ollama_error(StatusCode::BAD_REQUEST, "missing \"model\"");
    };
    let keep_alive = req.get("keep_alive").and_then(parse_keep_alive);
    let empty_msgs = req
        .get("messages")
        .and_then(Value::as_array)
        .is_none_or(|a| a.is_empty());

    // Ollama unload / preload idiom: empty messages + keep_alive: 0 unloads immediately.
    if empty_msgs && keep_alive == Some(Duration::ZERO) {
        let resolved = st
            .resolve(name)
            .await
            .map(|m| m.name)
            .unwrap_or_else(|| name.to_string());
        st.sup.stop(&resolved).await;
        return Json(json!({
            "model": resolved,
            "created_at": rfc3339_now(),
            "message": {"role": "assistant", "content": ""},
            "done": true,
            "done_reason": "unload",
        }))
        .into_response();
    }

    let Some((model, resolved_agent, _)) = st.resolve_with_agent_for_req(name, Some(&req)).await
    else {
        return ollama_error(StatusCode::NOT_FOUND, format!("model '{name}' not found"));
    };
    let lease = match st.sup.acquire(&model).await {
        Ok(l) => l,
        Err(e) => return ollama_error(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
    };
    if let Some(ka) = keep_alive {
        lease.set_keep_alive(ka);
    }
    let load_dur = t0.elapsed();

    // Empty messages without keep_alive:0 is Ollama's preload idiom.
    if empty_msgs {
        return Json(json!({
            "model": model.name,
            "created_at": rfc3339_now(),
            "message": {"role": "assistant", "content": ""},
            "done": true,
            "done_reason": "load",
            "load_duration": load_dur.as_nanos() as u64,
        }))
        .into_response();
    }

    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(true);
    let mut oai_body = ollama_chat_to_openai(&req, &model.name, stream);
    #[cfg(feature = "studio")]
    if let Some(agent) = &resolved_agent {
        crate::agents_api::apply_agent_to_openai_req(&mut oai_body, agent, &model.name);
        crate::agents_api::inject_kb_context_for_agent(&st.kb, &mut oai_body, agent);
    }
    #[cfg(not(feature = "studio"))]
    let _ = &resolved_agent;

    // Prefix-aware slot routing + per-client fairness + shared-prefix single-flight / disk cache!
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

    let upstream = st
        .client
        .post(format!("{}/v1/chat/completions", lease.base_url()))
        .json(&oai_body)
        .send()
        .await;
    let resp = match upstream {
        Ok(r) => r,
        Err(e) => return ollama_error(StatusCode::BAD_GATEWAY, format!("backend error: {e}")),
    };
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return ollama_error(
            StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
            text,
        );
    }

    if !stream {
        let body: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                return ollama_error(
                    StatusCode::BAD_GATEWAY,
                    format!("invalid backend JSON: {e}"),
                )
            }
        };
        let (pn, cn, en, _, ems, da, dt) = extract_timings(&body);
        lease.router.telemetry.record(pn, cn, en, ems, da, dt);
        let slot_id = slot_guard.as_ref().map(|g| g.id_slot as i64).unwrap_or(-1);
        st.record_request(
            &model.name,
            "/api/chat",
            slot_id,
            pn,
            cn,
            en,
            ems,
            t0.elapsed().as_millis() as u64,
        );
        let out = openai_response_to_ollama_chat(&body, &model.name, t0.elapsed(), load_dur);
        tracing::info!(
            target: "kiln::request",
            model = %model.name,
            path = "/api/chat",
            stream = false,
            slot = slot_guard.as_ref().map(|g| g.id_slot as i64).unwrap_or(-1),
            prompt = pn,
            cached = cn,
            gen = en,
            tps = format!("{:.1}", if ems > 0.0 { en as f64 / (ems / 1000.0) } else { 0.0 }),
            "request"
        );
        return Json(out).into_response();
    }

    stream_openai_sse_as_ollama(resp, model.name, t0, load_dur, lease, slot_guard, false)
}

/// Stream an OpenAI SSE response from `llama-server` as Ollama NDJSON chunk by chunk (zero buffering).
pub(super) fn stream_openai_sse_as_ollama(
    resp: reqwest::Response,
    model_name: String,
    t0: Instant,
    load_dur: Duration,
    lease: kiln_core::Lease,
    slot_guard: Option<kiln_core::SlotGuard>,
    is_generate: bool,
) -> Response {
    struct StreamState {
        buf: String,
        model: String,
        t0: Instant,
        load_dur: Duration,
        lease: kiln_core::Lease,
        slot_guard: Option<kiln_core::SlotGuard>,
        is_generate: bool,
        finish_reason: String,
        /// Accumulated streaming tool calls by index: (id, name, arguments_buf).
        tool_calls: BTreeMap<u64, (String, String, String)>,
        prompt_n: u64,
        cache_n: u64,
        eval_n: u64,
        prompt_ms: f64,
        eval_ms: f64,
        draft_acc: u64,
        draft_tot: u64,
        sent_done: bool,
    }

    let st = StreamState {
        buf: String::new(),
        model: model_name,
        t0,
        load_dur,
        lease,
        slot_guard,
        is_generate,
        finish_reason: "stop".into(),
        tool_calls: BTreeMap::new(),
        prompt_n: 0,
        cache_n: 0,
        eval_n: 0,
        prompt_ms: 0.0,
        eval_ms: 0.0,
        draft_acc: 0,
        draft_tot: 0,
        sent_done: false,
    };

    let upstream = resp.bytes_stream();
    let out_stream =
        futures_util::stream::unfold((upstream, st), |(mut upstream, mut st)| async move {
            loop {
                match upstream.next().await {
                    Some(Ok(chunk)) => {
                        st.buf.push_str(&String::from_utf8_lossy(&chunk));
                        let mut out = String::new();
                        while let Some(nl) = st.buf.find('\n') {
                            let line = st.buf[..nl].trim().to_string();
                            st.buf.drain(..=nl);
                            let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                                continue;
                            };
                            if data == "[DONE]" {
                                emit_done_chunk(&mut st, &mut out);
                                continue;
                            }
                            let Ok(val) = serde_json::from_str::<Value>(data) else {
                                continue;
                            };
                            // Capture timings/usage if present
                            let (pn, cn, en, pms, ems, da, dt) = extract_timings(&val);
                            if pn + cn > 0 {
                                st.prompt_n = pn;
                                st.cache_n = cn;
                            }
                            if en > 0 {
                                st.eval_n = en;
                            }
                            if pms > 0.0 {
                                st.prompt_ms = pms;
                            }
                            if ems > 0.0 {
                                st.eval_ms = ems;
                            }
                            if dt > 0 {
                                st.draft_acc = da;
                                st.draft_tot = dt;
                            }

                            if let Some(choice) = val
                                .get("choices")
                                .and_then(Value::as_array)
                                .and_then(|a| a.first())
                            {
                                if let Some(fr) =
                                    choice.get("finish_reason").and_then(Value::as_str)
                                {
                                    st.finish_reason = if fr == "length" {
                                        "length".into()
                                    } else {
                                        "stop".into()
                                    };
                                }
                                if let Some(delta) = choice.get("delta") {
                                    // Accumulate tool call fragments
                                    if let Some(tcs) =
                                        delta.get("tool_calls").and_then(Value::as_array)
                                    {
                                        for tc in tcs {
                                            let idx = tc
                                                .get("index")
                                                .and_then(Value::as_u64)
                                                .unwrap_or(0);
                                            let entry =
                                                st.tool_calls.entry(idx).or_insert_with(|| {
                                                    (String::new(), String::new(), String::new())
                                                });
                                            if let Some(id) = tc.get("id").and_then(Value::as_str) {
                                                entry.0 = id.to_string();
                                            }
                                            if let Some(f) = tc.get("function") {
                                                if let Some(n) =
                                                    f.get("name").and_then(Value::as_str)
                                                {
                                                    entry.1.push_str(n);
                                                }
                                                if let Some(a) =
                                                    f.get("arguments").and_then(Value::as_str)
                                                {
                                                    entry.2.push_str(a);
                                                }
                                            }
                                        }
                                    }
                                    let content =
                                        delta.get("content").and_then(Value::as_str).unwrap_or("");
                                    let thinking = delta
                                        .get("reasoning_content")
                                        .or_else(|| delta.get("reasoning"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    if !content.is_empty() || !thinking.is_empty() {
                                        if st.is_generate {
                                            let mut line_obj = json!({
                                                "model": st.model,
                                                "created_at": rfc3339_now(),
                                                "response": content,
                                                "done": false,
                                            });
                                            if !thinking.is_empty() {
                                                line_obj["thinking"] = json!(thinking);
                                            }
                                            out.push_str(&line_obj.to_string());
                                            out.push('\n');
                                        } else {
                                            let mut msg =
                                                json!({"role": "assistant", "content": content});
                                            if !thinking.is_empty() {
                                                msg["thinking"] = json!(thinking);
                                            }
                                            let line_obj = json!({
                                                "model": st.model,
                                                "created_at": rfc3339_now(),
                                                "message": msg,
                                                "done": false,
                                            });
                                            out.push_str(&line_obj.to_string());
                                            out.push('\n');
                                        }
                                    }
                                }
                            }
                        }
                        if !out.is_empty() {
                            return Some((
                                Ok::<_, std::io::Error>(axum::body::Bytes::from(out)),
                                (upstream, st),
                            ));
                        }
                    }
                    Some(Err(e)) => {
                        return Some((Err(std::io::Error::other(e)), (upstream, st)));
                    }
                    None => {
                        if !st.sent_done {
                            let mut out = String::new();
                            emit_done_chunk(&mut st, &mut out);
                            return Some((Ok(axum::body::Bytes::from(out)), (upstream, st)));
                        }
                        return None;
                    }
                }
            }
        });

    #[allow(clippy::too_many_arguments)]
    fn emit_done_chunk_inner(
        model: &str,
        t0: Instant,
        load_dur: Duration,
        lease: &kiln_core::Lease,
        slot_guard: &Option<kiln_core::SlotGuard>,
        is_generate: bool,
        finish_reason: &str,
        tool_calls: &BTreeMap<u64, (String, String, String)>,
        prompt_n: u64,
        cache_n: u64,
        eval_n: u64,
        prompt_ms: f64,
        eval_ms: f64,
        draft_acc: u64,
        draft_tot: u64,
        out: &mut String,
    ) {
        lease
            .router
            .telemetry
            .record(prompt_n, cache_n, eval_n, eval_ms, draft_acc, draft_tot);
        tracing::info!(
            target: "kiln::request",
            model,
            path = if is_generate { "/api/generate" } else { "/api/chat" },
            stream = true,
            slot = slot_guard.as_ref().map(|g| g.id_slot as i64).unwrap_or(-1),
            prompt = prompt_n,
            cached = cache_n,
            gen = eval_n,
            tps = format!("{:.1}", if eval_ms > 0.0 { eval_n as f64 / (eval_ms / 1000.0) } else { 0.0 }),
            "request"
        );
        // Emit accumulated tool_calls chunk right before done:true if any were streamed.
        if !is_generate && !tool_calls.is_empty() {
            let tcs: Vec<Value> = tool_calls
                .values()
                .map(|(id, name, args)| {
                    let parsed = serde_json::from_str::<Value>(args).unwrap_or_else(|_| json!({}));
                    let mut obj = json!({"function": {"name": name, "arguments": parsed}});
                    if !id.is_empty() {
                        obj["id"] = json!(id);
                    }
                    obj
                })
                .collect();
            let tc_line = json!({
                "model": model,
                "created_at": rfc3339_now(),
                "message": {"role": "assistant", "content": "", "tool_calls": tcs},
                "done": false,
            });
            out.push_str(&tc_line.to_string());
            out.push('\n');
        }
        let total_dur = t0.elapsed();
        let done_obj = if is_generate {
            json!({
                "model": model,
                "created_at": rfc3339_now(),
                "response": "",
                "done": true,
                "done_reason": finish_reason,
                "total_duration": total_dur.as_nanos() as u64,
                "load_duration": load_dur.as_nanos() as u64,
                "prompt_eval_count": prompt_n + cache_n,
                "prompt_eval_duration": (prompt_ms * 1_000_000.0) as u64,
                "eval_count": eval_n,
                "eval_duration": (eval_ms * 1_000_000.0) as u64,
            })
        } else {
            json!({
                "model": model,
                "created_at": rfc3339_now(),
                "message": {"role": "assistant", "content": ""},
                "done": true,
                "done_reason": finish_reason,
                "total_duration": total_dur.as_nanos() as u64,
                "load_duration": load_dur.as_nanos() as u64,
                "prompt_eval_count": prompt_n + cache_n,
                "prompt_eval_duration": (prompt_ms * 1_000_000.0) as u64,
                "eval_count": eval_n,
                "eval_duration": (eval_ms * 1_000_000.0) as u64,
            })
        };
        out.push_str(&done_obj.to_string());
        out.push('\n');
    }

    fn emit_done_chunk(st: &mut StreamState, out: &mut String) {
        if st.sent_done {
            return;
        }
        st.sent_done = true;
        emit_done_chunk_inner(
            &st.model,
            st.t0,
            st.load_dur,
            &st.lease,
            &st.slot_guard,
            st.is_generate,
            &st.finish_reason,
            &st.tool_calls,
            st.prompt_n,
            st.cache_n,
            st.eval_n,
            st.prompt_ms,
            st.eval_ms,
            st.draft_acc,
            st.draft_tot,
            out,
        );
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(out_stream))
        .unwrap_or_else(|e| ollama_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}
