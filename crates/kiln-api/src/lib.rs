#![cfg_attr(not(test), deny(clippy::unwrap_used))]
//! kiln's HTTP layer:
//! - Built-in Kiln Fire Web Chat Interface & Live Agent Dashboard (`/`, `/favicon.svg`)
//! - OpenAI-compatible API (`/v1/chat/completions`, `/v1/completions`, `/v1/embeddings`, `/v1/models`)
//! - Anthropic-compatible API (`/v1/messages`)
//! - Ollama-compatible API (`/api/chat`, `/api/generate`, `/api/embed`, `/api/embeddings`, `/api/tags`, `/api/ps`, `/api/show`, `/api/version`)
//! - kiln control, cache & live metrics (`/kiln/status`, `/kiln/models`, `/kiln/metrics`, `/kiln/cache`, `/kiln/stop`, `/kiln/warm`)

#[cfg(feature = "studio")]
pub mod agents_api;
pub mod anthropic;
pub mod audio;
pub mod batches;
#[cfg(feature = "studio")]
pub mod bench_tune;
#[cfg(feature = "studio")]
pub mod doctor;
pub mod extras;
#[cfg(feature = "studio")]
pub mod hf_pull;
#[cfg(feature = "studio")]
pub mod mcp;
pub mod mlx_remote;
pub mod ollama;
#[cfg(feature = "studio")]
pub mod rag_api;
#[cfg(feature = "studio")]
pub mod research;
pub mod responses;
#[cfg(feature = "studio")]
pub mod sandbox;
pub mod security;
#[cfg(feature = "studio")]
pub mod swarm_engine;
pub mod think;
pub mod traces;
pub mod version;
#[cfg(feature = "studio")]
pub mod web_assets;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
#[cfg(feature = "studio")]
use axum::routing::put;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use kiln_core::config::{home_dir, Config};
use kiln_core::{
    gguf, prefetch, resolve_model_with_routing, slot_cache, Agent, AgentStore, BackendKind,
    EmbedCache, KbStore, Model, Registry, ResponseCache, Roots, RouteMatch, Supervisor,
    VIRTUAL_TIERS,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_BODY: usize = 512 << 20; // agents send long prompts and base64 images
const MAX_HISTORY: usize = 64;

#[derive(Debug, Clone, Serialize)]
pub struct RequestRecord {
    pub ts: u64,
    pub model: String,
    pub path: String,
    pub slot: i64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub tps: f64,
    pub wall_ms: u64,
}

pub struct AppState {
    pub sup: Arc<Supervisor>,
    pub roots: Roots,
    pub registry: RwLock<Registry>,
    registry_scanned_at: RwLock<Instant>,
    pub agents: AgentStore,
    pub kb: KbStore,
    pub embed_cache: EmbedCache,
    pub response_cache: ResponseCache,
    pub traces: traces::TraceStore,
    pub batches: batches::BatchManager,
    #[cfg(feature = "studio")]
    pub swarms: swarm_engine::SwarmManager,
    pub config_path: std::path::PathBuf,
    pub chats_path: std::path::PathBuf,
    #[cfg(feature = "studio")]
    pub pulls: hf_pull::PullManager,
    pub auth_token: String,
    pub client: reqwest::Client,
    pub update_cache: version::UpdateCache,
    history: Mutex<VecDeque<RequestRecord>>,
    started: Instant,
}

impl AppState {
    pub fn new(sup: Arc<Supervisor>, roots: Roots) -> Arc<AppState> {
        let home = home_dir();
        let swarm_path = sup.cache_dir().join("swarm_runs.json");
        Self::new_with_paths(
            sup,
            roots,
            Config::default_path(&home),
            AgentStore::default_path(&home),
            home.join(".config/kiln/chats.json"),
            KbStore::default_dir(&home),
            Config::auth_token_path(&home),
            swarm_path,
        )
    }

    /// Construct an `AppState` whose persistent config, agents, chats, KB, and auth token
    /// all live inside `state_dir` (ideal for isolated integration tests and custom profiles).
    pub fn new_in_dir(
        sup: Arc<Supervisor>,
        roots: Roots,
        state_dir: &std::path::Path,
    ) -> Arc<AppState> {
        Self::new_with_paths(
            sup,
            roots,
            state_dir.join("kiln.toml"),
            state_dir.join("agents.json"),
            state_dir.join("chats.json"),
            state_dir.join("kb"),
            state_dir.join("token"),
            state_dir.join("swarm_runs.json"),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_paths(
        sup: Arc<Supervisor>,
        roots: Roots,
        config_path: std::path::PathBuf,
        agents_path: std::path::PathBuf,
        chats_path: std::path::PathBuf,
        kb_dir: std::path::PathBuf,
        token_path: std::path::PathBuf,
        swarm_runs_path: std::path::PathBuf,
    ) -> Arc<AppState> {
        #[cfg(not(feature = "studio"))]
        let _ = &swarm_runs_path;
        let registry = Registry::scan(&roots);
        let agents = AgentStore::new(agents_path);
        let kb = KbStore::new(kb_dir);
        let auth_token = security::load_or_create_token(&token_path);
        let client = reqwest::Client::builder()
            .no_proxy() // backends are on localhost; never route through HTTP(S)_PROXY
            .connect_timeout(Duration::from_secs(5))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_nodelay(true)
            .build()
            .expect("http client");
        Arc::new(AppState {
            sup,
            roots,
            registry: RwLock::new(registry),
            registry_scanned_at: RwLock::new(Instant::now()),
            agents,
            kb,
            embed_cache: EmbedCache::default(),
            response_cache: ResponseCache::default(),
            traces: traces::TraceStore::default(),
            batches: batches::BatchManager::default(),
            #[cfg(feature = "studio")]
            swarms: swarm_engine::SwarmManager::new(swarm_runs_path),
            config_path,
            chats_path,
            #[cfg(feature = "studio")]
            pulls: hf_pull::PullManager::default(),
            auth_token,
            client,
            update_cache: version::UpdateCache::default(),
            history: Mutex::new(VecDeque::with_capacity(MAX_HISTORY)),
            started: Instant::now(),
        })
    }

    /// Return a fresh `Registry` snapshot, rescanning disk at most once every 3 seconds unless `force` is set.
    pub async fn registry_snapshot(&self, force: bool) -> Registry {
        if !force {
            let age = self.registry_scanned_at.read().await.elapsed();
            if age < Duration::from_secs(3) {
                return self.registry.read().await.clone();
            }
        }
        let fresh = Registry::scan(&self.roots);
        *self.registry.write().await = fresh.clone();
        *self.registry_scanned_at.write().await = Instant::now();
        fresh
    }

    /// Resolve a model name with custom `[aliases]` and built-in smart virtual tiers
    /// (`auto`, `fast`, `smart`, `code`, `embed`), rescanning disk once on a miss.
    pub async fn resolve_routed(&self, name: &str, req: Option<&Value>) -> Option<RouteMatch> {
        let cfg = self.sup.config_snapshot();
        let budget = self.sup.budget();
        {
            let reg = self.registry.read().await;
            if let Some(rm) = resolve_model_with_routing(name, req, &reg, &cfg, budget) {
                return Some(rm);
            }
        }
        let fresh = self.registry_snapshot(true).await;
        resolve_model_with_routing(name, req, &fresh, &cfg, budget)
    }

    /// Resolve a model name (including aliases and virtual tiers), rescanning the stores once on a miss.
    pub async fn resolve(&self, name: &str) -> Option<Model> {
        self.resolve_routed(name, None).await.map(|r| r.model)
    }

    pub async fn first_servable_model(&self) -> Option<Model> {
        self.registry
            .read()
            .await
            .models
            .values()
            .find(|m| m.servable())
            .cloned()
    }

    pub async fn resolve_model_for_agent(&self, agent: &Agent) -> Option<Model> {
        if !agent.model.trim().is_empty() {
            if let Some(m) = self.resolve(&agent.model).await.filter(|m| m.servable()) {
                return Some(m);
            }
        }
        if let Some(def) = self.sup.config_snapshot().server.default_model {
            if let Some(m) = self.resolve(&def).await.filter(|m| m.servable()) {
                return Some(m);
            }
        }
        self.first_servable_model().await
    }

    /// Resolve either a `gem:<id>` / `agent:<id>` virtual model, a smart tier (`auto`, `fast`,
    /// `smart`, `code`, `embed`), a custom alias, OR a normal GGUF model.
    pub async fn resolve_with_agent(&self, name: &str) -> Option<(Model, Option<Agent>)> {
        self.resolve_with_agent_for_req(name, None)
            .await
            .map(|(m, a, _)| (m, a))
    }

    /// Request-aware resolution returning `(model, optional_gem, optional_route_reason)`.
    pub async fn resolve_with_agent_for_req(
        &self,
        name: &str,
        req: Option<&Value>,
    ) -> Option<(Model, Option<Agent>, Option<String>)> {
        if name.starts_with("gem:") || name.starts_with("agent:") {
            let agent = self.agents.get(name)?;
            let model = self.resolve_model_for_agent(&agent).await?;
            let via = format!("gem:{}", agent.id);
            return Some((model, Some(agent), Some(via)));
        }
        self.resolve_routed(name, req)
            .await
            .map(|r| (r.model, None, r.routed_via))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_request(
        &self,
        model: &str,
        path: &str,
        slot: i64,
        prompt_tokens: u64,
        cached_tokens: u64,
        completion_tokens: u64,
        eval_ms: f64,
        wall_ms: u64,
    ) {
        let tps = if eval_ms > 0.0 {
            completion_tokens as f64 / (eval_ms / 1000.0)
        } else if wall_ms > 0 {
            completion_tokens as f64 / (wall_ms as f64 / 1000.0)
        } else {
            0.0
        };
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut h = self.history.lock().unwrap_or_else(|e| e.into_inner());
        if h.len() >= MAX_HISTORY {
            h.pop_front();
        }
        h.push_back(RequestRecord {
            ts,
            model: model.to_string(),
            path: path.to_string(),
            slot,
            prompt_tokens,
            cached_tokens,
            completion_tokens,
            tps,
            wall_ms,
        });
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    let base = Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/metrics", get(prometheus_metrics))
        // OpenAI-compatible endpoints (R16)
        .route("/v1/models", get(v1_models))
        .route(
            "/v1/chat/completions",
            post(|s, h, b| proxy(s, h, b, "/v1/chat/completions")),
        )
        .route(
            "/v1/completions",
            post(|s, h, b| proxy(s, h, b, "/v1/completions")),
        )
        .route("/v1/embeddings", post(extras::v1_embeddings))
        .route("/v1/rerank", post(extras::v1_rerank))
        .route("/rerank", post(extras::v1_rerank))
        .route("/v1/tokenize", post(extras::v1_tokenize))
        .route("/tokenize", post(extras::v1_tokenize))
        .route("/v1/detokenize", post(extras::v1_detokenize))
        .route("/detokenize", post(extras::v1_detokenize))
        .route("/v1/infill", post(extras::v1_infill))
        .route("/infill", post(extras::v1_infill))
        // Local Voice API (`/v1/audio/speech` & `/v1/audio/transcriptions`)
        .route("/v1/audio/speech", post(audio::v1_audio_speech))
        .route(
            "/v1/audio/transcriptions",
            post(audio::v1_audio_transcriptions),
        )
        // OpenAI-compatible Parallel Batch Runner (`/v1/batches`)
        .route(
            "/v1/batches",
            get(batches::list_batches).post(batches::create_batch),
        )
        .route("/v1/batches/{id}", get(batches::get_batch))
        .route("/v1/batches/{id}/cancel", post(batches::cancel_batch))
        // OpenAI Responses API (`/v1/responses`) & Anthropic Messages API (`/v1/messages`)
        .route("/v1/responses", post(responses::v1_responses))
        .route("/v1/messages", post(anthropic::v1_messages))
        // Ollama-compatible endpoints (R17)
        .route(
            "/api/version",
            get(|| async { Json(json!({"version": VERSION})) }),
        )
        .route("/api/tags", get(ollama::api_tags))
        .route("/api/ps", get(ollama::api_ps))
        .route("/api/show", post(ollama::api_show))
        .route("/api/chat", post(ollama::api_chat))
        .route("/api/generate", post(ollama::api_generate))
        .route("/api/embed", post(|s, j| ollama::api_embed(s, j, false)))
        .route(
            "/api/embeddings",
            post(|s, j| ollama::api_embed(s, j, true)),
        )
        // Core kiln management & telemetry (protected by security_middleware token auth)
        .route("/kiln/status", get(kiln_status))
        .route(
            "/kiln/version",
            get(|| async { Json(version::build_info_json()) }),
        )
        .route("/kiln/update-check", get(version::update_check))
        .route("/kiln/models", get(kiln_models))
        .route("/kiln/metrics", get(kiln_metrics))
        .route("/kiln/cache", get(kiln_cache_list).delete(kiln_cache_clear))
        .route("/kiln/stop", post(kiln_stop))
        .route("/kiln/stop-all", post(kiln_stop_all))
        .route("/kiln/warm", post(kiln_warm))
        .route(
            "/kiln/traces",
            get(traces::list_traces).delete(traces::clear_traces),
        )
        .route("/kiln/traces/{id}", get(traces::get_trace))
        .route("/kiln/audio/capabilities", get(audio::capabilities));

    #[cfg(feature = "studio")]
    let app = base
        // Built-in modular Kiln Studio Web UI (embedded via include_str! in web_assets.rs)
        .merge(web_assets::routes())
        .route("/kiln/system", get(doctor::system_info))
        .route("/kiln/doctor", get(doctor::run_doctor))
        .route("/kiln/doctor/fix", post(doctor::apply_fix))
        .route(
            "/kiln/chats",
            get(agents_api::list_chats).put(agents_api::save_chats),
        )
        .route(
            "/kiln/chats/{id}",
            put(agents_api::upsert_chat).delete(agents_api::delete_chat),
        )
        .route(
            "/kiln/agents",
            get(agents_api::list_agents).post(agents_api::upsert_agent),
        )
        .route(
            "/kiln/agents/enhance",
            post(agents_api::enhance_instructions),
        )
        .route("/kiln/agents/generate", post(agents_api::generate_agent))
        .route(
            "/kiln/agents/{id}",
            get(agents_api::get_agent).delete(agents_api::delete_agent),
        )
        .route("/kiln/agents/{id}/warm", post(agents_api::warm_agent))
        .route("/kiln/tools/execute", post(agents_api::run_tool))
        .route("/kiln/config", get(agents_api::get_config))
        .route("/kiln/config/server", put(agents_api::update_server_config))
        .route("/kiln/config/model", put(agents_api::update_model_config))
        .route("/kiln/config/aliases", put(agents_api::update_aliases))
        .route("/kiln/config/remotes", put(agents_api::update_remotes))
        .route(
            "/kiln/config/mcp-servers",
            put(agents_api::update_mcp_servers),
        )
        .route("/kiln/warm-prefix", post(agents_api::warm_prefix))
        .route("/kiln/benchmark/tune", post(bench_tune::benchmark_tune))
        .route("/kiln/benchmark/draft", post(bench_tune::benchmark_draft))
        // Server-side Persistent Multi-Round Swarm Engine (DAG, Blackboard, Self-Repair, SSE, Steering)
        .route(
            "/kiln/swarm/runs",
            get(swarm_engine::list_swarm_runs).post(swarm_engine::create_swarm_run),
        )
        .route("/kiln/swarm/runs/{id}", get(swarm_engine::get_swarm_run))
        .route(
            "/kiln/swarm/runs/{id}/events",
            get(swarm_engine::stream_swarm_events),
        )
        .route(
            "/kiln/swarm/runs/{id}/steer",
            post(swarm_engine::steer_swarm_run),
        )
        .route(
            "/kiln/swarm/runs/{id}/blackboard",
            post(swarm_engine::post_blackboard_entry),
        )
        .route(
            "/kiln/swarm/runs/{id}/{action}",
            post(swarm_engine::control_swarm_run),
        )
        .route(
            "/kiln/sandbox",
            get(sandbox::list_sandboxes).post(sandbox::create_sandbox),
        )
        .route(
            "/kiln/sandbox/{id}",
            axum::routing::delete(sandbox::delete_sandbox),
        )
        .route("/kiln/sandbox/{id}/files", get(sandbox::list_files))
        .route(
            "/kiln/sandbox/{id}/file",
            get(sandbox::read_file).post(sandbox::write_file),
        )
        .route("/kiln/sandbox/{id}/exec", post(sandbox::exec_command))
        .route("/kiln/sandbox/{id}/verify", post(sandbox::run_verify))
        .route(
            "/kiln/sandbox/{id}/run",
            get(sandbox::get_run_history).post(sandbox::save_run_history),
        )
        .route("/kiln/sandbox/{id}/tool", post(sandbox::dispatch_tool))
        .route("/kiln/sandbox/{id}/preview", get(sandbox::preview_index))
        .route("/kiln/sandbox/{id}/preview/", get(sandbox::preview_index))
        .route(
            "/kiln/sandbox/{id}/preview/{*path}",
            get(sandbox::preview_asset),
        )
        .route("/kiln/hf/search", get(agents_api::hf_search))
        .route("/kiln/hf/files", get(hf_pull::list_repo_files))
        .route("/kiln/hf/pull", post(hf_pull::start_pull))
        .route("/kiln/hf/pulls", get(hf_pull::list_pulls))
        .route(
            "/kiln/hf/pulls/{id}",
            axum::routing::delete(hf_pull::cancel_pull),
        )
        // Native Model Context Protocol (MCP) Streamable HTTP Server
        .route("/mcp", post(mcp::handle_mcp))
        // Local Knowledge Base (BM25 RAG), Live Web Search & Autonomous Deep Research
        .route(
            "/kiln/kb",
            get(rag_api::list_collections).post(rag_api::create_collection),
        )
        .route("/kiln/kb/query", post(rag_api::query_kb))
        .route(
            "/kiln/kb/{id}",
            get(rag_api::get_collection).delete(rag_api::delete_collection),
        )
        .route("/kiln/kb/{id}/docs", post(rag_api::add_doc))
        .route(
            "/kiln/kb/{id}/docs/{doc_id}",
            axum::routing::delete(rag_api::delete_doc),
        )
        .route("/kiln/kb/{id}/url", post(rag_api::ingest_url))
        .route("/kiln/kb/{id}/embed", post(rag_api::embed_collection))
        .route("/kiln/web/search", post(rag_api::web_search_endpoint))
        .route("/kiln/news/search", post(rag_api::news_search_endpoint))
        .route("/kiln/research", post(research::run_deep_research));

    #[cfg(not(feature = "studio"))]
    let app = base;

    app.layer(middleware::from_fn_with_state(
        state.clone(),
        security::security_middleware,
    ))
    .layer(DefaultBodyLimit::max(MAX_BODY))
    .with_state(state)
}

/// Extract a stable client/agent identifier for per-client fairness scheduling across all dialects
/// (`X-Kiln-Client`, `X-Agent-Id`, `X-Session-Id`, OpenAI `user`, or Anthropic `metadata.user_id`).
pub fn extract_client_id(headers: &HeaderMap, req: &Value) -> Option<String> {
    headers
        .get("x-kiln-client")
        .or_else(|| headers.get("x-agent-id"))
        .or_else(|| headers.get("x-session-id"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            req.get("user")
                .or_else(|| req.get("metadata").and_then(|m| m.get("user_id")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
}

/// OpenAI-style error body.
pub fn oai_error(status: StatusCode, kind: &str, msg: impl Into<String>) -> Response {
    let msg = msg.into();
    (
        status,
        Json(json!({"error": {"message": msg, "type": kind, "code": status.as_u16()}})),
    )
        .into_response()
}

/// Extract `(prompt_n, cache_n, eval_n, prompt_ms, eval_ms, draft_acc, draft_tot)` from a llama-server response/chunk.
pub fn extract_timings(v: &Value) -> (u64, u64, u64, f64, f64, u64, u64) {
    let t = v.get("timings");
    let u = v.get("usage");
    let cache_n = t
        .and_then(|x| x.get("cache_n"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let prompt_n = t
        .and_then(|x| x.get("prompt_n"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            u.and_then(|x| x.get("prompt_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .saturating_sub(cache_n)
        });
    let eval_n = t
        .and_then(|x| x.get("predicted_n"))
        .and_then(Value::as_u64)
        .or_else(|| {
            u.and_then(|x| x.get("completion_tokens"))
                .and_then(Value::as_u64)
        })
        .unwrap_or(0);
    let prompt_ms = t
        .and_then(|x| x.get("prompt_ms"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let eval_ms = t
        .and_then(|x| x.get("predicted_ms"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let draft_acc = t
        .and_then(|x| x.get("draft_n_accepted"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let draft_tot = t
        .and_then(|x| x.get("draft_n"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (
        prompt_n, cache_n, eval_n, prompt_ms, eval_ms, draft_acc, draft_tot,
    )
}

async fn v1_models(State(st): State<Arc<AppState>>) -> Json<Value> {
    let fresh = st.registry_snapshot(false).await;
    let cfg = st.sup.config_snapshot();
    let mut seen: HashSet<String> = HashSet::new();
    let mut data: Vec<Value> = fresh
        .models
        .values()
        .filter(|m| m.servable())
        .map(|m| {
            seen.insert(m.name.clone());
            let created = m
                .modified
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            json!({"id": m.name, "object": "model", "created": created, "owned_by": "kiln"})
        })
        .collect();
    // Expose smart routing tiers (`auto`, `fast`, `smart`, `code`, `embed`) and user `[aliases]`.
    if !data.is_empty() {
        for &tier in VIRTUAL_TIERS {
            if seen.insert(tier.to_string()) {
                data.push(
                    json!({"id": tier, "object": "model", "created": 0, "owned_by": "kiln-router"}),
                );
            }
        }
    }
    for alias in cfg.aliases.keys() {
        if seen.insert(alias.clone()) {
            data.push(
                json!({"id": alias, "object": "model", "created": 0, "owned_by": "kiln-alias"}),
            );
        }
    }
    for (worker, rc) in &cfg.remotes {
        for rm in &rc.models {
            let full = format!("remote:{worker}/{rm}");
            if seen.insert(full.clone()) {
                data.push(json!({"id": full, "object": "model", "created": 0, "owned_by": format!("kiln-remote:{worker}")}));
            }
        }
    }
    // Expose Custom Gems as virtual OpenAI models (`gem:<id>`) so any external agent can call them!
    for a in st.agents.list() {
        data.push(json!({"id": format!("gem:{}", a.id), "object": "model", "created": a.updated_at, "owned_by": "kiln-gem"}));
    }
    Json(json!({"object": "list", "data": data}))
}

async fn proxy(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
    path: &'static str,
) -> Response {
    let t0 = Instant::now();
    let mut req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return oai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!("invalid JSON body: {e}"),
            )
        }
    };
    let Some(name) = req.get("model").and_then(Value::as_str).map(String::from) else {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing \"model\"",
        );
    };
    let Some((model, resolved_agent, routed_via)) =
        st.resolve_with_agent_for_req(&name, Some(&req)).await
    else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("model '{name}' not found; see GET /v1/models"),
        );
    };
    if routed_via.is_some() {
        if let Some(obj) = req.as_object_mut() {
            obj.insert("model".into(), json!(model.name));
        }
    }
    #[cfg(feature = "studio")]
    if let Some(agent) = &resolved_agent {
        agents_api::apply_agent_to_openai_req(&mut req, agent, &model.name);
        agents_api::inject_kb_context_for_agent(&st.kb, &mut req, agent);
    }
    #[cfg(not(feature = "studio"))]
    let _ = &resolved_agent;
    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let (prompt_preview, orig_msgs) = traces::summarize_request_prompt(&req);

    // Opt-in deterministic response cache (`server.response_cache = true` or `X-Kiln-Cache: true`).
    let header_cache = headers
        .get("x-kiln-cache")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on"));
    let use_resp_cache =
        !stream && (header_cache || st.sup.config_snapshot().server.response_cache);
    let resp_cache_key = if use_resp_cache {
        ResponseCache::cache_key_for_request(&model.name, &req)
    } else {
        None
    };
    if let Some(ref key) = resp_cache_key {
        if let Some(cached_bytes) = st.response_cache.get(key) {
            let wall_ms = t0.elapsed().as_millis() as u64;
            let resp_prev = serde_json::from_slice::<Value>(&cached_bytes)
                .ok()
                .map(|v| traces::summarize_response_body(&v))
                .unwrap_or_default();
            st.traces.record(
                &model.name,
                mlx_remote::backend_label(model.backend),
                path,
                -1,
                routed_via.clone(),
                Some("response_cache".into()),
                0,
                0,
                0,
                0,
                0,
                0,
                wall_ms,
                prompt_preview,
                resp_prev,
                orig_msgs,
            );
            let mut out = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-kiln-response-cache", "HIT");
            if let Some(ref via) = routed_via {
                out = out
                    .header("x-kiln-routed-model", &model.name)
                    .header("x-kiln-route-via", via);
            }
            return out
                .body(Body::from(cached_bytes))
                .unwrap_or_else(|_| Response::new(Body::empty()));
        }
    }

    // Dispatch non-llama.cpp backends (Ollama native Apple Silicon MLX, Remote LAN workers, HF MLX).
    if model.backend != BackendKind::LlamaCpp {
        return mlx_remote::proxy_external_openai(&st, &model, req, path, routed_via, t0).await;
    }

    let lease = match st.sup.acquire(&model).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(model = %model.name, "{e:#}");
            let status = if model.servable() {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_REQUEST
            };
            return oai_error(status, "server_error", format!("{e:#}"));
        }
    };
    let load_ms = t0.elapsed().as_millis();

    // For chat completions: apply thinking controls (R12) + prefix-aware slot pinning & disk KV cache (R10).
    let mut slot_guard = None;
    let outbound_bytes = if path == "/v1/chat/completions" {
        if let Some(obj) = req.as_object_mut() {
            think::apply_to_openai_body(obj, None);
        }
        let caller_pinned = req.get("id_slot").is_some();
        if !caller_pinned {
            if let Some(plan) = slot_cache::plan_from_chat(&req) {
                let client_id = extract_client_id(&headers, &req);
                let g = lease
                    .router
                    .prepare_for_client(&st.client, &lease.base_url(), &plan, client_id.as_deref())
                    .await;
                if let Some(obj) = req.as_object_mut() {
                    obj.insert("id_slot".into(), json!(g.id_slot));
                    obj.entry("cache_prompt").or_insert(json!(true));
                }
                slot_guard = Some(g);
            }
        }
        match serde_json::to_vec(&req) {
            Ok(v) => Bytes::from(v),
            Err(_) => body,
        }
    } else {
        body
    };

    let mut upstream = st
        .client
        .post(format!("{}{path}", lease.base_url()))
        .header(header::CONTENT_TYPE, "application/json")
        .body(outbound_bytes);
    if let Some(accept) = headers.get(header::ACCEPT) {
        upstream = upstream.header(header::ACCEPT, accept);
    }
    let resp = match upstream.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(model = %model.name, "backend request failed: {e}");
            return oai_error(
                StatusCode::BAD_GATEWAY,
                "server_error",
                format!("backend for {} failed: {e}", model.name),
            );
        }
    };
    let status = resp.status();
    let mut out = Response::builder().status(status.as_u16());
    for h in [header::CONTENT_TYPE, header::CACHE_CONTROL] {
        if let Some(v) = resp.headers().get(&h) {
            out = out.header(h, v.as_bytes());
        }
    }
    if let Some(ref via) = routed_via {
        out = out
            .header("x-kiln-routed-model", &model.name)
            .header("x-kiln-route-via", via);
    }

    let slot_id = slot_guard.as_ref().map(|g| g.id_slot as i64).unwrap_or(-1);

    // Non-streaming: read body once to record exact timings/cache telemetry, then return untouched.
    if !stream {
        let bytes = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                return oai_error(
                    StatusCode::BAD_GATEWAY,
                    "server_error",
                    format!("backend read failed: {e}"),
                )
            }
        };
        if status.is_success() && path != "/v1/embeddings" {
            if let Some(ref key) = resp_cache_key {
                st.response_cache.put(key.clone(), bytes.to_vec());
            }
            if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                let (pn, cn, en, pms, ems, da, dt) = extract_timings(&v);
                lease.router.telemetry.record(pn, cn, en, ems, da, dt);
                let wall_ms = t0.elapsed().as_millis() as u64;
                st.record_request(&model.name, path, slot_id, pn, cn, en, ems, wall_ms);
                st.traces.record(
                    &model.name,
                    "llama_cpp",
                    path,
                    slot_id,
                    routed_via.clone(),
                    None,
                    pn,
                    cn,
                    en,
                    load_ms as u64,
                    pms as u64,
                    ems as u64,
                    wall_ms,
                    prompt_preview,
                    traces::summarize_response_body(&v),
                    orig_msgs,
                );
                let tps = if ems > 0.0 {
                    en as f64 / (ems / 1000.0)
                } else {
                    0.0
                };
                tracing::info!(
                    target: "kiln::request",
                    model = %model.name,
                    path,
                    slot = slot_id,
                    status = status.as_u16(),
                    load_ms,
                    prompt = pn,
                    cached = cn,
                    gen = en,
                    tps = format!("{tps:.1}"),
                    draft = format!("{da}/{dt}"),
                    "request"
                );
            }
        }
        drop(slot_guard);
        drop(lease);
        if resp_cache_key.is_some() {
            out = out.header("x-kiln-response-cache", "MISS");
        }
        return out.body(Body::from(bytes)).unwrap_or_else(|e| {
            oai_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                e.to_string(),
            )
        });
    }

    // Streaming: forward chunk by chunk immediately (N2, zero buffering), while keeping Lease & SlotGuard
    // alive until stream end and capturing final timings + trace preview when present.
    tracing::info!(
        target: "kiln::request",
        model = %model.name,
        path,
        stream = true,
        slot = slot_id,
        status = status.as_u16(),
        load_ms,
        ttfb_ms = t0.elapsed().as_millis() as u64,
        "request"
    );
    let model_name = model.name.clone();
    let telemetry = lease.router.telemetry.clone();
    let st_rec = st.clone();
    let routed_trace = routed_via.clone();
    let mut streamed_text = String::new();
    let body_stream = resp.bytes_stream().map(move |chunk| {
        let _held_lease = &lease;
        let _held_slot = &slot_guard;
        match chunk {
            Ok(b) => {
                let s = String::from_utf8_lossy(&b);
                if streamed_text.len() < 4096 || b.windows(9).any(|w| w == b"\"timings\"") {
                    for line in s.lines() {
                        if let Some(data) = line.trim().strip_prefix("data:").map(str::trim) {
                            if let Ok(v) = serde_json::from_str::<Value>(data) {
                                if streamed_text.len() < 4096 {
                                    if let Some(delta) = v
                                        .pointer("/choices/0/delta/content")
                                        .and_then(Value::as_str)
                                    {
                                        streamed_text.push_str(delta);
                                    }
                                }
                                if v.get("timings").is_some() {
                                    let (pn, cn, en, pms, ems, da, dt) = extract_timings(&v);
                                    telemetry.record(pn, cn, en, ems, da, dt);
                                    let wall_ms = t0.elapsed().as_millis() as u64;
                                    st_rec.record_request(
                                        &model_name,
                                        path,
                                        slot_id,
                                        pn,
                                        cn,
                                        en,
                                        ems,
                                        wall_ms,
                                    );
                                    st_rec.traces.record(
                                        &model_name,
                                        "llama_cpp",
                                        path,
                                        slot_id,
                                        routed_trace.clone(),
                                        None,
                                        pn,
                                        cn,
                                        en,
                                        load_ms as u64,
                                        pms as u64,
                                        ems as u64,
                                        wall_ms,
                                        prompt_preview.clone(),
                                        streamed_text.clone(),
                                        orig_msgs.clone(),
                                    );
                                }
                            }
                        }
                    }
                }
                Ok(b)
            }
            Err(e) => {
                tracing::warn!(model = %model_name, "backend stream error: {e}");
                Err(std::io::Error::other(e))
            }
        }
    });
    out.body(Body::from_stream(body_stream))
        .unwrap_or_else(|e| {
            oai_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                e.to_string(),
            )
        })
}

fn detect_power_status() -> Value {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("pmset")
            .args(["-g", "batt"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let on_battery = text.contains("Battery Power");
            let pct = text.split('%').next().and_then(|before| {
                before
                    .rsplit(|c: char| !c.is_ascii_digit())
                    .next()
                    .and_then(|n| n.parse::<u32>().ok())
            });
            return json!({ "on_battery": on_battery, "battery_pct": pct });
        }
    }
    json!({ "on_battery": false, "battery_pct": null })
}

async fn kiln_status(State(st): State<Arc<AppState>>) -> Json<Value> {
    let backends = st.sup.status().await;
    let reg = st.registry.read().await;
    let cfg = st.sup.config_snapshot();
    let servable = reg.models.values().filter(|m| m.servable()).count();
    let rss_total: u64 = backends.iter().filter_map(|b| b.rss_bytes).sum();
    #[cfg(feature = "studio")]
    let active_swarms = st.swarms.active_summaries();
    #[cfg(not(feature = "studio"))]
    let active_swarms: Vec<Value> = Vec::new();
    Json(json!({
        "version": VERSION,
        "commit": version::COMMIT,
        "built_at": version::built_at(),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "repo": version::REPO,
        "releases_url": version::RELEASES_URL,
        "default_model": cfg.server.default_model,
        "aliases": cfg.aliases,
        "remotes": cfg.remotes.keys().collect::<Vec<_>>(),
        "mcp_servers": cfg.mcp_servers.keys().collect::<Vec<_>>(),
        "embed_cache": st.embed_cache.snapshot(),
        "response_cache": st.response_cache.snapshot(),
        "response_cache_enabled": cfg.server.response_cache,
        "power": detect_power_status(),
        "uptime_secs": st.started.elapsed().as_secs(),
        "llama_server": st.sup.llama,
        "memory_budget_bytes": st.sup.budget(),
        "memory_estimated_bytes": backends.iter().map(|b| b.profile.est_bytes).sum::<u64>(),
        "memory_rss_bytes": rss_total,
        "models_servable": servable,
        "models_total": reg.models.len(),
        "loaded": backends,
        "recovery": st.sup.recovery_states(),
        "active_swarms": active_swarms,
        "time": SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
    }))
}

async fn kiln_models(State(st): State<Arc<AppState>>) -> Json<Value> {
    let fresh = st.registry_snapshot(true).await;
    let loaded_names: HashSet<String> =
        st.sup.status().await.into_iter().map(|b| b.model).collect();
    // Parse GGUF headers once per model so we can also auto-detect tokenizer-compatible
    // smaller draft models for speculative decoding (`compatible_drafts`).
    let metas: Vec<(&Model, Option<gguf::Metadata>)> = fresh
        .models
        .values()
        .map(|m| {
            let meta = m.path.as_deref().and_then(|p| gguf::read_metadata(p).ok());
            (m, meta)
        })
        .collect();
    let models: Vec<Value> = metas
        .iter()
        .map(|(m, meta)| {
            let mut compatible_drafts: Vec<(u64, String)> = vec![];
            if let Some(target_meta) = meta.as_ref() {
                if m.servable() && !target_meta.is_embedding() && !target_meta.is_reranker() {
                    for (cand, cand_meta) in &metas {
                        if cand.name == m.name || !cand.servable() {
                            continue;
                        }
                        // Require candidate to be substantially smaller (<= 45% of target size)
                        // and share the exact GGUF tokenizer + architecture family.
                        if cand.size > 0
                            && cand.size <= (m.size * 45) / 100
                            && cand_meta
                                .as_ref()
                                .is_some_and(|cm| cm.is_draft_compatible_with(target_meta))
                        {
                            compatible_drafts.push((cand.size, cand.name.clone()));
                        }
                    }
                }
            }
            compatible_drafts.sort_by_key(|(sz, _)| *sz);
            let drafts: Vec<String> = compatible_drafts.into_iter().map(|(_, n)| n).collect();
            json!({
                "name": m.name,
                "source": m.source,
                "backend": m.backend,
                "size": m.size,
                "servable": m.servable(),
                "loaded": loaded_names.contains(&m.name),
                "unservable": m.unservable,
                "arch": meta.as_ref().and_then(|g| g.architecture()).or(match m.backend {
                    BackendKind::OllamaMlx => Some("mlx"),
                    BackendKind::MlxLm => Some("mlx-hf"),
                    BackendKind::Remote => Some("remote"),
                    BackendKind::LlamaCpp => None,
                }),
                "quant": meta.as_ref().and_then(|g| g.quantization_label()),
                "context_length": meta.as_ref().and_then(|g| g.context_length()),
                "supports_thinking": meta.as_ref().is_some_and(|g| g.supports_thinking()),
                "is_moe": meta.as_ref().is_some_and(|g| g.expert_count().unwrap_or(0) > 0),
                "is_embedding": meta.as_ref().is_some_and(|g| g.is_embedding()),
                "is_reranker": meta.as_ref().is_some_and(|g| g.is_reranker()),
                "compatible_drafts": drafts,
            })
        })
        .collect();
    Json(json!({"models": models}))
}

async fn kiln_metrics(State(st): State<Arc<AppState>>) -> Json<Value> {
    let reqs: Vec<RequestRecord> = st
        .history
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect();
    Json(json!({"requests": reqs}))
}

/// `GET /metrics` — Prometheus text exposition format (`text/plain; version=0.0.4`).
async fn prometheus_metrics(State(st): State<Arc<AppState>>) -> Response {
    let backends = st.sup.status().await;
    let rss_total: u64 = backends.iter().filter_map(|b| b.rss_bytes).sum();
    let mut out = String::with_capacity(1024);
    out.push_str(
        "# HELP kiln_up Whether Kiln server is running.\n# TYPE kiln_up gauge\nkiln_up 1\n",
    );
    out.push_str(&format!(
        "# HELP kiln_uptime_seconds Server uptime in seconds.\n# TYPE kiln_uptime_seconds counter\nkiln_uptime_seconds {}\n",
        st.started.elapsed().as_secs()
    ));
    out.push_str(&format!(
        "# HELP kiln_loaded_models Number of currently loaded model backends.\n# TYPE kiln_loaded_models gauge\nkiln_loaded_models {}\n",
        backends.len()
    ));
    out.push_str(&format!(
        "# HELP kiln_memory_rss_bytes Total resident memory of loaded backends.\n# TYPE kiln_memory_rss_bytes gauge\nkiln_memory_rss_bytes {}\n",
        rss_total
    ));
    out.push_str(&format!(
        "# HELP kiln_memory_budget_bytes Configured memory budget in bytes.\n# TYPE kiln_memory_budget_bytes gauge\nkiln_memory_budget_bytes {}\n",
        st.sup.budget()
    ));
    let ec = st.embed_cache.snapshot();
    let rc = st.response_cache.snapshot();
    out.push_str(&format!(
        "kiln_embed_cache_entries {}\n\
         kiln_embed_cache_hits_total {}\n\
         kiln_embed_cache_misses_total {}\n\
         kiln_response_cache_entries {}\n\
         kiln_response_cache_hits_total {}\n\
         kiln_response_cache_misses_total {}\n",
        ec.entries, ec.hits, ec.misses, rc.entries, rc.hits, rc.misses
    ));
    for b in &backends {
        let lbl = b.model.replace('\\', "\\\\").replace('"', "\\\"");
        let hst = b.health_state.replace('"', "");
        out.push_str(&format!(
            "kiln_model_prompt_tokens_total{{model=\"{lbl}\"}} {}\n\
             kiln_model_cached_tokens_total{{model=\"{lbl}\"}} {}\n\
             kiln_model_completion_tokens_total{{model=\"{lbl}\"}} {}\n\
             kiln_model_cache_hit_ratio{{model=\"{lbl}\"}} {:.4}\n\
             kiln_model_avg_decode_tps{{model=\"{lbl}\"}} {:.2}\n\
             kiln_model_inflight_requests{{model=\"{lbl}\"}} {}\n\
             kiln_model_queued_waiters{{model=\"{lbl}\"}} {}\n\
             kiln_model_restarts_total{{model=\"{lbl}\"}} {}\n\
             kiln_model_slot_session_hits_total{{model=\"{lbl}\"}} {}\n\
             kiln_model_radix_prefix_hits_total{{model=\"{lbl}\"}} {}\n\
             kiln_model_disk_cache_hits_total{{model=\"{lbl}\"}} {}\n\
             kiln_model_health_state{{model=\"{lbl}\",state=\"{hst}\"}} 1\n",
            b.telemetry.prompt_tokens,
            b.telemetry.cached_tokens,
            b.telemetry.completion_tokens,
            b.telemetry.cache_hit_rate,
            b.telemetry.avg_decode_tps,
            b.inflight,
            b.queued_waiters,
            b.restarts,
            b.telemetry.slot_session_hits,
            b.telemetry.radix_prefix_hits,
            b.telemetry.disk_cache_hits,
        ));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )
        .body(Body::from(out))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

async fn kiln_cache_list(State(st): State<Arc<AppState>>) -> Json<Value> {
    let root = st.sup.cache_dir().join("slots");
    let files = slot_cache::list_disk_cache(&root);
    let total_bytes: u64 = files.iter().map(|f| f.bytes).sum();
    Json(json!({"files": files, "total_bytes": total_bytes}))
}

async fn kiln_cache_clear(State(st): State<Arc<AppState>>) -> Json<Value> {
    let root = st.sup.cache_dir().join("slots");
    let (removed, bytes_freed) = slot_cache::clear_disk_cache(&root);
    Json(json!({"removed": removed, "bytes_freed": bytes_freed}))
}

async fn kiln_stop_all(State(st): State<Arc<AppState>>) -> Json<Value> {
    let loaded = st.sup.status().await;
    let names: Vec<String> = loaded.into_iter().map(|b| b.model).collect();
    for m in &names {
        st.sup.stop(m).await;
    }
    Json(json!({ "stopped": names }))
}

async fn kiln_stop(State(st): State<Arc<AppState>>, Json(req): Json<Value>) -> Response {
    let Some(name) = req.get("model").and_then(Value::as_str) else {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing \"model\"",
        );
    };
    let name = st
        .resolve(name)
        .await
        .map(|m| m.name)
        .unwrap_or_else(|| name.to_string());
    let stopped = st.sup.stop(&name).await;
    Json(json!({"model": name, "stopped": stopped})).into_response()
}

/// `POST /kiln/warm` — pre-warm model weights into OS page cache and (by default) start the backend.
async fn kiln_warm(State(st): State<Arc<AppState>>, Json(req): Json<Value>) -> Response {
    let Some(name) = req.get("model").and_then(Value::as_str) else {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing \"model\"",
        );
    };
    let Some(model) = st.resolve(name).await else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("model '{name}' not found"),
        );
    };
    if let Some(reason) = &model.unservable {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!("not servable: {reason}"),
        );
    }
    let prefetch_os = req.get("prefetch").and_then(Value::as_bool).unwrap_or(true);
    let load = req.get("load").and_then(Value::as_bool).unwrap_or(true);

    let mut prefetch_ms = 0u64;
    let mut prefetch_gbps = 0.0f64;
    if prefetch_os {
        if let Some(p) = model.path.clone() {
            if let Ok(Ok(stats)) =
                tokio::task::spawn_blocking(move || prefetch::warm_file(&p, 4)).await
            {
                prefetch_ms = stats.elapsed.as_millis() as u64;
                prefetch_gbps = stats.gb_per_sec();
            }
        }
    }
    let mut load_ms = 0u64;
    if load {
        let t0 = Instant::now();
        if let Err(e) = st.sup.acquire(&model).await {
            return oai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                format!("{e:#}"),
            );
        }
        load_ms = t0.elapsed().as_millis() as u64;
    }
    Json(json!({
        "model": model.name,
        "prefetched": prefetch_os,
        "prefetch_ms": prefetch_ms,
        "prefetch_gbps": prefetch_gbps,
        "loaded": load,
        "load_ms": load_ms,
    }))
    .into_response()
}
