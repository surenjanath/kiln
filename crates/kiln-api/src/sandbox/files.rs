//! Sandbox workspace lifecycle & path-jailed file CRUD HTTP handlers.

use super::{
    safe_join, sandbox_env_dir, sandboxes_base, validate_sandbox_id, MAX_FILE_BYTES, SANDBOX_SEQ,
};
use crate::{oai_error, AppState};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path as StdPath;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize)]
pub struct SandboxFileEntry {
    pub path: String,
    pub size: u64,
    pub ext: String,
}

fn collect_files(root: &StdPath, dir: &StdPath, out: &mut Vec<SandboxFileEntry>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let name = ent.file_name().to_string_lossy().to_string();
        if matches!(
            name.as_str(),
            ".git" | "node_modules" | "__pycache__" | "target" | ".venv" | ".DS_Store"
        ) {
            continue;
        }
        let Ok(md) = ent.metadata() else {
            continue;
        };
        if md.is_dir() {
            if out.len() < 400 {
                collect_files(root, &p, out);
            }
        } else if md.is_file() {
            if let Ok(rel) = p.strip_prefix(root) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                out.push(SandboxFileEntry {
                    path: rel_str,
                    size: md.len(),
                    ext,
                });
            }
        }
    }
}

pub fn list_sandbox_files_sync(root: &StdPath) -> Vec<SandboxFileEntry> {
    let mut files = Vec::new();
    collect_files(root, root, &mut files);
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files
}

#[derive(Debug, Deserialize, Default)]
pub struct CreateSandboxReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub task: Option<String>,
}

/// `POST /kiln/sandbox` — create an isolated workspace directory for a Swarm run.
pub async fn create_sandbox(
    State(state): State<Arc<AppState>>,
    body: Option<Json<CreateSandboxReq>>,
) -> Response {
    let req = body.map(|b| b.0).unwrap_or_default();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let seq = SANDBOX_SEQ.fetch_add(1, Ordering::Relaxed);
    let slug: String = req
        .name
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(20)
        .collect();
    let id = if slug.is_empty() {
        format!("sw-{now_ms:x}-{seq}")
    } else {
        format!("sw-{slug}-{seq}")
    };
    if let Err(e) = validate_sandbox_id(&id) {
        return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e);
    }

    let root = sandboxes_base(&state).join(&id);
    if let Err(e) = std::fs::create_dir_all(&root) {
        return oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sandbox_error",
            format!("create sandbox: {e}"),
        );
    }
    let env_dir = sandbox_env_dir(&state, &id);
    let _ = std::fs::create_dir_all(env_dir.join("tmp"));

    Json(json!({
        "id": id,
        "path": root.to_string_lossy(),
        "preview_url": format!("/kiln/sandbox/{id}/preview/"),
        "task": req.task.unwrap_or_default(),
        "created_at": now_ms / 1000,
    }))
    .into_response()
}

/// `GET /kiln/sandbox` — list recent sandboxes.
pub async fn list_sandboxes(State(state): State<Arc<AppState>>) -> Response {
    let base = sandboxes_base(&state);
    let mut items = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&base) {
        for ent in rd.flatten() {
            let p = ent.path();
            if !p.is_dir() {
                continue;
            }
            let id = ent.file_name().to_string_lossy().to_string();
            if validate_sandbox_id(&id).is_err() {
                continue;
            }
            let files = list_sandbox_files_sync(&p);
            let total_bytes: u64 = files.iter().map(|f| f.size).sum();
            let modified = ent
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            let run_meta: Option<Value> =
                std::fs::read_to_string(sandbox_env_dir(&state, &id).join("run.json"))
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok());
            let task_preview = run_meta
                .as_ref()
                .and_then(|v| v["task"].as_str())
                .unwrap_or("")
                .chars()
                .take(72)
                .collect::<String>();
            items.push(json!({
                "id": id,
                "files": files.len(),
                "bytes": total_bytes,
                "modified": modified,
                "has_index": files.iter().any(|f| f.path == "index.html"),
                "has_run": run_meta.is_some(),
                "task": task_preview,
                "phase": run_meta.as_ref().and_then(|v| v["phase"].as_str()).unwrap_or(""),
                "orch_model": run_meta.as_ref().and_then(|v| v["orch_model"].as_str()).unwrap_or(""),
                "worker_model": run_meta.as_ref().and_then(|v| v["worker_model"].as_str()).unwrap_or(""),
                "wall_sec": run_meta.as_ref().and_then(|v| v["wall_sec"].as_f64()).unwrap_or(0.0),
                "preview_url": format!("/kiln/sandbox/{id}/preview/"),
            }));
        }
    }
    items.sort_by(|a, b| {
        b["modified"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["modified"].as_u64().unwrap_or(0))
    });
    items.truncate(25);
    Json(json!({ "sandboxes": items })).into_response()
}

/// `DELETE /kiln/sandbox/{id}` — remove a sandbox and its temp env.
pub async fn delete_sandbox(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(e) = validate_sandbox_id(&id) {
        return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e);
    }
    let root = sandboxes_base(&state).join(&id);
    let env_dir = sandbox_env_dir(&state, &id);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&env_dir);
    Json(json!({ "deleted": id })).into_response()
}

/// `GET /kiln/sandbox/{id}/files` — list all files inside the sandbox.
pub async fn list_files(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if let Err(e) = validate_sandbox_id(&id) {
        return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e);
    }
    let root = sandboxes_base(&state).join(&id);
    if !root.is_dir() {
        return oai_error(StatusCode::NOT_FOUND, "not_found", "sandbox not found");
    }
    let files = list_sandbox_files_sync(&root);
    let has_index = files.iter().any(|f| f.path == "index.html");
    Json(json!({
        "id": id,
        "path": root.to_string_lossy(),
        "has_index": has_index,
        "preview_url": format!("/kiln/sandbox/{id}/preview/"),
        "files": files,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct WriteFileReq {
    pub path: String,
    pub content: String,
}

/// `POST /kiln/sandbox/{id}/file` — write/overwrite a file inside the sandbox.
pub async fn write_file(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<WriteFileReq>,
) -> Response {
    if let Err(e) = validate_sandbox_id(&id) {
        return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e);
    }
    let root = sandboxes_base(&state).join(&id);
    if !root.is_dir() {
        return oai_error(StatusCode::NOT_FOUND, "not_found", "sandbox not found");
    }
    if req.content.len() > MAX_FILE_BYTES {
        return oai_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request_error",
            "file exceeds 2 MiB sandbox limit",
        );
    }
    let target = match safe_join(&root, &req.path) {
        Ok(p) => p,
        Err(e) => return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e),
    };
    if let Some(parent) = target.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return oai_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "sandbox_error",
                format!("mkdir failed: {e}"),
            );
        }
    }
    if let Err(e) = std::fs::write(&target, req.content.as_bytes()) {
        return oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sandbox_error",
            format!("write failed: {e}"),
        );
    }
    let rel = target
        .strip_prefix(&root)
        .unwrap_or(&target)
        .to_string_lossy()
        .replace('\\', "/");
    Json(json!({
        "ok": true,
        "path": rel,
        "bytes": req.content.len(),
        "preview_url": format!("/kiln/sandbox/{id}/preview/"),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct ReadFileQuery {
    pub path: String,
}

/// `GET /kiln/sandbox/{id}/file?path=...` — read a file inside the sandbox.
pub async fn read_file(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<ReadFileQuery>,
) -> Response {
    if let Err(e) = validate_sandbox_id(&id) {
        return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e);
    }
    let root = sandboxes_base(&state).join(&id);
    let target = match safe_join(&root, &q.path) {
        Ok(p) => p,
        Err(e) => return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e),
    };
    match std::fs::read(&target) {
        Ok(bytes) => {
            let content = String::from_utf8_lossy(&bytes).into_owned();
            Json(json!({
                "path": q.path.replace('\\', "/"),
                "bytes": bytes.len(),
                "content": content,
            }))
            .into_response()
        }
        Err(_) => oai_error(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("file not found: {}", q.path),
        ),
    }
}
