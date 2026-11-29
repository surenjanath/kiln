//! HTTP handlers for Kiln Gems (Custom Agents), Magic Instruction Enhancement,
//! NVMe Knowledge Pre-Warming, Built-in Tool Execution, Live Config Tuning, and HF GGUF Search.

use crate::{oai_error, AppState};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kiln_core::config::ModelOverride;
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

/// `POST /kiln/agents/generate` — use ANY installed local model to generate a brand-new Gem OR
/// intelligently update an existing Gem from a plain-English description.
pub async fn generate_agent(State(st): State<Arc<AppState>>, Json(req): Json<Value>) -> Response {
    let description = req
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if description.is_empty() {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "description cannot be empty",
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

    let existing = req.get("current_gem").filter(|v| v.is_object());
    let prompt = if let Some(cur) = existing {
        format!(
            "You are an expert AI agent designer. Update the existing custom AI agent (Gem) JSON below according to the user's change request.\n\
Preserve fields the user did NOT ask to change, and improve/update the fields they requested.\n\
Return ONLY a single valid JSON object with these exact keys:\n\
- \"name\": string (short memorable title)\n\
- \"tagline\": string (1 crisp sentence)\n\
- \"category\": string (e.g. Engineering, Research, Writing, Analytics, Creative, Education, Custom)\n\
- \"avatar\": string (single emoji)\n\
- \"color\": string (hex color like \"#ff6b2b\")\n\
- \"instructions\": string (detailed, structured second-person system prompt starting with \"You are...\")\n\
- \"tools\": array containing any relevant subset of [\"calculator\", \"datetime\", \"json_check\"]\n\
- \"temperature\": number between 0.0 and 1.2\n\
- \"max_tokens\": integer (use 0 for Auto/unlimited)\n\
- \"think\": boolean\n\
- \"starters\": array of 3 concise example user prompts\n\n\
Existing Gem JSON:\n{}\n\nUser Update Request:\n{description}\n\nOutput ONLY raw JSON with no markdown fences or commentary.",
            serde_json::to_string_pretty(cur).unwrap_or_default()
        )
    } else {
        format!(
            "You are an expert AI agent designer. Design a complete, high-impact custom AI agent (Gem) from the user's description.\n\
Return ONLY a single valid JSON object with these exact keys:\n\
- \"name\": string (short memorable title)\n\
- \"tagline\": string (1 crisp sentence describing its specialty)\n\
- \"category\": string (e.g. Engineering, Research, Writing, Analytics, Creative, Education, Custom)\n\
- \"avatar\": string (single fitting emoji)\n\
- \"color\": string (vibrant hex color like \"#ff6b2b\" or \"#38bdf8\")\n\
- \"instructions\": string (detailed, structured second-person system prompt starting with \"You are...\", covering role, workflow, formatting, and guardrails)\n\
- \"tools\": array containing any relevant subset of [\"calculator\", \"datetime\", \"json_check\"]\n\
- \"temperature\": number between 0.0 and 1.2\n\
- \"max_tokens\": integer (use 0 for Auto/unlimited)\n\
- \"think\": boolean\n\
- \"starters\": array of 3 engaging example user prompts\n\n\
User Description:\n{description}\n\nOutput ONLY raw JSON with no markdown fences or commentary."
        )
    };

    let body = json!({
        "model": model.name,
        "messages": [
            {"role": "system", "content": "You output strictly valid JSON objects representing Kiln Gem configurations. Never wrap in prose."},
            {"role": "user", "content": prompt}
        ],
        "temperature": 0.4,
        "max_tokens": 1400,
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
    let raw = val["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .trim();
    let parsed = extract_json_object(raw).unwrap_or_else(|| {
        json!({
            "name": "Custom Gem",
            "tagline": description.chars().take(90).collect::<String>(),
            "category": "Custom",
            "avatar": "✨",
            "color": "#ff6b2b",
            "instructions": if raw.is_empty() { format!("You are a helpful specialist assistant. {description}") } else { raw.to_string() },
            "tools": [],
            "temperature": 0.4,
            "max_tokens": 0,
            "think": false,
            "starters": []
        })
    });
    Json(json!({ "gem": parsed, "model": model.name })).into_response()
}

fn extract_json_object(raw: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        if v.is_object() {
            return Some(v);
        }
    }
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str::<Value>(&raw[start..=end])
        .ok()
        .filter(|v| v.is_object())
}

/// `POST /kiln/tools/execute` — run a built-in safe Gem tool (`calculator`, `datetime`, `json_check`, `web_fetch`).
pub async fn run_tool(State(st): State<Arc<AppState>>, Json(req): Json<Value>) -> Response {
    let Some(name) = req.get("name").and_then(Value::as_str) else {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing \"name\"",
        );
    };
    let args = req.get("arguments").cloned().unwrap_or_else(|| json!({}));
    if name == "web_fetch" {
        let url = args.get("url").and_then(Value::as_str).unwrap_or("").trim();
        let output = match crate::rag_api::fetch_url_text(url, 10_000).await {
            Ok((status, cleaned)) => format!("HTTP {status} ({url}):\n{cleaned}"),
            Err(e) => format!("web_fetch error: {e}"),
        };
        return Json(json!({ "name": name, "output": output })).into_response();
    }
    if name == "web_search" {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(5) as usize;
        let output = match crate::rag_api::perform_web_search(query, limit).await {
            Ok(results) if results.is_empty() => "No web search results found.".into(),
            Ok(results) => results
                .iter()
                .enumerate()
                .map(|(i, r)| format!("{}. {} ({})\n   {}", i + 1, r.title, r.url, r.snippet))
                .collect::<Vec<_>>()
                .join("\n\n"),
            Err(e) => format!("web_search error: {e}"),
        };
        return Json(json!({ "name": name, "output": output })).into_response();
    }
    if name == "news_search" {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(8) as usize;
        let output = match crate::rag_api::perform_news_search(query, limit).await {
            Ok(items) if items.is_empty() => "No live news stories found.".into(),
            Ok(items) => items
                .iter()
                .enumerate()
                .map(|(i, n)| {
                    format!(
                        "{}. [{} · {}] {}\n   URL: {}\n   {}",
                        i + 1,
                        n.source,
                        n.pub_date,
                        n.title,
                        n.url,
                        n.snippet
                    )
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
            Err(e) => format!("news_search error: {e}"),
        };
        return Json(json!({ "name": name, "output": output })).into_response();
    }
    if name == "kb_search" {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let top_k = args.get("top_k").and_then(Value::as_u64).unwrap_or(4) as usize;
        let cols: Vec<String> = args
            .get("collection")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| vec![s.trim().to_string()])
            .unwrap_or_default();
        let preferred = st.kb.embedding_model_for(&cols);
        let q_emb = if preferred.is_some() {
            crate::rag_api::compute_local_embeddings(
                &st,
                &[query.to_string()],
                preferred.as_deref(),
            )
            .await
            .and_then(|(_, mut v)| v.pop())
        } else {
            None
        };
        let hits = st.kb.search_hybrid(&cols, query, q_emb.as_deref(), top_k);
        let output = if hits.is_empty() {
            "No matching excerpts found in local Knowledge Base.".into()
        } else {
            kiln_core::rag::format_rag_context(&hits)
        };
        return Json(json!({ "name": name, "output": output })).into_response();
    }
    let output = tools::execute_tool(name, &args);
    Json(json!({ "name": name, "output": output })).into_response()
}

static CHATS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn read_chats_locked(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
        .unwrap_or_default()
}

fn write_chats_locked(path: &std::path::Path, chats: &[Value]) -> std::io::Result<()> {
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let text = serde_json::to_string(chats)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text.as_bytes())?;
    std::fs::rename(&tmp, path)
}

fn chat_updated_at(v: &Value) -> u64 {
    v.get("updated_at")
        .or_else(|| v.get("updatedAt"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn chat_msg_len(v: &Value) -> usize {
    v.get("messages")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

/// `GET /kiln/chats` — load persistent server-side Chat history from `~/.config/kiln/chats.json`.
pub async fn list_chats(State(st): State<Arc<AppState>>) -> Json<Value> {
    let _guard = CHATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = &st.chats_path;
    let chats = read_chats_locked(path);
    Json(json!({ "path": path, "chats": chats }))
}

/// `PUT /kiln/chats` — merge-safe bulk sync to `~/.config/kiln/chats.json` (never clobbers newer chats from another tab).
pub async fn save_chats(State(st): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let Some(arr) = body.get("chats").and_then(Value::as_array) else {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing \"chats\" array",
        );
    };
    let _guard = CHATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = &st.chats_path;
    let existing = read_chats_locked(path);

    let mut by_id: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for c in existing {
        if let Some(id) = c.get("id").and_then(Value::as_str) {
            order.push(id.to_string());
            by_id.insert(id.to_string(), c);
        }
    }
    let now = now_millis();
    for raw in arr.iter().take(60) {
        let Some(id) = raw.get("id").and_then(Value::as_str) else {
            continue;
        };
        let mut incoming = raw.clone();
        let in_ts = chat_updated_at(&incoming);
        if in_ts == 0 {
            if let Some(obj) = incoming.as_object_mut() {
                obj.insert("updated_at".into(), json!(now));
            }
        }
        let replace = match by_id.get(id) {
            None => true,
            Some(ex) => {
                let ex_ts = chat_updated_at(ex);
                let in_eff = chat_updated_at(&incoming);
                if ex_ts > 0 && in_eff < ex_ts {
                    false
                } else if ex_ts == in_eff {
                    chat_msg_len(&incoming) >= chat_msg_len(ex)
                } else {
                    true
                }
            }
        };
        if !by_id.contains_key(id) {
            order.insert(0, id.to_string());
        }
        if replace {
            by_id.insert(id.to_string(), incoming);
        }
    }

    let mut merged: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in order {
        if seen.insert(id.clone()) {
            if let Some(v) = by_id.remove(&id) {
                merged.push(v);
            }
        }
    }
    merged.sort_by_key(|v| std::cmp::Reverse(chat_updated_at(v)));
    merged.truncate(60);

    let approx_len = serde_json::to_string(&merged).map_or(0, |s| s.len());
    if approx_len > 12 * 1024 * 1024 {
        return oai_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request_error",
            "chats payload exceeds 12 MiB",
        );
    }
    if let Err(e) = write_chats_locked(path, &merged) {
        return oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "io_error",
            format!("save chats: {e}"),
        );
    }
    Json(json!({ "ok": true, "count": merged.len(), "path": path, "chats": merged }))
        .into_response()
}

/// `PUT /kiln/chats/{id}` — save a single chat with optimistic concurrency control (`expected_updated_at`).
/// Returns `409 Conflict` with the fresher `server_chat` if another tab wrote a newer version.
pub async fn upsert_chat(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let id = id.trim().to_string();
    if id.is_empty() || id.len() > 128 {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid chat id",
        );
    }
    let expected_updated_at = body.get("expected_updated_at").and_then(Value::as_u64);
    let mut chat = body.get("chat").cloned().unwrap_or(body);
    let Some(obj) = chat.as_object_mut() else {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "chat payload must be a JSON object",
        );
    };
    obj.insert("id".into(), json!(id));

    let _guard = CHATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = &st.chats_path;
    let mut all = read_chats_locked(path);

    if let Some(existing) = all
        .iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some(id.as_str()))
    {
        let server_ts = chat_updated_at(existing);
        if let Some(exp) = expected_updated_at {
            if server_ts > exp {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": {
                            "type": "conflict",
                            "code": 409,
                            "message": "chat was updated in another tab (stale updated_at)"
                        },
                        "server_updated_at": server_ts,
                        "server_chat": existing,
                    })),
                )
                    .into_response();
            }
        }
    }

    let prev_ts = all
        .iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some(id.as_str()))
        .map_or(0, chat_updated_at);
    let new_ts = now_millis().max(prev_ts + 1);
    obj.insert("updated_at".into(), json!(new_ts));

    if let Some(pos) = all
        .iter()
        .position(|c| c.get("id").and_then(Value::as_str) == Some(id.as_str()))
    {
        all[pos] = chat.clone();
    } else {
        all.insert(0, chat.clone());
    }
    all.truncate(60);

    if let Err(e) = write_chats_locked(path, &all) {
        return oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "io_error",
            format!("save chat: {e}"),
        );
    }
    Json(json!({ "ok": true, "id": id, "updated_at": new_ts, "chat": chat })).into_response()
}

/// `DELETE /kiln/chats/{id}` — atomically remove a single chat without touching other tabs' chats.
pub async fn delete_chat(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let _guard = CHATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = &st.chats_path;
    let mut all = read_chats_locked(path);
    let before = all.len();
    all.retain(|c| c.get("id").and_then(Value::as_str) != Some(id.as_str()));
    let deleted = all.len() != before;
    if deleted {
        if let Err(e) = write_chats_locked(path, &all) {
            return oai_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "io_error",
                format!("delete chat: {e}"),
            );
        }
    }
    Json(json!({ "ok": true, "id": id, "deleted": deleted })).into_response()
}

/// `GET /kiln/config` — return live server & per-model tuning configuration.
pub async fn get_config(State(st): State<Arc<AppState>>) -> Json<Value> {
    let cfg = st.sup.config_snapshot();
    Json(json!({
        "path": &st.config_path,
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
    if let Err(e) = crate::security::validate_llama_extra_args(&req.ov.extra_args) {
        return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e);
    }
    if let Some(ref draft) = req.ov.draft_model {
        let d = draft.trim();
        if d.starts_with('-') {
            return oai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "draft_model cannot start with '-'",
            );
        }
    }
    let cfg = st.sup.set_model_override(&req.model, req.ov);
    let path = &st.config_path;
    let saved = cfg.save(path).is_ok();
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
pub struct ServerConfigReq {
    pub default_model: Option<String>,
    pub preload_default: Option<bool>,
    pub allow_shell_exec: Option<bool>,
    pub response_cache: Option<bool>,
}

/// `PUT /kiln/config/server` — set persistent server settings (`default_model`, `preload`, `allow_shell_exec`, `response_cache`) in `kiln.toml`.
pub async fn update_server_config(
    State(st): State<Arc<AppState>>,
    Json(req): Json<ServerConfigReq>,
) -> Response {
    if req.allow_shell_exec == Some(true) {
        if let Err(reason) = crate::sandbox::os_sandbox_available() {
            return oai_error(StatusCode::BAD_REQUEST, "sandbox_unavailable", reason);
        }
    }
    let mut cfg = st.sup.set_server_defaults(
        req.default_model.clone(),
        req.preload_default,
        req.allow_shell_exec,
    );
    if let Some(rc) = req.response_cache {
        cfg = st.sup.set_response_cache(rc);
    }
    let path = &st.config_path;
    let saved = cfg.save(path).is_ok();
    Json(json!({
        "default_model": cfg.server.default_model,
        "preload": cfg.server.preload,
        "allow_shell_exec": cfg.server.allow_shell_exec,
        "response_cache": cfg.server.response_cache,
        "saved": saved,
        "path": path,
        "config": cfg,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct McpServersReq {
    pub mcp_servers: std::collections::BTreeMap<String, kiln_core::McpConnectorConfig>,
}

/// `PUT /kiln/config/mcp-servers` — configure scoped external MCP tool connectors for Swarm workers.
pub async fn update_mcp_servers(
    State(st): State<Arc<AppState>>,
    Json(req): Json<McpServersReq>,
) -> Response {
    let cfg = st.sup.set_mcp_servers(req.mcp_servers);
    let path = &st.config_path;
    let saved = cfg.save(path).is_ok();
    Json(json!({
        "mcp_servers": cfg.mcp_servers,
        "saved": saved,
        "path": path,
        "config": cfg,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct RemotesReq {
    pub remotes: std::collections::BTreeMap<String, kiln_core::RemoteBackendConfig>,
}

/// `PUT /kiln/config/remotes` — configure multi-machine LAN / remote OpenAI backends in `kiln.toml`.
pub async fn update_remotes(
    State(st): State<Arc<AppState>>,
    Json(req): Json<RemotesReq>,
) -> Response {
    let cfg = st.sup.set_remotes(req.remotes);
    let path = &st.config_path;
    let saved = cfg.save(path).is_ok();
    Json(json!({
        "remotes": cfg.remotes,
        "saved": saved,
        "path": path,
        "config": cfg,
    }))
    .into_response()
}

/// `POST /kiln/warm-prefix` — background non-blocking pre-warm of a system prompt / Gem prefix
/// into an idle slot + NVMe cache while the user types, cutting first-turn TTFT to near zero.
pub async fn warm_prefix(State(st): State<Arc<AppState>>, Json(req): Json<Value>) -> Response {
    let model_name = req.get("model").and_then(Value::as_str).unwrap_or("smart");
    let system = req
        .get("system")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if system.len() < 200 {
        return Json(json!({"scheduled": false, "reason": "system prompt too short to cache"}))
            .into_response();
    }
    let Some((model, agent, _)) = st.resolve_with_agent_for_req(model_name, None).await else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("model '{model_name}' not found"),
        );
    };
    if model.backend != kiln_core::BackendKind::LlamaCpp {
        return Json(
            json!({"scheduled": false, "reason": "only llama_cpp supports KV slot pre-warming"}),
        )
        .into_response();
    }
    let full_sys = match agent {
        Some(a) => a.full_system_prompt(),
        None => system,
    };
    let tools = req.get("tools").cloned();
    let st_bg = st.clone();
    let m_name = model.name.clone();
    tokio::spawn(async move {
        if let Ok(lease) = st_bg.sup.acquire(&model).await {
            let mut synth = json!({
                "model": model.name,
                "messages": [
                    {"role": "system", "content": full_sys},
                    {"role": "user", "content": "Ready?"}
                ]
            });
            if let Some(t) = tools {
                synth["tools"] = t;
            }
            if let Some(plan) = slot_cache::plan_from_chat(&synth) {
                if plan.shared.is_some() {
                    let _g = lease
                        .router
                        .prepare(&st_bg.client, &lease.base_url(), &plan)
                        .await;
                }
            }
        }
    });
    Json(json!({"scheduled": true, "model": m_name})).into_response()
}

#[derive(Deserialize)]
pub struct AliasesReq {
    pub aliases: std::collections::BTreeMap<String, String>,
}

/// `PUT /kiln/config/aliases` — save custom model aliases (e.g. `gpt-4o -> ornith:35b`) to `kiln.toml`.
pub async fn update_aliases(
    State(st): State<Arc<AppState>>,
    Json(req): Json<AliasesReq>,
) -> Response {
    let cfg = st.sup.set_aliases(req.aliases);
    let path = &st.config_path;
    let saved = cfg.save(path).is_ok();
    Json(json!({
        "aliases": cfg.aliases,
        "saved": saved,
        "path": path,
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
    // max_tokens == 0 means Auto (full slot context, no artificial truncation).
    if agent.max_tokens > 0 {
        obj.entry("max_tokens")
            .or_insert_with(|| json!(agent.max_tokens));
    }
    if agent.think && !obj.contains_key("think") && !obj.contains_key("reasoning_effort") {
        obj.insert("think".into(), json!(true));
    }
}

/// If the resolved Gem attaches Knowledge Base collections, retrieve the top BM25 chunks
/// for the latest user message and append them to the system prompt automatically.
pub fn inject_kb_context_for_agent(kb: &kiln_core::KbStore, req: &mut Value, agent: &Agent) {
    if agent.kb_collections.is_empty() {
        return;
    }
    let last_user = req
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().rev().find_map(|m| {
                if m.get("role").and_then(Value::as_str) == Some("user") {
                    m.get("content").and_then(Value::as_str).map(String::from)
                } else {
                    None
                }
            })
        })
        .unwrap_or_default();
    if last_user.trim().is_empty() {
        return;
    }
    let hits = kb.search(&agent.kb_collections, &last_user, 4);
    let rag_ctx = kiln_core::rag::format_rag_context(&hits);
    if rag_ctx.is_empty() {
        return;
    }
    if let Some(arr) = req.get_mut("messages").and_then(Value::as_array_mut) {
        if arr
            .first()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("system")
        {
            if let Some(existing) = arr[0]
                .get("content")
                .and_then(Value::as_str)
                .map(String::from)
            {
                arr[0]["content"] = json!(format!("{existing}\n\n{rag_ctx}"));
            }
        } else {
            arr.insert(0, json!({"role": "system", "content": rag_ctx}));
        }
    }
}
