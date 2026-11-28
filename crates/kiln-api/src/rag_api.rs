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
use kiln_core::tools::{html_to_text, parse_ddg_html, WebSearchResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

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

/// Fetch a URL and extract readable text (reused by `web_fetch` tool, KB URL ingestion, and MCP).
pub async fn fetch_url_text(url: &str, max_chars: usize) -> Result<(u16, String), String> {
    let url = url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("url must start with http:// or https://".into());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .user_agent(format!("kiln/{}", crate::VERSION))
        .build()
        .map_err(|e| format!("http client error: {e}"))?;
    let resp = client
        .get(url)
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
    match st.kb.add_document(&id, &req.name, &source, &req.content) {
        Ok(doc) => Json(json!({
            "ok": true,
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
    match st.kb.add_document(&id, &title, req.url.trim(), &text) {
        Ok(doc) => Json(json!({
            "ok": true,
            "http_status": status,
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
}
fn default_top_k() -> usize {
    5
}

pub async fn query_kb(State(st): State<Arc<AppState>>, Json(req): Json<QueryKbReq>) -> Json<Value> {
    let hits = st.kb.search(&req.collections, &req.query, req.top_k);
    let context = format_rag_context(&hits);
    Json(json!({
        "query": req.query,
        "count": hits.len(),
        "hits": hits,
        "context": context,
    }))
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
    match perform_web_search(&req.query, req.limit).await {
        Ok(results) => {
            let mut context = String::new();
            if !results.is_empty() {
                context.push_str(
                    "## Live Web Search Results\nUse these current web results to ground your answer and cite URLs where helpful:\n",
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
        Err(e) => oai_error(StatusCode::BAD_GATEWAY, "upstream_error", e),
    }
}
