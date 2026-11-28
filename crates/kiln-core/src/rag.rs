//! Local Knowledge Base & Hybrid BM25 + Vector Retrieval-Augmented Generation (RAG) engine (`~/.config/kiln/kb/`).
//!
//! Zero external database required:
//! - Stores named Knowledge Collections as atomic JSON files under `~/.config/kiln/kb/<id>.json`,
//!   with optional per-chunk dense embedding vectors stored right alongside the text chunks.
//! - Chunks markdown, code, text, JSON, CSV, and web pages with heading/paragraph awareness and overlap.
//! - Ranks chunks with **Hybrid Search** blending BM25F (lexical + title boost) and Cosine Similarity
//!   (local embeddings via Kiln's own `/v1/embeddings` / `/api/embed` backend) using Reciprocal Rank Fusion (RRF),
//!   falling back cleanly to pure BM25F when no local embedding model is installed.

use crate::agents::slugify;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_CHUNK_CHARS: usize = 900;
const DEFAULT_OVERLAP_CHARS: usize = 120;
const MAX_DOC_BYTES: usize = 4 << 20; // 4 MiB per document
const MIN_VECTOR_COSINE: f64 = 0.22;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KbChunk {
    pub index: usize,
    pub text: String,
    pub char_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding: Option<Vec<f32>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KbDocument {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub source: String,
    pub bytes: usize,
    pub added_at: u64,
    pub chunks: Vec<KbChunk>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KbCollection {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_model: Option<String>,
    #[serde(default)]
    pub docs: Vec<KbDocument>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KbSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub doc_count: usize,
    pub chunk_count: usize,
    pub vector_chunks: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_model: Option<String>,
    pub total_bytes: usize,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KbHit {
    pub collection_id: String,
    pub collection_name: String,
    pub doc_id: String,
    pub doc_name: String,
    pub source: String,
    pub chunk_index: usize,
    pub score: f64,
    #[serde(default)]
    pub match_mode: String,
    pub text: String,
}

impl KbCollection {
    pub fn summary(&self) -> KbSummary {
        let vector_chunks = self
            .docs
            .iter()
            .flat_map(|d| d.chunks.iter())
            .filter(|c| c.embedding.as_ref().is_some_and(|v| !v.is_empty()))
            .count();
        KbSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            doc_count: self.docs.len(),
            chunk_count: self.docs.iter().map(|d| d.chunks.len()).sum(),
            vector_chunks,
            embedding_model: self.embedding_model.clone(),
            total_bytes: self.docs.iter().map(|d| d.bytes).sum(),
            updated_at: self.updated_at,
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Cosine similarity between two dense embedding vectors (returns 0.0 on mismatch or zero norm).
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0_f64;
    let mut na = 0.0_f64;
    let mut nb = 0.0_f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = x as f64;
        let yf = y as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom <= 1e-12 {
        0.0
    } else {
        (dot / denom).clamp(-1.0, 1.0)
    }
}

/// Persistent thread-safe Knowledge Base store backed by `~/.config/kiln/kb/*.json`.
pub struct KbStore {
    dir: PathBuf,
    collections: RwLock<HashMap<String, KbCollection>>,
}

impl KbStore {
    pub fn default_dir(home: &Path) -> PathBuf {
        home.join(".config").join("kiln").join("kb")
    }

    pub fn new(dir: PathBuf) -> Self {
        let mut map = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for ent in entries.flatten() {
                let p = ent.path();
                if p.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(raw) = std::fs::read_to_string(&p) {
                    if let Ok(col) = serde_json::from_str::<KbCollection>(&raw) {
                        map.insert(col.id.clone(), col);
                    }
                }
            }
        }
        Self {
            dir,
            collections: RwLock::new(map),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn persist(&self, col: &KbCollection) -> Result<()> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("create {}", self.dir.display()))?;
        let target = self.dir.join(format!("{}.json", col.id));
        let tmp = self.dir.join(format!("{}.json.tmp", col.id));
        let json = serde_json::to_string_pretty(col)?;
        std::fs::write(&tmp, json).with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, &target).with_context(|| format!("rename {}", target.display()))?;
        Ok(())
    }

    pub fn list(&self) -> Vec<KbSummary> {
        let guard = self.collections.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<KbSummary> = guard.values().map(KbCollection::summary).collect();
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.name.cmp(&b.name)));
        out
    }

    pub fn get(&self, id: &str) -> Option<KbCollection> {
        self.collections
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    /// Return the embedding model name recorded on any of the selected collections (if chunks are vectorized).
    pub fn embedding_model_for(&self, collection_ids: &[String]) -> Option<String> {
        let guard = self.collections.read().unwrap_or_else(|e| e.into_inner());
        let iter: Vec<&KbCollection> = if collection_ids.is_empty() {
            guard.values().collect()
        } else {
            collection_ids
                .iter()
                .filter_map(|id| guard.get(id))
                .collect()
        };
        for col in iter {
            let has_vecs = col
                .docs
                .iter()
                .flat_map(|d| d.chunks.iter())
                .any(|c| c.embedding.as_ref().is_some_and(|v| !v.is_empty()));
            if has_vecs {
                if let Some(ref m) = col.embedding_model {
                    return Some(m.clone());
                }
            }
        }
        None
    }

    pub fn create(&self, name: &str, description: &str) -> Result<KbCollection> {
        let name = name.trim();
        if name.is_empty() {
            return Err(anyhow!("collection name cannot be empty"));
        }
        let mut guard = self.collections.write().unwrap_or_else(|e| e.into_inner());
        let base_id = slugify(name);
        let mut id = base_id.clone();
        let mut n = 2usize;
        while guard.contains_key(&id) {
            id = format!("{base_id}-{n}");
            n += 1;
        }
        let now = now_secs();
        let col = KbCollection {
            id: id.clone(),
            name: name.to_string(),
            description: description.trim().to_string(),
            created_at: now,
            updated_at: now,
            embedding_model: None,
            docs: vec![],
        };
        self.persist(&col)?;
        guard.insert(id, col.clone());
        Ok(col)
    }

    pub fn delete(&self, id: &str) -> Result<bool> {
        let mut guard = self.collections.write().unwrap_or_else(|e| e.into_inner());
        let existed = guard.remove(id).is_some();
        let path = self.dir.join(format!("{id}.json"));
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        Ok(existed)
    }

    pub fn add_document(
        &self,
        collection_id: &str,
        name: &str,
        source: &str,
        content: &str,
    ) -> Result<KbDocument> {
        self.add_document_with_embeddings(collection_id, name, source, content, None)
    }

    pub fn add_document_with_embeddings(
        &self,
        collection_id: &str,
        name: &str,
        source: &str,
        content: &str,
        embeddings: Option<(String, Vec<Vec<f32>>)>,
    ) -> Result<KbDocument> {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("document content is empty"));
        }
        if trimmed.len() > MAX_DOC_BYTES {
            return Err(anyhow!(
                "document exceeds {} MiB limit",
                MAX_DOC_BYTES >> 20
            ));
        }
        let doc_name = if name.trim().is_empty() {
            "untitled.txt".to_string()
        } else {
            name.trim().to_string()
        };
        let mut chunks = chunk_text(trimmed, DEFAULT_CHUNK_CHARS, DEFAULT_OVERLAP_CHARS);
        let embed_model = if let Some((model_name, vecs)) = embeddings {
            if vecs.len() == chunks.len() {
                for (ch, v) in chunks.iter_mut().zip(vecs) {
                    if !v.is_empty() {
                        ch.embedding = Some(v);
                    }
                }
                Some(model_name)
            } else {
                None
            }
        } else {
            None
        };
        let now = now_secs();
        let doc = KbDocument {
            id: format!("doc_{}_{}", now, slugify(&doc_name)),
            name: doc_name,
            source: source.trim().to_string(),
            bytes: trimmed.len(),
            added_at: now,
            chunks,
        };
        let mut guard = self.collections.write().unwrap_or_else(|e| e.into_inner());
        let col = guard
            .get_mut(collection_id)
            .ok_or_else(|| anyhow!("collection '{collection_id}' not found"))?;
        col.docs
            .retain(|d| !(d.name == doc.name && d.source == doc.source));
        col.docs.push(doc.clone());
        if let Some(m) = embed_model {
            col.embedding_model = Some(m);
        }
        col.updated_at = now;
        self.persist(col)?;
        Ok(doc)
    }

    /// Attach or refresh dense embedding vectors on an existing document's chunks.
    pub fn set_doc_embeddings(
        &self,
        collection_id: &str,
        doc_id: &str,
        embedding_model: &str,
        vectors: Vec<Vec<f32>>,
    ) -> Result<usize> {
        let mut guard = self.collections.write().unwrap_or_else(|e| e.into_inner());
        let col = guard
            .get_mut(collection_id)
            .ok_or_else(|| anyhow!("collection '{collection_id}' not found"))?;
        let doc = col
            .docs
            .iter_mut()
            .find(|d| d.id == doc_id)
            .ok_or_else(|| anyhow!("document '{doc_id}' not found"))?;
        let mut updated = 0usize;
        for (ch, v) in doc.chunks.iter_mut().zip(vectors) {
            if !v.is_empty() {
                ch.embedding = Some(v);
                updated += 1;
            }
        }
        if updated > 0 {
            col.embedding_model = Some(embedding_model.to_string());
            col.updated_at = now_secs();
            self.persist(col)?;
        }
        Ok(updated)
    }

    pub fn delete_document(&self, collection_id: &str, doc_id: &str) -> Result<bool> {
        let mut guard = self.collections.write().unwrap_or_else(|e| e.into_inner());
        let col = guard
            .get_mut(collection_id)
            .ok_or_else(|| anyhow!("collection '{collection_id}' not found"))?;
        let before = col.docs.len();
        col.docs.retain(|d| d.id != doc_id);
        let removed = col.docs.len() != before;
        if removed {
            col.updated_at = now_secs();
            self.persist(col)?;
        }
        Ok(removed)
    }

    /// Lexical BM25F search across one or more collections (empty `collection_ids` searches all).
    pub fn search(&self, collection_ids: &[String], query: &str, top_k: usize) -> Vec<KbHit> {
        self.search_hybrid(collection_ids, query, None, top_k)
    }

    /// Hybrid search blending BM25F lexical ranking and dense cosine-similarity vector ranking
    /// via Reciprocal Rank Fusion (RRF, `k = 60`). When `query_embedding` is `None` or no chunks
    /// carry vectors, transparently falls back to BM25F.
    pub fn search_hybrid(
        &self,
        collection_ids: &[String],
        query: &str,
        query_embedding: Option<&[f32]>,
        top_k: usize,
    ) -> Vec<KbHit> {
        let q_terms = tokenize(query);
        let q_vec = query_embedding.filter(|v| !v.is_empty());
        if q_terms.is_empty() && q_vec.is_none() {
            return vec![];
        }
        let top_k = top_k.clamp(1, 20);
        let guard = self.collections.read().unwrap_or_else(|e| e.into_inner());
        let selected: Vec<&KbCollection> = if collection_ids.is_empty() {
            guard.values().collect()
        } else {
            collection_ids
                .iter()
                .filter_map(|id| guard.get(id))
                .collect()
        };
        if selected.is_empty() {
            return vec![];
        }

        struct IndexedChunk<'a> {
            col: &'a KbCollection,
            doc: &'a KbDocument,
            chunk: &'a KbChunk,
            tf: HashMap<String, usize>,
            title_terms: HashSet<String>,
            len: usize,
        }
        let mut indexed = Vec::new();
        let mut df: HashMap<String, usize> = HashMap::new();
        let mut total_len = 0usize;

        for col in selected {
            for doc in &col.docs {
                let title_terms: HashSet<String> = tokenize(&doc.name).into_iter().collect();
                for chunk in &doc.chunks {
                    let tokens = tokenize(&chunk.text);
                    let len = tokens.len().max(1);
                    total_len += len;
                    let mut tf: HashMap<String, usize> = HashMap::new();
                    for tok in tokens {
                        *tf.entry(tok).or_insert(0) += 1;
                    }
                    for term in tf.keys() {
                        *df.entry(term.clone()).or_insert(0) += 1;
                    }
                    indexed.push(IndexedChunk {
                        col,
                        doc,
                        chunk,
                        tf,
                        title_terms: title_terms.clone(),
                        len,
                    });
                }
            }
        }
        if indexed.is_empty() {
            return vec![];
        }

        let n_docs = indexed.len() as f64;
        let avg_len = (total_len as f64 / n_docs).max(1.0);
        let k1 = 1.5_f64;
        let b = 0.75_f64;
        let unique_q: Vec<String> = {
            let mut seen = HashSet::new();
            q_terms
                .into_iter()
                .filter(|t| seen.insert(t.clone()))
                .collect()
        };

        // 1. Score every chunk with BM25F and (when available) dense cosine similarity.
        let mut bm25_scored: Vec<(usize, f64)> = Vec::new();
        let mut vec_scored: Vec<(usize, f64)> = Vec::new();
        for (idx, item) in indexed.iter().enumerate() {
            let mut bm25 = 0.0_f64;
            let dl = item.len as f64;
            for term in &unique_q {
                let doc_freq = *df.get(term).unwrap_or(&0) as f64;
                let idf = ((n_docs - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0).ln();
                if let Some(&freq) = item.tf.get(term) {
                    let f = freq as f64;
                    bm25 += idf * (f * (k1 + 1.0)) / (f + k1 * (1.0 - b + b * dl / avg_len));
                }
                if item.title_terms.contains(term) {
                    bm25 += idf * 0.85;
                }
            }
            if bm25 > 0.0 {
                bm25_scored.push((idx, bm25));
            }
            if let (Some(qv), Some(cv)) = (q_vec, item.chunk.embedding.as_deref()) {
                let cos = cosine_similarity(qv, cv);
                if cos >= MIN_VECTOR_COSINE {
                    vec_scored.push((idx, cos));
                }
            }
        }

        // Pure BM25 path when no vector matches exist
        if vec_scored.is_empty() {
            let mut hits: Vec<KbHit> = bm25_scored
                .into_iter()
                .map(|(idx, score)| {
                    let item = &indexed[idx];
                    KbHit {
                        collection_id: item.col.id.clone(),
                        collection_name: item.col.name.clone(),
                        doc_id: item.doc.id.clone(),
                        doc_name: item.doc.name.clone(),
                        source: item.doc.source.clone(),
                        chunk_index: item.chunk.index,
                        score: (score * 1000.0).round() / 1000.0,
                        match_mode: "bm25".into(),
                        text: item.chunk.text.clone(),
                    }
                })
                .collect();
            hits.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.doc_name.cmp(&b.doc_name))
                    .then_with(|| a.chunk_index.cmp(&b.chunk_index))
            });
            hits.truncate(top_k);
            return hits;
        }

        // 2. Hybrid Reciprocal Rank Fusion (RRF, k = 60) + cosine tiebreak boost.
        bm25_scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        vec_scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        let rrf_k = 60.0_f64;
        let mut combined: HashMap<usize, (f64, bool, bool)> = HashMap::new();
        for (rank, &(idx, _)) in bm25_scored.iter().enumerate() {
            let entry = combined.entry(idx).or_insert((0.0, false, false));
            entry.0 += 1.0 / (rrf_k + (rank + 1) as f64);
            entry.1 = true;
        }
        for (rank, &(idx, cos)) in vec_scored.iter().enumerate() {
            let entry = combined.entry(idx).or_insert((0.0, false, false));
            // Give semantic similarity equal RRF weight + small cosine tie-breaker so stronger
            // semantic matches win cleanly when lexical terms don't overlap (e.g. "car" -> "vehicle").
            entry.0 += (1.0 / (rrf_k + (rank + 1) as f64)) + cos * 0.004;
            entry.2 = true;
        }

        let mut hits: Vec<KbHit> = combined
            .into_iter()
            .map(|(idx, (rrf, has_bm25, has_vec))| {
                let item = &indexed[idx];
                let mode = match (has_bm25, has_vec) {
                    (true, true) => "hybrid",
                    (false, true) => "vector",
                    _ => "bm25",
                };
                // Scale RRF into a human-readable 0..10 score range.
                let display_score = (rrf * 100.0 * 1000.0).round() / 1000.0;
                KbHit {
                    collection_id: item.col.id.clone(),
                    collection_name: item.col.name.clone(),
                    doc_id: item.doc.id.clone(),
                    doc_name: item.doc.name.clone(),
                    source: item.doc.source.clone(),
                    chunk_index: item.chunk.index,
                    score: display_score,
                    match_mode: mode.into(),
                    text: item.chunk.text.clone(),
                }
            })
            .collect();

        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.doc_name.cmp(&b.doc_name))
                .then_with(|| a.chunk_index.cmp(&b.chunk_index))
        });
        hits.truncate(top_k);
        hits
    }
}

/// Format retrieved RAG hits into a clean system grounding block with citations.
pub fn format_rag_context(hits: &[KbHit]) -> String {
    if hits.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "## Retrieved Local Knowledge Base Context\nUse these verified excerpts when answering and cite them as [Source: <file>#<chunk>] where helpful:\n",
    );
    for hit in hits {
        out.push_str(&format!(
            "\n### [Source: {}#{}] (collection: {}, mode: {}, score: {:.2})\n{}\n",
            hit.doc_name,
            hit.chunk_index + 1,
            hit.collection_name,
            if hit.match_mode.is_empty() {
                "bm25"
            } else {
                &hit.match_mode
            },
            hit.score,
            hit.text.trim()
        ));
    }
    out
}

/// Split text into semantically clean overlapping chunks without ever breaking UTF-8 boundaries.
pub fn chunk_text(input: &str, max_chars: usize, overlap: usize) -> Vec<KbChunk> {
    let normalized = input.replace("\r\n", "\n");
    let blocks: Vec<&str> = normalized
        .split("\n\n")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    let mut raw_chunks: Vec<String> = Vec::new();
    let mut buf = String::new();

    for block in blocks {
        if block.chars().count() > max_chars {
            if !buf.is_empty() {
                raw_chunks.push(std::mem::take(&mut buf));
            }
            let chars: Vec<char> = block.chars().collect();
            let step = max_chars.saturating_sub(overlap).max(100);
            let mut start = 0;
            while start < chars.len() {
                let end = (start + max_chars).min(chars.len());
                let slice: String = chars[start..end].iter().collect();
                let trimmed = slice.trim().to_string();
                if !trimmed.is_empty() {
                    raw_chunks.push(trimmed);
                }
                if end >= chars.len() {
                    break;
                }
                start += step;
            }
            continue;
        }
        let next_len = buf.chars().count() + block.chars().count() + 2;
        if !buf.is_empty() && next_len > max_chars {
            let tail = tail_chars(&buf, overlap);
            raw_chunks.push(std::mem::take(&mut buf));
            if !tail.is_empty() {
                buf.push_str(&tail);
                buf.push_str("\n\n");
            }
        }
        if !buf.is_empty() {
            buf.push_str("\n\n");
        }
        buf.push_str(block);
    }
    if !buf.trim().is_empty() {
        raw_chunks.push(buf.trim().to_string());
    }
    if raw_chunks.is_empty() && !input.trim().is_empty() {
        raw_chunks.push(input.trim().to_string());
    }

    raw_chunks
        .into_iter()
        .enumerate()
        .map(|(index, text)| {
            let char_count = text.chars().count();
            KbChunk {
                index,
                text,
                char_count,
                embedding: None,
            }
        })
        .collect()
}

fn tail_chars(s: &str, count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= count {
        return s.trim().to_string();
    }
    let start = chars.len() - count;
    let mut adj = start;
    while adj < chars.len() && !chars[adj].is_whitespace() {
        adj += 1;
    }
    let slice: String = chars[adj.min(chars.len())..].iter().collect();
    slice.trim().to_string()
}

fn is_stop_word(w: &str) -> bool {
    matches!(
        w,
        "the"
            | "and"
            | "for"
            | "that"
            | "this"
            | "with"
            | "from"
            | "are"
            | "was"
            | "were"
            | "have"
            | "has"
            | "had"
            | "not"
            | "but"
            | "you"
            | "your"
            | "can"
            | "will"
            | "into"
            | "about"
            | "what"
            | "when"
            | "where"
            | "which"
            | "how"
            | "why"
            | "use"
            | "using"
            | "all"
            | "any"
            | "its"
            | "our"
            | "their"
    )
}

pub fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .map(|w| w.to_ascii_lowercase())
        .filter(|w| w.len() >= 2 && !is_stop_word(w))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunking_and_bm25_retrieval_ranks_relevant_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let store = KbStore::new(dir.path().to_path_buf());
        let col = store.create("Kiln Docs", "Architecture notes").unwrap();
        store
            .add_document(
                &col.id,
                "kv_cache.md",
                "upload",
                "Kiln pins every agent conversation to an id_slot using a prefix hash.\n\nShared KV prefixes are saved to NVMe disk under ~/.cache/kiln/slots/ and restored in 70 milliseconds.",
            )
            .unwrap();
        store
            .add_document(
                &col.id,
                "recipes.md",
                "upload",
                "Sourdough bread needs flour, water, salt, and an active starter fermented overnight.",
            )
            .unwrap();

        let hits = store.search(
            std::slice::from_ref(&col.id),
            "how does NVMe KV prefix caching work",
            3,
        );
        assert!(!hits.is_empty());
        assert_eq!(hits[0].doc_name, "kv_cache.md");
        assert_eq!(hits[0].match_mode, "bm25");
        assert!(hits[0].score > 0.0);

        let reloaded = KbStore::new(dir.path().to_path_buf());
        let list = reloaded.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].doc_count, 2);
        assert!(reloaded.delete(&col.id).unwrap());
        assert!(reloaded.list().is_empty());
    }

    #[test]
    fn hybrid_search_finds_semantic_match_without_keyword_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let store = KbStore::new(dir.path().to_path_buf());
        let col = store.create("Fleet", "Vehicles & baking").unwrap();

        // Doc 1 talks about "electric vehicle" (no word "car"!) with vector [0.95, 0.05, 0.0]
        store
            .add_document_with_embeddings(
                &col.id,
                "ev.md",
                "upload",
                "An electric vehicle uses lithium batteries and regenerative braking.",
                Some(("nomic-embed-text".into(), vec![vec![0.95, 0.05, 0.0]])),
            )
            .unwrap();
        // Doc 2 talks about baking with orthogonal vector [0.0, 0.0, 1.0]
        store
            .add_document_with_embeddings(
                &col.id,
                "bread.md",
                "upload",
                "Artisan sourdough fermentation takes 18 hours.",
                Some(("nomic-embed-text".into(), vec![vec![0.0, 0.0, 1.0]])),
            )
            .unwrap();

        // Pure BM25 query for "car" misses "electric vehicle"
        assert!(store
            .search(std::slice::from_ref(&col.id), "car", 3)
            .is_empty());

        // Hybrid query for "car" with embedding close to "vehicle" [0.98, 0.02, 0.0] FINDS ev.md!
        let hits = store.search_hybrid(
            std::slice::from_ref(&col.id),
            "car",
            Some(&[0.98, 0.02, 0.0]),
            3,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc_name, "ev.md");
        assert_eq!(hits[0].match_mode, "vector");

        // When both keyword AND vector match ("electric vehicle"), mode is "hybrid"
        let both = store.search_hybrid(
            std::slice::from_ref(&col.id),
            "electric vehicle",
            Some(&[0.98, 0.02, 0.0]),
            3,
        );
        assert_eq!(both[0].doc_name, "ev.md");
        assert_eq!(both[0].match_mode, "hybrid");
    }
}
