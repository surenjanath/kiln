//! Prefix-aware slot routing, single-flight shared-prefix prefill, and persistent disk KV caching (R10).
//!
//! Why this exists:
//! 1. **Session slot pinning**: Interleaved multi-turn agents hash to distinct `id_slot`s based on
//!    their conversation root (`tools + system + first user message`), eliminating prompt-cache thrash.
//! 2. **Shared-prefix single-flight + disk KV cache**: When multiple agents share a long prefix
//!    (system prompt + tool schemas, or a long shared file/context), Kiln prefills the exact shared
//!    prefix ONCE, saves the slot state to NVMe (`--slot-save-path`), and restores it into other
//!    agents' slots in ~70 ms instead of re-prefilling 8k–32k tokens repeatedly.

use crate::registry::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Notify};

/// Minimum character length for a shared prefix to be worth single-flight warming & disk caching.
const MIN_SHARED_PREFIX_CHARS: usize = 600;
/// Maximum cached prefix files kept on disk per model before LRU pruning.
const MAX_DISK_PREFIX_FILES: usize = 16;
/// Default total disk KV cache cap across all models (8 GiB).
pub const DEFAULT_MAX_DISK_CACHE_BYTES: u64 = 8 * (1u64 << 30);

/// Version fingerprint stored alongside saved NVMe KV slots (`cache_manifest.json`).
/// Any mismatch in model bytes/mtime, `llama.cpp` build, KV quantization, or context invalidates
/// stale `.bin` files immediately so incompatible state is never loaded silently.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheFingerprint {
    pub model_id: String,
    pub model_size: u64,
    pub model_mtime_secs: u64,
    pub llama_version: String,
    pub kv_type: String,
    pub ctx_per_slot: u32,
    pub parallel: u32,
}

/// Verify `<slot_dir>/cache_manifest.json` against `expected`. If missing or mismatched,
/// purge all stale `pfx_*.bin` files in `slot_dir` and write the new manifest atomically.
/// Returns the number of stale files purged.
pub fn ensure_cache_version(slot_dir: &Path, expected: &CacheFingerprint) -> usize {
    let manifest_path = slot_dir.join("cache_manifest.json");
    let matches_existing = std::fs::read_to_string(&manifest_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<CacheFingerprint>(&raw).ok())
        .is_some_and(|existing| existing == *expected);
    if matches_existing {
        return 0;
    }
    let mut purged = 0usize;
    if let Ok(rd) = std::fs::read_dir(slot_dir) {
        for ent in rd.flatten() {
            let name = ent.file_name();
            if name
                .to_str()
                .is_some_and(|s| s.starts_with("pfx_") && s.ends_with(".bin"))
                && std::fs::remove_file(ent.path()).is_ok()
            {
                purged += 1;
            }
        }
    }
    if std::fs::create_dir_all(slot_dir).is_ok() {
        if let Ok(json) = serde_json::to_string_pretty(expected) {
            let tmp = slot_dir.join("cache_manifest.json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &manifest_path);
            }
        }
    }
    if purged > 0 {
        tracing::info!(
            dir = %slot_dir.display(),
            purged,
            llama_version = %expected.llama_version,
            "invalidated stale NVMe slot cache after model/llama.cpp/profile change"
        );
    }
    purged
}

#[derive(Debug, Clone)]
pub struct PrefixPlan {
    /// Stable 64-bit hash of the conversation root (pins multi-turn sessions to one slot).
    pub session_key: u64,
    /// Primary shared prefix to warm on a cold miss (most reusable across parallel agents).
    pub shared: Option<SharedPrefix>,
    /// Ordered hierarchy of candidate shared prefixes (longest/most-specific -> broadest),
    /// enabling SGLang-style Radix prefix matching across multi-turn branches, shared docs,
    /// and shared system+tools prompts.
    pub prefixes: Vec<SharedPrefix>,
}

#[derive(Debug, Clone)]
pub struct SharedPrefix {
    /// Short hex hash used as filename `pfx_<key>.bin`.
    pub key: String,
    /// Messages array to render via `/apply-template`.
    pub messages: Vec<Value>,
    /// Optional OpenAI `tools` array (included in template rendering when present).
    pub tools: Option<Value>,
    /// If set, trim the rendered prompt right AFTER this anchor (partial user message prefix).
    pub trim_after: Option<String>,
    /// If set, trim the rendered prompt right BEFORE this sentinel (system+tools prefix).
    pub trim_before: Option<String>,
}

impl SharedPrefix {
    pub fn filename(&self) -> String {
        format!("pfx_{}.bin", self.key)
    }
}

#[derive(Debug, Default)]
struct SlotEntry {
    busy: bool,
    session_key: Option<u64>,
    prefix_key: Option<String>,
    last_used: Option<Instant>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SlotInfo {
    pub id: usize,
    pub busy: bool,
    pub has_session: bool,
    pub prefix_key: Option<String>,
    pub idle_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiskPrefixFile {
    pub model_dir: String,
    pub filename: String,
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub struct Telemetry {
    pub prompt_tokens: AtomicU64,
    pub cached_tokens: AtomicU64,
    pub completion_tokens: AtomicU64,
    pub draft_accepted: AtomicU64,
    pub draft_total: AtomicU64,
    pub slot_session_hits: AtomicU64,
    pub radix_prefix_hits: AtomicU64,
    pub disk_cache_hits: AtomicU64,
    pub disk_cache_saves: AtomicU64,
    /// Sum of completion generation time in microseconds (for avg tok/s).
    pub eval_us: AtomicU64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TelemetrySnapshot {
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub cache_hit_rate: f64,
    pub completion_tokens: u64,
    pub avg_decode_tps: f64,
    pub draft_accepted: u64,
    pub draft_total: u64,
    pub slot_session_hits: u64,
    pub radix_prefix_hits: u64,
    pub disk_cache_hits: u64,
    pub disk_cache_saves: u64,
    pub disk_prefix_files: usize,
}

impl Telemetry {
    pub fn record(
        &self,
        prompt_n: u64,
        cache_n: u64,
        predicted_n: u64,
        predicted_ms: f64,
        draft_acc: u64,
        draft_tot: u64,
    ) {
        self.prompt_tokens
            .fetch_add(prompt_n + cache_n, Ordering::Relaxed);
        self.cached_tokens.fetch_add(cache_n, Ordering::Relaxed);
        self.completion_tokens
            .fetch_add(predicted_n, Ordering::Relaxed);
        self.draft_accepted.fetch_add(draft_acc, Ordering::Relaxed);
        self.draft_total.fetch_add(draft_tot, Ordering::Relaxed);
        if predicted_ms > 0.0 {
            self.eval_us
                .fetch_add((predicted_ms * 1000.0) as u64, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self, slot_dir: Option<&Path>) -> TelemetrySnapshot {
        let prompt_tokens = self.prompt_tokens.load(Ordering::Relaxed);
        let cached_tokens = self.cached_tokens.load(Ordering::Relaxed);
        let completion_tokens = self.completion_tokens.load(Ordering::Relaxed);
        let eval_us = self.eval_us.load(Ordering::Relaxed);
        let cache_hit_rate = if prompt_tokens > 0 {
            cached_tokens as f64 / prompt_tokens as f64
        } else {
            0.0
        };
        let avg_decode_tps = if eval_us > 0 {
            completion_tokens as f64 / (eval_us as f64 / 1_000_000.0)
        } else {
            0.0
        };
        let disk_prefix_files = slot_dir
            .and_then(|d| std::fs::read_dir(d).ok())
            .map(|rd| {
                rd.flatten()
                    .filter(|e| {
                        e.file_name()
                            .to_str()
                            .is_some_and(|n| n.starts_with("pfx_") && n.ends_with(".bin"))
                    })
                    .count()
            })
            .unwrap_or(0);
        TelemetrySnapshot {
            prompt_tokens,
            cached_tokens,
            cache_hit_rate,
            completion_tokens,
            avg_decode_tps,
            draft_accepted: self.draft_accepted.load(Ordering::Relaxed),
            draft_total: self.draft_total.load(Ordering::Relaxed),
            slot_session_hits: self.slot_session_hits.load(Ordering::Relaxed),
            radix_prefix_hits: self.radix_prefix_hits.load(Ordering::Relaxed),
            disk_cache_hits: self.disk_cache_hits.load(Ordering::Relaxed),
            disk_cache_saves: self.disk_cache_saves.load(Ordering::Relaxed),
            disk_prefix_files,
        }
    }
}

struct FairWaiter {
    id: u64,
    client_id: String,
    session_key: u64,
    notify: Arc<Notify>,
    granted: bool,
}

#[derive(Default)]
struct FairState {
    next_id: u64,
    active_by_client: HashMap<String, usize>,
    waiters: VecDeque<FairWaiter>,
}

impl FairState {
    fn inc_active(&mut self, client_id: &str) {
        *self
            .active_by_client
            .entry(client_id.to_string())
            .or_insert(0) += 1;
    }

    fn dec_active(&mut self, client_id: &str) {
        if let Some(cnt) = self.active_by_client.get_mut(client_id) {
            if *cnt <= 1 {
                self.active_by_client.remove(client_id);
            } else {
                *cnt -= 1;
            }
        }
    }

    fn has_other_granted(&self, my_id: Option<u64>) -> bool {
        self.waiters
            .iter()
            .any(|w| w.granted && Some(w.id) != my_id)
    }

    fn wake_fairest(&mut self, freed_session: Option<u64>) {
        // Pick the waiting client with the FEWEST currently active slots so one client
        // streaming burst requests cannot starve other agents across the parallel slots.
        // Ties break by matching the freed slot's session affinity, then FIFO arrival id.
        let best_idx = self
            .waiters
            .iter()
            .enumerate()
            .filter(|(_, w)| !w.granted)
            .min_by_key(|(_, w)| {
                let active = self
                    .active_by_client
                    .get(&w.client_id)
                    .copied()
                    .unwrap_or(0);
                let affinity_miss = freed_session != Some(w.session_key);
                (active, affinity_miss, w.id)
            })
            .map(|(i, _)| i);
        if let Some(i) = best_idx {
            if let Some(w) = self.waiters.get_mut(i) {
                w.granted = true;
                w.notify.notify_one();
            }
        }
    }
}

/// Manages slot pinning, per-client fairness scheduling, shared-prefix single-flight warming,
/// and disk KV cache for one backend.
pub struct SlotRouter {
    slots: StdMutex<Vec<SlotEntry>>,
    fair: StdMutex<FairState>,
    prefix_locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    slot_dir: Option<PathBuf>,
    max_disk_cache_bytes: u64,
    pub telemetry: Arc<Telemetry>,
}

/// RAII guard holding a pinned `id_slot` for the lifetime of an upstream request/stream.
pub struct SlotGuard {
    pub id_slot: usize,
    client_id: String,
    router: Arc<SlotRouter>,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut slots = self.router.slots.lock().unwrap_or_else(|e| e.into_inner());
        let mut fair = self.router.fair.lock().unwrap_or_else(|e| e.into_inner());
        let freed_session = if let Some(s) = slots.get_mut(self.id_slot) {
            s.busy = false;
            s.last_used = Some(Instant::now());
            s.session_key
        } else {
            None
        };
        fair.dec_active(&self.client_id);
        fair.wake_fairest(freed_session);
    }
}

struct WaiterCleanup<'a> {
    router: &'a SlotRouter,
    waiter_id: Option<u64>,
}

impl Drop for WaiterCleanup<'_> {
    fn drop(&mut self) {
        if let Some(wid) = self.waiter_id.take() {
            let mut fair = self.router.fair.lock().unwrap_or_else(|e| e.into_inner());
            let mut was_granted = false;
            if let Some(pos) = fair.waiters.iter().position(|w| w.id == wid) {
                if let Some(w) = fair.waiters.remove(pos) {
                    was_granted = w.granted;
                }
            }
            if was_granted {
                fair.wake_fairest(None);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchKind {
    SessionHit,
    PrefixHit,
    Cold,
}

impl SlotRouter {
    pub fn new(parallel: u32, slot_dir: Option<PathBuf>) -> Arc<Self> {
        Self::new_with_config(parallel, slot_dir, None, DEFAULT_MAX_DISK_CACHE_BYTES)
    }

    pub fn new_with_config(
        parallel: u32,
        slot_dir: Option<PathBuf>,
        fingerprint: Option<&CacheFingerprint>,
        max_disk_cache_bytes: u64,
    ) -> Arc<Self> {
        if let (Some(dir), Some(fp)) = (&slot_dir, fingerprint) {
            ensure_cache_version(dir, fp);
        }
        let n = parallel.max(1) as usize;
        let slots = (0..n).map(|_| SlotEntry::default()).collect();
        Arc::new(Self {
            slots: StdMutex::new(slots),
            fair: StdMutex::new(FairState::default()),
            prefix_locks: StdMutex::new(HashMap::new()),
            slot_dir,
            max_disk_cache_bytes: max_disk_cache_bytes.max(64 << 20),
            telemetry: Arc::new(Telemetry::default()),
        })
    }

    pub fn slot_dir(&self) -> Option<&Path> {
        self.slot_dir.as_deref()
    }

    pub fn queued_waiters(&self) -> usize {
        self.fair
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiters
            .len()
    }

    pub fn slot_states(&self) -> Vec<SlotInfo> {
        let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots
            .iter()
            .enumerate()
            .map(|(id, s)| SlotInfo {
                id,
                busy: s.busy,
                has_session: s.session_key.is_some(),
                prefix_key: s.prefix_key.clone(),
                idle_secs: s.last_used.map(|t| t.elapsed().as_secs()),
            })
            .collect()
    }

    fn prefix_lock(&self, key: &str) -> Arc<AsyncMutex<()>> {
        self.prefix_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    /// Acquire the best slot for `plan`, using `session_key` as the default fairness client ID.
    pub async fn prepare(
        self: &Arc<Self>,
        client: &reqwest::Client,
        base_url: &str,
        plan: &PrefixPlan,
    ) -> SlotGuard {
        self.prepare_for_client(client, base_url, plan, None).await
    }

    /// Acquire the best slot for `plan` under per-client fairness scheduling (`client_id`),
    /// and automatically warm or restore a shared prefix from NVMe disk cache when beneficial.
    pub async fn prepare_for_client(
        self: &Arc<Self>,
        client: &reqwest::Client,
        base_url: &str,
        plan: &PrefixPlan,
        client_id: Option<&str>,
    ) -> SlotGuard {
        let cid = client_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("sess:{:016x}", plan.session_key));
        let (slot_id, kind) = self.acquire_slot(plan, &cid).await;
        let guard = SlotGuard {
            id_slot: slot_id,
            client_id: cid,
            router: self.clone(),
        };

        if kind == MatchKind::SessionHit {
            self.telemetry
                .slot_session_hits
                .fetch_add(1, Ordering::Relaxed);
            return guard;
        }
        if kind == MatchKind::PrefixHit {
            self.telemetry
                .radix_prefix_hits
                .fetch_add(1, Ordering::Relaxed);
            return guard;
        }

        // Cold slot + hierarchical radix prefixes:
        // 1. Fast path (lock-free!): restore the LONGEST already-cached prefix file on NVMe.
        if let Some(dir) = &self.slot_dir {
            let candidates: Vec<&SharedPrefix> = if !plan.prefixes.is_empty() {
                plan.prefixes.iter().collect()
            } else {
                plan.shared.iter().collect()
            };
            for cand in &candidates {
                let file_path = dir.join(cand.filename());
                if file_path.is_file()
                    && restore_slot(client, base_url, slot_id, &cand.filename()).await
                {
                    self.mark_prefix(slot_id, &cand.key);
                    self.telemetry
                        .disk_cache_hits
                        .fetch_add(1, Ordering::Relaxed);
                    return guard;
                }
            }

            // 2. Single-flight warm the primary shared prefix. Crucially, if another concurrent
            // worker just finished saving it while we waited for the lock, DROP the lock BEFORE
            // calling `restore_slot` so all waiting agents restore from NVMe in parallel!
            if let Some(shared) = plan.shared.as_ref().or_else(|| candidates.first().copied()) {
                let file_path = dir.join(shared.filename());
                let lock = self.prefix_lock(&shared.key);
                let pfx_guard = lock.lock().await;
                if file_path.is_file() {
                    drop(pfx_guard);
                    if restore_slot(client, base_url, slot_id, &shared.filename()).await {
                        self.mark_prefix(slot_id, &shared.key);
                        self.telemetry
                            .disk_cache_hits
                            .fetch_add(1, Ordering::Relaxed);
                        return guard;
                    }
                } else {
                    if warm_and_save_prefix(client, base_url, slot_id, shared).await {
                        self.mark_prefix(slot_id, &shared.key);
                        self.telemetry
                            .disk_cache_saves
                            .fetch_add(1, Ordering::Relaxed);
                        prune_old_prefixes(dir, MAX_DISK_PREFIX_FILES);
                        if let Some(slots_root) = dir.parent() {
                            prune_disk_cache_to_budget(slots_root, self.max_disk_cache_bytes);
                        }
                    }
                    drop(pfx_guard);
                }
            }
        }

        guard
    }

    fn mark_prefix(&self, slot_id: usize, key: &str) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = slots.get_mut(slot_id) {
            s.prefix_key = Some(key.to_string());
        }
    }

    fn try_claim_idle_slot(
        slots: &mut [SlotEntry],
        plan: &PrefixPlan,
        pfx_keys: &[&str],
    ) -> Option<(usize, MatchKind)> {
        // 1. Exact idle session hit (zero cache thrash across interleaved turns)
        if let Some((i, s)) = slots
            .iter_mut()
            .enumerate()
            .find(|(_, s)| !s.busy && s.session_key == Some(plan.session_key))
        {
            s.busy = true;
            return Some((i, MatchKind::SessionHit));
        }
        // 2. Hierarchical Radix RAM hit: match longest shared prefix already sitting in an idle slot
        // (avoids even NVMe disk restore!). Check unpinned slots first, then pinned idle slots.
        for &pk in pfx_keys {
            if let Some((i, s)) = slots.iter_mut().enumerate().find(|(_, s)| {
                !s.busy && s.prefix_key.as_deref() == Some(pk) && s.session_key.is_none()
            }) {
                s.busy = true;
                s.session_key = Some(plan.session_key);
                return Some((i, MatchKind::PrefixHit));
            }
        }
        // 3. Empty idle slot first, else least-recently-used idle slot
        let pick = slots
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.busy)
            .min_by_key(|(_, s)| (s.session_key.is_some(), s.last_used));
        if let Some((i, _)) = pick {
            let s = &mut slots[i];
            s.busy = true;
            let matched_pfx = s
                .prefix_key
                .as_deref()
                .is_some_and(|existing| pfx_keys.contains(&existing));
            let kind = if matched_pfx {
                MatchKind::PrefixHit
            } else {
                s.prefix_key = None;
                MatchKind::Cold
            };
            s.session_key = Some(plan.session_key);
            return Some((i, kind));
        }
        None
    }

    async fn acquire_slot(&self, plan: &PrefixPlan, client_id: &str) -> (usize, MatchKind) {
        let pfx_keys: Vec<&str> = if !plan.prefixes.is_empty() {
            plan.prefixes.iter().map(|s| s.key.as_str()).collect()
        } else {
            plan.shared.iter().map(|s| s.key.as_str()).collect()
        };
        let mut cleanup = WaiterCleanup {
            router: self,
            waiter_id: None,
        };
        let mut my_notify: Option<Arc<Notify>> = None;

        loop {
            {
                let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
                let mut fair = self.fair.lock().unwrap_or_else(|e| e.into_inner());
                let my_granted = cleanup
                    .waiter_id
                    .is_some_and(|wid| fair.waiters.iter().any(|w| w.id == wid && w.granted));
                let may_claim = my_granted
                    || (fair.waiters.is_empty() && !fair.has_other_granted(cleanup.waiter_id));
                if may_claim {
                    if let Some((i, kind)) = Self::try_claim_idle_slot(&mut slots, plan, &pfx_keys)
                    {
                        if let Some(wid) = cleanup.waiter_id.take() {
                            if let Some(pos) = fair.waiters.iter().position(|w| w.id == wid) {
                                fair.waiters.remove(pos);
                            }
                        }
                        fair.inc_active(client_id);
                        return (i, kind);
                    }
                }
                if cleanup.waiter_id.is_none() {
                    fair.next_id = fair.next_id.wrapping_add(1).max(1);
                    let wid = fair.next_id;
                    let n = Arc::new(Notify::new());
                    fair.waiters.push_back(FairWaiter {
                        id: wid,
                        client_id: client_id.to_string(),
                        session_key: plan.session_key,
                        notify: n.clone(),
                        granted: false,
                    });
                    cleanup.waiter_id = Some(wid);
                    my_notify = Some(n);
                }
            }
            if let Some(ref n) = my_notify {
                let _ = tokio::time::timeout(Duration::from_millis(200), n.notified()).await;
            }
        }
    }
}

/// Extract a deterministic `PrefixPlan` from an OpenAI `/v1/chat/completions` JSON request.
/// Returns `None` if the request has no messages or contains multimodal non-text content in the root.
pub fn plan_from_chat(req: &Value) -> Option<PrefixPlan> {
    let msgs = req.get("messages")?.as_array()?;
    if msgs.is_empty() {
        return None;
    }
    let tools = req
        .get("tools")
        .filter(|t| t.as_array().is_some_and(|a| !a.is_empty()));
    let tools_str = tools.map(|t| t.to_string()).unwrap_or_default();

    // Collect leading system/developer messages + first user message to identify the conversation root.
    let mut sys_msgs: Vec<Value> = vec![];
    let mut sys_text = String::new();
    let mut first_user: Option<&str> = None;

    for m in msgs {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "system" | "developer" => {
                if let Some(c) = m.get("content").and_then(Value::as_str) {
                    sys_msgs.push(m.clone());
                    sys_text.push_str(c);
                    sys_text.push('\n');
                }
            }
            "user" if first_user.is_none() => {
                // Skip multimodal array content for prefix caching to stay safe.
                let content = m.get("content").and_then(Value::as_str)?;
                first_user = Some(content);
                break;
            }
            _ => {}
        }
    }

    let root_user = first_user.unwrap_or("");
    let session_input = format!("T:{tools_str}\nS:{sys_text}\nU:{root_user}");
    let session_key = fnv1a_64(session_input.as_bytes());

    // Build an ordered Radix hierarchy of reusable shared prefixes (longest -> broadest):
    // L1: Multi-turn branch prefix (all leading messages before the final user message)
    // L2: Shared document / root user prefix (tools + system + shared bulk of first user message)
    // L3: Shared system + tools prefix (always reusable across agents with completely different tasks!)
    let (shared, prefixes) =
        build_prefix_hierarchy(msgs, &sys_msgs, &sys_text, tools, &tools_str, root_user);

    Some(PrefixPlan {
        session_key,
        shared,
        prefixes,
    })
}

fn build_prefix_hierarchy(
    msgs: &[Value],
    sys_msgs: &[Value],
    sys_text: &str,
    tools: Option<&Value>,
    tools_str: &str,
    first_user: &str,
) -> (Option<SharedPrefix>, Vec<SharedPrefix>) {
    const SENTINEL: &str = "__KILN_PREFIX_SENTINEL_9f3a__";
    let mut prefixes: Vec<SharedPrefix> = Vec::with_capacity(3);
    let mut user_was_split = false;

    // Level 1: Multi-turn branch prefix (e.g. forked chat / tree-of-thought / recursive agent branch).
    // Include everything before the last user message when there are >= 3 messages and all are text.
    if msgs.len() >= 3
        && msgs
            .last()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("user")
    {
        let prefix_slice = &msgs[..msgs.len() - 1];
        let all_text = prefix_slice
            .iter()
            .all(|m| m.get("content").and_then(Value::as_str).is_some());
        if all_text {
            let branch_chars: usize = prefix_slice
                .iter()
                .filter_map(|m| m.get("content").and_then(Value::as_str))
                .map(str::len)
                .sum();
            if branch_chars + tools_str.len() >= MIN_SHARED_PREFIX_CHARS {
                let mut hash_in = format!("B1\n{tools_str}\n");
                for m in prefix_slice {
                    let r = m.get("role").and_then(Value::as_str).unwrap_or("");
                    let c = m.get("content").and_then(Value::as_str).unwrap_or("");
                    hash_in.push_str(r);
                    hash_in.push(':');
                    hash_in.push_str(c);
                    hash_in.push('\n');
                }
                let key = sha256_hex(hash_in.as_bytes())[..16].to_string();
                let mut pfx_msgs = prefix_slice.to_vec();
                pfx_msgs.push(json!({"role": "user", "content": SENTINEL}));
                prefixes.push(SharedPrefix {
                    key,
                    messages: pfx_msgs,
                    tools: tools.cloned(),
                    trim_after: None,
                    trim_before: Some(SENTINEL.to_string()),
                });
            }
        }
    }

    // Level 2: Long first user message (e.g., shared file / repo dump / data table + short per-agent task line).
    let mut user_pfx: Option<SharedPrefix> = None;
    if first_user.len() >= MIN_SHARED_PREFIX_CHARS {
        let prefix_part = split_shared_user_prefix(first_user);
        user_was_split = prefix_part.len() < first_user.len();
        let trimmed = prefix_part.trim_end();
        if trimmed.len() >= MIN_SHARED_PREFIX_CHARS {
            let mut pfx_msgs = sys_msgs.to_vec();
            pfx_msgs.push(json!({"role": "user", "content": trimmed}));
            let hash_in = format!("U1\n{tools_str}\n{sys_text}\n{trimmed}");
            let key = sha256_hex(hash_in.as_bytes())[..16].to_string();
            let anchor_start = floor_char_boundary(trimmed, trimmed.len().saturating_sub(128));
            let sp = SharedPrefix {
                key,
                messages: pfx_msgs,
                tools: tools.cloned(),
                trim_after: Some(trimmed[anchor_start..].to_string()),
                trim_before: None,
            };
            user_pfx = Some(sp.clone());
            prefixes.push(sp);
        }
    }

    // Level 3: Long system prompt + tool definitions (standard coding agent setup).
    // Always included alongside L2 so agents with different long user files STILL share the
    // warm system+tools KV cache!
    let mut sys_pfx: Option<SharedPrefix> = None;
    if sys_text.len() + tools_str.len() >= MIN_SHARED_PREFIX_CHARS && !sys_msgs.is_empty() {
        let hash_in = format!("S1\n{tools_str}\n{sys_text}");
        let key = sha256_hex(hash_in.as_bytes())[..16].to_string();
        let mut pfx_msgs = sys_msgs.to_vec();
        pfx_msgs.push(json!({"role": "user", "content": SENTINEL}));
        let sp = SharedPrefix {
            key,
            messages: pfx_msgs,
            tools: tools.cloned(),
            trim_after: None,
            trim_before: Some(SENTINEL.to_string()),
        };
        sys_pfx = Some(sp.clone());
        prefixes.push(sp);
    }

    // Deduplicate keys while preserving longest -> broadest order.
    let mut seen = std::collections::HashSet::new();
    prefixes.retain(|p| seen.insert(p.key.clone()));

    // Pick the best primary prefix to warm on a cold miss:
    // - If first_user had an explicit shared bulk body + trailing task line, warm L2 (covers both!).
    // - Else if we have a shared system+tools prompt AND first_user wasn't split, prefer L3 so
    //   other agents with completely different user prompts hit the warmed cache immediately!
    // - Otherwise fall back to L2 or L1.
    let primary = if user_was_split {
        user_pfx.or(sys_pfx).or_else(|| prefixes.first().cloned())
    } else {
        sys_pfx.or(user_pfx).or_else(|| prefixes.first().cloned())
    };

    (primary, prefixes)
}

/// Split a long user message into its shared bulk prefix by trimming a short trailing task line
/// (e.g. `Data file:\n...250 rows...\nAgent 0: summarize.` -> `Data file:\n...250 rows...\n`).
fn split_shared_user_prefix(text: &str) -> &str {
    if let Some(pos) = text.rfind('\n') {
        let tail_len = text.len() - pos - 1;
        // If there is a short trailing line (< 320 bytes) after a big shared body, keep up to the newline.
        if tail_len > 0 && tail_len < 320 && pos >= MIN_SHARED_PREFIX_CHARS {
            return &text[..=pos];
        }
    }
    text
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

async fn restore_slot(
    client: &reqwest::Client,
    base_url: &str,
    slot_id: usize,
    filename: &str,
) -> bool {
    let url = format!("{base_url}/slots/{slot_id}?action=restore");
    let t0 = Instant::now();
    match client
        .post(&url)
        .json(&json!({"filename": filename}))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => {
            if let Ok(v) = r.json::<Value>().await {
                let n = v.get("n_restored").and_then(Value::as_u64).unwrap_or(0);
                tracing::debug!(
                    slot_id,
                    filename,
                    n_restored = n,
                    ms = t0.elapsed().as_millis() as u64,
                    "restored prefix slot cache"
                );
                return n > 0;
            }
            false
        }
        Ok(r) => {
            tracing::debug!(
                slot_id,
                filename,
                status = r.status().as_u16(),
                "slot restore rejected"
            );
            false
        }
        Err(e) => {
            tracing::debug!(slot_id, filename, "slot restore error: {e}");
            false
        }
    }
}

async fn warm_and_save_prefix(
    client: &reqwest::Client,
    base_url: &str,
    slot_id: usize,
    shared: &SharedPrefix,
) -> bool {
    let t0 = Instant::now();
    // 1. Render exact model chat template for the shared prefix via /apply-template.
    let mut tpl_body = json!({
        "messages": shared.messages,
        "add_generation_prompt": false,
    });
    if let Some(tools) = &shared.tools {
        tpl_body["tools"] = tools.clone();
    }
    let resp = match client
        .post(format!("{base_url}/apply-template"))
        .json(&tpl_body)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            tracing::warn!(
                slot_id,
                status = r.status().as_u16(),
                "apply-template rejected prefix warm"
            );
            return false;
        }
        Err(e) => {
            tracing::warn!(slot_id, "apply-template error: {e}");
            return false;
        }
    };
    let Ok(val) = resp.json::<Value>().await else {
        tracing::warn!(slot_id, "apply-template returned non-JSON");
        return false;
    };
    let Some(mut prompt) = val.get("prompt").and_then(Value::as_str).map(String::from) else {
        tracing::warn!(slot_id, "apply-template missing prompt field");
        return false;
    };

    // Trim to the exact shared prefix boundary so we never prefill a premature `<|im_end|>` or sentinel.
    if let Some(sentinel) = &shared.trim_before {
        if let Some(pos) = prompt.find(sentinel.as_str()) {
            prompt.truncate(pos);
        } else {
            tracing::warn!(slot_id, prefix = %shared.key, "prefix sentinel not found in rendered template");
            return false;
        }
    } else if let Some(anchor) = &shared.trim_after {
        if let Some(pos) = prompt.rfind(anchor.as_str()) {
            prompt.truncate(pos + anchor.len());
        } else {
            tracing::warn!(slot_id, prefix = %shared.key, "prefix anchor not found in rendered template");
            return false;
        }
    }

    if prompt.len() < MIN_SHARED_PREFIX_CHARS {
        return false;
    }

    // 2. Prefill exact shared prefix into `slot_id` with n_predict = 0 (creates exact KV/SSM checkpoint!).
    let comp = client
        .post(format!("{base_url}/completion"))
        .json(&json!({
            "prompt": prompt,
            "n_predict": 0,
            "cache_prompt": true,
            "id_slot": slot_id,
        }))
        .send()
        .await;
    let Ok(cr) = comp else {
        tracing::warn!(slot_id, "prefix prefill /completion request failed");
        return false;
    };
    if !cr.status().is_success() {
        tracing::warn!(
            slot_id,
            status = cr.status().as_u16(),
            "prefix prefill /completion rejected"
        );
        return false;
    }
    let _ = cr.bytes().await;

    // 3. Persist the warmed prefix slot state to NVMe disk so other slots & future runs restore in ~70ms.
    let save_url = format!("{base_url}/slots/{slot_id}?action=save");
    match client
        .post(&save_url)
        .json(&json!({"filename": shared.filename()}))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => {
            if let Ok(v) = r.json::<Value>().await {
                let n = v.get("n_saved").and_then(Value::as_u64).unwrap_or(0);
                tracing::info!(
                    slot_id,
                    prefix = %shared.key,
                    n_saved = n,
                    ms = t0.elapsed().as_millis() as u64,
                    "warmed and saved shared prefix cache"
                );
                return n > 0;
            }
            false
        }
        Ok(r) => {
            tracing::warn!(slot_id, status = r.status().as_u16(), "slot save rejected");
            false
        }
        Err(e) => {
            tracing::warn!(slot_id, "slot save error: {e}");
            false
        }
    }
}

/// List all persisted NVMe prefix cache files under `<cache_dir>/slots`.
pub fn list_disk_cache(slots_root: &Path) -> Vec<DiskPrefixFile> {
    let mut out = vec![];
    let Ok(models) = std::fs::read_dir(slots_root) else {
        return out;
    };
    for m in models.flatten() {
        if !m.path().is_dir() {
            continue;
        }
        let model_dir = m.file_name().to_string_lossy().into_owned();
        let Ok(files) = std::fs::read_dir(m.path()) else {
            continue;
        };
        for f in files.flatten() {
            let fname = f.file_name().to_string_lossy().into_owned();
            if fname.starts_with("pfx_") && fname.ends_with(".bin") {
                let bytes = f.metadata().map_or(0, |md| md.len());
                out.push(DiskPrefixFile {
                    model_dir: model_dir.clone(),
                    filename: fname,
                    bytes,
                });
            }
        }
    }
    out.sort_by(|a, b| {
        a.model_dir
            .cmp(&b.model_dir)
            .then(a.filename.cmp(&b.filename))
    });
    out
}

/// Remove all persisted NVMe prefix cache files under `<cache_dir>/slots`. Returns `(files_removed, bytes_freed)`.
pub fn clear_disk_cache(slots_root: &Path) -> (usize, u64) {
    let files = list_disk_cache(slots_root);
    let mut removed = 0usize;
    let mut bytes = 0u64;
    for f in files {
        let p = slots_root.join(&f.model_dir).join(&f.filename);
        if std::fs::remove_file(p).is_ok() {
            removed += 1;
            bytes += f.bytes;
        }
    }
    (removed, bytes)
}

fn prune_old_prefixes(dir: &Path, max_files: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_str()?;
            if s.starts_with("pfx_") && s.ends_with(".bin") {
                let m = e.metadata().ok()?.modified().ok()?;
                Some((m, e.path()))
            } else {
                None
            }
        })
        .collect();
    if files.len() <= max_files {
        return;
    }
    files.sort_by_key(|(m, _)| *m);
    for (_, p) in &files[..files.len() - max_files] {
        let _ = std::fs::remove_file(p);
    }
}

/// Evict least-recently-used `pfx_*.bin` files across all model slot directories until total
/// disk usage under `slots_root` is within `max_bytes`. Returns `(files_removed, bytes_freed)`.
pub fn prune_disk_cache_to_budget(slots_root: &Path, max_bytes: u64) -> (usize, u64) {
    let Ok(models) = std::fs::read_dir(slots_root) else {
        return (0, 0);
    };
    let mut entries: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    let mut total = 0u64;
    for m in models.flatten() {
        if !m.path().is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(m.path()) else {
            continue;
        };
        for f in files.flatten() {
            let fname = f.file_name();
            if !fname
                .to_str()
                .is_some_and(|s| s.starts_with("pfx_") && s.ends_with(".bin"))
            {
                continue;
            }
            if let Ok(md) = f.metadata() {
                let len = md.len();
                let mtime = md.modified().unwrap_or(std::time::UNIX_EPOCH);
                total = total.saturating_add(len);
                entries.push((mtime, len, f.path()));
            }
        }
    }
    if total <= max_bytes {
        return (0, 0);
    }
    entries.sort_by_key(|(m, _, _)| *m);
    let mut removed = 0usize;
    let mut freed = 0u64;
    for (_, len, path) in entries {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
            freed = freed.saturating_add(len);
            removed += 1;
        }
    }
    (removed, freed)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_prefix_matches_across_parallel_agents() {
        let ctx = "Data file:\n".to_string() + &"O0001,2026-05-01,C001,EUR,completed\n".repeat(60);
        let a0 = json!({
            "model": "ornith:35b",
            "messages": [
                {"role": "system", "content": "You are a data agent."},
                {"role": "user", "content": format!("{ctx}Agent 0: summarize step by step.")}
            ]
        });
        let a1 = json!({
            "model": "ornith:35b",
            "messages": [
                {"role": "system", "content": "You are a data agent."},
                {"role": "user", "content": format!("{ctx}Agent 1: summarize step by step.")}
            ]
        });
        let p0 = plan_from_chat(&a0).unwrap();
        let p1 = plan_from_chat(&a1).unwrap();
        // Distinct session keys -> pinned to different slots!
        assert_ne!(p0.session_key, p1.session_key);
        // Identical shared prefix key -> single-flight prefilled ONCE and cloned!
        assert_eq!(
            p0.shared.as_ref().unwrap().key,
            p1.shared.as_ref().unwrap().key
        );
    }

    #[test]
    fn multi_turn_same_agent_keeps_same_session_key() {
        let turn1 = json!({
            "messages": [
                {"role": "system", "content": "You are an agent."},
                {"role": "user", "content": "Fix bug #42"}
            ]
        });
        let turn3 = json!({
            "messages": [
                {"role": "system", "content": "You are an agent."},
                {"role": "user", "content": "Fix bug #42"},
                {"role": "assistant", "content": "Reading file..."},
                {"role": "user", "content": "Here is the file output."}
            ]
        });
        assert_eq!(
            plan_from_chat(&turn1).unwrap().session_key,
            plan_from_chat(&turn3).unwrap().session_key
        );
    }

    #[test]
    fn system_plus_tools_becomes_shared_prefix() {
        let big_sys = "You are a coding assistant.\n".repeat(100);
        let r0 = json!({
            "messages": [
                {"role": "system", "content": big_sys},
                {"role": "user", "content": "Task A"}
            ],
            "tools": [{"type": "function", "function": {"name": "bash"}}]
        });
        let r1 = json!({
            "messages": [
                {"role": "system", "content": big_sys},
                {"role": "user", "content": "Task B"}
            ],
            "tools": [{"type": "function", "function": {"name": "bash"}}]
        });
        let p0 = plan_from_chat(&r0).unwrap();
        let p1 = plan_from_chat(&r1).unwrap();
        assert_ne!(p0.session_key, p1.session_key);
        assert_eq!(
            p0.shared.as_ref().unwrap().key,
            p1.shared.as_ref().unwrap().key
        );
        assert!(p0.shared.as_ref().unwrap().trim_after.is_none());
    }

    #[tokio::test]
    async fn slot_router_pins_interleaved_agents_without_eviction() {
        let router = SlotRouter::new(4, None);
        let client = reqwest::Client::new();
        let p0 = PrefixPlan {
            session_key: 111,
            shared: None,
            prefixes: vec![],
        };
        let p1 = PrefixPlan {
            session_key: 222,
            shared: None,
            prefixes: vec![],
        };

        let g0 = router.prepare(&client, "http://127.0.0.1:1", &p0).await;
        let s0 = g0.id_slot;
        let g1 = router.prepare(&client, "http://127.0.0.1:1", &p1).await;
        let s1 = g1.id_slot;
        assert_ne!(s0, s1);
        drop(g0);
        drop(g1);

        // Next turns MUST return to the exact same slots!
        let g0_t2 = router.prepare(&client, "http://127.0.0.1:1", &p0).await;
        assert_eq!(g0_t2.id_slot, s0);
        let g1_t2 = router.prepare(&client, "http://127.0.0.1:1", &p1).await;
        assert_eq!(g1_t2.id_slot, s1);
        assert_eq!(
            router.telemetry.slot_session_hits.load(Ordering::Relaxed),
            2
        );
    }

    #[tokio::test]
    async fn slot_router_evicts_lru_slot_under_pressure() {
        let router = SlotRouter::new(2, None);
        let client = reqwest::Client::new();
        let p0 = PrefixPlan {
            session_key: 10,
            shared: None,
            prefixes: vec![],
        };
        let p1 = PrefixPlan {
            session_key: 20,
            shared: None,
            prefixes: vec![],
        };
        let p2 = PrefixPlan {
            session_key: 30,
            shared: None,
            prefixes: vec![],
        };

        let g0 = router.prepare(&client, "http://127.0.0.1:1", &p0).await;
        let s0 = g0.id_slot;
        drop(g0);
        tokio::time::sleep(Duration::from_millis(5)).await;

        let g1 = router.prepare(&client, "http://127.0.0.1:1", &p1).await;
        let s1 = g1.id_slot;
        assert_ne!(s0, s1);
        drop(g1);

        // Third distinct session must evict the least-recently-used slot (s0), preserving s1!
        let g2 = router.prepare(&client, "http://127.0.0.1:1", &p2).await;
        assert_eq!(g2.id_slot, s0);
        drop(g2);
    }

    #[test]
    fn disk_cache_invalidates_on_llama_version_or_model_change() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ornith_35b");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("pfx_aaa.bin"), b"stale-kv-data").unwrap();

        let fp1 = CacheFingerprint {
            model_id: "sha256:abc".into(),
            model_size: 1000,
            model_mtime_secs: 1700000000,
            llama_version: "1.1.0 (build 12774)".into(),
            kv_type: "q8_0".into(),
            ctx_per_slot: 16384,
            parallel: 4,
        };
        // First run without manifest purges unversioned stale files and writes manifest.
        assert_eq!(ensure_cache_version(&dir, &fp1), 1);
        assert!(!dir.join("pfx_aaa.bin").exists());

        // Matching version keeps new cache files intact.
        std::fs::write(dir.join("pfx_bbb.bin"), b"fresh-kv-data").unwrap();
        assert_eq!(ensure_cache_version(&dir, &fp1), 0);
        assert!(dir.join("pfx_bbb.bin").exists());

        // Upgrading llama.cpp invalidates the old binary cache automatically!
        let mut fp2 = fp1.clone();
        fp2.llama_version = "1.2.0 (build 13500)".into();
        assert_eq!(ensure_cache_version(&dir, &fp2), 1);
        assert!(!dir.join("pfx_bbb.bin").exists());
    }

    #[test]
    fn disk_cache_enforces_size_budget_lru() {
        let tmp = tempfile::tempdir().unwrap();
        let m1 = tmp.path().join("model_a");
        let m2 = tmp.path().join("model_b");
        std::fs::create_dir_all(&m1).unwrap();
        std::fs::create_dir_all(&m2).unwrap();

        std::fs::write(m1.join("pfx_old.bin"), vec![1u8; 600]).unwrap();
        std::thread::sleep(Duration::from_millis(15));
        std::fs::write(m2.join("pfx_mid.bin"), vec![2u8; 600]).unwrap();
        std::thread::sleep(Duration::from_millis(15));
        std::fs::write(m1.join("pfx_new.bin"), vec![3u8; 600]).unwrap();

        // Total is 1800 bytes; cap to 1300 bytes -> must evict pfx_old.bin only.
        let (removed, freed) = prune_disk_cache_to_budget(tmp.path(), 1300);
        assert_eq!(removed, 1);
        assert_eq!(freed, 600);
        assert!(!m1.join("pfx_old.bin").exists());
        assert!(m2.join("pfx_mid.bin").exists());
        assert!(m1.join("pfx_new.bin").exists());
    }

    #[tokio::test]
    async fn per_client_fairness_prevents_burst_starvation() {
        let router = SlotRouter::new(2, None);
        let client = reqwest::Client::new();
        let make_plan = |k: u64| PrefixPlan {
            session_key: k,
            shared: None,
            prefixes: vec![],
        };

        // Client A fills BOTH available slots.
        let g_a1 = router
            .prepare_for_client(
                &client,
                "http://127.0.0.1:1",
                &make_plan(1),
                Some("client-a"),
            )
            .await;
        let g_a2 = router
            .prepare_for_client(
                &client,
                "http://127.0.0.1:1",
                &make_plan(2),
                Some("client-a"),
            )
            .await;

        let order = Arc::new(StdMutex::new(Vec::<&'static str>::new()));

        // Client A queues a 3rd request first (burst)...
        let r1 = router.clone();
        let c1 = client.clone();
        let o1 = order.clone();
        let t_a = tokio::spawn(async move {
            let _g = r1
                .prepare_for_client(&c1, "http://127.0.0.1:1", &make_plan(3), Some("client-a"))
                .await;
            o1.lock().unwrap().push("client-a");
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        // ...then Client B (0 active slots) arrives after Client A's queued burst!
        let r2 = router.clone();
        let c2 = client.clone();
        let o2 = order.clone();
        let t_b = tokio::spawn(async move {
            let _g = r2
                .prepare_for_client(&c2, "http://127.0.0.1:1", &make_plan(4), Some("client-b"))
                .await;
            o2.lock().unwrap().push("client-b");
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(router.queued_waiters(), 2);

        // Release one slot: Client B MUST win the freed slot ahead of Client A's queued 3rd request!
        drop(g_a1);
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(g_a2);

        t_a.await.unwrap();
        t_b.await.unwrap();
        let seq = order.lock().unwrap().clone();
        assert_eq!(
            seq,
            vec!["client-b", "client-a"],
            "fair scheduler must serve starved client-b before client-a's burst"
        );
    }

    #[test]
    fn hierarchical_radix_prefix_shares_system_across_distinct_long_users_and_branches() {
        let big_sys = "You are a senior systems engineer with strict Rust rules.\n".repeat(30);
        let long_user_a = "File A content: ".to_string() + &"alpha_line ".repeat(80);
        let long_user_b = "File B content: ".to_string() + &"beta_line ".repeat(80);

        let req_a = json!({
            "messages": [
                {"role": "system", "content": big_sys},
                {"role": "user", "content": long_user_a}
            ]
        });
        let req_b = json!({
            "messages": [
                {"role": "system", "content": big_sys},
                {"role": "user", "content": long_user_b}
            ]
        });
        let pa = plan_from_chat(&req_a).unwrap();
        let pb = plan_from_chat(&req_b).unwrap();

        // Both plans must include BOTH L2 (user) and L3 (system), and share the exact same L3 key!
        assert_eq!(pa.prefixes.len(), 2);
        assert_eq!(pb.prefixes.len(), 2);
        assert_eq!(pa.prefixes[1].key, pb.prefixes[1].key);
        // Primary warm target for unsplit distinct long users must be the reusable L3 system prefix!
        assert_eq!(
            pa.shared.as_ref().unwrap().key,
            pb.shared.as_ref().unwrap().key
        );

        // Multi-turn branching: two agents share [sys, u1, a1] and diverge on u2!
        let branch1 = json!({
            "messages": [
                {"role": "system", "content": big_sys},
                {"role": "user", "content": long_user_a},
                {"role": "assistant", "content": "Analyzed file A thoroughly."},
                {"role": "user", "content": "Branch 1: optimize memory"}
            ]
        });
        let branch2 = json!({
            "messages": [
                {"role": "system", "content": big_sys},
                {"role": "user", "content": long_user_a},
                {"role": "assistant", "content": "Analyzed file A thoroughly."},
                {"role": "user", "content": "Branch 2: write unit tests"}
            ]
        });
        let pb1 = plan_from_chat(&branch1).unwrap();
        let pb2 = plan_from_chat(&branch2).unwrap();
        // L1 (branch), L2 (user), L3 (system) all present and matching across both branches!
        assert_eq!(pb1.prefixes.len(), 3);
        assert_eq!(pb1.prefixes[0].key, pb2.prefixes[0].key);
        assert_eq!(pb1.prefixes[1].key, pb2.prefixes[1].key);
        assert_eq!(pb1.prefixes[2].key, pb2.prefixes[2].key);
    }
}
