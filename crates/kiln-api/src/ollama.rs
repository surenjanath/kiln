//! Ollama-compatible HTTP dialect (`/api/*`, R17).
//!
//! Translates Ollama's `/api/chat`, `/api/generate`, `/api/embed`, `/api/embeddings`, `/api/tags`,
//! `/api/ps`, and `/api/show` onto kiln's managed `llama-server` backends, including NDJSON
//! chunk-by-chunk streaming, tool-call object arguments, thinking tokens, and `keep_alive`.

use crate::think;
use crate::{extract_timings, AppState};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use kiln_core::config::parse_duration;
use kiln_core::{gguf, slot_cache, Model, Registry};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn ollama_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({"error": msg.into()}))).into_response()
}

fn rfc3339_now() -> String {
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

fn apply_ollama_format(fmt: Option<&Value>, out: &mut Map<String, Value>) {
    match fmt {
        Some(Value::String(s)) if s == "json" => {
            out.insert("response_format".into(), json!({"type": "json_object"}));
        }
        Some(Value::Object(_)) => {
            out.insert(
                "response_format".into(),
                json!({"type": "json_schema", "json_schema": {"name": "ollama_schema", "schema": fmt.unwrap()}}),
            );
        }
        _ => {}
    }
}

fn apply_ollama_options(opts: Option<&Value>, out: &mut Map<String, Value>) {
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

/// Convert OpenAI `tool_calls` (arguments as JSON string) to Ollama's shape (arguments as JSON object).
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
pub async fn api_chat(State(st): State<Arc<AppState>>, Json(req): Json<Value>) -> Response {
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

    let Some(model) = st.resolve(name).await else {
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

    // Prefix-aware slot routing + shared-prefix single-flight / disk cache!
    let slot_guard = if let Some(plan) = slot_cache::plan_from_chat(&oai_body) {
        let g = lease
            .router
            .prepare(&st.client, &lease.base_url(), &plan)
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

/// `POST /api/generate` — Ollama generate endpoint (supports `keep_alive: 0` unload and streaming NDJSON).
pub async fn api_generate(State(st): State<Arc<AppState>>, Json(req): Json<Value>) -> Response {
    let t0 = Instant::now();
    let Some(name) = req.get("model").and_then(Value::as_str) else {
        return ollama_error(StatusCode::BAD_REQUEST, "missing \"model\"");
    };
    let keep_alive = req.get("keep_alive").and_then(parse_keep_alive);
    let prompt = req.get("prompt").and_then(Value::as_str).unwrap_or("");

    if prompt.is_empty() && keep_alive == Some(Duration::ZERO) {
        let resolved = st
            .resolve(name)
            .await
            .map(|m| m.name)
            .unwrap_or_else(|| name.to_string());
        st.sup.stop(&resolved).await;
        return Json(json!({
            "model": resolved,
            "created_at": rfc3339_now(),
            "response": "",
            "done": true,
            "done_reason": "unload",
        }))
        .into_response();
    }

    let Some(model) = st.resolve(name).await else {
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

    if prompt.is_empty() {
        return Json(json!({
            "model": model.name,
            "created_at": rfc3339_now(),
            "response": "",
            "done": true,
            "done_reason": "load",
            "load_duration": load_dur.as_nanos() as u64,
        }))
        .into_response();
    }

    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(true);
    // Build a synthetic chat request so generate gets template formatting, thinking control, and slot pinning.
    let mut msgs = vec![];
    if let Some(sys) = req
        .get("system")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        msgs.push(json!({"role": "system", "content": sys}));
    }
    let mut user_msg = json!({"role": "user", "content": prompt});
    if let Some(imgs) = req.get("images") {
        user_msg["images"] = imgs.clone();
    }
    msgs.push(user_msg);
    let mut synth = req.clone();
    if let Some(obj) = synth.as_object_mut() {
        obj.insert("messages".into(), Value::Array(msgs));
    }
    let mut oai_body = ollama_chat_to_openai(&synth, &model.name, stream);

    let slot_guard = if let Some(plan) = slot_cache::plan_from_chat(&oai_body) {
        let g = lease
            .router
            .prepare(&st.client, &lease.base_url(), &plan)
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
        let (pn, cn, en, pms, ems, da, dt) = extract_timings(&body);
        lease.router.telemetry.record(pn, cn, en, ems, da, dt);
        let choice = body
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
        let mut out = json!({
            "model": model.name,
            "created_at": rfc3339_now(),
            "response": content,
            "done": true,
            "done_reason": "stop",
            "total_duration": t0.elapsed().as_nanos() as u64,
            "load_duration": load_dur.as_nanos() as u64,
            "prompt_eval_count": pn + cn,
            "prompt_eval_duration": (pms * 1_000_000.0) as u64,
            "eval_count": en,
            "eval_duration": (ems * 1_000_000.0) as u64,
        });
        if let Some(t) = thinking {
            out["thinking"] = json!(t);
        }
        return Json(out).into_response();
    }

    stream_openai_sse_as_ollama(resp, model.name, t0, load_dur, lease, slot_guard, true)
}

/// Stream an OpenAI SSE response from `llama-server` as Ollama NDJSON chunk by chunk (zero buffering).
fn stream_openai_sse_as_ollama(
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

/// `POST /api/embed` (and legacy `POST /api/embeddings`).
pub async fn api_embed(
    State(st): State<Arc<AppState>>,
    Json(req): Json<Value>,
    legacy: bool,
) -> Response {
    let t0 = Instant::now();
    let Some(name) = req.get("model").and_then(Value::as_str) else {
        return ollama_error(StatusCode::BAD_REQUEST, "missing \"model\"");
    };
    let Some(model) = st.resolve(name).await else {
        return ollama_error(StatusCode::NOT_FOUND, format!("model '{name}' not found"));
    };
    let lease = match st.sup.acquire(&model).await {
        Ok(l) => l,
        Err(e) => return ollama_error(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
    };
    if let Some(ka) = req.get("keep_alive").and_then(parse_keep_alive) {
        lease.set_keep_alive(ka);
    }
    let load_dur = t0.elapsed();
    let input = req
        .get("input")
        .or_else(|| req.get("prompt"))
        .cloned()
        .unwrap_or_else(|| json!(""));
    let oai = json!({"model": model.name, "input": input});
    let resp = match st
        .client
        .post(format!("{}/v1/embeddings", lease.base_url()))
        .json(&oai)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return ollama_error(StatusCode::BAD_GATEWAY, format!("backend error: {e}")),
    };
    if !resp.status().is_success() {
        let code = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        return ollama_error(code, resp.text().await.unwrap_or_default());
    }
    let body: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            return ollama_error(
                StatusCode::BAD_GATEWAY,
                format!("invalid backend JSON: {e}"),
            )
        }
    };
    let embs: Vec<Value> = body
        .get("data")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|d| d.get("embedding").cloned())
                .collect()
        })
        .unwrap_or_default();
    if legacy {
        let first = embs.into_iter().next().unwrap_or_else(|| json!([]));
        Json(json!({"embedding": first})).into_response()
    } else {
        Json(json!({
            "model": model.name,
            "embeddings": embs,
            "total_duration": t0.elapsed().as_nanos() as u64,
            "load_duration": load_dur.as_nanos() as u64,
            "prompt_eval_count": body.get("usage").and_then(|u| u.get("prompt_tokens")).and_then(Value::as_u64).unwrap_or(0),
        }))
        .into_response()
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
