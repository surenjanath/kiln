//! HTTP handlers for Kiln Gems (Custom Agents), Magic Instruction Enhancement,
//! NVMe Knowledge Pre-Warming, Built-in Tool Execution, Live Config Tuning, and HF GGUF Search.

use crate::{oai_error, AppState};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kiln_core::config::{home_dir, Config, ModelOverride};
use kiln_core::{slot_cache, tools, Agent};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Instant;

/// `GET /kiln/agents` — list all saved & starter Kiln Gems.
pub async fn list_agents(State(st): State<Arc<AppState>>) -> Json<Value> {
    let agents = st.agents.list();
    Json(json!({ "agents": agents }))
}

/// `GET /kiln/agents/{id}` — get a single Gem.
pub async fn get_agent(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match st.agents.get(&id) {
        Some(a) => Json(json!(a)).into_response(),
        None => oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("gem '{id}' not found"),
        ),
    }
}

/// `POST /kiln/agents` — create or update a Gem.
pub async fn upsert_agent(State(st): State<Arc<AppState>>, Json(agent): Json<Agent>) -> Response {
    if agent.name.trim().is_empty() {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "agent name cannot be empty",
        );
    }
    match st.agents.upsert(agent) {
        Ok(saved) => Json(json!(saved)).into_response(),
        Err(e) => oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            format!("{e:#}"),
        ),
    }
}

/// `DELETE /kiln/agents/{id}` — delete a Gem.
pub async fn delete_agent(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match st.agents.delete(&id) {
        Ok(deleted) => Json(json!({ "id": id, "deleted": deleted })).into_response(),
        Err(e) => oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            format!("{e:#}"),
        ),
    }
}

/// `POST /kiln/agents/{id}/warm` — load the Gem's model and pre-warm its instructions + knowledge
/// documents into the NVMe KV prefix cache so first-turn TTFT is sub-second.
pub async fn warm_agent(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Some(agent) = st.agents.get(&id) else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("gem '{id}' not found"),
        );
    };
    let model = match st.resolve_model_for_agent(&agent).await {
        Some(m) => m,
        None => {
            return oai_error(
                StatusCode::NOT_FOUND,
                "not_found_error",
                format!("model '{}' not found", agent.model),
            )
        }
    };
    let t0 = Instant::now();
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
    let load_ms = t0.elapsed().as_millis() as u64;

    let sys = agent.full_system_prompt();
    let mut synth = json!({
        "model": model.name,
        "messages": [
            {"role": "system", "content": sys},
            {"role": "user", "content": "Ready?"}
        ]
    });
    let tdefs = tools::tool_definitions(&agent.tools);
    if !tdefs.is_empty() {
        synth["tools"] = Value::Array(tdefs);
    }

    let t1 = Instant::now();
    let mut prefix_warmed = false;
    if let Some(plan) = slot_cache::plan_from_chat(&synth) {
        if plan.shared.is_some() {
            let _guard = lease
                .router
                .prepare(&st.client, &lease.base_url(), &plan)
                .await;
            prefix_warmed = true;
        }
    }
    Json(json!({
        "agent": agent.id,
        "model": model.name,
        "load_ms": load_ms,
        "prefix_warmed": prefix_warmed,
        "prefix_ms": t1.elapsed().as_millis() as u64,
        "knowledge_bytes": agent.knowledge_bytes(),
        "system_chars": sys.len(),
    }))
    .into_response()
}

/// `POST /kiln/agents/enhance` — Google-Gem-style "Magic Wand" that expands a rough draft into
/// crisp, well-structured agent instructions using a local model.
pub async fn enhance_instructions(
    State(st): State<Arc<AppState>>,
    Json(req): Json<Value>,
) -> Response {
    let name = req
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Custom Assistant");
    let draft = req
        .get("draft")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if draft.is_empty() {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "draft instructions cannot be empty",
        );
    }
    let model_name = req
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("ornith:35b");
    let model = match st.resolve(model_name).await {
        Some(m) => m,
        None => match st.first_servable_model().await {
            Some(m) => m,
            None => {
                return oai_error(
                    StatusCode::NOT_FOUND,
                    "not_found_error",
                    "no servable model available",
                )
            }
        },
    };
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
    let prompt = format!(
        "You are an expert prompt engineer. Expand the following brief description into clear, high-impact system instructions for a custom AI assistant named \"{name}\".\n\nInclude:\n- Role & persona\n- Core capabilities & workflow\n- Output style & formatting guidelines\n- Guardrails & edge-case behavior\n\nKeep it concise (under 220 words), direct, and written in second person (\"You are...\"). Output ONLY the system instructions with no preamble or markdown fences.\n\nDraft idea:\n{draft}"
    );
    let body = json!({
        "model": model.name,
        "messages": [{"role": "user", "content": prompt}],
        "temperature": 0.4,
        "max_tokens": 450,
        "stream": false
    });
    let resp = match st
        .client
        .post(format!("{}/v1/chat/completions", lease.base_url()))
        .json(&body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return oai_error(StatusCode::BAD_GATEWAY, "server_error", format!("{e}")),
    };
    let Ok(val) = resp.json::<Value>().await else {
        return oai_error(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "invalid response from backend",
        );
    };
    let enhanced = val["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or(draft)
        .trim()
        .to_string();
    Json(json!({ "instructions": enhanced, "model": model.name })).into_response()
}

/// `POST /kiln/tools/execute` — run a built-in safe Gem tool (`calculator`, `datetime`, `json_check`).
pub async fn run_tool(Json(req): Json<Value>) -> Response {
    let Some(name) = req.get("name").and_then(Value::as_str) else {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing \"name\"",
        );
    };
    let args = req.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let output = tools::execute_tool(name, &args);
    Json(json!({ "name": name, "output": output })).into_response()
}

/// `GET /kiln/config` — return live server & per-model tuning configuration.
pub async fn get_config(State(st): State<Arc<AppState>>) -> Json<Value> {
    let cfg = st.sup.config_snapshot();
    Json(json!({
        "path": Config::default_path(&home_dir()),
        "config": cfg,
    }))
}

#[derive(Deserialize)]
pub struct ModelOverrideReq {
    pub model: String,
    #[serde(flatten)]
    pub ov: ModelOverride,
    #[serde(default)]
    pub restart: bool,
}

/// `PUT /kiln/config/model` — live-update a model's tuning profile and persist to `~/.config/kiln/kiln.toml`.
pub async fn update_model_config(
    State(st): State<Arc<AppState>>,
    Json(req): Json<ModelOverrideReq>,
) -> Response {
    let cfg = st.sup.set_model_override(&req.model, req.ov);
    let path = Config::default_path(&home_dir());
    let saved = cfg.save(&path).is_ok();
    if req.restart {
        st.sup.stop(&req.model).await;
    }
    Json(json!({
        "model": req.model,
        "saved": saved,
        "path": path,
        "restarted": req.restart,
        "config": cfg,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct HfQuery {
    pub q: String,
}

/// `GET /kiln/hf/search?q=...` — search Hugging Face Hub for GGUF models (LM Studio-style discovery).
pub async fn hf_search(Query(q): Query<HfQuery>) -> Response {
    let query = q.q.trim();
    if query.is_empty() {
        return Json(json!({"results": []})).into_response();
    }
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return oai_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                e.to_string(),
            )
        }
    };
    let url = format!(
        "https://huggingface.co/api/models?search={}&filter=gguf&sort=downloads&direction=-1&limit=12",
        urlencoding_minimal(query)
    );
    let resp = match client.get(&url).send().await {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            return oai_error(
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                format!("HF HTTP {}", r.status()),
            )
        }
        Err(e) => {
            return oai_error(
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                format!("HF unreachable: {e}"),
            )
        }
    };
    let arr: Vec<Value> = resp.json().await.unwrap_or_default();
    let results: Vec<Value> = arr
        .into_iter()
        .map(|m| {
            let id = m.get("id").and_then(Value::as_str).unwrap_or("");
            json!({
                "id": id,
                "downloads": m.get("downloads").and_then(Value::as_u64).unwrap_or(0),
                "likes": m.get("likes").and_then(Value::as_u64).unwrap_or(0),
                "url": format!("https://huggingface.co/{id}"),
                "ollama_pull_cmd": format!("ollama pull hf.co/{id}"),
            })
        })
        .collect();
    Json(json!({"results": results})).into_response()
}

fn urlencoding_minimal(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Apply a resolved `Agent` (Gem) onto an OpenAI `/v1/chat/completions` JSON request body:
/// prepends the Gem's instructions + attached knowledge base, injects built-in tools if none were
/// supplied, and applies temperature / max_tokens / think defaults.
pub fn apply_agent_to_openai_req(req: &mut Value, agent: &Agent, resolved_model: &str) {
    let Some(obj) = req.as_object_mut() else {
        return;
    };
    obj.insert("model".into(), json!(resolved_model));

    let sys = agent.full_system_prompt();
    if !sys.is_empty() {
        let msgs = obj.entry("messages").or_insert_with(|| json!([]));
        if let Some(arr) = msgs.as_array_mut() {
            let has_sys = arr
                .first()
                .and_then(|m| m.get("role"))
                .and_then(Value::as_str)
                == Some("system");
            if has_sys {
                if let Some(existing) = arr[0]
                    .get("content")
                    .and_then(Value::as_str)
                    .map(String::from)
                {
                    arr[0]["content"] = json!(format!("{sys}\n\n{existing}"));
                }
            } else {
                arr.insert(0, json!({"role": "system", "content": sys}));
            }
        }
    }

    obj.entry("temperature")
        .or_insert_with(|| json!(agent.temperature));
    obj.entry("max_tokens")
        .or_insert_with(|| json!(agent.max_tokens));
    if agent.think && !obj.contains_key("think") && !obj.contains_key("reasoning_effort") {
        obj.insert("think".into(), json!(true));
    }
}
