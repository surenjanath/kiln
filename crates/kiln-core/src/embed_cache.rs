//! Bounded in-memory LRU cache for deterministic text embeddings.
//!
//! Text embeddings are pure functions of `(model_name, text)`. Caching them in RAM cuts repeated
//! RAG queries, Hybrid KB lookups, and rerank passes from ~25–80 ms down to < 0.2 ms, and supports
//! partial-batch lookups so only uncached texts hit `llama-server`.

use crate::registry::sha256_hex;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub const DEFAULT_EMBED_CACHE_CAPACITY: usize = 4096;

#[derive(Debug, Clone, Serialize)]
pub struct EmbedCacheSnapshot {
    pub entries: usize,
    pub capacity: usize,
    pub hits: u64,
    pub misses: u64,
    pub hit_rate: f64,
}

struct Inner {
    map: HashMap<String, Vec<f32>>,
    order: VecDeque<String>,
}

pub struct EmbedCache {
    capacity: usize,
    inner: Mutex<Inner>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl Default for EmbedCache {
    fn default() -> Self {
        Self::new(DEFAULT_EMBED_CACHE_CAPACITY)
    }
}

impl EmbedCache {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(16);
        Self {
            capacity: cap,
            inner: Mutex::new(Inner {
                map: HashMap::with_capacity(cap.min(512)),
                order: VecDeque::with_capacity(cap.min(512)),
            }),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    fn key(model: &str, text: &str) -> String {
        let mut buf = Vec::with_capacity(model.len() + 1 + text.len());
        buf.extend_from_slice(model.as_bytes());
        buf.push(0);
        buf.extend_from_slice(text.as_bytes());
        sha256_hex(&buf)
    }

    pub fn get(&self, model: &str, text: &str) -> Option<Vec<f32>> {
        let k = Self::key(model, text);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(vec) = guard.map.get(&k).cloned() {
            // Touch LRU order (move key to back).
            if let Some(pos) = guard.order.iter().position(|x| x == &k) {
                guard.order.remove(pos);
            }
            guard.order.push_back(k);
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some(vec)
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    /// Look up a batch of texts for `model`. Returns `(slots, missing_indices)` where each hit is
    /// pre-populated in `slots` and only `missing_indices` need to be sent to the backend.
    pub fn get_many(&self, model: &str, texts: &[String]) -> (Vec<Option<Vec<f32>>>, Vec<usize>) {
        let mut out = Vec::with_capacity(texts.len());
        let mut missing = Vec::new();
        for (i, t) in texts.iter().enumerate() {
            if let Some(v) = self.get(model, t) {
                out.push(Some(v));
            } else {
                out.push(None);
                missing.push(i);
            }
        }
        (out, missing)
    }

    pub fn put(&self, model: &str, text: &str, embedding: Vec<f32>) {
        if embedding.is_empty() {
            return;
        }
        let k = Self::key(model, text);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.map.contains_key(&k) {
            if let Some(pos) = guard.order.iter().position(|x| x == &k) {
                guard.order.remove(pos);
            }
        } else if guard.map.len() >= self.capacity {
            if let Some(oldest) = guard.order.pop_front() {
                guard.map.remove(&oldest);
            }
        }
        guard.map.insert(k.clone(), embedding);
        guard.order.push_back(k);
    }

    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.map.clear();
        guard.order.clear();
    }

    pub fn snapshot(&self) -> EmbedCacheSnapshot {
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
        EmbedCacheSnapshot {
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

    #[test]
    fn partial_batch_hits_and_lru_eviction() {
        let cache = EmbedCache::new(16);
        cache.put("nomic", "hello", vec![1.0, 2.0]);
        cache.put("nomic", "world", vec![3.0, 4.0]);

        let inputs = vec!["hello".into(), "new".into(), "world".into()];
        let (slots, missing) = cache.get_many("nomic", &inputs);
        assert_eq!(missing, vec![1]);
        assert_eq!(slots[0], Some(vec![1.0, 2.0]));
        assert_eq!(slots[1], None);
        assert_eq!(slots[2], Some(vec![3.0, 4.0]));

        // Different model must not collide.
        assert_eq!(cache.get("bge", "hello"), None);

        let snap = cache.snapshot();
        assert_eq!(snap.entries, 2);
        assert_eq!(snap.hits, 2);
        assert_eq!(snap.misses, 2);

        // Fill past capacity (16) and verify oldest gets evicted.
        for i in 0..20 {
            cache.put("nomic", &format!("doc-{i}"), vec![i as f32]);
        }
        assert_eq!(cache.snapshot().entries, 16);
        assert_eq!(cache.get("nomic", "doc-0"), None);
        assert_eq!(cache.get("nomic", "doc-19"), Some(vec![19.0]));
    }
}
