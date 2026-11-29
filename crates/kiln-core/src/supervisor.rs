//! llama-server process supervision (R5–R8): lazy start, health wait, idle unload,
//! memory-budget LRU eviction, one restart after a crash, and a flag-capability probe.

use crate::config::{Config, ModelOverride};
use crate::gguf;
use crate::profile::{self, Profile};
use crate::registry::Model;
use crate::slot_cache::{CacheFingerprint, SlotInfo, SlotRouter, TelemetrySnapshot};
use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

const HEALTH_TIMEOUT: Duration = Duration::from_secs(300);
const REAP_INTERVAL: Duration = Duration::from_secs(5);
/// Maximum automatic restarts allowed within `CRASH_WINDOW` before opening the circuit breaker.
pub const MAX_CRASHES_PER_WINDOW: u32 = 5;
/// Sliding window used to cap crash-restart loops.
pub const CRASH_WINDOW: Duration = Duration::from_secs(300);
/// Continuous uptime after which the consecutive crash counter resets to 0 ("healthy").
pub const STABLE_RESET_DURATION: Duration = Duration::from_secs(60);
/// Base exponential backoff delay before restarting a crashed backend (500ms -> 1s -> 2s -> 4s -> 8s -> 16s).
pub const BASE_BACKOFF_MS: u64 = 500;
pub const MAX_BACKOFF_MS: u64 = 16_000;

/// Compute exponential backoff delay in milliseconds for consecutive crash attempt `attempt` (1-indexed).
pub fn crash_backoff_ms(attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(5);
    BASE_BACKOFF_MS
        .saturating_mul(1u64 << shift)
        .min(MAX_BACKOFF_MS)
}

#[derive(Debug, Clone, Serialize)]
pub struct RecoverySnapshot {
    pub model: String,
    /// `"healthy"` | `"recovering"` | `"degraded"` | `"circuit_open"`
    pub state: String,
    pub consecutive_failures: u32,
    pub total_restarts: u32,
    pub crashes_in_window: u32,
    pub max_crashes_per_window: u32,
    pub retry_in_secs: u64,
    pub last_error: Option<String>,
    pub last_crash_at: Option<u64>,
}

#[derive(Debug, Clone)]
struct CrashState {
    state: String,
    window_crashes: Vec<Instant>,
    consecutive_failures: u32,
    total_restarts: u32,
    backoff_until: Option<Instant>,
    last_error: Option<String>,
    last_crash_at: Option<u64>,
}

impl Default for CrashState {
    fn default() -> Self {
        Self {
            state: "healthy".into(),
            window_crashes: Vec::new(),
            consecutive_failures: 0,
            total_restarts: 0,
            backoff_until: None,
            last_error: None,
            last_crash_at: None,
        }
    }
}

impl CrashState {
    fn prune_window(&mut self, now: Instant) {
        self.window_crashes
            .retain(|&t| now.saturating_duration_since(t) <= CRASH_WINDOW);
    }

    fn record_crash(
        &mut self,
        now: Instant,
        uptime: Duration,
        err: String,
    ) -> Result<Duration, u64> {
        self.prune_window(now);
        if uptime >= STABLE_RESET_DURATION {
            self.consecutive_failures = 0;
        }
        self.window_crashes.push(now);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.total_restarts = self.total_restarts.saturating_add(1);
        self.last_error = Some(err);
        self.last_crash_at = Some(now_ms() / 1000);

        if self.window_crashes.len() as u32 > MAX_CRASHES_PER_WINDOW {
            let cooldown = Duration::from_millis(MAX_BACKOFF_MS);
            self.backoff_until = Some(now + cooldown);
            self.state = "circuit_open".into();
            return Err(cooldown.as_secs().max(1));
        }

        let delay = Duration::from_millis(crash_backoff_ms(self.consecutive_failures));
        self.backoff_until = Some(now + delay);
        self.state = "recovering".into();
        Ok(delay)
    }

    fn mark_recovered(&mut self) {
        self.backoff_until = None;
        self.state = if self.total_restarts > 0 {
            "degraded".into()
        } else {
            "healthy".into()
        };
    }

    fn mark_stable(&mut self) {
        self.consecutive_failures = 0;
        self.backoff_until = None;
        self.state = "healthy".into();
    }

    fn snapshot(&self, model: &str, now: Instant) -> RecoverySnapshot {
        let crashes_in_window = self
            .window_crashes
            .iter()
            .filter(|&&t| now.saturating_duration_since(t) <= CRASH_WINDOW)
            .count() as u32;
        let retry_in_secs = self
            .backoff_until
            .and_then(|u| u.checked_duration_since(now))
            .map_or(0, |d| d.as_secs());
        RecoverySnapshot {
            model: model.to_string(),
            state: self.state.clone(),
            consecutive_failures: self.consecutive_failures,
            total_restarts: self.total_restarts,
            crashes_in_window,
            max_crashes_per_window: MAX_CRASHES_PER_WINDOW,
            retry_in_secs,
            last_error: self.last_error.clone(),
            last_crash_at: self.last_crash_at,
        }
    }
}

/// Minimum supported `llama.cpp` build number (older builds lack `--kv-unified`, `--slot-save-path`,
/// and reliable Apple Silicon Metal Flash Attention).
pub const MIN_LLAMA_BUILD: u64 = 5000;

/// Extract the numeric build number from `llama-server --version` (e.g. `"1.1.0 (build 12774, ...)"` or `"5400 (...)"`).
pub fn parse_llama_build(version: &str) -> Option<u64> {
    if let Some(idx) = version.to_ascii_lowercase().find("build ") {
        let rest = &version[idx + 6..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u64>() {
            return Some(n);
        }
    }
    let digits: String = version
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.len() >= 4 {
        return digits.parse::<u64>().ok();
    }
    None
}

/// The llama-server binary kiln drives, and what its build supports.
#[derive(Debug, Clone, Serialize)]
pub struct LlamaServer {
    pub path: PathBuf,
    pub version: String,
    #[serde(skip)]
    help: String,
}

impl LlamaServer {
    /// R8: config path, then PATH, then known Homebrew locations.
    pub fn discover(configured: Option<&Path>) -> Result<LlamaServer> {
        let path = match configured {
            Some(p) => p.to_path_buf(),
            None => find_in_path("llama-server")
                .or_else(|| {
                    ["/opt/homebrew/bin/llama-server", "/usr/local/bin/llama-server"]
                        .iter()
                        .map(PathBuf::from)
                        .find(|p| p.is_file())
                })
                .ok_or_else(|| anyhow!("llama-server not found; install llama.cpp (brew install llama.cpp) or set server.llama_server in kiln.toml"))?,
        };
        Self::probe(path)
    }

    pub fn probe(path: PathBuf) -> Result<LlamaServer> {
        let run = |arg: &str| -> Result<String> {
            let out = std::process::Command::new(&path)
                .arg(arg)
                .stdin(Stdio::null())
                .output()
                .with_context(|| format!("run {} {arg}", path.display()))?;
            Ok(format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ))
        };
        let version_text = run("--version")?;
        let version = version_text
            .lines()
            .find_map(|l| {
                l.trim()
                    .strip_prefix("version:")
                    .map(|v| v.trim().to_string())
            })
            .unwrap_or_else(|| "unknown".into());
        let help = run("--help")?;
        if !help.contains("--port") {
            bail!(
                "{} does not look like llama-server (no --port in --help)",
                path.display()
            );
        }
        Ok(LlamaServer {
            path,
            version,
            help,
        })
    }

    /// Whether this build accepts a flag (matched as a whole word in `--help`).
    pub fn supports(&self, flag: &str) -> bool {
        supports_flag(&self.help, flag)
    }

    /// Drop flags this build does not know (with their value), so flag churn degrades instead of failing.
    pub fn filter_args(&self, args: Vec<String>) -> (Vec<String>, Vec<String>) {
        filter_args(&self.help, args)
    }

    /// Construct a lightweight stub `LlamaServer` for unit & router security tests without spawning a binary.
    #[doc(hidden)]
    pub fn stub_for_test() -> Self {
        LlamaServer {
            path: PathBuf::from("/nonexistent/llama-server"),
            version: "1.1.0 (build 12774)".into(),
            help: "--port --kv-unified --cache-reuse --spec-type --slot-save-path -fit --no-warmup --ctx-checkpoints --reasoning".into(),
        }
    }
}

fn supports_flag(help: &str, flag: &str) -> bool {
    help.match_indices(flag).any(|(i, _)| {
        let before = help[..i].chars().next_back();
        let after = help[i + flag.len()..].chars().next();
        matches!(before, None | Some(' ' | ',' | '\n' | '\t'))
            && matches!(after, None | Some(' ' | ',' | '\n' | '\t' | '='))
    })
}

fn filter_args(help: &str, args: Vec<String>) -> (Vec<String>, Vec<String>) {
    let mut kept = vec![];
    let mut dropped = vec![];
    let mut it = args.into_iter().peekable();
    while let Some(a) = it.next() {
        let is_flag =
            a.starts_with('-') && a.len() > 1 && !a[1..].starts_with(|c: char| c.is_ascii_digit());
        if !is_flag || supports_flag(help, &a) {
            kept.push(a);
            continue;
        }
        let value =
            it.next_if(|n| !n.starts_with('-') || n[1..].starts_with(|c: char| c.is_ascii_digit()));
        dropped.push(match value {
            Some(v) => format!("{a} {v}"),
            None => a,
        });
    }
    (kept, dropped)
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Shared counters for a running backend; leases update them.
#[derive(Debug)]
pub struct Activity {
    inflight: AtomicUsize,
    last_used_ms: AtomicU64,
    /// Idle time before unload, in ms; u64::MAX = never.
    keep_alive_ms: AtomicU64,
    requests: AtomicU64,
}

/// Held while a request uses a backend; keeps it from being unloaded.
pub struct Lease {
    pub port: u16,
    pub model: String,
    pub parallel: u32,
    pub embedding: bool,
    pub supports_thinking: bool,
    pub router: Arc<SlotRouter>,
    activity: Arc<Activity>,
}

impl Lease {
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
    /// Per-request keep_alive (Ollama semantics): applies from the end of this request.
    pub fn set_keep_alive(&self, d: Duration) {
        let ms = u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        self.activity.keep_alive_ms.store(ms, Ordering::Relaxed);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.activity
            .last_used_ms
            .store(now_ms(), Ordering::Relaxed);
        self.activity.inflight.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Backend {
    child: Child,
    port: u16,
    model: Model,
    profile: Profile,
    supports_thinking: bool,
    args: Vec<String>,
    started: Instant,
    restarts: u32,
    log_path: PathBuf,
    pidfile: PathBuf,
    router: Arc<SlotRouter>,
    activity: Arc<Activity>,
}

impl Backend {
    fn lease(&self) -> Lease {
        self.activity.inflight.fetch_add(1, Ordering::AcqRel);
        self.activity.requests.fetch_add(1, Ordering::Relaxed);
        self.activity
            .last_used_ms
            .store(now_ms(), Ordering::Relaxed);
        Lease {
            port: self.port,
            model: self.model.name.clone(),
            parallel: self.profile.parallel,
            embedding: self.profile.embedding,
            supports_thinking: self.supports_thinking,
            router: self.router.clone(),
            activity: self.activity.clone(),
        }
    }
    fn idle_for(&self) -> Duration {
        Duration::from_millis(
            now_ms().saturating_sub(self.activity.last_used_ms.load(Ordering::Relaxed)),
        )
    }
    fn inflight(&self) -> usize {
        self.activity.inflight.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BackendInfo {
    pub model: String,
    pub port: u16,
    pub pid: Option<u32>,
    pub profile: Profile,
    pub args: Vec<String>,
    pub inflight: usize,
    pub requests: u64,
    pub idle_secs: u64,
    pub uptime_secs: u64,
    pub restarts: u32,
    pub log: PathBuf,
    /// Seconds until idle unload; None = never.
    pub expires_in_secs: Option<u64>,
    /// Actual resident memory of the backend process in bytes, if measurable.
    pub rss_bytes: Option<u64>,
    /// Live prompt-cache & decode telemetry.
    pub telemetry: TelemetrySnapshot,
    /// Per-slot busy & cache assignment state.
    pub slots: Vec<SlotInfo>,
    /// Number of queued requests waiting in the per-client fairness scheduler.
    pub queued_waiters: usize,
    /// Current backend health/recovery state (`"healthy"`, `"recovering"`, `"degraded"`, `"circuit_open"`).
    pub health_state: String,
}

type Slot = Arc<Mutex<Option<Backend>>>;

pub struct Supervisor {
    pub llama: LlamaServer,
    config: std::sync::RwLock<Config>,
    budget: u64,
    cache_dir: PathBuf,
    slots: std::sync::Mutex<HashMap<String, Slot>>,
    recovery: std::sync::Mutex<HashMap<String, CrashState>>,
}

impl Supervisor {
    pub fn new(llama: LlamaServer, config: Config) -> Arc<Supervisor> {
        let budget = config
            .server
            .memory_budget_gb
            .map(|g| (g * (1u64 << 30) as f64) as u64)
            .unwrap_or_else(profile::default_budget);
        let cache_dir = config
            .server
            .cache_dir
            .clone()
            .unwrap_or_else(|| crate::config::home_dir().join(".cache/kiln"));
        Arc::new(Supervisor {
            llama,
            config: std::sync::RwLock::new(config),
            budget,
            cache_dir,
            slots: Default::default(),
            recovery: Default::default(),
        })
    }

    pub fn recovery_states(&self) -> Vec<RecoverySnapshot> {
        let now = Instant::now();
        let guard = self.recovery.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<RecoverySnapshot> =
            guard.iter().map(|(m, st)| st.snapshot(m, now)).collect();
        out.sort_by(|a, b| a.model.cmp(&b.model));
        out
    }

    fn health_state_for(&self, model: &str, uptime: Duration) -> String {
        let mut guard = self.recovery.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = guard.get_mut(model) {
            if uptime >= STABLE_RESET_DURATION && st.state != "healthy" {
                st.mark_stable();
            }
            return st.state.clone();
        }
        "healthy".into()
    }

    pub fn config_snapshot(&self) -> Config {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_model_override(&self, model: &str, ov: ModelOverride) -> Config {
        let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
        cfg.models.insert(model.to_string(), ov);
        cfg.clone()
    }

    pub fn set_mcp_servers(
        &self,
        mcp_servers: std::collections::BTreeMap<String, crate::config::McpConnectorConfig>,
    ) -> Config {
        let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
        cfg.mcp_servers = mcp_servers
            .into_iter()
            .filter_map(|(k, mut v)| {
                let k = k.trim().to_string();
                v.url = v.url.trim().trim_end_matches('/').to_string();
                (!k.is_empty() && !v.url.is_empty()).then_some((k, v))
            })
            .collect();
        cfg.clone()
    }

    pub fn set_remotes(
        &self,
        remotes: std::collections::BTreeMap<String, crate::config::RemoteBackendConfig>,
    ) -> Config {
        let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
        cfg.remotes = remotes
            .into_iter()
            .filter_map(|(k, mut v)| {
                let k = k.trim().to_string();
                v.url = v.url.trim().trim_end_matches('/').to_string();
                (!k.is_empty() && !v.url.is_empty()).then_some((k, v))
            })
            .collect();
        cfg.clone()
    }

    pub fn set_response_cache(&self, enabled: bool) -> Config {
        let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
        cfg.server.response_cache = enabled;
        cfg.clone()
    }

    pub fn set_aliases(&self, aliases: std::collections::BTreeMap<String, String>) -> Config {
        let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
        cfg.aliases = aliases
            .into_iter()
            .filter_map(|(k, v)| {
                let k = k.trim().to_string();
                let v = v.trim().to_string();
                (!k.is_empty() && !v.is_empty()).then_some((k, v))
            })
            .collect();
        cfg.clone()
    }

    pub fn set_server_defaults(
        &self,
        default_model: Option<String>,
        preload_default: Option<bool>,
        allow_shell_exec: Option<bool>,
    ) -> Config {
        let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
        if let Some(dm) = default_model {
            let cleaned = Some(dm.trim().to_string()).filter(|s| !s.is_empty());
            cfg.server.default_model = cleaned.clone();
            if let Some(do_preload) = preload_default {
                if do_preload {
                    if let Some(m) = cleaned {
                        cfg.server.preload = vec![m];
                    }
                } else {
                    cfg.server.preload.clear();
                }
            }
        } else if let Some(do_preload) = preload_default {
            if !do_preload {
                cfg.server.preload.clear();
            } else if let Some(m) = cfg.server.default_model.clone() {
                cfg.server.preload = vec![m];
            }
        }
        if let Some(allow) = allow_shell_exec {
            cfg.server.allow_shell_exec = allow;
        }
        cfg.clone()
    }

    fn pidfile(&self, model: &str) -> PathBuf {
        self.cache_dir
            .join("run")
            .join(format!("{}.pid", sanitize(model)))
    }

    /// Kill llama-server processes left behind by a kiln that was killed without cleanup.
    /// Only processes whose command line still matches the recorded model are touched.
    pub fn reap_orphans(&self) -> usize {
        let Ok(rd) = std::fs::read_dir(self.cache_dir.join("run")) else {
            return 0;
        };
        let mut n = 0;
        for e in rd.flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap_or_default();
            let mut lines = text.lines();
            let (Some(pid), Some(model)) = (
                lines.next().and_then(|p| p.trim().parse::<u32>().ok()),
                lines.next(),
            ) else {
                let _ = std::fs::remove_file(e.path());
                continue;
            };
            let cmd = std::process::Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "command="])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            if cmd.contains("llama-server") && cmd.contains(&format!("--alias {model}")) {
                tracing::warn!(
                    pid,
                    model,
                    "killing orphaned llama-server from a previous kiln"
                );
                let _ = std::process::Command::new("kill")
                    .arg(pid.to_string())
                    .status();
                n += 1;
            }
            let _ = std::fs::remove_file(e.path());
        }
        n
    }

    pub fn budget(&self) -> u64 {
        self.budget
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Start the idle reaper. Call once from inside a tokio runtime.
    pub fn spawn_reaper(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(REAP_INTERVAL).await;
                let Some(sup) = me.upgrade() else { break };
                sup.reap_idle().await;
            }
        });
    }

    fn slot(&self, name: &str) -> Slot {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(name.to_string())
            .or_default()
            .clone()
    }

    fn all_slots(&self) -> Vec<(String, Slot)> {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn profile_for(&self, model: &Model) -> Result<(Profile, ModelOverride, gguf::Metadata)> {
        let path = model
            .path
            .as_ref()
            .ok_or_else(|| anyhow!("{} is not servable", model.name))?;
        let meta = gguf::read_metadata(path)?;
        let ov = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .override_for(&model.name);
        Ok((profile::choose(&meta, model, &ov, self.budget), ov, meta))
    }

    /// Write a bundled chat template to the cache dir (once) and return its path.
    fn template_file(&self, name: &str, body: &str) -> Result<PathBuf> {
        let dir = self.cache_dir.join("templates");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(name);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(body) {
            std::fs::write(&path, body).with_context(|| format!("write {}", path.display()))?;
        }
        Ok(path)
    }

    /// The full command line kiln would run for a model (for `kiln show` and logs).
    pub fn command_for(
        &self,
        model: &Model,
        port: u16,
    ) -> Result<(Profile, Vec<String>, Vec<String>)> {
        let (p, ov, meta) = self.profile_for(model)?;
        let slot_dir =
            (!p.embedding).then(|| self.cache_dir.join("slots").join(sanitize(&model.name)));
        let draft_path = ov.draft_model.as_deref().and_then(|d| {
            let p = PathBuf::from(d);
            if p.is_file() {
                return Some(p);
            }
            let roots = crate::registry::Roots::default_for_home(&crate::config::home_dir());
            crate::registry::Registry::scan(&roots)
                .resolve(d)
                .and_then(|m| m.path.clone())
        });
        let mut args = profile::args(
            model,
            &model.name,
            &p,
            &ov,
            slot_dir.as_deref(),
            draft_path.as_deref(),
        );
        let user_template = ov
            .extra_args
            .iter()
            .any(|a| a.starts_with("--chat-template"));
        if let (Some((name, body)), false) = (profile::fallback_template(&meta), user_template) {
            args.extend([
                "--chat-template-file".into(),
                self.template_file(name, body)?
                    .to_string_lossy()
                    .into_owned(),
            ]);
        }
        args.extend([
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            port.to_string(),
        ]);
        let (kept, dropped) = self.llama.filter_args(args);
        Ok((p, kept, dropped))
    }

    /// Get a ready backend for `model`, starting it if needed (R5), or restarting with exponential
    /// backoff and window capping after a crash (resets automatically after 60s of stable uptime).
    pub async fn acquire(&self, model: &Model) -> Result<Lease> {
        if let Some(reason) = &model.unservable {
            bail!("model {} cannot be served: {reason}", model.name);
        }
        let slot = self.slot(&model.name);
        let mut guard = slot.lock().await;
        if let Some(b) = guard.as_mut() {
            let status = b.child.try_wait();
            if matches!(status, Ok(None)) {
                if b.started.elapsed() >= STABLE_RESET_DURATION {
                    let mut rec = self.recovery.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(st) = rec.get_mut(&model.name) {
                        st.mark_stable();
                    }
                }
                return Ok(b.lease());
            }
            let tail = log_tail(&b.log_path, 15);
            let uptime = b.started.elapsed();
            let err_summary = format!("backend exited unexpectedly ({status:?})");
            *guard = None;

            let (delay, total_restarts) = {
                let mut rec = self.recovery.lock().unwrap_or_else(|e| e.into_inner());
                let st = rec.entry(model.name.clone()).or_default();
                match st.record_crash(Instant::now(), uptime, err_summary.clone()) {
                    Ok(d) => (d, st.total_restarts),
                    Err(wait_secs) => {
                        bail!(
                            "backend for {} tripped crash circuit breaker ({MAX_CRASHES_PER_WINDOW} crashes in {}s); retry in {wait_secs}s; log tail:\n{tail}",
                            model.name,
                            CRASH_WINDOW.as_secs()
                        );
                    }
                }
            };
            tracing::warn!(
                model = %model.name,
                restarts = total_restarts,
                backoff_ms = delay.as_millis() as u64,
                ?status,
                "backend exited; retrying after exponential backoff"
            );
            tokio::time::sleep(delay).await;
            return match self.start(model, total_restarts).await {
                Ok(nb) => {
                    let lease = nb.lease();
                    *guard = Some(nb);
                    let mut rec = self.recovery.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(st) = rec.get_mut(&model.name) {
                        st.mark_recovered();
                    }
                    Ok(lease)
                }
                Err(e) => {
                    let mut rec = self.recovery.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(st) = rec.get_mut(&model.name) {
                        st.last_error = Some(format!("{e:#}"));
                    }
                    Err(anyhow!("{e:#}\nprevious crash log:\n{tail}"))
                }
            };
        }

        // Check active circuit-breaker cooldown before cold-starting a repeatedly crashing model.
        {
            let mut rec = self.recovery.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(st) = rec.get_mut(&model.name) {
                let now = Instant::now();
                st.prune_window(now);
                if st.state == "circuit_open" {
                    if let Some(until) = st.backoff_until {
                        if until > now {
                            let rem = until.duration_since(now).as_secs().max(1);
                            bail!(
                                "backend for {} is in crash cooldown ({} crashes in {}s); retry in {rem}s",
                                model.name,
                                st.window_crashes.len(),
                                CRASH_WINDOW.as_secs()
                            );
                        }
                    }
                    // Cooldown expired — allow a probe restart.
                    st.state = "recovering".into();
                    st.backoff_until = None;
                }
            }
        }

        let prior_restarts = self
            .recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&model.name)
            .map_or(0, |st| st.total_restarts);
        match self.start(model, prior_restarts).await {
            Ok(nb) => {
                let lease = nb.lease();
                *guard = Some(nb);
                let mut rec = self.recovery.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(st) = rec.get_mut(&model.name) {
                    st.mark_recovered();
                }
                Ok(lease)
            }
            Err(e) => {
                let mut rec = self.recovery.lock().unwrap_or_else(|e| e.into_inner());
                let st = rec.entry(model.name.clone()).or_default();
                let _ = st.record_crash(Instant::now(), Duration::ZERO, format!("{e:#}"));
                Err(e)
            }
        }
    }

    async fn start(&self, model: &Model, restarts: u32) -> Result<Backend> {
        let (profile, _, meta) = self.profile_for(model)?;
        let supports_thinking = meta.supports_thinking();
        self.make_room(&model.name, profile.est_bytes).await;
        let port = free_port()?;
        let (profile, args, dropped) = self.command_for(model, port)?;
        if !dropped.is_empty() {
            tracing::warn!(model = %model.name, ?dropped, "llama-server build lacks these flags; dropped");
        }
        let logs = self.cache_dir.join("logs");
        std::fs::create_dir_all(&logs).with_context(|| format!("create {}", logs.display()))?;
        let slot_dir =
            (!profile.embedding).then(|| self.cache_dir.join("slots").join(sanitize(&model.name)));
        if let Some(dir) = &slot_dir {
            let _ = std::fs::create_dir_all(dir);
        }
        let log_path = logs.join(format!("{}.log", sanitize(&model.name)));
        let log = std::fs::File::create(&log_path)?;
        tracing::info!(model = %model.name, port, parallel = profile.parallel, ctx = profile.ctx_per_slot,
            kv = %profile.kv_type, spec = %profile.spec_type, reasoning = %profile.reasoning,
            notes = ?profile.notes, "starting llama-server");
        tracing::debug!("{} {}", self.llama.path.display(), args.join(" "));
        let mut child = Command::new(&self.llama.path)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawn {}", self.llama.path.display()))?;
        let pidfile = self.pidfile(&model.name);
        if let Some(pid) = child.id() {
            if let Some(parent) = pidfile.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&pidfile, format!("{pid}\n{}\n", model.name));
        }
        let t0 = Instant::now();
        if let Err(e) = wait_healthy(&mut child, port, HEALTH_TIMEOUT).await {
            let _ = std::fs::remove_file(&pidfile);
            let _ = child.start_kill();
            let _ = child.wait().await;
            bail!(
                "{} failed to start: {e:#}\nlog tail ({}):\n{}",
                model.name,
                log_path.display(),
                log_tail(&log_path, 20)
            );
        }
        tracing::info!(model = %model.name, port, secs = format!("{:.2}", t0.elapsed().as_secs_f32()), "backend ready");
        let cfg_snap = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let keep = cfg_snap.keep_alive();
        let model_mtime_secs = model
            .modified
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let fp = CacheFingerprint {
            model_id: if model.digest.is_empty() {
                model.name.clone()
            } else {
                model.digest.clone()
            },
            model_size: model.size,
            model_mtime_secs,
            llama_version: self.llama.version.clone(),
            kv_type: profile.kv_type.clone(),
            ctx_per_slot: profile.ctx_per_slot,
            parallel: profile.parallel,
        };
        let router = SlotRouter::new_with_config(
            profile.parallel,
            slot_dir,
            Some(&fp),
            cfg_snap.max_disk_cache_bytes(),
        );
        Ok(Backend {
            child,
            port,
            model: model.clone(),
            profile,
            supports_thinking,
            args,
            started: Instant::now(),
            restarts,
            log_path,
            pidfile,
            router,
            activity: Arc::new(Activity {
                inflight: AtomicUsize::new(0),
                last_used_ms: AtomicU64::new(now_ms()),
                keep_alive_ms: AtomicU64::new(u64::try_from(keep.as_millis()).unwrap_or(u64::MAX)),
                requests: AtomicU64::new(0),
            }),
        })
    }

    /// R6: unload least-recently-used idle backends until `need` more bytes fit in the budget.
    async fn make_room(&self, for_model: &str, need: u64) {
        loop {
            let mut used = 0u64;
            let mut lru: Option<(Duration, Slot, String)> = None;
            for (name, slot) in self.all_slots() {
                if name == for_model {
                    continue;
                }
                let Ok(g) = slot.try_lock() else { continue }; // loading or busy elsewhere: leave it
                let Some(b) = g.as_ref() else { continue };
                used += b.profile.est_bytes;
                if b.inflight() == 0 && lru.as_ref().is_none_or(|(idle, _, _)| b.idle_for() > *idle)
                {
                    lru = Some((b.idle_for(), slot.clone(), name.clone()));
                }
            }
            if used + need <= self.budget {
                return;
            }
            let Some((_, slot, name)) = lru else {
                tracing::warn!(
                    for_model,
                    "memory budget exceeded and nothing idle to unload; starting anyway"
                );
                return;
            };
            tracing::info!(unload = %name, for_model, "unloading least recently used model to make room");
            stop_slot(&slot).await;
        }
    }

    async fn reap_idle(&self) {
        for (name, slot) in self.all_slots() {
            let Ok(mut g) = slot.try_lock() else { continue };
            let Some(b) = g.as_mut() else { continue };
            if let Ok(Some(status)) = b.child.try_wait() {
                tracing::warn!(model = %name, %status, "backend exited while idle");
                continue; // next acquire restarts it (once)
            }
            let keep = b.activity.keep_alive_ms.load(Ordering::Relaxed);
            if b.inflight() == 0 && keep != u64::MAX && b.idle_for() >= Duration::from_millis(keep)
            {
                tracing::info!(model = %name, idle_secs = b.idle_for().as_secs(), "unloading idle model");
                if let Some(b) = g.take() {
                    stop_backend(b).await;
                }
            }
        }
    }

    /// Stop one model. Returns false if it was not loaded.
    pub async fn stop(&self, name: &str) -> bool {
        let slot = self
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned();
        match slot {
            Some(s) => stop_slot(&s).await,
            None => false,
        }
    }

    pub async fn shutdown(&self) {
        for (_, slot) in self.all_slots() {
            stop_slot(&slot).await;
        }
    }

    pub async fn status(&self) -> Vec<BackendInfo> {
        let mut out = vec![];
        for (_, slot) in self.all_slots() {
            let Ok(g) = slot.try_lock() else { continue };
            let Some(b) = g.as_ref() else { continue };
            let keep = b.activity.keep_alive_ms.load(Ordering::Relaxed);
            let idle = b.idle_for();
            let pid = b.child.id();
            out.push(BackendInfo {
                model: b.model.name.clone(),
                port: b.port,
                pid,
                profile: b.profile.clone(),
                args: b.args.clone(),
                inflight: b.inflight(),
                requests: b.activity.requests.load(Ordering::Relaxed),
                idle_secs: idle.as_secs(),
                uptime_secs: b.started.elapsed().as_secs(),
                restarts: b.restarts,
                log: b.log_path.clone(),
                expires_in_secs: (keep != u64::MAX)
                    .then(|| Duration::from_millis(keep).saturating_sub(idle).as_secs()),
                rss_bytes: pid.and_then(process_rss_bytes),
                telemetry: b.router.telemetry.snapshot(b.router.slot_dir()),
                slots: b.router.slot_states(),
                queued_waiters: b.router.queued_waiters(),
                health_state: self.health_state_for(&b.model.name, b.started.elapsed()),
            });
        }
        out.sort_by(|a, b| a.model.cmp(&b.model));
        out
    }
}

async fn stop_slot(slot: &Slot) -> bool {
    let mut g = slot.lock().await;
    match g.take() {
        Some(b) => {
            stop_backend(b).await;
            true
        }
        None => false,
    }
}

async fn stop_backend(mut b: Backend) {
    let _ = b.child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(10), b.child.wait()).await;
    let _ = std::fs::remove_file(&b.pidfile);
}

fn free_port() -> Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

async fn wait_healthy(child: &mut Child, port: u16, timeout: Duration) -> Result<()> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()?;
    let url = format!("http://127.0.0.1:{port}/health");
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            bail!("llama-server exited during startup ({status})");
        }
        if let Ok(r) = client.get(&url).send().await {
            if r.status().is_success() {
                return Ok(());
            }
        }
        if Instant::now() > deadline {
            bail!("not healthy after {}s", timeout.as_secs());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn process_rss_bytes(pid: u32) -> Option<u64> {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let kb: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    Some(kb * 1024)
}

pub fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn log_tail(path: &Path, n: usize) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELP: &str = "-m,    --model FNAME\n-np,   --parallel N    slots\n--kv-unified, -no-kvu, --no-kv-unified\n--cache-reuse N\n-c,    --ctx-size N\n--port PORT\n--spec-type none,ngram-mod\n";

    #[test]
    fn flag_matching_is_whole_word() {
        assert!(supports_flag(HELP, "--parallel"));
        assert!(supports_flag(HELP, "-np"));
        assert!(supports_flag(HELP, "--kv-unified"));
        assert!(supports_flag(HELP, "-c"));
        assert!(!supports_flag(HELP, "--cache-ram"));
        assert!(!supports_flag(HELP, "--kv")); // prefix of --kv-unified
        assert!(!supports_flag(HELP, "-n"));
    }

    #[test]
    fn filters_unknown_flags_with_values() {
        let args: Vec<String> =
            "-m /x/blob -np 4 --cache-ram 8192 --kv-unified --draft 16 -c 1024 --metrics"
                .split(' ')
                .map(String::from)
                .collect();
        let (kept, dropped) = filter_args(HELP, args);
        assert_eq!(kept.join(" "), "-m /x/blob -np 4 --kv-unified -c 1024");
        assert_eq!(dropped, vec!["--cache-ram 8192", "--draft 16", "--metrics"]);
    }

    #[test]
    fn sanitizes_names() {
        assert_eq!(sanitize("gpt-oss:20b"), "gpt-oss_20b");
        assert_eq!(sanitize("hf:org/repo/f"), "hf_org_repo_f");
    }

    #[test]
    fn crash_recovery_backoff_window_cap_and_stability_reset() {
        assert_eq!(crash_backoff_ms(1), 500);
        assert_eq!(crash_backoff_ms(2), 1_000);
        assert_eq!(crash_backoff_ms(3), 2_000);
        assert_eq!(crash_backoff_ms(4), 4_000);
        assert_eq!(crash_backoff_ms(5), 8_000);
        assert_eq!(crash_backoff_ms(6), 16_000);
        assert_eq!(crash_backoff_ms(10), 16_000);

        let now = Instant::now();
        let mut st = CrashState::default();
        for attempt in 1..=MAX_CRASHES_PER_WINDOW {
            let d = st
                .record_crash(now, Duration::from_secs(5), format!("crash #{attempt}"))
                .expect("within window cap");
            assert_eq!(d.as_millis() as u64, crash_backoff_ms(attempt));
            assert_eq!(st.state, "recovering");
        }
        // Exceeding MAX_CRASHES_PER_WINDOW trips circuit breaker
        let tripped = st.record_crash(now, Duration::from_secs(5), "crash overflow".into());
        assert!(tripped.is_err());
        assert_eq!(st.state, "circuit_open");

        // Stable uptime resets consecutive failure counter & returns to healthy
        st.mark_stable();
        assert_eq!(st.consecutive_failures, 0);
        assert_eq!(st.state, "healthy");
    }
}
