//! OpenAI-compatible Parallel Batch Runner (`POST /v1/batches`, `GET /v1/batches`,
//! `GET /v1/batches/{id}`, `POST /v1/batches/{id}/cancel`).
//!
//! Runs arrays of prompts concurrently across Kiln's parallel slots (default concurrency = 4)
//! with shared-prefix KV reuse, live progress tracking, and structured / JSONL output.

use crate::{extract_timings, oai_error, AppState};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kiln_core::{slot_cache, BackendKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;

#[derive(Debug, Clone, Deserialize)]
pub struct BatchItemInput {
    #[serde(default)]
    pub custom_id: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub messages: Option<Vec<Value>>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateBatchReq {
    pub model: String,
    #[serde(default)]
    pub system: Option<String>,
    #[serde(default)]
    pub concurrency: Option<usize>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f64>,
    pub requests: Vec<BatchItemInput>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchItemResult {
    pub custom_id: String,
    pub status: String,
    pub content: String,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub wall_ms: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchJob {
    pub id: String,
    pub object: &'static str,
    pub model: String,
    pub status: String,
    pub created_at: u64,
    pub total: usize,
    pub completed: usize,
    pub failed: usize,
    pub concurrency: usize,
    pub elapsed_ms: u64,
    pub total_prompt_tokens: u64,
    pub total_cached_tokens: u64,
    pub total_completion_tokens: u64,
    pub results: Vec<BatchItemResult>,
}

pub struct BatchManager {
    jobs: Mutex<HashMap<String, BatchJob>>,
    cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl Default for BatchManager {
    fn default() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            cancels: Mutex::new(HashMap::new()),
        }
    }
}

impl BatchManager {
    pub fn list(&self) -> Vec<BatchJob> {
        let mut out: Vec<BatchJob> = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        out.sort_by_key(|b| std::cmp::Reverse(b.created_at));
        out
    }

    pub fn get(&self, id: &str) -> Option<BatchJob> {
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    pub fn cancel(&self, id: &str) -> bool {
        if let Some(flag) = self
            .cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
        {
            flag.store(true, Ordering::Relaxed);
            if let Some(job) = self
                .jobs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(id)
            {
                if job.status == "in_progress" {
                    job.status = "cancelling".into();
                }
            }
            return true;
        }
        false
    }
}

/// `POST /v1/batches` — launch a parallel inference batch saturating Kiln's parallel slots.
pub async fn create_batch(
    State(st): State<Arc<AppState>>,
    Json(req): Json<CreateBatchReq>,
) -> Response {
    if req.requests.is_empty() {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "requests array cannot be empty",
        );
    }
    if req.requests.len() > 256 {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "batch size capped at 256 items per job",
        );
    }
    let Some(route) = st.resolve_routed(&req.model, None).await else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("model '{}' not found", req.model),
        );
    };
    let model = route.model;
    let concurrency = req.concurrency.unwrap_or(4).clamp(1, 8);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let id = format!(
        "batch_{}_{}",
        now,
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_millis())
    );
    let total = req.requests.len();
    let job = BatchJob {
        id: id.clone(),
        object: "batch",
        model: model.name.clone(),
        status: "in_progress".into(),
        created_at: now,
        total,
        completed: 0,
        failed: 0,
        concurrency,
        elapsed_ms: 0,
        total_prompt_tokens: 0,
        total_cached_tokens: 0,
        total_completion_tokens: 0,
        results: Vec::with_capacity(total),
    };
    let cancel_flag = Arc::new(AtomicBool::new(false));
    {
        let mut jobs = st.batches.jobs.lock().unwrap_or_else(|e| e.into_inner());
        // Prune oldest if > 32 batch jobs in memory.
        if jobs.len() >= 32 {
            if let Some(oldest_id) = jobs
                .values()
                .min_by_key(|j| j.created_at)
                .map(|j| j.id.clone())
            {
                jobs.remove(&oldest_id);
            }
        }
        jobs.insert(id.clone(), job.clone());
    }
    st.batches
        .cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.clone(), cancel_flag.clone());

    let st_bg = st.clone();
    let id_bg = id.clone();
    let sys_prompt = req.system.clone();
    let default_max_tokens = req.max_tokens.unwrap_or(512);
    let default_temp = req.temperature.unwrap_or(0.2);
    let items = req.requests;

    tokio::spawn(async move {
        let t_all = Instant::now();
        let sem = Arc::new(Semaphore::new(concurrency));
        let mut handles = Vec::with_capacity(items.len());

        for (idx, item) in items.into_iter().enumerate() {
            let permit = match sem.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => break,
            };
            let st_i = st_bg.clone();
            let model_i = model.clone();
            let id_i = id_bg.clone();
            let sys_i = sys_prompt.clone();
            let cancel_i = cancel_flag.clone();
            handles.push(tokio::spawn(async move {
                let _p = permit;
                let cid = item.custom_id.unwrap_or_else(|| format!("req-{}", idx + 1));
                if cancel_i.load(Ordering::Relaxed) {
                    return;
                }
                let t0 = Instant::now();
                let mut msgs = item.messages.unwrap_or_else(|| {
                    vec![json!({
                        "role": "user",
                        "content": item.prompt.unwrap_or_default()
                    })]
                });
                if let Some(sys) = sys_i.filter(|s| !s.trim().is_empty()) {
                    let has_sys = msgs
                        .first()
                        .and_then(|m| m.get("role"))
                        .and_then(Value::as_str)
                        == Some("system");
                    if !has_sys {
                        msgs.insert(0, json!({"role": "system", "content": sys}));
                    }
                }
                let mut body = json!({
                    "model": model_i.name,
                    "messages": msgs,
                    "max_tokens": item.max_tokens.unwrap_or(default_max_tokens),
                    "temperature": item.temperature.unwrap_or(default_temp),
                    "stream": false,
                });

                let res = run_one_batch_item(&st_i, &model_i, &mut body, &cid, t0).await;
                let mut jobs = st_i.batches.jobs.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(j) = jobs.get_mut(&id_i) {
                    if res.status == "completed" {
                        j.completed += 1;
                    } else {
                        j.failed += 1;
                    }
                    j.total_prompt_tokens += res.prompt_tokens;
                    j.total_cached_tokens += res.cached_tokens;
                    j.total_completion_tokens += res.completion_tokens;
                    j.elapsed_ms = t_all.elapsed().as_millis() as u64;
                    j.results.push(res);
                }
            }));
        }

        for h in handles {
            let _ = h.await;
        }
        let cancelled = cancel_flag.load(Ordering::Relaxed);
        let mut jobs = st_bg.batches.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(j) = jobs.get_mut(&id_bg) {
            j.elapsed_ms = t_all.elapsed().as_millis() as u64;
            j.status = if cancelled {
                "cancelled".into()
            } else {
                "completed".into()
            };
        }
        st_bg
            .batches
            .cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id_bg);
    });

    (StatusCode::ACCEPTED, Json(json!(job))).into_response()
}

async fn run_one_batch_item(
    st: &AppState,
    model: &kiln_core::Model,
    body: &mut Value,
    custom_id: &str,
    t0: Instant,
) -> BatchItemResult {
    let fail = |msg: String| BatchItemResult {
        custom_id: custom_id.to_string(),
        status: "failed".into(),
        content: String::new(),
        prompt_tokens: 0,
        cached_tokens: 0,
        completion_tokens: 0,
        wall_ms: t0.elapsed().as_millis() as u64,
        error: Some(msg),
    };

    let resp = if model.backend == BackendKind::LlamaCpp {
        let lease = match st.sup.acquire(model).await {
            Ok(l) => l,
            Err(e) => return fail(format!("{e:#}")),
        };
        let _guard = if let Some(plan) = slot_cache::plan_from_chat(body) {
            let g = lease
                .router
                .prepare_for_client(&st.client, &lease.base_url(), &plan, Some(custom_id))
                .await;
            if let Some(obj) = body.as_object_mut() {
                obj.insert("id_slot".into(), json!(g.id_slot));
                obj.insert("cache_prompt".into(), json!(true));
            }
            Some(g)
        } else {
            None
        };
        match st
            .client
            .post(format!("{}/v1/chat/completions", lease.base_url()))
            .json(body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => return fail(format!("{e}")),
        }
    } else {
        match crate::mlx_remote::forward_openai_non_stream(st, model, "/v1/chat/completions", body)
            .await
        {
            Ok(r) => r,
            Err(e) => return fail(e),
        }
    };

    if !resp.status().is_success() {
        return fail(format!(
            "HTTP {}: {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        ));
    }
    let Ok(v) = resp.json::<Value>().await else {
        return fail("invalid JSON from backend".into());
    };
    let (pn, cn, en, _, _, _, _) = extract_timings(&v);
    let content = v
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    BatchItemResult {
        custom_id: custom_id.to_string(),
        status: "completed".into(),
        content,
        prompt_tokens: pn,
        cached_tokens: cn,
        completion_tokens: en,
        wall_ms: t0.elapsed().as_millis() as u64,
        error: None,
    }
}

pub async fn list_batches(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({ "object": "list", "data": st.batches.list() }))
}

pub async fn get_batch(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match st.batches.get(&id) {
        Some(j) => Json(json!(j)).into_response(),
        None => oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("batch '{id}' not found"),
        ),
    }
}

pub async fn cancel_batch(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if st.batches.cancel(&id) {
        Json(json!({ "id": id, "status": "cancelling" })).into_response()
    } else {
        oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("active batch '{id}' not found"),
        )
    }
}
