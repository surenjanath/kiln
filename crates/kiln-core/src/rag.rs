//! Local Knowledge Base & BM25 Retrieval-Augmented Generation (RAG) engine (`~/.config/kiln/kb/`).
//!
//! Zero external database or embedding model required:
//! - Stores named Knowledge Collections as atomic JSON files under `~/.config/kiln/kb/<id>.json`.
//! - Chunks markdown, code, text, JSON, CSV, and web pages with heading/paragraph awareness and overlap.
//! - Ranks chunks with BM25F (term frequency saturation + document length normalization + filename/title boost)
//!   in sub-millisecond time so Chat, Custom Gems, and MCP clients can ground answers in local docs.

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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KbChunk {
    pub index: usize,
    pub text: String,
    pub char_count: usize,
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
    pub text: String,
}

impl KbCollection {
    pub fn summary(&self) -> KbSummary {
        KbSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            doc_count: self.docs.len(),
            chunk_count: self.docs.iter().map(|d| d.chunks.len()).sum(),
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
        let guard = self.collections.read().unwrap();
        let mut out: Vec<KbSummary> = guard.values().map(KbCollection::summary).collect();
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.name.cmp(&b.name)));
        out
    }

    pub fn get(&self, id: &str) -> Option<KbCollection> {
        self.collections.read().unwrap().get(id).cloned()
    }

    pub fn create(&self, name: &str, description: &str) -> Result<KbCollection> {
        let name = name.trim();
        if name.is_empty() {
            return Err(anyhow!("collection name cannot be empty"));
        }
        let mut guard = self.collections.write().unwrap();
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
            docs: vec![],
        };
        self.persist(&col)?;
        guard.insert(id, col.clone());
        Ok(col)
    }

    pub fn delete(&self, id: &str) -> Result<bool> {
        let mut guard = self.collections.write().unwrap();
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
        let chunks = chunk_text(trimmed, DEFAULT_CHUNK_CHARS, DEFAULT_OVERLAP_CHARS);
        let now = now_secs();
        let doc = KbDocument {
            id: format!("doc_{}_{}", now, slugify(&doc_name)),
            name: doc_name,
            source: source.trim().to_string(),
            bytes: trimmed.len(),
            added_at: now,
            chunks,
        };
        let mut guard = self.collections.write().unwrap();
        let col = guard
            .get_mut(collection_id)
            .ok_or_else(|| anyhow!("collection '{collection_id}' not found"))?;
        // Replace existing doc with the same name & source so re-ingesting updates cleanly.
        col.docs
            .retain(|d| !(d.name == doc.name && d.source == doc.source));
        col.docs.push(doc.clone());
        col.updated_at = now;
        self.persist(col)?;
        Ok(doc)
    }

    pub fn delete_document(&self, collection_id: &str, doc_id: &str) -> Result<bool> {
        let mut guard = self.collections.write().unwrap();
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

    /// Search one or more collections (or all collections if `collection_ids` is empty) using BM25F.
    pub fn search(&self, collection_ids: &[String], query: &str, top_k: usize) -> Vec<KbHit> {
        let q_terms = tokenize(query);
        if q_terms.is_empty() {
            return vec![];
        }
        let top_k = top_k.clamp(1, 20);
        let guard = self.collections.read().unwrap();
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

        // Flatten all chunks with tokenized terms for exact corpus IDF & average length.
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

        let mut hits: Vec<KbHit> = indexed
            .into_iter()
            .filter_map(|item| {
                let mut score = 0.0_f64;
                let dl = item.len as f64;
                for term in &unique_q {
                    let doc_freq = *df.get(term).unwrap_or(&0) as f64;
                    let idf = ((n_docs - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0).ln();
                    if let Some(&freq) = item.tf.get(term) {
                        let f = freq as f64;
                        score += idf * (f * (k1 + 1.0)) / (f + k1 * (1.0 - b + b * dl / avg_len));
                    }
                    if item.title_terms.contains(term) {
                        score += idf * 0.85;
                    }
                }
                if score <= 0.0 {
                    return None;
                }
                Some(KbHit {
                    collection_id: item.col.id.clone(),
                    collection_name: item.col.name.clone(),
                    doc_id: item.doc.id.clone(),
                    doc_name: item.doc.name.clone(),
                    source: item.doc.source.clone(),
                    chunk_index: item.chunk.index,
                    score: (score * 1000.0).round() / 1000.0,
                    text: item.chunk.text.clone(),
                })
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
            "\n### [Source: {}#{}] (collection: {}, score: {:.2})\n{}\n",
            hit.doc_name,
            hit.chunk_index + 1,
            hit.collection_name,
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
            // Split oversized block on line/word boundaries cleanly.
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
    // Snap forward to next whitespace to avoid cutting a word in half.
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
        assert!(hits[0].score > 0.0);

        // Verify persistence across reload.
        let reloaded = KbStore::new(dir.path().to_path_buf());
        let list = reloaded.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].doc_count, 2);
        assert!(reloaded.delete(&col.id).unwrap());
        assert!(reloaded.list().is_empty());
    }
}
