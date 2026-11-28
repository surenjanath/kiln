//! Sandboxed static HTTP preview serving (`/kiln/sandbox/{id}/preview/*`) with strict CSP
//! (`sandbox allow-scripts; connect-src 'none'`), ensuring an opaque origin even in top-level tabs.

use super::files::list_sandbox_files_sync;
use super::{safe_join, sandboxes_base, validate_sandbox_id};
use crate::{oai_error, AppState};
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use std::path::Path as StdPath;
use std::sync::Arc;

const PREVIEW_CSP: &str =
    "default-src 'self' 'unsafe-inline' 'unsafe-eval' data: blob:; connect-src 'none'; frame-ancestors 'self'; sandbox allow-scripts";

fn mime_for_path(p: &StdPath) -> &'static str {
    match p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" | "cjs" => "application/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "txt" | "md" | "py" | "rs" | "ts" | "sh" | "toml" | "yaml" | "yml" => {
            "text/plain; charset=utf-8"
        }
        _ => "application/octet-stream",
    }
}

/// `GET /kiln/sandbox/{id}/preview` and `/kiln/sandbox/{id}/preview/`
pub async fn preview_index(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    serve_preview_file(&state, &id, "index.html")
}

/// `GET /kiln/sandbox/{id}/preview/{*path}`
pub async fn preview_asset(
    State(state): State<Arc<AppState>>,
    Path((id, rel)): Path<(String, String)>,
) -> Response {
    let target = if rel.trim_matches('/').is_empty() {
        "index.html"
    } else {
        rel.as_str()
    };
    serve_preview_file(&state, &id, target)
}

fn serve_preview_file(state: &AppState, id: &str, rel: &str) -> Response {
    if let Err(e) = validate_sandbox_id(id) {
        return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e);
    }
    let root = sandboxes_base(state).join(id);
    if !root.is_dir() {
        return oai_error(StatusCode::NOT_FOUND, "not_found", "sandbox not found");
    }
    let mut target = match safe_join(&root, rel) {
        Ok(p) => p,
        Err(e) => return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e),
    };
    if target.is_dir() {
        target = target.join("index.html");
    }
    match std::fs::read(&target) {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime_for_path(&target))
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::CONTENT_SECURITY_POLICY, PREVIEW_CSP)
            .body(Body::from(bytes))
            .unwrap_or_else(|_| Response::new(Body::empty())),
        Err(_) => {
            if rel == "index.html" {
                let files = list_sandbox_files_sync(&root);
                let list_html = if files.is_empty() {
                    "<p style='color:#94a3b8'>Sandbox is active — switch to <b>Terminal &amp; Tool Log</b> or <b>Files</b> to watch live commands and scripts. Live Preview activates automatically if a task builds an <code>index.html</code>.</p>".to_string()
                } else {
                    let items: String = files
                        .iter()
                        .map(|f| {
                            format!(
                                "<li><a href=\"{}\" style=\"color:#fb923c\">{}</a> ({} bytes)</li>",
                                f.path, f.path, f.size
                            )
                        })
                        .collect();
                    format!("<ul>{items}</ul>")
                };
                let html = format!(
                    "<!doctype html><html><body style='margin:24px;font-family:system-ui;background:#0f1117;color:#e2e8f0'><h2>Kiln Sandbox <code>{id}</code></h2>{list_html}</body></html>"
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .header(header::CACHE_CONTROL, "no-store")
                    .header(header::CONTENT_SECURITY_POLICY, PREVIEW_CSP)
                    .body(Body::from(html))
                    .unwrap_or_else(|_| Response::new(Body::empty()))
            } else {
                oai_error(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    format!("asset not found: {rel}"),
                )
            }
        }
    }
}
