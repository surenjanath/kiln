//! Extra high-value inference endpoints inspired by vLLM, LiteLLM, Cohere/Jina, and llama.cpp:
//! - `POST /v1/embeddings` — OpenAI embeddings backed by `EmbedCache` (partial-batch LRU cache)
//! - `POST /v1/rerank` & `POST /rerank` — Cohere/Jina/vLLM-compatible reranking (native GGUF
//!   cross-encoder when loaded, else Hybrid Semantic Embedding + BM25 RRF reranker)
//! - `POST /v1/tokenize` & `POST /v1/detokenize` — model-exact token counting & detokenization
//! - `POST /v1/infill` — native Fill-in-the-Middle (FIM) code completion for IDEs

use crate::{oai_error, AppState};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kiln_core::{gguf, Model};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Embed `texts` with `model`, serving cached texts in <0.2ms from `st.embed_cache` and only
/// sending uncached texts to `llama-server` in a single batch!
pub async fn embed_texts_cached(
    st: &AppState,
    model: &Model,
    texts: &[String],
) -> Result<(Vec<Vec<f32>>, usize, u64), (StatusCode, String)> {
    if texts.is_empty() {
        return Ok((vec![], 0, 0));
    }
    let (mut slots, missing_idx) = st.embed_cache.get_many(&model.name, texts);
    let cache_hits = texts.len().saturating_sub(missing_idx.len());
    let mut prompt_tokens = 0u64;

    if !missing_idx.is_empty() {
        let lease = st
            .sup
            .acquire(model)
            .await
            .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")))?;
        let missing_texts: Vec<&str> = missing_idx.iter().map(|&i| texts[i].as_str()).collect();
        let oai = json!({
            "model": model.name,
            "input": missing_texts,
        });
        let resp = st
            .client
            .post(format!("{}/v1/embeddings", lease.base_url()))
            .json(&oai)
            .send()
            .await
            .map_err(|e| (StatusCode::BAD_GATEWAY, format!("backend error: {e}")))?;
        if !resp.status().is_success() {
            let code =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let txt = resp.text().await.unwrap_or_default();
            return Err((code, txt));
        }
        let body: Value = resp.json().await.map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                format!("invalid backend JSON: {e}"),
            )
        })?;
        prompt_tokens = body
            .get("usage")
            .and_then(|u| u.get("prompt_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let data = body
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| (StatusCode::BAD_GATEWAY, "missing data array".to_string()))?;
        for (pos, item) in data.iter().enumerate() {
            let Some(&orig_idx) = missing_idx.get(pos) else {
                break;
            };
            let vec: Vec<f32> = item
                .get("embedding")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_f64)
                        .map(|f| f as f32)
                        .collect()
                })
                .unwrap_or_default();
            if !vec.is_empty() {
                st.embed_cache
                    .put(&model.name, &texts[orig_idx], vec.clone());
                slots[orig_idx] = Some(vec);
            }
        }
    }

    let out: Vec<Vec<f32>> = slots.into_iter().map(Option::unwrap_or_default).collect();
    Ok((out, cache_hits, prompt_tokens))
}

fn parse_embed_inputs(val: Option<&Value>) -> Option<Vec<String>> {
    let v = val?;
    if let Some(s) = v.as_str() {
        return Some(vec![s.to_string()]);
    }
    if let Some(arr) = v.as_array() {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let s = item.as_str()?;
            out.push(s.to_string());
        }
        return Some(out);
    }
    None
}

/// `POST /v1/embeddings` — OpenAI embeddings with transparent partial-batch LRU caching.
pub async fn v1_embeddings(State(st): State<Arc<AppState>>, Json(req): Json<Value>) -> Response {
    let Some(name) = req.get("model").and_then(Value::as_str) else {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing \"model\"",
        );
    };
    let Some(route) = st.resolve_routed(name, Some(&req)).await else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("model '{name}' not found; see GET /v1/models"),
        );
    };
    let model = route.model;

    // Fast cached path for string / string[] inputs.
    if let Some(texts) = parse_embed_inputs(req.get("input")) {
        match embed_texts_cached(&st, &model, &texts).await {
            Ok((vecs, hits, prompt_tokens)) => {
                let data: Vec<Value> = vecs
                    .into_iter()
                    .enumerate()
                    .map(|(i, emb)| {
                        json!({
                            "object": "embedding",
                            "index": i,
                            "embedding": emb,
                        })
                    })
                    .collect();
                let mut res = Json(json!({
                    "object": "list",
                    "model": model.name,
                    "data": data,
                    "usage": {
                        "prompt_tokens": prompt_tokens,
                        "total_tokens": prompt_tokens,
                    }
                }))
                .into_response();
                if let Ok(hv) = axum::http::HeaderValue::from_str(if hits == texts.len() {
                    "HIT"
                } else if hits > 0 {
                    "PARTIAL"
                } else {
                    "MISS"
                }) {
                    res.headers_mut().insert("x-kiln-embed-cache", hv);
                }
                if route.routed_via.is_some() {
                    if let Ok(hv) = axum::http::HeaderValue::from_str(&model.name) {
                        res.headers_mut().insert("x-kiln-routed-model", hv);
                    }
                }
                return res;
            }
            Err((code, msg)) => return oai_error(code, "server_error", msg),
        }
    }

    // Fallback passthrough for token-ID array inputs.
    let lease = match st.sup.acquire(&model).await {
        Ok(l) => l,
        Err(e) => {
            return oai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                format!("{e:#}"),
            )
        }
    };
    let mut forwarded = req;
    if let Some(obj) = forwarded.as_object_mut() {
        obj.insert("model".into(), json!(model.name));
    }
    match st
        .client
        .post(format!("{}/v1/embeddings", lease.base_url()))
        .json(&forwarded)
        .send()
        .await
    {
        Ok(r) => {
            let status = StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::OK);
            let bytes = r.bytes().await.unwrap_or_default();
            Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(bytes))
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }
        Err(e) => oai_error(StatusCode::BAD_GATEWAY, "server_error", format!("{e}")),
    }
}

fn doc_text(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    v.get("text")
        .or_else(|| v.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn tokenize_words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 2)
        .map(|w| w.to_ascii_lowercase())
        .collect()
}

/// Lightweight BM25 scorer across an ad-hoc document list (used for hybrid RRF reranking and
/// zero-model lexical fallback).
pub fn bm25_rerank_scores(query: &str, docs: &[String]) -> Vec<f64> {
    let n = docs.len();
    if n == 0 {
        return vec![];
    }
    let q_terms: Vec<String> = {
        let mut seen = HashSet::new();
        tokenize_words(query)
            .into_iter()
            .filter(|t| seen.insert(t.clone()))
            .collect()
    };
    if q_terms.is_empty() {
        return vec![0.0; n];
    }
    let tokenized: Vec<Vec<String>> = docs.iter().map(|d| tokenize_words(d)).collect();
    let avg_dl = (tokenized.iter().map(Vec::len).sum::<usize>() as f64 / n as f64).max(1.0);
    let mut df: HashMap<&str, usize> = HashMap::new();
    for qt in &q_terms {
        let count = tokenized
            .iter()
            .filter(|toks| toks.iter().any(|t| t == qt))
            .count();
        df.insert(qt.as_str(), count);
    }
    let k1 = 1.5;
    let b = 0.75;
    tokenized
        .iter()
        .map(|toks| {
            let dl = toks.len() as f64;
            let mut score = 0.0;
            for qt in &q_terms {
                let tf = toks.iter().filter(|t| *t == qt).count() as f64;
                if tf == 0.0 {
                    continue;
                }
                let df_i = *df.get(qt.as_str()).unwrap_or(&0) as f64;
                let idf = (((n as f64) - df_i + 0.5) / (df_i + 0.5) + 1.0).ln();
                score += idf * (tf * (k1 + 1.0)) / (tf + k1 * (1.0 - b + b * dl / avg_dl));
            }
            score
        })
        .collect()
}

fn cosine_sim(a: &[f32], b: &[f32]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = x as f64;
        let yf = y as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    if na <= 0.0 || nb <= 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

/// Fuse semantic cosine scores and BM25 lexical scores via Reciprocal Rank Fusion + normalized cosine.
pub fn fuse_rerank_scores(semantic: &[f64], bm25: &[f64]) -> Vec<f64> {
    let n = bm25.len();
    if n == 0 {
        return vec![];
    }
    let has_sem = semantic.len() == n && semantic.iter().any(|&v| v.abs() > 1e-6);
    if !has_sem {
        let max_b = bm25.iter().copied().fold(0.0f64, f64::max);
        return bm25
            .iter()
            .map(|&v| if max_b > 0.0 { v / max_b } else { 0.0 })
            .collect();
    }

    let mut sem_ord: Vec<usize> = (0..n).collect();
    sem_ord.sort_by(|&a, &b| {
        semantic[b]
            .partial_cmp(&semantic[a])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut bm_ord: Vec<usize> = (0..n).collect();
    bm_ord.sort_by(|&a, &b| {
        bm25[b]
            .partial_cmp(&bm25[a])
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut sem_rank = vec![n; n];
    for (r, &idx) in sem_ord.iter().enumerate() {
        sem_rank[idx] = r;
    }
    let mut bm_rank = vec![n; n];
    for (r, &idx) in bm_ord.iter().enumerate() {
        bm_rank[idx] = r;
    }

    const K: f64 = 30.0;
    (0..n)
        .map(|i| {
            let sem_norm = ((semantic[i] + 1.0) * 0.5).clamp(0.0, 1.0);
            let rrf_sem = 1.0 / (K + sem_rank[i] as f64 + 1.0);
            let rrf_bm = if bm25[i] > 0.0 {
                1.0 / (K + bm_rank[i] as f64 + 1.0)
            } else {
                0.0
            };
            // Blend cosine similarity (70%) + normalized RRF fusion (30%) into [0, 1].
            let rrf_norm = ((rrf_sem + rrf_bm) / (2.0 / (K + 1.0))).clamp(0.0, 1.0);
            (0.70 * sem_norm + 0.30 * rrf_norm).clamp(0.0, 1.0)
        })
        .collect()
}

/// `POST /v1/rerank` (and `/rerank`) — Cohere/Jina/vLLM-compatible reranking.
/// Uses a native GGUF cross-encoder when requested, otherwise Hybrid Cached Embedding + BM25 RRF.
pub async fn v1_rerank(State(st): State<Arc<AppState>>, Json(req): Json<Value>) -> Response {
    let t0 = Instant::now();
    let Some(query) = req
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing non-empty \"query\"",
        );
    };
    let Some(raw_docs) = req.get("documents").and_then(Value::as_array) else {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing \"documents\" array",
        );
    };
    let docs: Vec<String> = raw_docs.iter().map(doc_text).collect();
    let top_n = req
        .get("top_n")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, docs.len().max(1)))
        .unwrap_or(docs.len());
    let return_documents = req
        .get("return_documents")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let requested_model = req
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // 1. If a native GGUF cross-encoder reranker model is requested, proxy to llama-server /v1/rerank.
    if let Some(mname) = requested_model {
        if let Some(route) = st.resolve_routed(mname, None).await {
            let is_rerank = route
                .model
                .path
                .as_deref()
                .and_then(|p| gguf::read_metadata(p).ok())
                .is_some_and(|meta| meta.is_reranker());
            if is_rerank {
                if let Ok(lease) = st.sup.acquire(&route.model).await {
                    let payload = json!({
                        "model": route.model.name,
                        "query": query,
                        "documents": docs,
                        "top_n": top_n,
                    });
                    if let Ok(resp) = st
                        .client
                        .post(format!("{}/v1/rerank", lease.base_url()))
                        .json(&payload)
                        .send()
                        .await
                    {
                        if resp.status().is_success() {
                            if let Ok(mut v) = resp.json::<Value>().await {
                                if let Some(obj) = v.as_object_mut() {
                                    obj.entry("mode").or_insert_with(|| json!("cross_encoder"));
                                }
                                return Json(v).into_response();
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Hybrid Cached Semantic Embedding + BM25 RRF reranker (zero-download works with any local
    //    embedding model like nomic-embed-text / bge-small, or pure BM25 if no embed model exists).
    let embed_model = match requested_model {
        Some(m) if !m.eq_ignore_ascii_case("auto") && !m.eq_ignore_ascii_case("bm25") => {
            st.resolve_routed(m, None).await.map(|r| r.model)
        }
        Some(m) if m.eq_ignore_ascii_case("bm25") => None,
        _ => st.resolve_routed("embed", None).await.map(|r| r.model),
    };

    let bm25 = bm25_rerank_scores(query, &docs);
    let mut semantic: Vec<f64> = vec![];
    let mut used_model = "kiln-bm25".to_string();
    let mut mode = "bm25";

    if let Some(em) = embed_model {
        let mut all_texts = Vec::with_capacity(docs.len() + 1);
        all_texts.push(query.to_string());
        all_texts.extend(docs.iter().cloned());
        if let Ok((vecs, _hits, _toks)) = embed_texts_cached(&st, &em, &all_texts).await {
            if let Some((q_vec, d_vecs)) = vecs.split_first() {
                if !q_vec.is_empty() && d_vecs.len() == docs.len() {
                    semantic = d_vecs.iter().map(|dv| cosine_sim(q_vec, dv)).collect();
                    used_model = em.name;
                    mode = "hybrid_rrf";
                }
            }
        }
    }

    let scores = fuse_rerank_scores(&semantic, &bm25);
    let mut ranked: Vec<(usize, f64)> = scores.into_iter().enumerate().collect();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    ranked.truncate(top_n);

    let results: Vec<Value> = ranked
        .into_iter()
        .map(|(index, relevance_score)| {
            let mut obj = json!({
                "index": index,
                "relevance_score": (relevance_score * 10_000.0).round() / 10_000.0,
            });
            if return_documents {
                obj["document"] = json!({"text": docs[index]});
            }
            obj
        })
        .collect();

    let id = format!(
        "rerank-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis())
    );
    Json(json!({
        "id": id,
        "model": used_model,
        "mode": mode,
        "elapsed_ms": t0.elapsed().as_millis() as u64,
        "results": results,
    }))
    .into_response()
}

/// `POST /v1/tokenize` & `POST /tokenize` — exact model tokenization & token count.
pub async fn v1_tokenize(State(st): State<Arc<AppState>>, Json(req): Json<Value>) -> Response {
    let content = req
        .get("content")
        .or_else(|| req.get("text"))
        .or_else(|| req.get("prompt"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let model = match req.get("model").and_then(Value::as_str) {
        Some(name) => match st.resolve_routed(name, None).await {
            Some(r) => r.model,
            None => {
                return oai_error(
                    StatusCode::NOT_FOUND,
                    "not_found_error",
                    format!("model '{name}' not found"),
                )
            }
        },
        None => match st.resolve_routed("smart", None).await {
            Some(r) => r.model,
            None => {
                return oai_error(
                    StatusCode::NOT_FOUND,
                    "not_found_error",
                    "no servable model available",
                )
            }
        },
    };
    let lease = match st.sup.acquire(&model).await {
        Ok(l) => l,
        Err(e) => {
            return oai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                format!("{e:#}"),
            )
        }
    };
    let payload = json!({
        "content": content,
        "add_special": req.get("add_special").and_then(Value::as_bool).unwrap_or(false),
        "with_pieces": req.get("with_pieces").and_then(Value::as_bool).unwrap_or(false),
    });
    match st
        .client
        .post(format!("{}/tokenize", lease.base_url()))
        .json(&payload)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => match r.json::<Value>().await {
            Ok(mut v) => {
                let count = v
                    .get("tokens")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("count".into(), json!(count));
                    obj.insert("model".into(), json!(model.name));
                }
                Json(v).into_response()
            }
            Err(e) => oai_error(StatusCode::BAD_GATEWAY, "server_error", format!("{e}")),
        },
        Ok(r) => oai_error(
            StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
            "server_error",
            r.text().await.unwrap_or_default(),
        ),
        Err(e) => oai_error(StatusCode::BAD_GATEWAY, "server_error", format!("{e}")),
    }
}

/// `POST /v1/detokenize` & `POST /detokenize` — convert token IDs back to text.
pub async fn v1_detokenize(State(st): State<Arc<AppState>>, Json(req): Json<Value>) -> Response {
    let Some(tokens) = req.get("tokens").and_then(Value::as_array) else {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing \"tokens\" array",
        );
    };
    let model = match req.get("model").and_then(Value::as_str) {
        Some(name) => match st.resolve_routed(name, None).await {
            Some(r) => r.model,
            None => {
                return oai_error(
                    StatusCode::NOT_FOUND,
                    "not_found_error",
                    format!("model '{name}' not found"),
                )
            }
        },
        None => match st.resolve_routed("smart", None).await {
            Some(r) => r.model,
            None => {
                return oai_error(
                    StatusCode::NOT_FOUND,
                    "not_found_error",
                    "no servable model available",
                )
            }
        },
    };
    let lease = match st.sup.acquire(&model).await {
        Ok(l) => l,
        Err(e) => {
            return oai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                format!("{e:#}"),
            )
        }
    };
    match st
        .client
        .post(format!("{}/detokenize", lease.base_url()))
        .json(&json!({ "tokens": tokens }))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => match r.json::<Value>().await {
            Ok(mut v) => {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("model".into(), json!(model.name));
                }
                Json(v).into_response()
            }
            Err(e) => oai_error(StatusCode::BAD_GATEWAY, "server_error", format!("{e}")),
        },
        Ok(r) => oai_error(
            StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
            "server_error",
            r.text().await.unwrap_or_default(),
        ),
        Err(e) => oai_error(StatusCode::BAD_GATEWAY, "server_error", format!("{e}")),
    }
}

/// `POST /v1/infill` & `POST /infill` — native Fill-in-the-Middle (FIM) code completion
/// for IDE extensions (Continue.dev, Zed, llama.vim, Twinny).
pub async fn v1_infill(State(st): State<Arc<AppState>>, Json(mut req): Json<Value>) -> Response {
    let req_name = req
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("code")
        .to_string();
    let Some(route) = st.resolve_routed(&req_name, Some(&req)).await else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("model '{req_name}' not found"),
        );
    };
    let model = route.model;
    let lease = match st.sup.acquire(&model).await {
        Ok(l) => l,
        Err(e) => {
            return oai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                format!("{e:#}"),
            )
        }
    };
    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
    if let Some(obj) = req.as_object_mut() {
        obj.insert("model".into(), json!(model.name));
        obj.entry("cache_prompt").or_insert_with(|| json!(true));
    }
    let resp = match st
        .client
        .post(format!("{}/infill", lease.base_url()))
        .json(&req)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return oai_error(StatusCode::BAD_GATEWAY, "server_error", format!("{e}")),
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
    // Graceful fallback: models without native FIM special tokens (e.g. Llama 3.2) return 501
    // from llama-server /infill. Fall back to a tight chat-completion infill prompt so IDEs still work!
    if status == StatusCode::NOT_IMPLEMENTED && !stream {
        let prefix = req
            .get("input_prefix")
            .and_then(Value::as_str)
            .unwrap_or("");
        let suffix = req
            .get("input_suffix")
            .and_then(Value::as_str)
            .unwrap_or("");
        let max_tokens = req
            .get("n_predict")
            .or_else(|| req.get("max_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(128);
        let chat_req = json!({
            "model": model.name,
            "messages": [
                {
                    "role": "system",
                    "content": "You are a code autocomplete engine. Output ONLY the exact code that belongs at <CURSOR>, with no explanation and no markdown fences."
                },
                {
                    "role": "user",
                    "content": format!("{prefix}<CURSOR>{suffix}")
                }
            ],
            "max_tokens": max_tokens,
            "temperature": req.get("temperature").and_then(Value::as_f64).unwrap_or(0.1),
            "stream": false
        });
        if let Ok(cr) = st
            .client
            .post(format!("{}/v1/chat/completions", lease.base_url()))
            .json(&chat_req)
            .send()
            .await
        {
            if cr.status().is_success() {
                if let Ok(v) = cr.json::<Value>().await {
                    let content = v["choices"][0]["message"]["content"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    let mut res = Json(json!({
                        "content": content,
                        "model": model.name,
                        "mode": "chat_fallback",
                        "timings": v.get("timings"),
                    }))
                    .into_response();
                    if route.routed_via.is_some() {
                        if let Ok(hv) = axum::http::HeaderValue::from_str(&model.name) {
                            res.headers_mut().insert("x-kiln-routed-model", hv);
                        }
                    }
                    return res;
                }
            }
        }
    }
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or(if stream {
            "text/event-stream"
        } else {
            "application/json"
        })
        .to_string();
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type);
    if route.routed_via.is_some() {
        builder = builder.header("x-kiln-routed-model", &model.name);
    }
    if stream {
        let s = resp.bytes_stream();
        builder
            .body(Body::from_stream(s))
            .unwrap_or_else(|_| Response::new(Body::empty()))
    } else {
        let bytes = resp.bytes().await.unwrap_or_default();
        builder
            .body(Body::from(bytes))
            .unwrap_or_else(|_| Response::new(Body::empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_rerank_ranks_semantic_and_lexical_matches_first() {
        let docs = vec![
            "Baking sourdough bread requires flour and water.".to_string(),
            "Electric vehicles use lithium-ion battery packs for zero-emission transport."
                .to_string(),
            "Quantum computing leverages qubit superposition.".to_string(),
        ];
        // Pure BM25 test
        let bm = bm25_rerank_scores("lithium battery electric vehicle", &docs);
        assert!(bm[1] > bm[0] && bm[1] > bm[2]);

        // Hybrid RRF fusion when semantic cosine strongly favors doc 1 even with 0 lexical overlap ("car")
        let bm_zero = bm25_rerank_scores("car", &docs);
        let sem = vec![0.05, 0.92, 0.08];
        let fused = fuse_rerank_scores(&sem, &bm_zero);
        assert!(fused[1] > fused[0] && fused[1] > fused[2]);
    }
}
