//! Ollama `/api/embed` and legacy `/api/embeddings` handlers.

use super::{ollama_error, parse_keep_alive};
use crate::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Instant;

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
    let input = req
        .get("input")
        .or_else(|| req.get("prompt"))
        .cloned()
        .unwrap_or_else(|| json!(""));

    // Fast cached path for string or string[] inputs (serves repeat RAG/agent embeds in <0.2ms,
    // without even needing to acquire/wake the backend on a 100% cache hit!).
    let texts: Option<Vec<String>> = if let Some(s) = input.as_str() {
        Some(vec![s.to_string()])
    } else {
        input.as_array().and_then(|arr| {
            arr.iter()
                .map(|v| v.as_str().map(String::from))
                .collect::<Option<Vec<String>>>()
        })
    };
    if req.get("keep_alive").is_none() {
        if let Some(ref texts) = texts {
            match crate::extras::embed_texts_cached(&st, &model, texts).await {
                Ok((vecs, _hits, prompt_tokens)) => {
                    if legacy {
                        let first = vecs.into_iter().next().unwrap_or_default();
                        return Json(json!({"embedding": first})).into_response();
                    }
                    return Json(json!({
                        "model": model.name,
                        "embeddings": vecs,
                        "total_duration": t0.elapsed().as_nanos() as u64,
                        "load_duration": 0u64,
                        "prompt_eval_count": prompt_tokens,
                    }))
                    .into_response();
                }
                Err((code, msg)) => return ollama_error(code, msg),
            }
        }
    }

    let lease = match st.sup.acquire(&model).await {
        Ok(l) => l,
        Err(e) => return ollama_error(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
    };
    if let Some(ka) = req.get("keep_alive").and_then(parse_keep_alive) {
        lease.set_keep_alive(ka);
    }
    let load_dur = t0.elapsed();
    if let Some(texts) = texts {
        match crate::extras::embed_texts_cached(&st, &model, &texts).await {
            Ok((vecs, _hits, prompt_tokens)) => {
                if legacy {
                    let first = vecs.into_iter().next().unwrap_or_default();
                    return Json(json!({"embedding": first})).into_response();
                }
                return Json(json!({
                    "model": model.name,
                    "embeddings": vecs,
                    "total_duration": t0.elapsed().as_nanos() as u64,
                    "load_duration": load_dur.as_nanos() as u64,
                    "prompt_eval_count": prompt_tokens,
                }))
                .into_response();
            }
            Err((code, msg)) => return ollama_error(code, msg),
        }
    }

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
