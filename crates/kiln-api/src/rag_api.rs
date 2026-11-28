//! HTTP handlers for Kiln Local Knowledge Base (RAG) & Live Web Search Grounding.
//!
//! Endpoints:
//! - `GET  /kiln/kb`                      — list Knowledge Base collections
//! - `POST /kiln/kb`                      — create a collection `{ name, description }`
//! - `GET  /kiln/kb/{id}`                 — get full collection with docs & chunk counts
//! - `DELETE /kiln/kb/{id}`               — delete collection
//! - `POST /kiln/kb/{id}/docs`            — ingest a text/markdown/code document `{ name, content, source }`
//! - `DELETE /kiln/kb/{id}/docs/{doc_id}` — remove a document
//! - `POST /kiln/kb/{id}/url`             — fetch a live URL, extract text, chunk & index `{ url, name? }`
//! - `POST /kiln/kb/query`                — BM25 search across selected/all collections `{ query, collections?, top_k? }`
//! - `POST /kiln/web/search`              — zero-API-key DuckDuckGo web search `{ query, limit? }`

use crate::{oai_error, AppState};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kiln_core::rag::format_rag_context;
use kiln_core::tools::{
    html_to_text, is_generic_homepage, parse_ddg_html, parse_rss_items, NewsItem, WebSearchResult,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;

/// Detect whether a prompt is asking for today's breaking news / current events.
pub fn is_news_query(q: &str) -> bool {
    let l = q.to_ascii_lowercase();
    [
        "news",
        "today",
        "headlines",
        "breaking",
        "latest",
        "happening",
        "this week",
        "current events",
        "recent developments",
        "update on",
    ]
    .iter()
    .any(|kw| l.contains(kw))
}

/// Detect whether a query is purely asking for general top headlines (not a specific narrow topic).
fn is_general_news_query(q: &str) -> bool {
    let cleaned: Vec<&str> = q
        .split(|c: char| !c.is_alphanumeric())
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .collect();
    let generic = [
        "research",
        "search",
        "find",
        "get",
        "show",
        "give",
        "me",
        "the",
        "latest",
        "top",
        "breaking",
        "today",
        "todays",
        "news",
        "headlines",
        "stories",
        "events",
        "current",
        "whats",
        "what",
        "is",
        "happening",
        "in",
        "world",
        "around",
        "right",
        "now",
        "update",
        "updates",
        "summary",
        "brief",
        "daily",
    ];
    let specific_count = cleaned
        .iter()
        .filter(|w| !generic.contains(&w.to_ascii_lowercase().as_str()))
        .count();
    specific_count == 0
}

/// Fetch live Hacker News stories (front page or query search) via Algolia API.
pub async fn perform_hn_search(query: &str, limit: usize) -> Vec<NewsItem> {
    let limit = limit.clamp(1, 10);
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(7))
        .user_agent(format!("kiln/{}", crate::VERSION))
        .build()
    {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let url = if query.trim().is_empty() || is_general_news_query(query) {
        format!("https://hn.algolia.com/api/v1/search?tags=front_page&hitsPerPage={limit}")
    } else {
        format!(
            "https://hn.algolia.com/api/v1/search?query={}&tags=story&hitsPerPage={limit}",
            encode_query(query.trim())
        )
    };
    let Ok(resp) = client.get(&url).send().await else {
        return vec![];
    };
    let Ok(v) = resp.json::<Value>().await else {
        return vec![];
    };
    let mut out = Vec::new();
    for hit in v
        .get("hits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let title = hit
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let story_url = hit
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("http"))
            .map(String::from)
            .unwrap_or_else(|| {
                let oid = hit.get("objectID").and_then(Value::as_str).unwrap_or("");
                format!("https://news.ycombinator.com/item?id={oid}")
            });
        let created = hit.get("created_at").and_then(Value::as_str).unwrap_or("");
        let pts = hit.get("points").and_then(Value::as_u64).unwrap_or(0);
        let comments = hit.get("num_comments").and_then(Value::as_u64).unwrap_or(0);
        if !title.is_empty() {
            out.push(NewsItem {
                title: title.to_string(),
                url: story_url,
                pub_date: created.chars().take(16).collect(),
                source: "Hacker News".to_string(),
                snippet: format!("{pts} points · {comments} comments on Hacker News"),
            });
        }
    }
    out
}

/// Fetch live breaking news from BBC World, NPR News, Google News RSS, and Hacker News in parallel.
/// Returns real timestamped articles with direct readable URLs prioritized first.
pub async fn perform_news_search(query: &str, limit: usize) -> Result<Vec<NewsItem>, String> {
    let limit = limit.clamp(1, 20);
    let q = query.trim();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(9))
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36")
        .build()
        .map_err(|e| format!("http client error: {e}"))?;

    let general = q.is_empty() || is_general_news_query(q);
    let gnews_url = if general {
        "https://news.google.com/rss?hl=en-US&gl=US&ceid=US:en".to_string()
    } else {
        format!(
            "https://news.google.com/rss/search?q={}&hl=en-US&gl=US&ceid=US:en",
            encode_query(q)
        )
    };

    let fetch_rss = |url: String, src: &'static str, max: usize| {
        let c = client.clone();
        async move {
            match c.get(&url).send().await {
                Ok(r) if r.status().is_success() => match r.text().await {
                    Ok(xml) => parse_rss_items(&xml, src, max),
                    Err(_) => vec![],
                },
                _ => vec![],
            }
        }
    };

    let (bbc, npr, gnews, hn) = if general {
        tokio::join!(
            fetch_rss(
                "https://feeds.bbci.co.uk/news/world/rss.xml".into(),
                "BBC World",
                6
            ),
            fetch_rss("https://feeds.npr.org/1001/rss.xml".into(), "NPR News", 6),
            fetch_rss(gnews_url, "Google News", 10),
            perform_hn_search("", 5),
        )
    } else {
        tokio::join!(
            fetch_rss(
                "https://feeds.bbci.co.uk/news/technology/rss.xml".into(),
                "BBC Tech",
                4
            ),
            async { Vec::<NewsItem>::new() },
            fetch_rss(gnews_url, "Google News", 12),
            perform_hn_search(q, 5),
        )
    };

    // Interleave direct-article sources (BBC, NPR, HN) with Google News so both direct-readable
    // articles and broad coverage are represented without duplicates.
    let mut combined = Vec::new();
    let mut seen_titles = HashSet::new();
    let mut push_unique = |items: Vec<NewsItem>| {
        for it in items {
            let key: String = it
                .title
                .to_ascii_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric())
                .take(42)
                .collect();
            if !key.is_empty() && seen_titles.insert(key) {
                combined.push(it);
            }
        }
    };

    if general {
        push_unique(bbc);
        push_unique(npr);
        push_unique(hn);
        push_unique(gnews);
    } else {
        push_unique(gnews);
        push_unique(hn);
        // Filter BBC tech by any query word when topic-specific
        let q_words: Vec<String> = q
            .to_ascii_lowercase()
            .split_whitespace()
            .filter(|w| w.len() >= 3)
            .map(String::from)
            .collect();
        let matching_bbc: Vec<NewsItem> = bbc
            .into_iter()
            .filter(|it| {
                let hay = format!("{} {}", it.title, it.snippet).to_ascii_lowercase();
                q_words.iter().any(|w| hay.contains(w))
            })
            .collect();
        push_unique(matching_bbc);
    }

    combined.truncate(limit);
    Ok(combined)
}

/// Execute a live zero-API-key web search via DuckDuckGo HTML endpoint (with Instant Answer fallback).
pub async fn perform_web_search(query: &str, limit: usize) -> Result<Vec<WebSearchResult>, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(vec![]);
    }
    let limit = limit.clamp(1, 8);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36")
        .build()
        .map_err(|e| format!("http client error: {e}"))?;

    let enc = encode_query(q);
    let html_url = format!("https://html.duckduckgo.com/html/?q={enc}");
    if let Ok(resp) = client.get(&html_url).send().await {
        if resp.status().is_success() {
            if let Ok(body) = resp.text().await {
                let parsed = parse_ddg_html(&body, limit);
                if !parsed.is_empty() {
                    return Ok(parsed);
                }
            }
        }
    }

    // Fallback: DuckDuckGo Instant Answer JSON API (works even when HTML endpoint throttles).
    let api_url =
        format!("https://api.duckduckgo.com/?q={enc}&format=json&no_html=1&skip_disambig=1");
    let resp = client
        .get(&api_url)
        .send()
        .await
        .map_err(|e| format!("web search request failed: {e}"))?;
    let v: Value = resp
        .json()
        .await
        .map_err(|e| format!("invalid search response: {e}"))?;
    let mut out = Vec::new();
    if let Some(abs) = v.get("AbstractText").and_then(Value::as_str) {
        if !abs.is_empty() {
            out.push(WebSearchResult {
                title: v
                    .get("Heading")
                    .and_then(Value::as_str)
                    .unwrap_or(q)
                    .to_string(),
                url: v
                    .get("AbstractURL")
                    .and_then(Value::as_str)
                    .unwrap_or("https://duckduckgo.com/")
                    .to_string(),
                snippet: abs.to_string(),
            });
        }
    }
    if let Some(related) = v.get("RelatedTopics").and_then(Value::as_array) {
        for item in related {
            if out.len() >= limit {
                break;
            }
            if let (Some(text), Some(url)) = (
                item.get("Text").and_then(Value::as_str),
                item.get("FirstURL").and_then(Value::as_str),
            ) {
                let title = text.split(" - ").next().unwrap_or(text).to_string();
                out.push(WebSearchResult {
                    title,
                    url: url.to_string(),
                    snippet: text.to_string(),
                });
            }
        }
    }
    Ok(out)
}

/// Fetch a public URL and extract readable text (SSRF-protected via connect-time DNS filtering across all redirects).
pub async fn fetch_url_text(url: &str, max_chars: usize) -> Result<(u16, String), String> {
    let validated = crate::security::validate_public_url(url).await?;
    let client = crate::security::build_ssrf_safe_client(12)?;
    let resp = client
        .get(validated)
        .send()
        .await
        .map_err(|e| format!("fetch failed: {e}"))?;
    let status = resp.status().as_u16();
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let raw = resp.text().await.unwrap_or_default();
    let body = if ct.contains("html") {
        html_to_text(&raw, max_chars)
    } else {
        raw.chars().take(max_chars).collect()
    };
    Ok((status, body))
}

fn encode_query(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Auto-discover a local GGUF embedding model in the registry (e.g. `nomic-embed-text`, `bge-*`,
/// `mxbai-embed-*`, `all-minilm`, or any GGUF with embedding metadata).
pub async fn find_local_embed_model(
    st: &AppState,
    preferred: Option<&str>,
) -> Option<kiln_core::Model> {
    if let Some(name) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(m) = st.resolve(name).await.filter(|m| m.servable()) {
            return Some(m);
        }
    }
    let reg = st.registry.read().await;
    for m in reg.models.values() {
        if !m.servable() {
            continue;
        }
        let low = m.name.to_ascii_lowercase();
        let name_match = low.contains("embed")
            || low.contains("bge-")
            || low.contains("minilm")
            || low.contains("nomic")
            || low.contains("gte-");
        if name_match {
            return Some(m.clone());
        }
        if let Some(path) = &m.path {
            if kiln_core::gguf::read_metadata(path)
                .map(|g| g.is_embedding())
                .unwrap_or(false)
            {
                return Some(m.clone());
            }
        }
    }
    None
}

/// Compute local dense embeddings via Kiln's own `llama-server` embedding backend (`/v1/embeddings`).
/// Returns `None` gracefully when no local embedding model is installed.
pub async fn compute_local_embeddings(
    st: &AppState,
    inputs: &[String],
    preferred_model: Option<&str>,
) -> Option<(String, Vec<Vec<f32>>)> {
    if inputs.is_empty() {
        return None;
    }
    let model = find_local_embed_model(st, preferred_model).await?;
    let lease = st.sup.acquire(&model).await.ok()?;
    let mut out = Vec::with_capacity(inputs.len());
    // Embed in bounded batches of 32 chunks so large docs don't exceed embedding context limits.
    for batch in inputs.chunks(32) {
        let resp = st
            .client
            .post(format!("{}/v1/embeddings", lease.base_url()))
            .json(&json!({ "model": model.name, "input": batch }))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let v: Value = resp.json().await.ok()?;
        let data = v.get("data").and_then(Value::as_array)?;
        if data.len() != batch.len() {
            return None;
        }
        for item in data {
            let emb = item.get("embedding").and_then(Value::as_array)?;
            let vec_f32: Vec<f32> = emb
                .iter()
                .filter_map(|x| x.as_f64().map(|f| f as f32))
                .collect();
            if vec_f32.is_empty() {
                return None;
            }
            out.push(vec_f32);
        }
    }
    Some((model.name, out))
}

pub async fn list_collections(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({ "collections": st.kb.list() }))
}

#[derive(Deserialize)]
pub struct CreateKbReq {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

pub async fn create_collection(
    State(st): State<Arc<AppState>>,
    Json(req): Json<CreateKbReq>,
) -> Response {
    match st.kb.create(&req.name, &req.description) {
        Ok(col) => Json(json!(col)).into_response(),
        Err(e) => oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            e.to_string(),
        ),
    }
}

pub async fn get_collection(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match st.kb.get(&id) {
        Some(col) => {
            let docs: Vec<Value> = col
                .docs
                .iter()
                .map(|d| {
                    json!({
                        "id": d.id,
                        "name": d.name,
                        "source": d.source,
                        "bytes": d.bytes,
                        "added_at": d.added_at,
                        "chunk_count": d.chunks.len(),
                        "preview": d.chunks.first().map(|c| c.text.chars().take(180).collect::<String>()).unwrap_or_default(),
                    })
                })
                .collect();
            Json(json!({
                "id": col.id,
                "name": col.name,
                "description": col.description,
                "created_at": col.created_at,
                "updated_at": col.updated_at,
                "summary": col.summary(),
                "docs": docs,
            }))
            .into_response()
        }
        None => oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("collection '{id}' not found"),
        ),
    }
}

pub async fn delete_collection(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    match st.kb.delete(&id) {
        Ok(deleted) => Json(json!({ "id": id, "deleted": deleted })).into_response(),
        Err(e) => oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            e.to_string(),
        ),
    }
}

#[derive(Deserialize)]
pub struct AddDocReq {
    pub name: String,
    pub content: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub embed_model: Option<String>,
}

pub async fn add_doc(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<AddDocReq>,
) -> Response {
    let source = if req.source.is_empty() {
        "upload".to_string()
    } else {
        req.source
    };
    let preview_chunks = kiln_core::rag::chunk_text(req.content.trim(), 900, 120);
    let texts: Vec<String> = preview_chunks.iter().map(|c| c.text.clone()).collect();
    let preferred = req
        .embed_model
        .or_else(|| st.kb.embedding_model_for(std::slice::from_ref(&id)));
    let embeddings = compute_local_embeddings(&st, &texts, preferred.as_deref()).await;
    let embedded = embeddings.is_some();
    match st
        .kb
        .add_document_with_embeddings(&id, &req.name, &source, &req.content, embeddings)
    {
        Ok(doc) => Json(json!({
            "ok": true,
            "hybrid_embedded": embedded,
            "doc": {
                "id": doc.id,
                "name": doc.name,
                "source": doc.source,
                "bytes": doc.bytes,
                "chunk_count": doc.chunks.len(),
            }
        }))
        .into_response(),
        Err(e) => oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            e.to_string(),
        ),
    }
}

pub async fn delete_doc(
    State(st): State<Arc<AppState>>,
    Path((id, doc_id)): Path<(String, String)>,
) -> Response {
    match st.kb.delete_document(&id, &doc_id) {
        Ok(deleted) => {
            Json(json!({ "id": id, "doc_id": doc_id, "deleted": deleted })).into_response()
        }
        Err(e) => oai_error(StatusCode::NOT_FOUND, "not_found_error", e.to_string()),
    }
}

#[derive(Deserialize)]
pub struct AddUrlReq {
    pub url: String,
    #[serde(default)]
    pub name: String,
}

pub async fn ingest_url(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<AddUrlReq>,
) -> Response {
    let (status, text) = match fetch_url_text(&req.url, 120_000).await {
        Ok(v) => v,
        Err(e) => return oai_error(StatusCode::BAD_GATEWAY, "upstream_error", e),
    };
    if text.trim().is_empty() {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!("URL returned HTTP {status} with no readable text"),
        );
    }
    let title = if req.name.trim().is_empty() {
        req.url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .chars()
            .take(64)
            .collect::<String>()
    } else {
        req.name.trim().to_string()
    };
    let preview_chunks = kiln_core::rag::chunk_text(text.trim(), 900, 120);
    let texts: Vec<String> = preview_chunks.iter().map(|c| c.text.clone()).collect();
    let preferred = st.kb.embedding_model_for(std::slice::from_ref(&id));
    let embeddings = compute_local_embeddings(&st, &texts, preferred.as_deref()).await;
    let embedded = embeddings.is_some();
    match st
        .kb
        .add_document_with_embeddings(&id, &title, req.url.trim(), &text, embeddings)
    {
        Ok(doc) => Json(json!({
            "ok": true,
            "http_status": status,
            "hybrid_embedded": embedded,
            "doc": {
                "id": doc.id,
                "name": doc.name,
                "source": doc.source,
                "bytes": doc.bytes,
                "chunk_count": doc.chunks.len(),
            }
        }))
        .into_response(),
        Err(e) => oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            e.to_string(),
        ),
    }
}

#[derive(Deserialize)]
pub struct QueryKbReq {
    pub query: String,
    #[serde(default)]
    pub collections: Vec<String>,
    #[serde(default = "default_top_k")]
    pub top_k: usize,
    #[serde(default)]
    pub embed_model: Option<String>,
}
fn default_top_k() -> usize {
    5
}

pub async fn query_kb(State(st): State<Arc<AppState>>, Json(req): Json<QueryKbReq>) -> Json<Value> {
    let preferred = req
        .embed_model
        .or_else(|| st.kb.embedding_model_for(&req.collections));
    let q_emb = if preferred.is_some() {
        compute_local_embeddings(&st, std::slice::from_ref(&req.query), preferred.as_deref())
            .await
            .and_then(|(_, mut vecs)| vecs.pop())
    } else {
        None
    };
    let hybrid = q_emb.is_some();
    let hits = st
        .kb
        .search_hybrid(&req.collections, &req.query, q_emb.as_deref(), req.top_k);
    let context = format_rag_context(&hits);
    Json(json!({
        "query": req.query,
        "hybrid": hybrid,
        "count": hits.len(),
        "hits": hits,
        "context": context,
    }))
}

#[derive(Deserialize, Default)]
pub struct ReembedReq {
    #[serde(default)]
    pub embed_model: Option<String>,
}

/// `POST /kiln/kb/{id}/embed` — backfill local embedding vectors for all chunks in a collection.
pub async fn embed_collection(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<ReembedReq>>,
) -> Response {
    let req = body.map(|b| b.0).unwrap_or_default();
    let Some(col) = st.kb.get(&id) else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("collection '{id}' not found"),
        );
    };
    let preferred = req.embed_model.or(col.embedding_model.clone());
    let mut updated_chunks = 0usize;
    let mut used_model = String::new();
    for doc in &col.docs {
        let texts: Vec<String> = doc.chunks.iter().map(|c| c.text.clone()).collect();
        let Some((model_name, vecs)) =
            compute_local_embeddings(&st, &texts, preferred.as_deref()).await
        else {
            return oai_error(
                StatusCode::BAD_REQUEST,
                "embed_model_unavailable",
                "No local GGUF embedding model found (pull one such as nomic-embed-text or bge-small-en-v1.5)",
            );
        };
        used_model = model_name.clone();
        if let Ok(n) = st.kb.set_doc_embeddings(&id, &doc.id, &model_name, vecs) {
            updated_chunks += n;
        }
    }
    Json(json!({
        "ok": true,
        "collection_id": id,
        "embedding_model": used_model,
        "embedded_chunks": updated_chunks,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct WebSearchReq {
    pub query: String,
    #[serde(default = "default_search_limit")]
    pub limit: usize,
}
fn default_search_limit() -> usize {
    5
}

pub async fn web_search_endpoint(Json(req): Json<WebSearchReq>) -> Response {
    let mut results = Vec::new();
    // If the user is asking for today's news / latest events, pull live RSS news feeds first so
    // we return real timestamped news stories instead of generic news homepages!
    if is_news_query(&req.query) {
        if let Ok(news) = perform_news_search(&req.query, req.limit.max(6)).await {
            for n in news {
                results.push(WebSearchResult {
                    title: if n.pub_date.is_empty() {
                        format!("{} — {}", n.title, n.source)
                    } else {
                        format!("{} — {} ({})", n.title, n.source, n.pub_date)
                    },
                    url: n.url,
                    snippet: n.snippet,
                });
            }
        }
    }
    if results.len() < req.limit {
        if let Ok(web) = perform_web_search(&req.query, req.limit).await {
            for r in web {
                if !is_generic_homepage(&r.url) && !results.iter().any(|x| x.url == r.url) {
                    results.push(r);
                }
            }
        }
    }
    results.truncate(req.limit.max(6));

    let mut context = String::new();
    if !results.is_empty() {
        context.push_str(
            "## Live Web & News Search Results\nUse these verified current articles/results (with their dates & URLs) to answer thoroughly and cite sources inline:\n",
        );
        for (i, r) in results.iter().enumerate() {
            context.push_str(&format!(
                "\n{}. **{}** ({})\n   {}\n",
                i + 1,
                r.title,
                r.url,
                r.snippet
            ));
        }
    }
    Json(json!({
        "query": req.query,
        "count": results.len(),
        "results": results,
        "context": context,
    }))
    .into_response()
}

pub async fn news_search_endpoint(Json(req): Json<WebSearchReq>) -> Response {
    match perform_news_search(&req.query, req.limit.max(8)).await {
        Ok(items) => Json(json!({
            "query": req.query,
            "count": items.len(),
            "items": items,
        }))
        .into_response(),
        Err(e) => oai_error(StatusCode::BAD_GATEWAY, "upstream_error", e),
    }
}
