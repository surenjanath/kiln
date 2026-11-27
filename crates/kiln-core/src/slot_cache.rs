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
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Notify};

/// Minimum character length for a shared prefix to be worth single-flight warming & disk caching.
const MIN_SHARED_PREFIX_CHARS: usize = 1500;
/// Maximum cached prefix files kept on disk per model before LRU pruning.
const MAX_DISK_PREFIX_FILES: usize = 16;

#[derive(Debug, Clone)]
pub struct PrefixPlan {
    /// Stable 64-bit hash of the conversation root (pins multi-turn sessions to one slot).
    pub session_key: u64,
    /// Optional long shared prefix eligible for single-flight prefill + disk save/restore.
    pub shared: Option<SharedPrefix>,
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
            disk_cache_hits: self.disk_cache_hits.load(Ordering::Relaxed),
            disk_cache_saves: self.disk_cache_saves.load(Ordering::Relaxed),
            disk_prefix_files,
        }
    }
}

/// Manages slot pinning, shared-prefix single-flight warming, and disk KV cache for one backend.
pub struct SlotRouter {
    slots: StdMutex<Vec<SlotEntry>>,
    notify: Notify,
    prefix_locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    slot_dir: Option<PathBuf>,
    pub telemetry: Arc<Telemetry>,
}

/// RAII guard holding a pinned `id_slot` for the lifetime of an upstream request/stream.
pub struct SlotGuard {
    pub id_slot: usize,
    router: Arc<SlotRouter>,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        {
            let mut slots = self.router.slots.lock().unwrap();
            if let Some(s) = slots.get_mut(self.id_slot) {
                s.busy = false;
                s.last_used = Some(Instant::now());
            }
        }
        self.router.notify.notify_one();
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
        let n = parallel.max(1) as usize;
        let slots = (0..n).map(|_| SlotEntry::default()).collect();
        Arc::new(Self {
            slots: StdMutex::new(slots),
            notify: Notify::new(),
            prefix_locks: StdMutex::new(HashMap::new()),
            slot_dir,
            telemetry: Arc::new(Telemetry::default()),
        })
    }

    pub fn slot_dir(&self) -> Option<&Path> {
        self.slot_dir.as_deref()
    }

    pub fn slot_states(&self) -> Vec<SlotInfo> {
        let slots = self.slots.lock().unwrap();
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
            .unwrap()
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    /// Acquire the best slot for `plan`, waiting if all slots are currently busy, and automatically
    /// warm or restore a shared prefix from NVMe disk cache when beneficial.
    pub async fn prepare(
        self: &Arc<Self>,
        client: &reqwest::Client,
        base_url: &str,
        plan: &PrefixPlan,
    ) -> SlotGuard {
        let (slot_id, kind) = self.acquire_slot(plan).await;
        let guard = SlotGuard {
            id_slot: slot_id,
            router: self.clone(),
        };

        if kind == MatchKind::SessionHit {
            self.telemetry
                .slot_session_hits
                .fetch_add(1, Ordering::Relaxed);
            return guard;
        }
        if kind == MatchKind::PrefixHit {
            return guard;
        }

        // Cold slot + eligible long shared prefix -> restore from disk or single-flight warm once!
        if let (Some(shared), Some(dir)) = (&plan.shared, &self.slot_dir) {
            let file_path = dir.join(shared.filename());
            if file_path.is_file()
                && restore_slot(client, base_url, slot_id, &shared.filename()).await
            {
                self.mark_prefix(slot_id, &shared.key);
                self.telemetry
                    .disk_cache_hits
                    .fetch_add(1, Ordering::Relaxed);
                return guard;
            }
            // Single-flight lock on this prefix so concurrent agents never duplicate prefill!
            let lock = self.prefix_lock(&shared.key);
            let _pfx_guard = lock.lock().await;
            // Another agent may have warmed and saved this prefix while we waited.
            if file_path.is_file()
                && restore_slot(client, base_url, slot_id, &shared.filename()).await
            {
                self.mark_prefix(slot_id, &shared.key);
                self.telemetry
                    .disk_cache_hits
                    .fetch_add(1, Ordering::Relaxed);
                return guard;
            }
            // First agent to see this prefix: prefill exact shared prefix once & save to disk.
            if warm_and_save_prefix(client, base_url, slot_id, shared).await {
                self.mark_prefix(slot_id, &shared.key);
                self.telemetry
                    .disk_cache_saves
                    .fetch_add(1, Ordering::Relaxed);
                prune_old_prefixes(dir, MAX_DISK_PREFIX_FILES);
            }
        }

        guard
    }

    fn mark_prefix(&self, slot_id: usize, key: &str) {
        let mut slots = self.slots.lock().unwrap();
        if let Some(s) = slots.get_mut(slot_id) {
            s.prefix_key = Some(key.to_string());
        }
    }

    async fn acquire_slot(&self, plan: &PrefixPlan) -> (usize, MatchKind) {
        let pfx_key = plan.shared.as_ref().map(|s| s.key.as_str());
        loop {
            let notified = self.notify.notified();
            {
                let mut slots = self.slots.lock().unwrap();
                // 1. Exact idle session hit (zero cache thrash across interleaved turns)
                if let Some((i, s)) = slots
                    .iter_mut()
                    .enumerate()
                    .find(|(_, s)| !s.busy && s.session_key == Some(plan.session_key))
                {
                    s.busy = true;
                    return (i, MatchKind::SessionHit);
                }
                // 2. Idle slot already holding the exact shared prefix (avoid even disk restore)
                if let Some(pk) = pfx_key {
                    if let Some((i, s)) = slots.iter_mut().enumerate().find(|(_, s)| {
                        !s.busy && s.prefix_key.as_deref() == Some(pk) && s.session_key.is_none()
                    }) {
                        s.busy = true;
                        s.session_key = Some(plan.session_key);
                        return (i, MatchKind::PrefixHit);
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
                    let kind = if pfx_key.is_some() && s.prefix_key.as_deref() == pfx_key {
                        MatchKind::PrefixHit
                    } else {
                        s.prefix_key = None;
                        MatchKind::Cold
                    };
                    s.session_key = Some(plan.session_key);
                    return (i, kind);
                }
            }
            // All slots busy: wait briefly for a slot to finish.
            let _ = tokio::time::timeout(Duration::from_millis(200), notified).await;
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

    // Identify a long shared prefix worth caching across agents & restarts.
    let shared = build_shared_prefix(&sys_msgs, &sys_text, tools, &tools_str, root_user);

    Some(PrefixPlan {
        session_key,
        shared,
    })
}

fn build_shared_prefix(
    sys_msgs: &[Value],
    sys_text: &str,
    tools: Option<&Value>,
    tools_str: &str,
    first_user: &str,
) -> Option<SharedPrefix> {
    // Case 1: Long first user message (e.g., shared file / repo dump / data table + short per-agent task line).
    if first_user.len() >= MIN_SHARED_PREFIX_CHARS {
        let prefix_part = split_shared_user_prefix(first_user);
        let trimmed = prefix_part.trim_end();
        if trimmed.len() >= MIN_SHARED_PREFIX_CHARS {
            let mut pfx_msgs = sys_msgs.to_vec();
            pfx_msgs.push(json!({"role": "user", "content": trimmed}));
            let hash_in = format!("U1\n{tools_str}\n{sys_text}\n{trimmed}");
            let key = sha256_hex(hash_in.as_bytes())[..16].to_string();
            // Anchor on the last 128 non-whitespace-terminated chars so Jinja templates that
            // strip trailing newlines still match the rendered prompt cleanly.
            let anchor_start = floor_char_boundary(trimmed, trimmed.len().saturating_sub(128));
            return Some(SharedPrefix {
                key,
                messages: pfx_msgs,
                tools: tools.cloned(),
                trim_after: Some(trimmed[anchor_start..].to_string()),
                trim_before: None,
            });
        }
    }

    // Case 2: Long system prompt + tool definitions (standard coding agent setup).
    // Include a sentinel user message so templates like Qwen3.5 (which throw "No user query found")
    // render cleanly, then trim right before the sentinel.
    if sys_text.len() + tools_str.len() >= MIN_SHARED_PREFIX_CHARS && !sys_msgs.is_empty() {
        const SENTINEL: &str = "__KILN_PREFIX_SENTINEL_9f3a__";
        let hash_in = format!("S1\n{tools_str}\n{sys_text}");
        let key = sha256_hex(hash_in.as_bytes())[..16].to_string();
        let mut pfx_msgs = sys_msgs.to_vec();
        pfx_msgs.push(json!({"role": "user", "content": SENTINEL}));
        return Some(SharedPrefix {
            key,
            messages: pfx_msgs,
            tools: tools.cloned(),
            trim_after: None,
            trim_before: Some(SENTINEL.to_string()),
        });
    }

    None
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
        };
        let p1 = PrefixPlan {
            session_key: 222,
            shared: None,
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
}
