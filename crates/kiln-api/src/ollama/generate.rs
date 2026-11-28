//! Ollama `/api/generate` handler.

use super::chat::{ollama_chat_to_openai, stream_openai_sse_as_ollama};
use super::{ollama_error, parse_keep_alive, rfc3339_now};
use crate::{extract_client_id, extract_timings, AppState};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kiln_core::slot_cache;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub async fn api_generate(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Response {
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
