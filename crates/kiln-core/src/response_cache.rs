//! Opt-in bounded LRU response cache for deterministic (`temperature == 0`) non-streaming calls.
//!
//! Activated when `server.response_cache = true` in `kiln.toml` OR per request via header
//! `X-Kiln-Cache: true`. Ideal for deterministic eval suites (e.g. Harnesssmith sweeps), CI tests,
//! and repeated tool-call turns — returning identical completions in < 0.5 ms.

use crate::registry::sha256_hex;
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const DEFAULT_RESPONSE_CACHE_CAPACITY: usize = 512;
pub const DEFAULT_RESPONSE_CACHE_TTL: Duration = Duration::from_secs(1800);

#[derive(Debug, Clone, Serialize)]
pub struct ResponseCacheSnapshot {
    pub entries: usize,
    pub capacity: usize,
    pub hits: u64,
    pub misses: u64,
    pub hit_rate: f64,
}

struct Entry {
    bytes: Vec<u8>,
    inserted: Instant,
}

struct Inner {
    map: HashMap<String, Entry>,
    order: VecDeque<String>,
}

pub struct ResponseCache {
    capacity: usize,
    ttl: Duration,
    inner: Mutex<Inner>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl Default for ResponseCache {
    fn default() -> Self {
        Self::new(DEFAULT_RESPONSE_CACHE_CAPACITY, DEFAULT_RESPONSE_CACHE_TTL)
    }
}

impl ResponseCache {
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        let cap = capacity.max(16);
        Self {
            capacity: cap,
            ttl,
            inner: Mutex::new(Inner {
                map: HashMap::with_capacity(cap.min(128)),
                order: VecDeque::with_capacity(cap.min(128)),
            }),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Build a deterministic cache key for a non-streaming OpenAI chat/completion request.
    /// Returns `None` if the request is non-deterministic (`temperature > 0` without `seed`) or streaming.
    pub fn cache_key_for_request(model: &str, req: &Value) -> Option<String> {
        if req.get("stream").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let temp = req.get("temperature").and_then(Value::as_f64);
        let has_seed = req.get("seed").and_then(Value::as_i64).is_some();
        let deterministic = matches!(temp, Some(t) if t <= 1e-6) || has_seed;
        if !deterministic {
            return None;
        }
        let key_obj = serde_json::json!({
            "model": model,
            "messages": req.get("messages"),
            "prompt": req.get("prompt"),
            "tools": req.get("tools"),
            "tool_choice": req.get("tool_choice"),
            "response_format": req.get("response_format"),
            "max_tokens": req.get("max_tokens").or_else(|| req.get("max_completion_tokens")),
            "stop": req.get("stop"),
            "seed": req.get("seed"),
            "temperature": temp.unwrap_or(0.0),
            "think": req.get("think"),
            "reasoning_effort": req.get("reasoning_effort"),
        });
        let raw = serde_json::to_vec(&key_obj).ok()?;
        Some(sha256_hex(&raw))
    }

    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let expired = guard
            .map
            .get(key)
            .is_some_and(|e| e.inserted.elapsed() > self.ttl);
        if expired {
            guard.map.remove(key);
            if let Some(pos) = guard.order.iter().position(|k| k == key) {
                guard.order.remove(pos);
            }
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if let Some(bytes) = guard.map.get(key).map(|e| e.bytes.clone()) {
            if let Some(pos) = guard.order.iter().position(|k| k == key) {
                guard.order.remove(pos);
            }
            guard.order.push_back(key.to_string());
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some(bytes)
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    pub fn put(&self, key: String, bytes: Vec<u8>) {
        // Avoid caching oversized multi-MB payloads.
        if bytes.is_empty() || bytes.len() > 2 * 1024 * 1024 {
            return;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.map.contains_key(&key) {
            if let Some(pos) = guard.order.iter().position(|k| k == &key) {
                guard.order.remove(pos);
            }
        } else if guard.map.len() >= self.capacity {
            if let Some(oldest) = guard.order.pop_front() {
                guard.map.remove(&oldest);
            }
        }
        guard.map.insert(
            key.clone(),
            Entry {
                bytes,
                inserted: Instant::now(),
            },
        );
        guard.order.push_back(key);
    }

    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.map.clear();
        guard.order.clear();
    }

    pub fn snapshot(&self) -> ResponseCacheSnapshot {
        let entries = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .len();
        let hits = self.hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        let total = hits + misses;
        let hit_rate = if total > 0 {
            hits as f64 / total as f64
        } else {
            0.0
        };
        ResponseCacheSnapshot {
            entries,
            capacity: self.capacity,
            hits,
            misses,
            hit_rate,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn caches_deterministic_requests_and_skips_nondeterministic() {
        let cache = ResponseCache::new(16, Duration::from_secs(60));
        let nondet = json!({"messages": [{"role":"user","content":"hi"}], "temperature": 0.7});
        assert!(ResponseCache::cache_key_for_request("m1", &nondet).is_none());

        let streaming = json!({"messages": [{"role":"user","content":"hi"}], "temperature": 0.0, "stream": true});
        assert!(ResponseCache::cache_key_for_request("m1", &streaming).is_none());

        let det = json!({"messages": [{"role":"user","content":"2+2?"}], "temperature": 0.0});
        let key = ResponseCache::cache_key_for_request("m1", &det).unwrap();
        assert!(cache.get(&key).is_none());
        cache.put(key.clone(), b"{\"ok\":true}".to_vec());
        assert_eq!(cache.get(&key).unwrap(), b"{\"ok\":true}");

        let snap = cache.snapshot();
        assert_eq!(snap.hits, 1);
        assert_eq!(snap.misses, 1);
        assert_eq!(snap.entries, 1);
    }
}
