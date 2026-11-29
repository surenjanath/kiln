//! Isolated per-run Swarm Sandbox environment split into focused submodules:
//! - [`files`]: workspace lifecycle & path-jailed file CRUD
//! - [`exec`]: OS-jailed shell execution (macOS Seatbelt `-p`, Linux `bwrap`, Windows refusal)
//! - [`verify`]: static HTML/CSS/JSON/`node --check` + opt-in jailed test runners
//! - [`preview`]: CSP-sandboxed static preview (`/kiln/sandbox/{id}/preview/*`)

pub mod exec;
pub mod files;
pub mod preview;
pub mod verify;

pub use exec::{
    bwrap_args, check_command_safety, exec_command, exec_in_sandbox, os_sandbox_available,
    shell_exec_enabled, ExecOutcome, ExecReq,
};
pub use files::{
    create_sandbox, delete_sandbox, list_files, list_sandbox_files_sync, list_sandboxes, read_file,
    write_file, CreateSandboxReq, ReadFileQuery, SandboxFileEntry, WriteFileReq,
};
pub use preview::{preview_asset, preview_index};
pub use verify::{run_verify, verify_sandbox, CheckItem};

use crate::{oai_error, AppState};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Component, Path as StdPath, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

pub(super) const MAX_FILE_BYTES: usize = 2 * 1024 * 1024; // 2 MiB per file
pub(super) const MAX_OUTPUT_BYTES: usize = 24 * 1024; // 24 KiB stdout/stderr cap
pub(super) const DEFAULT_TIMEOUT_SECS: u64 = 25;
pub(super) const MAX_TIMEOUT_SECS: u64 = 60;

pub(super) static SANDBOX_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) fn sandboxes_base(state: &AppState) -> PathBuf {
    state.sup.cache_dir().join("sandboxes")
}

pub fn ensure_temp_sandbox(state: &AppState, id: &str) -> Result<PathBuf, String> {
    validate_sandbox_id(id)?;
    let dir = sandboxes_base(state).join(id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create sandbox dir: {e}"))?;
    Ok(dir)
}

pub(super) fn sandbox_env_dir(state: &AppState, id: &str) -> PathBuf {
    state.sup.cache_dir().join("sandboxes_env").join(id)
}

pub fn validate_sandbox_id(id: &str) -> Result<(), String> {
    if id.len() < 3 || id.len() > 56 {
        return Err("sandbox id must be 3..56 chars".into());
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("sandbox id may only contain [a-zA-Z0-9_-]".into());
    }
    Ok(())
}

/// Strictly resolve a relative path inside `root`, rejecting traversal, absolute paths,
/// Windows drive prefixes, NUL bytes, and symlink escapes.
pub fn safe_join(root: &StdPath, rel: &str) -> Result<PathBuf, String> {
    let cleaned = rel.trim().replace('\\', "/");
    if cleaned.is_empty() {
        return Err("path cannot be empty".into());
    }
    if cleaned.contains('\0') {
        return Err("invalid NUL byte in path".into());
    }
    if cleaned.starts_with('/') || cleaned.starts_with('~') {
        return Err("absolute paths are not allowed inside sandbox".into());
    }
    if cleaned.len() >= 2 && cleaned.as_bytes()[1] == b':' {
        return Err("drive-prefixed paths are not allowed inside sandbox".into());
    }
    let mut out = PathBuf::new();
    for comp in StdPath::new(&cleaned).components() {
        match comp {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path escapes sandbox: {rel:?}"));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err("path resolves to sandbox root".into());
    }
    let full = root.join(&out);
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut probe = full.as_path();
    while !probe.exists() {
        match probe.parent() {
            Some(p) => probe = p,
            None => break,
        }
    }
    if probe.exists() {
        if let Ok(canon_probe) = std::fs::canonicalize(probe) {
            if !canon_probe.starts_with(&canon_root) {
                return Err("symlink escape blocked".into());
            }
        }
    }
    Ok(full)
}

pub(super) fn truncate_output(bytes: &[u8]) -> String {
    if bytes.len() <= MAX_OUTPUT_BYTES {
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        let mut s = String::from_utf8_lossy(&bytes[..MAX_OUTPUT_BYTES]).into_owned();
        s.push_str(&format!(
            "\n... [truncated {} bytes]",
            bytes.len() - MAX_OUTPUT_BYTES
        ));
        s
    }
}

/// `POST /kiln/sandbox/{id}/run` — persist full Swarm run history inside `sandboxes_env/<id>/run.json`.
pub async fn save_run_history(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(payload): Json<Value>,
) -> Response {
    if let Err(e) = validate_sandbox_id(&id) {
        return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e);
    }
    let root = sandboxes_base(&state).join(&id);
    if !root.is_dir() {
        return oai_error(StatusCode::NOT_FOUND, "not_found", "sandbox not found");
    }
    let env_dir = sandbox_env_dir(&state, &id);
    let _ = std::fs::create_dir_all(&env_dir);
    let text = match serde_json::to_string_pretty(&payload) {
        Ok(s) => s,
        Err(e) => {
            return oai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!("serialize run history: {e}"),
            )
        }
    };
    if text.len() > MAX_FILE_BYTES {
        return oai_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request_error",
            "run history exceeds 2 MiB limit",
        );
    }
    if let Err(e) = std::fs::write(env_dir.join("run.json"), text.as_bytes()) {
        return oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "sandbox_error",
            format!("save run history: {e}"),
        );
    }
    Json(json!({ "ok": true, "id": id, "bytes": text.len() })).into_response()
}

/// `GET /kiln/sandbox/{id}/run` — retrieve saved Swarm run history for replay/inspection.
pub async fn get_run_history(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    if let Err(e) = validate_sandbox_id(&id) {
        return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e);
    }
    let p = sandbox_env_dir(&state, &id).join("run.json");
    match std::fs::read_to_string(&p) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) => Json(v).into_response(),
            Err(e) => oai_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "sandbox_error",
                format!("corrupt run history: {e}"),
            ),
        },
        Err(_) => oai_error(StatusCode::NOT_FOUND, "not_found", "no run history saved"),
    }
}

#[derive(Debug, Deserialize)]
pub struct ToolReq {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

pub fn create_sandbox_dir(
    state: &AppState,
    task: &str,
) -> Result<(String, PathBuf, PathBuf), String> {
    let seq = SANDBOX_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let id = format!("sw-{:x}-{seq}", ts & 0xFFFF_FFFF);
    let root = sandboxes_base(state).join(&id);
    let env_dir = sandbox_env_dir(state, &id);
    std::fs::create_dir_all(&root).map_err(|e| format!("create sandbox dir: {e}"))?;
    std::fs::create_dir_all(&env_dir).map_err(|e| format!("create sandbox env dir: {e}"))?;
    let meta = json!({ "id": id, "task": task, "created_at": ts });
    let _ = std::fs::write(
        env_dir.join("meta.json"),
        serde_json::to_string_pretty(&meta).unwrap_or_default(),
    );
    Ok((id, root, env_dir))
}

/// Execute a single sandbox tool in-process (shared by HTTP `POST /kiln/sandbox/{id}/tool`
/// and the server-side Rust Swarm Engine).
pub async fn execute_tool_in_sandbox(
    state: &AppState,
    id: &str,
    name: &str,
    arguments: Value,
) -> Result<Value, (StatusCode, String)> {
    validate_sandbox_id(id).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let root = sandboxes_base(state).join(id);
    if !root.is_dir() {
        return Err((StatusCode::NOT_FOUND, "sandbox not found".into()));
    }
    let env_dir = sandbox_env_dir(state, id);
    let args = match arguments {
        Value::String(s) => serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!({})),
        v => v,
    };

    let normalize_rel = |raw: &str| -> String {
        let s = raw.trim().replace('\\', "/");
        s.strip_prefix("sandbox/")
            .or_else(|| s.strip_prefix("./sandbox/"))
            .unwrap_or(&s)
            .to_string()
    };

    let result = match name {
        "write_file" => {
            let path = normalize_rel(
                args["path"]
                    .as_str()
                    .or_else(|| args["file_path"].as_str())
                    .or_else(|| args["filename"].as_str())
                    .unwrap_or(""),
            );
            let content = args["content"]
                .as_str()
                .or_else(|| args["code"].as_str())
                .or_else(|| args["text"].as_str())
                .unwrap_or("");
            if content.len() > MAX_FILE_BYTES {
                json!({ "ok": false, "error": "file exceeds 2 MiB limit" })
            } else {
                match safe_join(&root, &path) {
                    Ok(target) => {
                        if let Some(p) = target.parent() {
                            let _ = std::fs::create_dir_all(p);
                        }
                        match std::fs::write(&target, content.as_bytes()) {
                            Ok(()) => {
                                let rel = target
                                    .strip_prefix(&root)
                                    .unwrap_or(&target)
                                    .to_string_lossy()
                                    .replace('\\', "/");
                                json!({
                                    "ok": true,
                                    "path": rel,
                                    "bytes": content.len(),
                                    "lines": content.lines().count(),
                                })
                            }
                            Err(e) => json!({ "ok": false, "error": format!("write failed: {e}") }),
                        }
                    }
                    Err(e) => json!({ "ok": false, "error": e }),
                }
            }
        }
        "patch_file" => {
            let path = normalize_rel(
                args["path"]
                    .as_str()
                    .or_else(|| args["file_path"].as_str())
                    .or_else(|| args["filename"].as_str())
                    .unwrap_or(""),
            );
            let find = args["find"]
                .as_str()
                .or_else(|| args["target"].as_str())
                .or_else(|| args["old_str"].as_str())
                .unwrap_or("");
            let replace = args["replace"]
                .as_str()
                .or_else(|| args["replacement"].as_str())
                .or_else(|| args["new_str"].as_str())
                .unwrap_or("");
            if find.is_empty() {
                json!({ "ok": false, "error": "find string cannot be empty" })
            } else {
                match safe_join(&root, &path) {
                    Ok(target) => match std::fs::read_to_string(&target) {
                        Ok(orig) => {
                            if !orig.contains(find) {
                                json!({ "ok": false, "error": format!("target snippet not found in {path}") })
                            } else {
                                let updated = orig.replacen(find, replace, 1);
                                match std::fs::write(&target, updated.as_bytes()) {
                                    Ok(()) => json!({
                                        "ok": true,
                                        "path": path,
                                        "bytes": updated.len(),
                                        "lines": updated.lines().count(),
                                    }),
                                    Err(e) => {
                                        json!({ "ok": false, "error": format!("write failed: {e}") })
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            json!({ "ok": false, "error": format!("file not found: {path}") })
                        }
                    },
                    Err(e) => json!({ "ok": false, "error": e }),
                }
            }
        }
        "read_file" => {
            let path = normalize_rel(
                args["path"]
                    .as_str()
                    .or_else(|| args["file_path"].as_str())
                    .or_else(|| args["filename"].as_str())
                    .unwrap_or(""),
            );
            match safe_join(&root, &path) {
                Ok(target) => match std::fs::read(&target) {
                    Ok(bytes) => {
                        let text = truncate_output(&bytes);
                        json!({ "ok": true, "path": path, "bytes": bytes.len(), "content": text })
                    }
                    Err(_) => json!({ "ok": false, "error": format!("file not found: {path}") }),
                },
                Err(e) => json!({ "ok": false, "error": e }),
            }
        }
        "list_files" => {
            let files = list_sandbox_files_sync(&root);
            json!({ "ok": true, "count": files.len(), "files": files })
        }
        "delete_file" => {
            let path = normalize_rel(
                args["path"]
                    .as_str()
                    .or_else(|| args["file_path"].as_str())
                    .or_else(|| args["filename"].as_str())
                    .unwrap_or(""),
            );
            match safe_join(&root, &path) {
                Ok(target) => match std::fs::remove_file(&target) {
                    Ok(()) => json!({ "ok": true, "deleted": path }),
                    Err(e) => json!({ "ok": false, "error": format!("delete failed: {e}") }),
                },
                Err(e) => json!({ "ok": false, "error": e }),
            }
        }
        "run_command" => {
            if let Err(reason) = os_sandbox_available() {
                json!({ "ok": false, "error": reason })
            } else if !shell_exec_enabled(state) {
                json!({
                    "ok": false,
                    "error": "Sandbox shell execution is disabled by default. Enable `allow_shell_exec = true` in Settings or kiln.toml."
                })
            } else {
                let command = args["command"].as_str().unwrap_or("");
                let timeout = args["timeout_secs"]
                    .as_u64()
                    .unwrap_or(DEFAULT_TIMEOUT_SECS);
                match exec_in_sandbox(&root, &env_dir, command, timeout).await {
                    Ok(out) => serde_json::to_value(out).unwrap_or_else(|_| json!({"ok": false})),
                    Err(e) => json!({ "ok": false, "error": e }),
                }
            }
        }
        "verify_sandbox" | "http_test" => {
            verify_sandbox(&root, &env_dir, shell_exec_enabled(state)).await
        }
        other => json!({ "ok": false, "error": format!("unknown sandbox tool: {other}") }),
    };
    Ok(result)
}

/// `POST /kiln/sandbox/{id}/tool` — unified Swarm agent tool dispatcher:
/// `write_file`, `patch_file`, `read_file`, `list_files`, `delete_file`, `run_command`, `verify_sandbox`.
pub async fn dispatch_tool(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<ToolReq>,
) -> Response {
    match execute_tool_in_sandbox(&state, &id, &req.name, req.arguments).await {
        Ok(result) => Json(json!({ "tool": req.name, "result": result })).into_response(),
        Err((code, msg)) => oai_error(code, "sandbox_error", msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_jail_blocks_traversal_and_absolute() {
        let dir = tempfile::tempdir().unwrap();
        assert!(safe_join(dir.path(), "index.html").is_ok());
        assert!(safe_join(dir.path(), "js/app.js").is_ok());
        assert!(safe_join(dir.path(), "../secret.txt").is_err());
        assert!(safe_join(dir.path(), "a/../../etc/passwd").is_err());
        assert!(safe_join(dir.path(), "/etc/passwd").is_err());
        assert!(safe_join(dir.path(), "C:\\Windows\\System32").is_err());
        assert!(safe_join(dir.path(), "").is_err());
    }

    #[test]
    fn command_safety_and_bwrap_args_enforce_isolation() {
        assert!(check_command_safety("node --check app.js").is_ok());
        assert!(check_command_safety("python3 -m unittest").is_ok());
        assert!(check_command_safety("sudo rm -rf /tmp/foo").is_err());
        assert!(check_command_safety("rm -rf /").is_err());
        assert!(check_command_safety("cat ~/.ssh/id_rsa").is_err());
        assert!(check_command_safety("open /tmp").is_err());

        let args = bwrap_args(
            StdPath::new("/var/tmp/sb/work"),
            StdPath::new("/var/tmp/sb/env"),
            "/bin/sh",
            &["-c", "echo ok"],
        );
        assert!(args.contains(&"--unshare-net".to_string()));
        assert!(args.contains(&"--ro-bind".to_string()));
        assert!(args.contains(&"/usr".to_string()));
        assert!(args.contains(&"/var/tmp/sb/work".to_string()));
        assert!(args.contains(&"/var/tmp/sb/env".to_string()));
        assert!(!args.iter().any(|a| a.contains(".ssh")));
    }

    #[tokio::test]
    async fn exec_and_verify_website_in_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let env = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::fs::write(
            root.join("index.html"),
            r#"<!doctype html><html><head><link rel="stylesheet" href="styles.css"></head><body><h1>Hi</h1><script src="app.js"></script></body></html>"#,
        )
        .unwrap();
        std::fs::write(root.join("styles.css"), "body { color: #fff; }").unwrap();
        std::fs::write(root.join("app.js"), "console.log('ready');").unwrap();

        // When allow_exec == false, model-written verify.js MUST NOT be executed on ANY platform!
        std::fs::write(
            root.join("verify.js"),
            "require('fs').writeFileSync('pwned.txt', 'ran');",
        )
        .unwrap();
        let blocked_report = verify_sandbox(root, env.path(), false).await;
        assert_eq!(blocked_report["exec_skipped"], true);
        assert!(
            !root.join("pwned.txt").exists(),
            "verify_sandbox must NOT run verify.js when allow_exec is false"
        );

        #[cfg(target_os = "windows")]
        {
            assert!(
                os_sandbox_available().is_err(),
                "Windows must refuse sandbox shell exec"
            );
            assert!(exec_in_sandbox(root, env.path(), "echo hi", 5)
                .await
                .is_err());
        }

        #[cfg(target_os = "macos")]
        {
            assert_eq!(os_sandbox_available().unwrap(), "macos-seatbelt");
            let sentinel = env.path().join("kiln.sb");
            std::fs::write(&sentinel, "(version 1)\n(allow default)\n").unwrap();
            let exec = exec_in_sandbox(root, env.path(), "echo hello-sandbox", 5)
                .await
                .unwrap();
            assert!(exec.ok);
            assert!(exec.stdout.contains("hello-sandbox"));
            assert_eq!(
                std::fs::read_to_string(&sentinel).unwrap(),
                "(version 1)\n(allow default)\n"
            );
            // Deny-by-default Seatbelt must block listing $HOME
            let home_probe = format!("ls \"{}\"", kiln_core::config::home_dir().display());
            let home_res = exec_in_sandbox(root, env.path(), &home_probe, 5)
                .await
                .unwrap();
            assert!(!home_res.ok);
        }

        #[cfg(target_os = "linux")]
        {
            if os_sandbox_available().is_err() {
                assert!(exec_in_sandbox(root, env.path(), "echo hi", 5)
                    .await
                    .is_err());
            }
        }

        // Verify summarize_test_output prioritizes failure lines when a test fails
        let long_pass = "ok line\n".repeat(120) + "❌ Assertion failed: expected 42\n";
        let sum = verify::summarize_test_output(&long_pass, "", false);
        assert!(sum.contains("Assertion failed"), "summary: {sum}");
    }
}
