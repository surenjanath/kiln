//! Server-side Multi-Round Autonomous Swarm Engine (`v0.18.0`):
//! 1. **Multi-Round Iterative Replan & Self-Repair Loop**: `Plan -> DAG Waves -> Verify -> Critique -> Replan`
//!    up to `max_rounds` (1..=5), stopping automatically once all verifiable assertions pass.
//! 2. **Shared Blackboard & Dependency DAG**: workers post/read structured findings (`FACT`, `DECISION`,
//!    `SCHEMA`, `BLOCKER`, `USER`) and execute in topological waves (`depends_on`).
//! 3. **Machine-Checkable Goal Criteria + Stuck Detection**: tracks repeated identical failing tool calls
//!    and unchanged failure fingerprints across rounds, halting cleanly as `stuck` / `waiting_approval`
//!    instead of spinning infinitely.
//! 4. **Human-in-the-Loop Checkpoints & Mid-Run Steering**: live `steer`, `pause`, `resume`, `approve`,
//!    and `cancel` controls plus `request_human_input` worker tool.
//! 5. **Server-Side Persistence & Real-Time SSE**: runs survive browser reloads, persist atomically to
//!    `swarm_runs.json`, and stream live progress over `GET /kiln/swarm/runs/{id}/events`.
//! 6. **Scoped External MCP Tool Connectors**: invokes explicitly authorized `[mcp_servers.<name>]`
//!    tools while keeping the code sandbox strictly network-isolated.

use crate::sandbox;
use crate::{extract_timings, oai_error, AppState};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::stream::{self, Stream, StreamExt};
use kiln_core::{slot_cache, BackendKind, McpConnectorConfig};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, Notify};

const MAX_PERSISTED_RUNS: usize = 24;
const MAX_EVENTS_PER_RUN: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalCriterion {
    pub id: String,
    pub description: String,
    pub status: String, // "pending" | "passed" | "failed"
    pub evidence: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlackboardEntry {
    pub id: u64,
    pub ts: u64,
    pub round: u32,
    pub author: String,
    /// `"fact"` | `"decision"` | `"schema"` | `"blocker"` | `"critique"` | `"user"`
    pub kind: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteeringNote {
    pub ts: u64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmWorkerSpec {
    pub id: usize,
    pub role: String,
    #[serde(default)]
    pub owned_files: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<usize>,
    pub subtask: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmWorkerState {
    pub id: usize,
    pub round: u32,
    pub wave: usize,
    pub role: String,
    pub owned_files: Vec<String>,
    pub depends_on: Vec<usize>,
    pub subtask: String,
    /// `"idle"` | `"running"` | `"done"` | `"error"` | `"stuck"`
    pub status: String,
    pub output: String,
    pub cmds_run: usize,
    pub files_written: usize,
    pub tokens: u64,
    pub cache_pct: f64,
    pub tps: f64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundVerifySummary {
    pub round: u32,
    pub passed: usize,
    pub failed: usize,
    pub ok: bool,
    pub fingerprint: String,
    pub checks: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmEvent {
    pub ts: u64,
    pub kind: String,
    pub round: u32,
    pub message: String,
    #[serde(default)]
    pub data: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmRun {
    pub id: String,
    pub task: String,
    pub orch_model: String,
    pub worker_model: String,
    pub max_workers: usize,
    pub max_rounds: u32,
    pub depth: usize,
    pub sandbox_enabled: bool,
    pub synthesize: bool,
    pub require_checkpoint_approval: bool,
    pub created_at: u64,
    pub updated_at: u64,
    pub elapsed_ms: u64,
    /// `"planning"` | `"running"` | `"verifying"` | `"waiting_approval"` | `"paused"` | `"synthesizing"` | `"completed"` | `"stuck"` | `"cancelled"` | `"failed"`
    pub status: String,
    pub phase: String,
    pub round: u32,
    pub contract: String,
    pub sandbox_id: Option<String>,
    pub sandbox_path: Option<String>,
    pub sandbox_preview_url: Option<String>,
    pub criteria: Vec<GoalCriterion>,
    pub waves: Vec<Vec<usize>>,
    pub workers: Vec<SwarmWorkerState>,
    pub blackboard: Vec<BlackboardEntry>,
    pub steering_notes: Vec<SteeringNote>,
    pub verify_history: Vec<RoundVerifySummary>,
    pub pending_question: Option<String>,
    pub stuck_reason: Option<String>,
    pub final_markdown: String,
    pub total_tokens: u64,
    pub total_cmds: usize,
    pub events: Vec<SwarmEvent>,
}

struct RunControl {
    cancel: AtomicBool,
    paused: AtomicBool,
    approved: AtomicBool,
    notify: Notify,
    tx: broadcast::Sender<SwarmEvent>,
}

impl RunControl {
    fn new() -> Arc<Self> {
        let (tx, _) = broadcast::channel(128);
        Arc::new(Self {
            cancel: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            approved: AtomicBool::new(false),
            notify: Notify::new(),
            tx,
        })
    }
}

pub struct SwarmManager {
    path: PathBuf,
    runs: Mutex<HashMap<String, SwarmRun>>,
    controls: Mutex<HashMap<String, Arc<RunControl>>>,
}

impl SwarmManager {
    pub fn new(path: PathBuf) -> Self {
        let mut loaded: HashMap<String, SwarmRun> = HashMap::new();
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(vec) = serde_json::from_str::<Vec<SwarmRun>>(&raw) {
                for mut r in vec {
                    // Runs that were mid-flight when a prior process exited become paused/interrupted.
                    if matches!(
                        r.status.as_str(),
                        "planning" | "running" | "verifying" | "synthesizing"
                    ) {
                        r.status = "cancelled".into();
                        r.stuck_reason =
                            Some("Interrupted when previous Kiln process restarted".into());
                    }
                    loaded.insert(r.id.clone(), r);
                }
            }
        }
        Self {
            path,
            runs: Mutex::new(loaded),
            controls: Mutex::new(HashMap::new()),
        }
    }

    fn persist_locked(path: &std::path::Path, map: &HashMap<String, SwarmRun>) {
        if let Some(p) = path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        let mut all: Vec<&SwarmRun> = map.values().collect();
        all.sort_by_key(|r| std::cmp::Reverse(r.created_at));
        all.truncate(MAX_PERSISTED_RUNS);
        if let Ok(text) = serde_json::to_string(&all) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, text.as_bytes()).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    pub fn list(&self) -> Vec<SwarmRun> {
        let mut out: Vec<SwarmRun> = self
            .runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        out.sort_by_key(|r| std::cmp::Reverse(r.created_at));
        out
    }

    pub fn active_summaries(&self) -> Vec<Value> {
        self.list()
            .into_iter()
            .filter(|r| {
                matches!(
                    r.status.as_str(),
                    "planning"
                        | "running"
                        | "verifying"
                        | "waiting_approval"
                        | "paused"
                        | "synthesizing"
                )
            })
            .map(|r| {
                json!({
                    "id": r.id,
                    "status": r.status,
                    "phase": r.phase,
                    "round": r.round,
                    "max_rounds": r.max_rounds,
                    "workers": r.workers.len(),
                    "blackboard": r.blackboard.len(),
                    "task": r.task.chars().take(60).collect::<String>(),
                })
            })
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<SwarmRun> {
        self.runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    fn update<F: FnOnce(&mut SwarmRun)>(&self, id: &str, f: F) {
        let mut map = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(run) = map.get_mut(id) {
            f(run);
            run.updated_at = now_secs();
            Self::persist_locked(&self.path, &map);
        }
    }

    fn emit(&self, id: &str, kind: &str, round: u32, message: impl Into<String>, data: Value) {
        let ev = SwarmEvent {
            ts: now_secs(),
            kind: kind.to_string(),
            round,
            message: message.into(),
            data,
        };
        {
            let mut map = self.runs.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(run) = map.get_mut(id) {
                run.events.push(ev.clone());
                if run.events.len() > MAX_EVENTS_PER_RUN {
                    let drop_n = run.events.len() - MAX_EVENTS_PER_RUN;
                    run.events.drain(..drop_n);
                }
                run.updated_at = ev.ts;
                Self::persist_locked(&self.path, &map);
            }
        }
        if let Some(ctrl) = self
            .controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
        {
            let _ = ctrl.tx.send(ev);
        }
    }

    fn add_blackboard(&self, id: &str, round: u32, author: &str, kind: &str, content: String) {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut entry_out = None;
        self.update(id, |run| {
            let next_id = run.blackboard.last().map_or(1, |b| b.id + 1);
            let e = BlackboardEntry {
                id: next_id,
                ts: now_secs(),
                round,
                author: author.to_string(),
                kind: kind.to_string(),
                content: trimmed.chars().take(1800).collect(),
            };
            entry_out = Some(e.clone());
            run.blackboard.push(e);
        });
        if let Some(e) = entry_out {
            self.emit(
                id,
                "blackboard",
                round,
                format!("[{}] {}: {}", e.kind.to_uppercase(), e.author, e.content),
                json!(e),
            );
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Topologically group workers into parallel dependency waves (`depends_on`), breaking any cycles
/// cleanly so the Swarm can never deadlock.
pub fn schedule_dag_waves(specs: &[SwarmWorkerSpec]) -> Vec<Vec<usize>> {
    let n = specs.len();
    if n == 0 {
        return vec![];
    }
    let mut done = HashSet::new();
    let mut waves: Vec<Vec<usize>> = Vec::new();
    while done.len() < n {
        let mut wave: Vec<usize> = (0..n)
            .filter(|i| {
                !done.contains(i)
                    && specs[*i]
                        .depends_on
                        .iter()
                        .all(|d| *d >= n || *d == *i || done.contains(d))
            })
            .collect();
        if wave.is_empty() {
            // Cycle detected — schedule all remaining workers together so execution never deadlocks.
            wave = (0..n).filter(|i| !done.contains(i)).collect();
        }
        for &i in &wave {
            done.insert(i);
        }
        waves.push(wave);
    }
    waves
}

/// Parse Orchestrator JSON plan containing `contract`, `criteria`, and `workers` (with optional `depends_on`).
pub fn parse_orchestrator_plan(
    raw: &str,
    task: &str,
    max_w: usize,
    sandbox_on: bool,
) -> (String, Vec<GoalCriterion>, Vec<SwarmWorkerSpec>) {
    let extract_obj = |s: &str| -> Option<Value> {
        let start = s.find('{')?;
        let end = s.rfind('}')?;
        (end > start)
            .then(|| serde_json::from_str::<Value>(&s[start..=end]).ok())
            .flatten()
    };

    if let Some(v) = extract_obj(raw) {
        if let Some(arr) = v.get("workers").and_then(Value::as_array) {
            if !arr.is_empty() {
                let contract = v
                    .get("contract")
                    .or_else(|| v.get("architecture"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let criteria: Vec<GoalCriterion> = v
                    .get("criteria")
                    .and_then(Value::as_array)
                    .map(|cs| {
                        cs.iter()
                            .enumerate()
                            .filter_map(|(i, c)| {
                                let desc = c
                                    .as_str()
                                    .or_else(|| c.get("description").and_then(Value::as_str))?
                                    .trim();
                                (!desc.is_empty()).then(|| GoalCriterion {
                                    id: format!("c{}", i + 1),
                                    description: desc.to_string(),
                                    status: "pending".into(),
                                    evidence: String::new(),
                                })
                            })
                            .take(8)
                            .collect()
                    })
                    .unwrap_or_default();
                let workers: Vec<SwarmWorkerSpec> = arr
                    .iter()
                    .take(max_w)
                    .enumerate()
                    .map(|(idx, item)| {
                        let role = item
                            .get("role")
                            .or_else(|| item.get("title"))
                            .and_then(Value::as_str)
                            .unwrap_or("Specialist")
                            .chars()
                            .take(38)
                            .collect();
                        let owned_files = item
                            .get("owned_files")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .map(String::from)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let depends_on = item
                            .get("depends_on")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_u64)
                                    .map(|x| x as usize)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let subtask = item
                            .get("subtask")
                            .or_else(|| item.get("task"))
                            .and_then(Value::as_str)
                            .unwrap_or(task)
                            .to_string();
                        SwarmWorkerSpec {
                            id: idx,
                            role,
                            owned_files,
                            depends_on,
                            subtask,
                        }
                    })
                    .collect();
                let criteria = if criteria.is_empty() {
                    default_criteria(sandbox_on)
                } else {
                    criteria
                };
                return (contract, criteria, workers);
            }
        }
    }

    // Fallback structured plan if the model didn't return valid JSON.
    let roles: Vec<(&str, Vec<usize>, String)> = if sandbox_on {
        vec![
            (
                "Discovery & Design",
                vec![],
                format!("Inspect workspace, design interfaces, and post key facts to the blackboard for: {task}"),
            ),
            (
                "Core Implementation",
                vec![0],
                format!("Implement the main code/script cleanly in the sandbox using blackboard facts for: {task}"),
            ),
            (
                "Tests & Edge Cases",
                vec![1],
                format!("Write automated tests verifying edge cases and run verification for: {task}"),
            ),
            (
                "Verification Lead",
                vec![1, 2],
                format!("Run verify_sandbox and confirm every goal criterion passes for: {task}"),
            ),
        ]
    } else {
        vec![
            (
                "Research Analyst",
                vec![],
                format!("Analyze core concepts and post key facts to the blackboard for: {task}"),
            ),
            (
                "Architect",
                vec![0],
                format!("Design a concrete architecture and solution for: {task}"),
            ),
            (
                "Edge-Case Reviewer",
                vec![1],
                format!("Identify risks, failure modes, and improvements for: {task}"),
            ),
            (
                "Verification Lead",
                vec![1, 2],
                format!("Check completeness against all requirements for: {task}"),
            ),
        ]
    };
    let workers = roles
        .into_iter()
        .take(max_w)
        .enumerate()
        .map(|(id, (role, depends_on, subtask))| SwarmWorkerSpec {
            id,
            role: role.into(),
            owned_files: vec![],
            depends_on: depends_on.into_iter().filter(|&d| d < max_w).collect(),
            subtask,
        })
        .collect();
    (
        format!("Iterative DAG plan for: {task}"),
        default_criteria(sandbox_on),
        workers,
    )
}

fn default_criteria(sandbox_on: bool) -> Vec<GoalCriterion> {
    if sandbox_on {
        vec![
            GoalCriterion {
                id: "c1".into(),
                description: "All generated source files pass syntax & static validation".into(),
                status: "pending".into(),
                evidence: String::new(),
            },
            GoalCriterion {
                id: "c2".into(),
                description: "Automated sandbox verification & unit tests pass with 0 failures"
                    .into(),
                status: "pending".into(),
                evidence: String::new(),
            },
        ]
    } else {
        vec![GoalCriterion {
            id: "c1".into(),
            description: "All worker findings are consistent and directly answer the user goal"
                .into(),
            status: "pending".into(),
            evidence: String::new(),
        }]
    }
}

/// Normalize a verification report into a compact failure fingerprint for stuck-loop detection.
pub fn verify_failure_fingerprint(verify: &Value) -> (usize, usize, String) {
    let checks = verify
        .get("checks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let passed = checks
        .iter()
        .filter(|c| c.get("ok").and_then(Value::as_bool) == Some(true))
        .count();
    let failed_parts: Vec<String> = checks
        .iter()
        .filter(|c| c.get("ok").and_then(Value::as_bool) != Some(true))
        .map(|c| {
            format!(
                "{}:{}",
                c.get("name").and_then(Value::as_str).unwrap_or(""),
                c.get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(120)
                    .collect::<String>()
            )
        })
        .collect();
    let failed = failed_parts.len();
    let fp = failed_parts.join(" | ");
    (passed, failed, fp)
}

#[derive(Debug, Deserialize)]
pub struct CreateSwarmRunReq {
    pub task: String,
    pub orch_model: String,
    #[serde(default)]
    pub worker_model: Option<String>,
    #[serde(default)]
    pub max_workers: Option<usize>,
    #[serde(default)]
    pub max_rounds: Option<u32>,
    #[serde(default)]
    pub depth: Option<usize>,
    #[serde(default = "default_true")]
    pub sandbox_enabled: bool,
    #[serde(default = "default_true")]
    pub synthesize: bool,
    #[serde(default)]
    pub require_checkpoint_approval: bool,
}

fn default_true() -> bool {
    true
}

/// `POST /kiln/swarm/runs` — launch a persistent, multi-round server-side Swarm run.
pub async fn create_swarm_run(
    State(st): State<Arc<AppState>>,
    Json(req): Json<CreateSwarmRunReq>,
) -> Response {
    let task = req.task.trim().to_string();
    if task.is_empty() {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "task cannot be empty",
        );
    }
    let Some(orch_route) = st.resolve_routed(&req.orch_model, None).await else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("orchestrator model '{}' not found", req.orch_model),
        );
    };
    let worker_req = req
        .worker_model
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&req.orch_model);
    let worker_name = st
        .resolve_routed(worker_req, None)
        .await
        .map(|r| r.model.name)
        .unwrap_or_else(|| orch_route.model.name.clone());

    let max_workers = req.max_workers.unwrap_or(4).clamp(1, 4);
    let max_rounds = req.max_rounds.unwrap_or(3).clamp(1, 5);
    let depth = req.depth.unwrap_or(6).clamp(2, 12);

    let (sandbox_id, sandbox_path, sandbox_preview_url) = if req.sandbox_enabled {
        match sandbox::create_sandbox_dir(&st, &task) {
            Ok((sid, root, _env)) => (
                Some(sid.clone()),
                Some(root.to_string_lossy().into_owned()),
                Some(format!("/kiln/sandbox/{sid}/preview/")),
            ),
            Err(e) => return oai_error(StatusCode::INTERNAL_SERVER_ERROR, "sandbox_error", e),
        }
    } else {
        (None, None, None)
    };

    let ts = now_secs();
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_millis());
    let id = format!("swarm-{ts:x}-{ms:03x}");
    let run = SwarmRun {
        id: id.clone(),
        task,
        orch_model: orch_route.model.name,
        worker_model: worker_name,
        max_workers,
        max_rounds,
        depth,
        sandbox_enabled: req.sandbox_enabled,
        synthesize: req.synthesize,
        require_checkpoint_approval: req.require_checkpoint_approval,
        created_at: ts,
        updated_at: ts,
        elapsed_ms: 0,
        status: "planning".into(),
        phase: "planning".into(),
        round: 1,
        contract: String::new(),
        sandbox_id,
        sandbox_path,
        sandbox_preview_url,
        criteria: vec![],
        waves: vec![],
        workers: vec![],
        blackboard: vec![],
        steering_notes: vec![],
        verify_history: vec![],
        pending_question: None,
        stuck_reason: None,
        final_markdown: String::new(),
        total_tokens: 0,
        total_cmds: 0,
        events: vec![],
    };

    let ctrl = RunControl::new();
    {
        let mut map = st.swarms.runs.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(id.clone(), run.clone());
        SwarmManager::persist_locked(&st.swarms.path, &map);
    }
    st.swarms
        .controls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.clone(), ctrl.clone());

    let st_bg = st.clone();
    let id_bg = id.clone();
    tokio::spawn(async move {
        execute_swarm_run(st_bg, id_bg, ctrl).await;
    });

    (StatusCode::ACCEPTED, Json(json!(run))).into_response()
}

/// Core multi-round server-side Swarm orchestration loop.
async fn execute_swarm_run(st: Arc<AppState>, run_id: String, ctrl: Arc<RunControl>) {
    let t_start = Instant::now();
    let Some(init) = st.swarms.get(&run_id) else {
        return;
    };

    st.swarms.emit(
        &run_id,
        "phase",
        1,
        format!(
            "Planning goal with {} (up to {} rounds)",
            init.orch_model, init.max_rounds
        ),
        json!({"phase": "planning"}),
    );

    // 1. Discover any explicitly authorized external MCP tools from `[mcp_servers]` in kiln.toml.
    let ext_mcp_tools = discover_authorized_mcp_tools(&st).await;
    if !ext_mcp_tools.is_empty() {
        st.swarms.add_blackboard(
            &run_id,
            1,
            "System",
            "fact",
            format!(
                "Authorized external MCP tools available: {}",
                ext_mcp_tools
                    .iter()
                    .map(|t| t.full_name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
    }

    // 2. PHASE 1: ORCHESTRATOR PLANNING (with explicit criteria + DAG dependencies!)
    let plan_prompt = build_plan_prompt(&init, &ext_mcp_tools);
    let plan_raw = match call_llm_simple(
        &st,
        &init.orch_model,
        "You are a concise lead Orchestrator. Output strictly valid JSON with contract, criteria, and workers (including depends_on indices).",
        &plan_prompt,
        900,
    )
    .await
    {
        Ok((text, toks)) => {
            st.swarms.update(&run_id, |r| r.total_tokens += toks);
            text
        }
        Err(e) => {
            finish_run(&st, &run_id, "failed", t_start, Some(format!("Orchestrator failed: {e}")));
            return;
        }
    };

    if ctrl.cancel.load(Ordering::Relaxed) {
        finish_run(&st, &run_id, "cancelled", t_start, None);
        return;
    }

    let (contract, criteria, mut current_specs) = parse_orchestrator_plan(
        &plan_raw,
        &init.task,
        init.max_workers,
        init.sandbox_enabled,
    );
    let mut waves = schedule_dag_waves(&current_specs);

    st.swarms.update(&run_id, |r| {
        r.contract = contract.clone();
        r.criteria = criteria.clone();
        r.waves = waves.clone();
        r.status = "running".into();
        r.phase = "workers".into();
    });
    st.swarms
        .add_blackboard(&run_id, 1, "Orchestrator", "decision", contract.clone());
    st.swarms.emit(
        &run_id,
        "plan",
        1,
        format!(
            "Planned {} workers across {} DAG wave(s) with {} goal criteria",
            current_specs.len(),
            waves.len(),
            criteria.len()
        ),
        json!({"contract": contract, "waves": waves, "criteria": criteria}),
    );

    let mut prev_fail_fingerprint: Option<String> = None;

    // 3. MULTI-ROUND ITERATIVE LOOP: DAG Waves -> Verify -> Critique -> Replan Repair!
    for round in 1..=init.max_rounds {
        if ctrl.cancel.load(Ordering::Relaxed) {
            finish_run(&st, &run_id, "cancelled", t_start, None);
            return;
        }
        wait_if_paused(&st, &run_id, &ctrl).await;
        if ctrl.cancel.load(Ordering::Relaxed) {
            finish_run(&st, &run_id, "cancelled", t_start, None);
            return;
        }

        waves = schedule_dag_waves(&current_specs);
        st.swarms.update(&run_id, |r| {
            r.round = round;
            r.status = "running".into();
            r.phase = "workers".into();
            r.waves = waves.clone();
            r.workers = current_specs
                .iter()
                .map(|sp| {
                    let wave_idx = waves.iter().position(|w| w.contains(&sp.id)).unwrap_or(0);
                    SwarmWorkerState {
                        id: sp.id,
                        round,
                        wave: wave_idx + 1,
                        role: sp.role.clone(),
                        owned_files: sp.owned_files.clone(),
                        depends_on: sp.depends_on.clone(),
                        subtask: sp.subtask.clone(),
                        status: "idle".into(),
                        output: String::new(),
                        cmds_run: 0,
                        files_written: 0,
                        tokens: 0,
                        cache_pct: 0.0,
                        tps: 0.0,
                        elapsed_ms: 0,
                    }
                })
                .collect();
        });
        st.swarms.emit(
            &run_id,
            "round_start",
            round,
            format!(
                "Round {round}/{}: executing {} wave(s)",
                init.max_rounds,
                waves.len()
            ),
            json!({"round": round, "waves": waves}),
        );

        // Execute DAG waves in order; workers inside each wave run in parallel across Kiln's slots!
        for (wave_idx, wave_ids) in waves.iter().enumerate() {
            if ctrl.cancel.load(Ordering::Relaxed) {
                finish_run(&st, &run_id, "cancelled", t_start, None);
                return;
            }
            wait_if_paused(&st, &run_id, &ctrl).await;

            st.swarms.emit(
                &run_id,
                "wave",
                round,
                format!(
                    "Round {round} · Wave {} ({} parallel worker(s))",
                    wave_idx + 1,
                    wave_ids.len()
                ),
                json!({"wave": wave_idx + 1, "worker_ids": wave_ids}),
            );

            let mut handles = Vec::with_capacity(wave_ids.len());
            for &wid in wave_ids {
                let spec = current_specs[wid].clone();
                let st_w = st.clone();
                let id_w = run_id.clone();
                let ctrl_w = ctrl.clone();
                let mcp_w = ext_mcp_tools.clone();
                handles.push(tokio::spawn(async move {
                    run_worker_agent(st_w, id_w, round, spec, ctrl_w, mcp_w).await;
                }));
            }
            for h in handles {
                let _ = h.await;
            }
        }

        // If any worker called `request_human_input`, pause cleanly until user steers/approves!
        if let Some(q) = st.swarms.get(&run_id).and_then(|r| r.pending_question) {
            st.swarms.update(&run_id, |r| {
                r.status = "waiting_approval".into();
                r.phase = "checkpoint".into();
            });
            st.swarms.emit(
                &run_id,
                "checkpoint",
                round,
                format!("Waiting for human input: {q}"),
                json!({"question": q}),
            );
            wait_for_approval(&ctrl).await;
            if ctrl.cancel.load(Ordering::Relaxed) {
                finish_run(&st, &run_id, "cancelled", t_start, None);
                return;
            }
            st.swarms.update(&run_id, |r| r.pending_question = None);
        }

        // 4. VERIFY PHASE
        let mut all_passed = true;
        let mut verify_detail_text = String::new();
        if let Some(ref sb_id) = init.sandbox_id {
            st.swarms.update(&run_id, |r| {
                r.status = "verifying".into();
                r.phase = "verify".into();
            });
            st.swarms.emit(
                &run_id,
                "verify",
                round,
                format!("Round {round}: running automated sandbox verification"),
                json!({}),
            );
            if let Ok(v) =
                sandbox::execute_tool_in_sandbox(&st, sb_id, "verify_sandbox", json!({})).await
            {
                let (passed, failed, fp) = verify_failure_fingerprint(&v);
                all_passed = failed == 0;
                let checks = v
                    .get("checks")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                verify_detail_text = checks
                    .iter()
                    .map(|c| {
                        format!(
                            "[{}] {}: {}",
                            if c["ok"].as_bool() == Some(true) {
                                "PASS"
                            } else {
                                "FAIL"
                            },
                            c["name"].as_str().unwrap_or(""),
                            c["detail"].as_str().unwrap_or("")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let summary = RoundVerifySummary {
                    round,
                    passed,
                    failed,
                    ok: all_passed,
                    fingerprint: fp.clone(),
                    checks,
                };
                st.swarms.update(&run_id, |r| {
                    r.verify_history.push(summary.clone());
                    for c in &mut r.criteria {
                        c.status = if all_passed { "passed" } else { "failed" }.into();
                        c.evidence = format!("Round {round}: {passed} passed, {failed} failed");
                    }
                });
                st.swarms.emit(
                    &run_id,
                    "verify_done",
                    round,
                    format!("Round {round} verification: {passed} passed, {failed} failed"),
                    json!(summary),
                );

                // Anti-loop stuck detector: if two consecutive rounds hit the exact same failure fingerprint!
                if !all_passed && prev_fail_fingerprint.as_deref() == Some(fp.as_str()) {
                    let msg = format!(
                        "Stuck detected in Round {round}: repeated identical verification failures ({fp}). Steer or supply guidance to continue."
                    );
                    st.swarms
                        .add_blackboard(&run_id, round, "Verifier", "blocker", msg.clone());
                    st.swarms.update(&run_id, |r| {
                        r.status = "stuck".into();
                        r.stuck_reason = Some(msg.clone());
                    });
                    st.swarms
                        .emit(&run_id, "stuck", round, msg, json!({"fingerprint": fp}));
                    break;
                }
                if !all_passed {
                    prev_fail_fingerprint = Some(fp);
                }
            }
        } else {
            // Non-sandbox research/design task: mark criteria passed after wave completes.
            st.swarms.update(&run_id, |r| {
                for c in &mut r.criteria {
                    c.status = "passed".into();
                    c.evidence = format!("Completed in Round {round}");
                }
            });
        }

        if all_passed {
            st.swarms.add_blackboard(
                &run_id,
                round,
                "Verifier",
                "fact",
                format!("All verification checks passed in Round {round}!"),
            );
            break;
        }

        if round >= init.max_rounds {
            break;
        }

        // Optional human-in-the-loop checkpoint gate before launching a repair round!
        if init.require_checkpoint_approval {
            let q = format!(
                "Round {round} had failing checks. Approve Round {} self-repair or send a steering note?",
                round + 1
            );
            st.swarms.update(&run_id, |r| {
                r.status = "waiting_approval".into();
                r.phase = "checkpoint".into();
                r.pending_question = Some(q.clone());
            });
            st.swarms.emit(&run_id, "checkpoint", round, q, json!({}));
            wait_for_approval(&ctrl).await;
            if ctrl.cancel.load(Ordering::Relaxed) {
                finish_run(&st, &run_id, "cancelled", t_start, None);
                return;
            }
            st.swarms.update(&run_id, |r| r.pending_question = None);
        }

        // 5. CRITIQUE & REPLAN FOR REPAIR ROUND (N + 1)
        st.swarms.emit(
            &run_id,
            "replan",
            round,
            format!(
                "Critiquing Round {round} failures and planning targeted Round {} repairs",
                round + 1
            ),
            json!({}),
        );
        let bb_snapshot = format_blackboard(&st.swarms.get(&run_id));
        let repair_prompt = format!(
            "Round {round} verification FAILED.\n\nOriginal Goal:\n{}\n\nVerification Output:\n{verify_detail_text}\n\nShared Blackboard & User Steering:\n{bb_snapshot}\n\nPlan 1 to {} targeted repair workers to fix ONLY the failing checks. Return strictly valid JSON: {{\"contract\":\"repair plan\",\"workers\":[{{\"role\":\"Repair Specialist\",\"owned_files\":[],\"depends_on\":[],\"subtask\":\"exact fix instructions\"}}]}}",
            init.task,
            init.max_workers.min(2)
        );
        match call_llm_simple(
            &st,
            &init.orch_model,
            "You are a precision debugging Orchestrator. Output strictly valid JSON only.",
            &repair_prompt,
            700,
        )
        .await
        {
            Ok((repair_raw, toks)) => {
                st.swarms.update(&run_id, |r| r.total_tokens += toks);
                let (rep_contract, _, rep_specs) = parse_orchestrator_plan(
                    &repair_raw,
                    &format!("Fix verification failures:\n{verify_detail_text}"),
                    init.max_workers.min(2),
                    init.sandbox_enabled,
                );
                st.swarms.add_blackboard(
                    &run_id,
                    round,
                    "Orchestrator",
                    "critique",
                    format!("Repair Round {} plan: {rep_contract}", round + 1),
                );
                current_specs = rep_specs;
            }
            Err(_) => break,
        }
    }

    // 6. SYNTHESIS PHASE
    let final_snap = st.swarms.get(&run_id);
    let was_stuck = final_snap.as_ref().is_some_and(|r| r.status == "stuck");
    if init.synthesize && !ctrl.cancel.load(Ordering::Relaxed) {
        st.swarms.update(&run_id, |r| {
            r.phase = "synthesizing".into();
            if !was_stuck {
                r.status = "synthesizing".into();
            }
        });
        st.swarms.emit(
            &run_id,
            "phase",
            final_snap.as_ref().map_or(1, |r| r.round),
            "Synthesizing final deliverable from verified outputs & shared blackboard",
            json!({"phase": "synthesizing"}),
        );
        let synth_input = build_synthesis_prompt(&st.swarms.get(&run_id));
        if let Ok((md, toks)) = call_llm_simple(
            &st,
            &init.orch_model,
            "You are a concise technical editor. Synthesize the Swarm's verified results, created files, test outcomes, and blackboard facts into a crisp Markdown report.",
            &synth_input,
            1400,
        )
        .await
        {
            st.swarms.update(&run_id, |r| {
                r.final_markdown = md;
                r.total_tokens += toks;
            });
        }
    }

    let end_status = if ctrl.cancel.load(Ordering::Relaxed) {
        "cancelled"
    } else if was_stuck {
        "stuck"
    } else {
        "completed"
    };
    finish_run(&st, &run_id, end_status, t_start, None);
    st.swarms
        .controls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&run_id);
}

fn finish_run(st: &AppState, run_id: &str, status: &str, t_start: Instant, err: Option<String>) {
    let elapsed_ms = t_start.elapsed().as_millis() as u64;
    let round = st.swarms.get(run_id).map_or(1, |r| r.round);
    st.swarms.update(run_id, |r| {
        r.status = status.into();
        r.phase = "done".into();
        r.elapsed_ms = elapsed_ms;
        if let Some(e) = err.clone() {
            r.stuck_reason = Some(e);
        }
    });
    st.swarms.emit(
        run_id,
        "done",
        round,
        format!("Swarm {status} in {:.1}s", elapsed_ms as f64 / 1000.0),
        json!({"status": status, "elapsed_ms": elapsed_ms, "error": err}),
    );
}

async fn wait_if_paused(st: &AppState, run_id: &str, ctrl: &RunControl) {
    while ctrl.paused.load(Ordering::Relaxed) && !ctrl.cancel.load(Ordering::Relaxed) {
        st.swarms.update(run_id, |r| r.status = "paused".into());
        let _ = tokio::time::timeout(Duration::from_millis(500), ctrl.notify.notified()).await;
    }
}

async fn wait_for_approval(ctrl: &RunControl) {
    ctrl.approved.store(false, Ordering::Relaxed);
    while !ctrl.approved.load(Ordering::Relaxed) && !ctrl.cancel.load(Ordering::Relaxed) {
        let _ = tokio::time::timeout(Duration::from_millis(500), ctrl.notify.notified()).await;
    }
}

fn build_plan_prompt(run: &SwarmRun, ext_tools: &[ExternalMcpTool]) -> String {
    let mut parts = vec![
        format!(
            "Coordinate up to {} specialist workers for this task (up to {} iterative rounds).",
            run.max_workers, run.max_rounds
        ),
        "Define explicit machine-checkable completion criteria, and use `depends_on` (0-based worker indices) when one worker should wait for another worker's blackboard findings or files.".into(),
    ];
    if run.sandbox_enabled {
        parts.push("Workers have an isolated code/file sandbox (write_file, patch_file, read_file, list_files, run_command, verify_sandbox) plus post_blackboard and request_human_input.".into());
    } else {
        parts
            .push("Workers have post_blackboard and request_human_input for collaboration.".into());
    }
    if !ext_tools.is_empty() {
        let names: Vec<&str> = ext_tools.iter().map(|t| t.full_name.as_str()).collect();
        parts.push(format!(
            "Authorized external MCP tools: {}",
            names.join(", ")
        ));
    }
    parts.push(r#"Return ONLY valid JSON: {"contract":"shared plan","criteria":["checkable criterion 1","criterion 2"],"workers":[{"role":"2-4 words","owned_files":[],"depends_on":[],"subtask":"clear actionable instruction"}]}"#.into());
    parts.push(format!("Task:\n{}", run.task));
    parts.join("\n\n")
}

fn format_blackboard(run: &Option<SwarmRun>) -> String {
    let Some(r) = run else {
        return String::new();
    };
    let mut out = String::new();
    if !r.blackboard.is_empty() {
        out.push_str("## Shared Blackboard\n");
        for b in r.blackboard.iter().rev().take(16).rev() {
            out.push_str(&format!(
                "- [R{} {} · {}]: {}\n",
                b.round,
                b.kind.to_uppercase(),
                b.author,
                b.content
            ));
        }
    }
    if !r.steering_notes.is_empty() {
        out.push_str("\n## Live User Steering Notes (HIGH PRIORITY)\n");
        for n in &r.steering_notes {
            out.push_str(&format!("- USER: {}\n", n.message));
        }
    }
    out
}

fn build_synthesis_prompt(run: &Option<SwarmRun>) -> String {
    let Some(r) = run else {
        return String::new();
    };
    let mut s = format!("Goal:\n{}\n\nContract:\n{}\n\n", r.task, r.contract);
    s.push_str(&format_blackboard(run));
    s.push_str("\n## Worker Outputs\n");
    for w in &r.workers {
        s.push_str(&format!(
            "### Worker {} ({} · {})\n{}\n\n",
            w.id + 1,
            w.role,
            w.status,
            w.output.chars().take(1600).collect::<String>()
        ));
    }
    if let Some(last_v) = r.verify_history.last() {
        s.push_str(&format!(
            "\n## Final Verification (Round {}): {} passed, {} failed\n",
            last_v.round, last_v.passed, last_v.failed
        ));
    }
    s
}

async fn run_worker_agent(
    st: Arc<AppState>,
    run_id: String,
    round: u32,
    spec: SwarmWorkerSpec,
    ctrl: Arc<RunControl>,
    ext_mcp: Vec<ExternalMcpTool>,
) {
    let t0 = Instant::now();
    let Some(snap) = st.swarms.get(&run_id) else {
        return;
    };
    st.swarms.update(&run_id, |r| {
        if let Some(w) = r.workers.iter_mut().find(|x| x.id == spec.id) {
            w.status = "running".into();
        }
    });
    st.swarms.emit(
        &run_id,
        "worker_start",
        round,
        format!("Worker {} ({}) started", spec.id + 1, spec.role),
        json!({"worker_id": spec.id, "role": spec.role}),
    );

    let bb = format_blackboard(&Some(snap.clone()));
    let sys_prompt = format!(
        "You are Worker {} ({}) in a collaborative multi-agent Swarm.\nShared Contract: {}\n{}\nRules:\n- Post important discoveries, schemas, decisions, or blockers to `post_blackboard` so other workers & repair rounds benefit.\n- If you are genuinely blocked on missing credentials, permissions, or ambiguous user intent, call `request_human_input` once instead of guessing.\n- Keep outputs concise and concrete.",
        spec.id + 1,
        spec.role,
        snap.contract,
        bb
    );
    let mut messages = vec![
        json!({"role": "system", "content": sys_prompt}),
        json!({
            "role": "user",
            "content": format!(
                "Goal: {}\nYour Subtask: {}\nOwned files: {:?}",
                snap.task, spec.subtask, spec.owned_files
            )
        }),
    ];

    let tools = build_worker_tools(snap.sandbox_enabled, &ext_mcp);
    let mut repeated_failures: HashMap<String, usize> = HashMap::new();
    let mut final_output = String::new();
    let mut total_toks = 0u64;
    let mut total_cmds = 0usize;
    let mut files_written = 0usize;
    let mut last_cache_pct = 0.0f64;
    let mut last_tps = 0.0f64;
    let mut worker_status = "done";

    for _step in 0..snap.depth {
        if ctrl.cancel.load(Ordering::Relaxed) {
            worker_status = "error";
            break;
        }
        wait_if_paused(&st, &run_id, &ctrl).await;

        // Inject any fresh mid-run user steering notes!
        if let Some(cur) = st.swarms.get(&run_id) {
            if let Some(latest_note) = cur.steering_notes.last() {
                let tag = format!("[USER STEERING]: {}", latest_note.message);
                let already_seen = messages
                    .iter()
                    .any(|m| m.get("content").and_then(Value::as_str) == Some(tag.as_str()));
                if !already_seen {
                    messages.push(json!({"role": "user", "content": tag}));
                }
            }
        }

        let resp_val = match call_llm_with_tools(
            &st,
            &snap.worker_model,
            &messages,
            &tools,
            &format!("swarm:{run_id}:w{}", spec.id),
            1600,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                final_output = format!("Error: {e}");
                worker_status = "error";
                break;
            }
        };

        let (pn, cn, en, _, ems, _, _) = extract_timings(&resp_val);
        total_toks += en;
        if pn + cn > 0 {
            last_cache_pct = (cn as f64 / (pn + cn) as f64) * 100.0;
        }
        if ems > 0.0 {
            last_tps = en as f64 / (ems / 1000.0);
        }

        let msg = &resp_val["choices"][0]["message"];
        let content = msg
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let tcs = msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        if !content.trim().is_empty() {
            final_output = content.clone();
        }
        if tcs.is_empty() {
            break;
        }

        messages.push(msg.clone());
        let mut hit_stuck = false;
        for tc in tcs {
            let tc_id = tc.get("id").and_then(Value::as_str).unwrap_or("call_1");
            let fn_name = tc
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let raw_args = tc
                .pointer("/function/arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let args = match raw_args {
                Value::String(s) => serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({})),
                v => v,
            };

            let tool_out = match fn_name {
                "post_blackboard" => {
                    let kind = args.get("kind").and_then(Value::as_str).unwrap_or("fact");
                    let body = args.get("content").and_then(Value::as_str).unwrap_or("");
                    st.swarms
                        .add_blackboard(&run_id, round, &spec.role, kind, body.to_string());
                    json!({"ok": true})
                }
                "request_human_input" => {
                    let q = args
                        .get("question")
                        .and_then(Value::as_str)
                        .unwrap_or("Worker requested clarification")
                        .to_string();
                    st.swarms.update(&run_id, |r| {
                        r.pending_question = Some(format!("{}: {q}", spec.role));
                    });
                    st.swarms
                        .add_blackboard(&run_id, round, &spec.role, "blocker", q.clone());
                    json!({"ok": true, "status": "queued_for_human"})
                }
                name if name.starts_with("mcp__") => {
                    call_authorized_mcp_tool(&st, name, args.clone(), &ext_mcp).await
                }
                sandbox_tool => {
                    if let Some(ref sb_id) = snap.sandbox_id {
                        if sandbox_tool == "run_command" {
                            total_cmds += 1;
                        } else if matches!(sandbox_tool, "write_file" | "patch_file") {
                            files_written += 1;
                        }
                        match sandbox::execute_tool_in_sandbox(
                            &st,
                            sb_id,
                            sandbox_tool,
                            args.clone(),
                        )
                        .await
                        {
                            Ok(res) => res,
                            Err((_, msg)) => json!({"ok": false, "error": msg}),
                        }
                    } else {
                        json!({"ok": false, "error": "sandbox disabled for this run"})
                    }
                }
            };

            // Anti-loop check: detect repeated identical failing tool invocations!
            let ok = tool_out.get("ok").and_then(Value::as_bool).unwrap_or(true);
            if !ok {
                let sig = format!(
                    "{fn_name}:{}",
                    tool_out.get("error").and_then(Value::as_str).unwrap_or("")
                );
                let count = repeated_failures.entry(sig.clone()).or_insert(0);
                *count += 1;
                if *count >= 3 {
                    st.swarms.add_blackboard(
                        &run_id,
                        round,
                        &spec.role,
                        "blocker",
                        format!("Repeated failing tool call stopped by anti-loop guard: {sig}"),
                    );
                    worker_status = "stuck";
                    hit_stuck = true;
                }
            }

            st.swarms.emit(
                &run_id,
                "tool",
                round,
                format!(
                    "{} → {fn_name} ({})",
                    spec.role,
                    if ok { "ok" } else { "err" }
                ),
                json!({"worker_id": spec.id, "tool": fn_name, "ok": ok}),
            );
            messages.push(json!({
                "role": "tool",
                "tool_call_id": tc_id,
                "content": tool_out.to_string().chars().take(4000).collect::<String>(),
            }));
        }
        if hit_stuck {
            break;
        }
    }

    let elapsed_ms = t0.elapsed().as_millis() as u64;
    st.swarms.update(&run_id, |r| {
        r.total_tokens += total_toks;
        r.total_cmds += total_cmds;
        if let Some(w) = r.workers.iter_mut().find(|x| x.id == spec.id) {
            w.status = worker_status.into();
            w.output = final_output.clone();
            w.cmds_run = total_cmds;
            w.files_written = files_written;
            w.tokens = total_toks;
            w.cache_pct = last_cache_pct;
            w.tps = last_tps;
            w.elapsed_ms = elapsed_ms;
        }
    });
    st.swarms.emit(
        &run_id,
        "worker_done",
        round,
        format!(
            "Worker {} ({}) {worker_status} in {:.1}s ({total_toks} tok)",
            spec.id + 1,
            spec.role,
            elapsed_ms as f64 / 1000.0
        ),
        json!({"worker_id": spec.id, "status": worker_status, "tokens": total_toks}),
    );
}

fn build_worker_tools(sandbox_on: bool, ext_mcp: &[ExternalMcpTool]) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "type": "function",
            "function": {
                "name": "post_blackboard",
                "description": "Share a key finding, schema, decision, or blocker with all other Swarm workers and repair rounds.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "kind": {"type": "string", "enum": ["fact", "decision", "schema", "blocker"]},
                        "content": {"type": "string"}
                    },
                    "required": ["content"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "request_human_input",
                "description": "Pause and ask the user for clarification, credentials, or approval when genuinely blocked.",
                "parameters": {
                    "type": "object",
                    "properties": {"question": {"type": "string"}},
                    "required": ["question"]
                }
            }
        }),
    ];
    if sandbox_on {
        tools.extend([
            json!({"type":"function","function":{"name":"write_file","description":"Write a file inside the isolated sandbox.","parameters":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}}}),
            json!({"type":"function","function":{"name":"patch_file","description":"Replace an exact snippet in a sandbox file.","parameters":{"type":"object","properties":{"path":{"type":"string"},"find":{"type":"string"},"replace":{"type":"string"}},"required":["path","find","replace"]}}}),
            json!({"type":"function","function":{"name":"read_file","description":"Read a file inside the sandbox.","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}}),
            json!({"type":"function","function":{"name":"list_files","description":"List files inside the sandbox.","parameters":{"type":"object","properties":{}}}}),
            json!({"type":"function","function":{"name":"run_command","description":"Run an OS-jailed shell command inside the sandbox (network isolated).","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}}),
            json!({"type":"function","function":{"name":"verify_sandbox","description":"Run automated static checks and sandbox unit tests.","parameters":{"type":"object","properties":{}}}}),
        ]);
    }
    for t in ext_mcp {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": t.full_name,
                "description": t.description,
                "parameters": t.input_schema,
            }
        }));
    }
    tools
}

async fn call_llm_simple(
    st: &AppState,
    model_name: &str,
    system: &str,
    user: &str,
    max_tokens: u32,
) -> Result<(String, u64), String> {
    let msgs = vec![
        json!({"role": "system", "content": system}),
        json!({"role": "user", "content": user}),
    ];
    let v = call_llm_with_tools(st, model_name, &msgs, &[], "swarm:orch", max_tokens).await?;
    let (_, _, en, _, _, _, _) = extract_timings(&v);
    let content = v["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .to_string();
    Ok((content, en))
}

async fn call_llm_with_tools(
    st: &AppState,
    model_name: &str,
    messages: &[Value],
    tools: &[Value],
    client_id: &str,
    max_tokens: u32,
) -> Result<Value, String> {
    let route = st
        .resolve_routed(model_name, None)
        .await
        .ok_or_else(|| format!("model '{model_name}' not found"))?;
    let model = route.model;
    let mut body = json!({
        "model": model.name,
        "messages": messages,
        "temperature": 0.25,
        "max_tokens": max_tokens.max(256),
        "stream": false,
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
    }

    if model.backend == BackendKind::LlamaCpp {
        let lease = st.sup.acquire(&model).await.map_err(|e| format!("{e:#}"))?;
        let _guard = if let Some(plan) = slot_cache::plan_from_chat(&body) {
            let g = lease
                .router
                .prepare_for_client(&st.client, &lease.base_url(), &plan, Some(client_id))
                .await;
            if let Some(obj) = body.as_object_mut() {
                obj.insert("id_slot".into(), json!(g.id_slot));
                obj.insert("cache_prompt".into(), json!(true));
            }
            Some(g)
        } else {
            None
        };
        let resp = st
            .client
            .post(format!("{}/v1/chat/completions", lease.base_url()))
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        resp.json::<Value>().await.map_err(|e| format!("{e}"))
    } else {
        let resp =
            crate::mlx_remote::forward_openai_non_stream(st, &model, "/v1/chat/completions", &body)
                .await?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        resp.json::<Value>().await.map_err(|e| format!("{e}"))
    }
}

// ============ SCOPED EXTERNAL MCP TOOL CONNECTORS ============

#[derive(Debug, Clone)]
struct ExternalMcpTool {
    server_name: String,
    tool_name: String,
    full_name: String,
    description: String,
    input_schema: Value,
    cfg: McpConnectorConfig,
}

async fn discover_authorized_mcp_tools(st: &AppState) -> Vec<ExternalMcpTool> {
    let servers: BTreeMap<String, McpConnectorConfig> = st.sup.config_snapshot().mcp_servers;
    let mut out = Vec::new();
    for (name, cfg) in servers {
        if !cfg.enabled || cfg.url.trim().is_empty() {
            continue;
        }
        let mut rb = st.client.post(&cfg.url).json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        }));
        if let Some(ref key) = cfg.api_key {
            rb = rb.header("Authorization", format!("Bearer {key}"));
        }
        let Ok(resp) = tokio::time::timeout(Duration::from_secs(4), rb.send()).await else {
            continue;
        };
        let Ok(r) = resp else { continue };
        let Ok(v) = r.json::<Value>().await else {
            continue;
        };
        let tools = v
            .pointer("/result/tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for t in tools {
            let Some(tname) = t.get("name").and_then(Value::as_str) else {
                continue;
            };
            if !cfg.allowed_tools.is_empty() && !cfg.allowed_tools.iter().any(|a| a == tname) {
                continue;
            }
            out.push(ExternalMcpTool {
                server_name: name.clone(),
                tool_name: tname.to_string(),
                full_name: format!("mcp__{name}__{tname}"),
                description: format!(
                    "[MCP:{name}] {}",
                    t.get("description")
                        .and_then(Value::as_str)
                        .unwrap_or(tname)
                ),
                input_schema: t
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                cfg: cfg.clone(),
            });
        }
    }
    out
}

async fn call_authorized_mcp_tool(
    st: &AppState,
    full_name: &str,
    arguments: Value,
    ext_mcp: &[ExternalMcpTool],
) -> Value {
    let Some(tool) = ext_mcp.iter().find(|t| t.full_name == full_name) else {
        return json!({"ok": false, "error": format!("unauthorized or unknown MCP tool: {full_name}")});
    };
    let mut rb = st.client.post(&tool.cfg.url).json(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": tool.tool_name,
            "arguments": arguments,
        }
    }));
    if let Some(ref key) = tool.cfg.api_key {
        rb = rb.header("Authorization", format!("Bearer {key}"));
    }
    match tokio::time::timeout(Duration::from_secs(15), rb.send()).await {
        Ok(Ok(r)) if r.status().is_success() => match r.json::<Value>().await {
            Ok(v) => {
                json!({"ok": true, "server": tool.server_name, "result": v.get("result").cloned().unwrap_or(v)})
            }
            Err(e) => json!({"ok": false, "error": format!("invalid MCP JSON: {e}")}),
        },
        Ok(Ok(r)) => json!({"ok": false, "error": format!("MCP HTTP {}", r.status())}),
        Ok(Err(e)) => json!({"ok": false, "error": format!("MCP call failed: {e}")}),
        Err(_) => json!({"ok": false, "error": "MCP tool call timed out"}),
    }
}

// ============ HTTP HANDLERS ============

pub async fn list_swarm_runs(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({ "runs": st.swarms.list() }))
}

pub async fn get_swarm_run(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match st.swarms.get(&id) {
        Some(r) => Json(json!(r)).into_response(),
        None => oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("swarm run '{id}' not found"),
        ),
    }
}

pub async fn stream_swarm_events(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let initial_snapshot = st.swarms.get(&id).map(|r| {
        Event::default()
            .event("snapshot")
            .data(serde_json::to_string(&r).unwrap_or_default())
    });
    let rx_opt = st
        .swarms
        .controls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .map(|c| c.tx.subscribe());

    let head = stream::iter(initial_snapshot.into_iter().map(Ok));
    let tail = stream::unfold(rx_opt, |mut state| async move {
        let rx = state.as_mut()?;
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let is_done = ev.kind == "done";
                    let sse = Event::default()
                        .event(ev.kind.clone())
                        .data(serde_json::to_string(&ev).unwrap_or_default());
                    return Some((Ok(sse), if is_done { None } else { state }));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(head.chain(tail)).keep_alive(KeepAlive::new().interval(Duration::from_secs(10)))
}

#[derive(Deserialize)]
pub struct SteerReq {
    pub message: String,
}

pub async fn steer_swarm_run(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<SteerReq>,
) -> Response {
    let msg = req.message.trim().to_string();
    if msg.is_empty() {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "steering message cannot be empty",
        );
    }
    let Some(cur) = st.swarms.get(&id) else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("swarm run '{id}' not found"),
        );
    };
    let round = cur.round;
    st.swarms.update(&id, |r| {
        r.steering_notes.push(SteeringNote {
            ts: now_secs(),
            message: msg.clone(),
        });
        r.pending_question = None;
    });
    st.swarms
        .add_blackboard(&id, round, "User", "user", msg.clone());
    // Also unblock paused / waiting_approval runs when the user sends guidance!
    if let Some(ctrl) = st
        .swarms
        .controls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned()
    {
        ctrl.paused.store(false, Ordering::Relaxed);
        ctrl.approved.store(true, Ordering::Relaxed);
        ctrl.notify.notify_waiters();
    }
    Json(json!({ "ok": true, "id": id, "message": msg })).into_response()
}

#[derive(Deserialize)]
pub struct BlackboardPostReq {
    #[serde(default = "default_fact")]
    pub kind: String,
    pub content: String,
}

fn default_fact() -> String {
    "fact".into()
}

pub async fn post_blackboard_entry(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<BlackboardPostReq>,
) -> Response {
    let Some(cur) = st.swarms.get(&id) else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("swarm run '{id}' not found"),
        );
    };
    st.swarms
        .add_blackboard(&id, cur.round, "User", &req.kind, req.content);
    Json(json!({ "ok": true, "id": id })).into_response()
}

pub async fn control_swarm_run(
    State(st): State<Arc<AppState>>,
    Path((id, action)): Path<(String, String)>,
) -> Response {
    let ctrl = st
        .swarms
        .controls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned();
    let Some(ctrl) = ctrl else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("active swarm run '{id}' not found"),
        );
    };
    match action.as_str() {
        "pause" => {
            ctrl.paused.store(true, Ordering::Relaxed);
            st.swarms.update(&id, |r| r.status = "paused".into());
        }
        "resume" => {
            ctrl.paused.store(false, Ordering::Relaxed);
            st.swarms.update(&id, |r| r.status = "running".into());
            ctrl.notify.notify_waiters();
        }
        "approve" => {
            ctrl.paused.store(false, Ordering::Relaxed);
            ctrl.approved.store(true, Ordering::Relaxed);
            st.swarms.update(&id, |r| {
                r.status = "running".into();
                r.pending_question = None;
            });
            ctrl.notify.notify_waiters();
        }
        "cancel" => {
            ctrl.cancel.store(true, Ordering::Relaxed);
            ctrl.notify.notify_waiters();
        }
        other => {
            return oai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!("unknown action '{other}' (expected pause, resume, approve, cancel)"),
            );
        }
    }
    Json(json!({ "ok": true, "id": id, "action": action })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dag_scheduler_groups_dependencies_and_breaks_cycles() {
        let specs = vec![
            SwarmWorkerSpec {
                id: 0,
                role: "Discover".into(),
                owned_files: vec![],
                depends_on: vec![],
                subtask: "s0".into(),
            },
            SwarmWorkerSpec {
                id: 1,
                role: "Research".into(),
                owned_files: vec![],
                depends_on: vec![],
                subtask: "s1".into(),
            },
            SwarmWorkerSpec {
                id: 2,
                role: "Implement".into(),
                owned_files: vec![],
                depends_on: vec![0, 1],
                subtask: "s2".into(),
            },
            SwarmWorkerSpec {
                id: 3,
                role: "Verify".into(),
                owned_files: vec![],
                depends_on: vec![2],
                subtask: "s3".into(),
            },
        ];
        assert_eq!(
            schedule_dag_waves(&specs),
            vec![vec![0, 1], vec![2], vec![3]]
        );

        // Cyclic dependency must not deadlock.
        let cyclic = vec![
            SwarmWorkerSpec {
                id: 0,
                role: "A".into(),
                owned_files: vec![],
                depends_on: vec![1],
                subtask: "a".into(),
            },
            SwarmWorkerSpec {
                id: 1,
                role: "B".into(),
                owned_files: vec![],
                depends_on: vec![0],
                subtask: "b".into(),
            },
        ];
        assert_eq!(schedule_dag_waves(&cyclic), vec![vec![0, 1]]);
    }

    #[test]
    fn parses_plan_with_criteria_and_detects_repeat_failure_fingerprint() {
        let raw = r#"{"contract":"build api","criteria":["node --check passes","unit tests green"],"workers":[{"role":"Coder","owned_files":["app.js"],"depends_on":[],"subtask":"write app.js"},{"role":"Tester","owned_files":["test.js"],"depends_on":[0],"subtask":"write tests"}]}"#;
        let (contract, criteria, workers) = parse_orchestrator_plan(raw, "task", 4, true);
        assert_eq!(contract, "build api");
        assert_eq!(criteria.len(), 2);
        assert_eq!(workers.len(), 2);
        assert_eq!(workers[1].depends_on, vec![0]);

        let v1 = json!({"checks":[{"name":"js","ok":true,"detail":"ok"},{"name":"test","ok":false,"detail":"AssertionError: expected 4"}]});
        let (p, f, fp) = verify_failure_fingerprint(&v1);
        assert_eq!((p, f), (1, 1));
        assert!(fp.contains("AssertionError"));
    }
}
