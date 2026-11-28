//! Isolated per-run Swarm Sandbox environment:
//! - Path-jailed workspace under `<cache_dir>/sandboxes/<run_id>/`
//! - File read/write/list/delete with strict traversal & symlink escape prevention
//! - Safe shell/code execution (`node`, `python3`, `cargo`, etc.) with isolated HOME/TMPDIR & hard timeouts
//! - Built-in automated web/code verification (`verify_sandbox`: HTML structure, asset links, `node --check`, CSS/JSON checks, test runner)
//! - Live static HTTP preview (`/kiln/sandbox/{id}/preview/{*path}`) so generated websites render natively in Kiln Studio.

use crate::{oai_error, AppState};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Component, Path as StdPath, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::process::Command;

const MAX_FILE_BYTES: usize = 2 * 1024 * 1024; // 2 MiB per file
const MAX_OUTPUT_BYTES: usize = 24 * 1024; // 24 KiB stdout/stderr cap
const DEFAULT_TIMEOUT_SECS: u64 = 25;
const MAX_TIMEOUT_SECS: u64 = 60;

static SANDBOX_SEQ: AtomicU64 = AtomicU64::new(1);

fn sandboxes_base(state: &AppState) -> PathBuf {
    state.sup.cache_dir().join("sandboxes")
}

pub fn ensure_temp_sandbox(state: &AppState, id: &str) -> Result<PathBuf, String> {
    validate_sandbox_id(id)?;
    let dir = sandboxes_base(state).join(id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create sandbox dir: {e}"))?;
    Ok(dir)
}

fn sandbox_env_dir(state: &AppState, id: &str) -> PathBuf {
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
    // Walk up until we find an existing ancestor and verify it stays inside canon_root.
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

/// Guardrail check blocking host-destructive or privilege-escalation commands while allowing
/// normal developer runtimes (node, python3, cargo, npm, pytest, curl localhost, etc.).
pub fn check_command_safety(cmd: &str) -> Result<(), String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Err("command cannot be empty".into());
    }
    if trimmed.len() > 4096 {
        return Err("command too long (max 4096 chars)".into());
    }
    let lower = trimmed.to_lowercase();
    let blocked = [
        "sudo ",
        "sudo\t",
        "\nsudo ",
        "rm -rf /",
        "rm -fr /",
        "rm -rf ~",
        "rm -fr ~",
        "rm -rf $home",
        "mkfs",
        "dd if=",
        "shutdown",
        "reboot",
        ":(){",
        "/etc/shadow",
        "/etc/passwd",
        "~/.ssh",
        "/.ssh/",
        "launchctl",
        "diskutil",
        "osascript",
        "/usr/bin/open",
        "open ",
        "\nopen ",
        "format c:",
    ];
    for pat in blocked {
        if lower.contains(pat) {
            return Err(format!(
                "blocked unsafe command pattern ({pat}) inside sandbox"
            ));
        }
    }
    Ok(())
}

fn truncate_output(bytes: &[u8]) -> String {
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

fn summarize_test_output(stdout: &str, stderr: &str, ok: bool) -> String {
    let combined = format!("{}\n{}", stdout.trim(), stderr.trim())
        .trim()
        .to_string();
    if combined.is_empty() {
        return String::new();
    }
    let limit = if ok { 420 } else { 1400 };
    if combined.chars().count() <= limit {
        return combined;
    }
    if ok {
        // Keep the tail summary on pass (usually contains "42 passed, 0 failed")
        let tail: String = combined
            .chars()
            .rev()
            .take(limit)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        format!("…{tail}")
    } else {
        // On failure, prioritize failure lines + tail so the self-healing Verifier sees exact errors
        let fail_lines: Vec<&str> = combined
            .lines()
            .filter(|l| {
                let low = l.to_lowercase();
                l.contains('❌')
                    || l.contains('✗')
                    || low.contains("fail")
                    || low.contains("error")
                    || low.contains("assert")
                    || low.contains("exception")
                    || low.contains("missing")
            })
            .take(20)
            .collect();
        let tail: String = combined
            .chars()
            .rev()
            .take(700)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if fail_lines.is_empty() {
            format!("…{tail}")
        } else {
            format!("Failures:\n{}\n\nTail:\n…{}", fail_lines.join("\n"), tail)
                .chars()
                .take(limit)
                .collect()
        }
    }
}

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

#[derive(Debug, Clone, Serialize)]
pub struct ExecOutcome {
    pub ok: bool,
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
}

async fn run_program_in_sandbox(
    root: &StdPath,
    env_dir: &StdPath,
    program: &str,
    args: &[&str],
    timeout_secs: u64,
    sandboxed: bool,
) -> Result<ExecOutcome, String> {
    let _ = std::fs::create_dir_all(env_dir.join("tmp"));
    let timeout_dur = Duration::from_secs(timeout_secs.clamp(1, MAX_TIMEOUT_SECS));
    let mut cmd = if sandboxed
        && cfg!(target_os = "macos")
        && StdPath::new("/usr/bin/sandbox-exec").is_file()
    {
        let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let canon_env = std::fs::canonicalize(env_dir).unwrap_or_else(|_| env_dir.to_path_buf());
        let profile = crate::security::macos_seatbelt_profile(
            &canon_root,
            &canon_env,
            &kiln_core::config::home_dir(),
        );
        let mut c = Command::new("/usr/bin/sandbox-exec");
        c.arg("-p").arg(profile).arg("--").arg(program).args(args);
        c
    } else {
        let mut c = Command::new(program);
        c.args(args);
        c
    };
    cmd.current_dir(root)
        .env("HOME", env_dir)
        .env("TMPDIR", env_dir.join("tmp"))
        .env("TEMP", env_dir.join("tmp"))
        .env("KILN_SANDBOX", root)
        .env("CI", "true")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let t0 = Instant::now();
    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {program}: {e}"))?;

    match tokio::time::timeout(timeout_dur, child.wait_with_output()).await {
        Ok(Ok(out)) => {
            let code = out.status.code().unwrap_or(-1);
            Ok(ExecOutcome {
                ok: out.status.success(),
                exit_code: code,
                timed_out: false,
                duration_ms: t0.elapsed().as_millis() as u64,
                stdout: truncate_output(&out.stdout),
                stderr: truncate_output(&out.stderr),
            })
        }
        Ok(Err(e)) => Err(format!("command execution error: {e}")),
        Err(_) => Ok(ExecOutcome {
            ok: false,
            exit_code: 124,
            timed_out: true,
            duration_ms: t0.elapsed().as_millis() as u64,
            stdout: String::new(),
            stderr: format!("Command timed out after {}s", timeout_dur.as_secs()),
        }),
    }
}

/// Whether sandbox shell execution is explicitly enabled (`allow_shell_exec = true` in `kiln.toml`
/// or `KILN_ALLOW_SHELL_EXEC=1`). Disabled by default for defense-in-depth.
pub fn shell_exec_enabled(st: &AppState) -> bool {
    if st.sup.config_snapshot().server.allow_shell_exec {
        return true;
    }
    std::env::var("KILN_ALLOW_SHELL_EXEC")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

pub async fn exec_in_sandbox(
    root: &StdPath,
    env_dir: &StdPath,
    command: &str,
    timeout_secs: u64,
) -> Result<ExecOutcome, String> {
    check_command_safety(command)?;
    let _ = std::fs::create_dir_all(env_dir.join("tmp"));
    let timeout_dur = Duration::from_secs(timeout_secs.clamp(1, MAX_TIMEOUT_SECS));

    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", command]);
        c
    } else if cfg!(target_os = "macos") && StdPath::new("/usr/bin/sandbox-exec").is_file() {
        // Deny-by-default kernel-enforced macOS Seatbelt sandbox passed inline via `-p`
        // (never written to a writable directory, preventing profile tamper/symlink attacks).
        let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let canon_env = std::fs::canonicalize(env_dir).unwrap_or_else(|_| env_dir.to_path_buf());
        let profile = crate::security::macos_seatbelt_profile(
            &canon_root,
            &canon_env,
            &kiln_core::config::home_dir(),
        );
        let mut c = Command::new("/usr/bin/sandbox-exec");
        c.arg("-p").arg(profile).args(["/bin/sh", "-c", command]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", command]);
        c
    };

    cmd.current_dir(root)
        .env("HOME", env_dir)
        .env("TMPDIR", env_dir.join("tmp"))
        .env("TEMP", env_dir.join("tmp"))
        .env("KILN_SANDBOX", root)
        .env("CI", "true")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let t0 = Instant::now();
    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn command: {e}"))?;

    match tokio::time::timeout(timeout_dur, child.wait_with_output()).await {
        Ok(Ok(out)) => {
            let code = out.status.code().unwrap_or(-1);
            Ok(ExecOutcome {
                ok: out.status.success(),
                exit_code: code,
                timed_out: false,
                duration_ms: t0.elapsed().as_millis() as u64,
                stdout: truncate_output(&out.stdout),
                stderr: truncate_output(&out.stderr),
            })
        }
        Ok(Err(e)) => Err(format!("command execution error: {e}")),
        Err(_) => Ok(ExecOutcome {
            ok: false,
            exit_code: 124,
            timed_out: true,
            duration_ms: t0.elapsed().as_millis() as u64,
            stdout: String::new(),
            stderr: format!("Command timed out after {}s", timeout_dur.as_secs()),
        }),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckItem {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

fn extract_attr_values(html: &str, attr: &str) -> Vec<String> {
    let mut out = Vec::new();
    let needle = format!("{attr}=");
    let lower = html.to_lowercase();
    let bytes = html.as_bytes();
    let mut idx = 0;
    while let Some(pos) = lower[idx..].find(&needle) {
        let start = idx + pos + needle.len();
        if start >= bytes.len() {
            break;
        }
        let quote = bytes[start];
        if quote == b'"' || quote == b'\'' {
            let val_start = start + 1;
            if let Some(end_off) = html[val_start..].find(quote as char) {
                out.push(html[val_start..val_start + end_off].trim().to_string());
                idx = val_start + end_off + 1;
                continue;
            }
        }
        idx = start + 1;
    }
    out
}

fn is_local_asset_ref(u: &str) -> bool {
    let u = u.trim();
    if u.is_empty()
        || u.starts_with('#')
        || u.starts_with("http://")
        || u.starts_with("https://")
        || u.starts_with("//")
        || u.starts_with("data:")
        || u.starts_with("mailto:")
        || u.starts_with("tel:")
        || u.starts_with("javascript:")
    {
        return false;
    }
    let clean = u.split(['?', '#']).next().unwrap_or("");
    let lower = clean.to_lowercase();
    lower.ends_with(".css")
        || lower.ends_with(".js")
        || lower.ends_with(".mjs")
        || lower.ends_with(".svg")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".webp")
        || lower.ends_with(".json")
}

/// Automated multi-layer verification inside a sandbox:
/// HTML validity, local CSS/JS asset link resolution, CSS brace balance, JSON parsing,
/// `node --check` on every `.js`/`.mjs`, and (only when `allow_exec` is explicitly enabled)
/// sandboxed execution of `test.mjs`/`test.js`/`test_*.py`.
pub async fn verify_sandbox(root: &StdPath, env_dir: &StdPath, allow_exec: bool) -> Value {
    let files = list_sandbox_files_sync(root);
    let mut checks: Vec<CheckItem> = Vec::new();

    if files.is_empty() {
        return json!({
            "passed": false,
            "checks_passed": 0,
            "checks_total": 1,
            "checks": [{"name": "Sandbox files", "ok": false, "detail": "No files exist in sandbox yet"}],
            "summary": "Sandbox is empty",
        });
    }

    checks.push(CheckItem {
        name: "Workspace files".into(),
        ok: true,
        detail: format!(
            "{} files ({})",
            files.len(),
            files
                .iter()
                .take(6)
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    });

    // 1. HTML structure & local asset references
    let html_files: Vec<&SandboxFileEntry> = files
        .iter()
        .filter(|f| f.ext == "html" || f.ext == "htm")
        .collect();
    for hf in &html_files {
        let full = root.join(&hf.path);
        if let Ok(text) = std::fs::read_to_string(&full) {
            let lower = text.to_lowercase();
            let has_html = lower.contains("<html") || lower.contains("<!doctype html");
            let has_close = lower.contains("</html>") || lower.contains("</body>");
            let ok = text.len() > 80 && has_html && has_close;
            checks.push(CheckItem {
                name: format!("HTML structure ({})", hf.path),
                ok,
                detail: if ok {
                    format!("{} bytes, valid HTML document", text.len())
                } else {
                    format!("{} bytes — missing <html/</html> structure", text.len())
                },
            });

            // Check local href/src references
            let mut missing = Vec::new();
            let mut verified = Vec::new();
            let mut refs = extract_attr_values(&text, "href");
            refs.extend(extract_attr_values(&text, "src"));
            for r in refs {
                if !is_local_asset_ref(&r) {
                    continue;
                }
                let clean = r
                    .split(['?', '#'])
                    .next()
                    .unwrap_or("")
                    .trim_start_matches("./")
                    .trim_start_matches('/');
                if clean.is_empty() {
                    continue;
                }
                match safe_join(root, clean) {
                    Ok(target) if target.is_file() => {
                        if !verified.contains(&clean.to_string()) {
                            verified.push(clean.to_string());
                        }
                    }
                    _ => {
                        if !missing.contains(&clean.to_string()) {
                            missing.push(clean.to_string());
                        }
                    }
                }
            }
            if !verified.is_empty() || !missing.is_empty() {
                checks.push(CheckItem {
                    name: format!("Local assets ({})", hf.path),
                    ok: missing.is_empty(),
                    detail: if missing.is_empty() {
                        format!("All linked assets exist: {}", verified.join(", "))
                    } else {
                        format!("Missing local assets: {}", missing.join(", "))
                    },
                });
            }
        }
    }

    // 2. CSS brace balance
    for cf in files.iter().filter(|f| f.ext == "css") {
        if let Ok(text) = std::fs::read_to_string(root.join(&cf.path)) {
            let open = text.chars().filter(|&c| c == '{').count();
            let close = text.chars().filter(|&c| c == '}').count();
            let ok = open > 0 && open == close;
            checks.push(CheckItem {
                name: format!("CSS syntax ({})", cf.path),
                ok,
                detail: if ok {
                    format!("{} bytes, {} balanced rule blocks", text.len(), open)
                } else {
                    format!("Unbalanced braces: {{ = {open}, }} = {close}")
                },
            });
        }
    }

    // 3. JSON validation
    for jf in files.iter().filter(|f| f.ext == "json") {
        if let Ok(text) = std::fs::read_to_string(root.join(&jf.path)) {
            match serde_json::from_str::<Value>(&text) {
                Ok(_) => checks.push(CheckItem {
                    name: format!("JSON valid ({})", jf.path),
                    ok: true,
                    detail: format!("{} bytes parsed cleanly", text.len()),
                }),
                Err(e) => checks.push(CheckItem {
                    name: format!("JSON valid ({})", jf.path),
                    ok: false,
                    detail: format!("JSON syntax error: {e}"),
                }),
            }
        }
    }

    // 4. JS/MJS syntax check via `node --check` (parse-only; never executes script code)
    let js_files: Vec<&SandboxFileEntry> = files
        .iter()
        .filter(|f| f.ext == "js" || f.ext == "mjs" || f.ext == "cjs")
        .collect();
    if !js_files.is_empty() {
        let mut bad = Vec::new();
        let mut checked = Vec::new();
        let mut node_missing = false;
        for jf in &js_files {
            match run_program_in_sandbox(root, env_dir, "node", &["--check", &jf.path], 10, true)
                .await
            {
                Ok(out) if out.ok => checked.push(jf.path.clone()),
                Ok(out) => {
                    let msg = out.stderr.trim();
                    bad.push(format!(
                        "{}: {}",
                        jf.path,
                        msg.lines().take(3).collect::<Vec<_>>().join(" | ")
                    ));
                }
                Err(_) => {
                    node_missing = true;
                    break;
                }
            }
        }
        if !node_missing {
            checks.push(CheckItem {
                name: "JS syntax (node --check)".into(),
                ok: bad.is_empty(),
                detail: if bad.is_empty() {
                    format!("Passed: {}", checked.join(", "))
                } else {
                    bad.join("; ")
                },
            });
        }
    }

    // 5. Run automated JS test scripts if present (ONLY when allow_shell_exec is explicitly enabled)
    let js_tests: Vec<&SandboxFileEntry> = files
        .iter()
        .filter(|f| {
            let n = f.path.to_lowercase();
            (n.ends_with(".mjs") || n.ends_with(".js"))
                && (n.contains("test") || n.contains("spec") || n.contains("verify"))
        })
        .collect();
    let py_tests: Vec<&SandboxFileEntry> = files
        .iter()
        .filter(|f| {
            let n = f.path.to_lowercase();
            n.ends_with(".py") && (n.starts_with("test_") || n.contains("/test_"))
        })
        .collect();

    let mut exec_skipped = false;
    if !allow_exec {
        if !js_tests.is_empty() || !py_tests.is_empty() {
            exec_skipped = true;
            checks.push(CheckItem {
                name: "Test script execution".into(),
                ok: true,
                detail:
                    "Skipped executing model-written test scripts (allow_shell_exec is disabled)"
                        .into(),
            });
        }
    } else {
        for tf in &js_tests {
            if let Ok(out) =
                run_program_in_sandbox(root, env_dir, "node", &[&tf.path], 20, true).await
            {
                let snippet = summarize_test_output(&out.stdout, &out.stderr, out.ok);
                checks.push(CheckItem {
                    name: format!("Run {}", tf.path),
                    ok: out.ok,
                    detail: if snippet.is_empty() {
                        format!("exit {} ({}ms)", out.exit_code, out.duration_ms)
                    } else {
                        format!(
                            "exit {} ({}ms): {}",
                            out.exit_code, out.duration_ms, snippet
                        )
                    },
                });
            }
        }

        // 6. Run automated Python test scripts if present (inside Seatbelt sandbox on macOS)
        if !py_tests.is_empty() {
            if let Ok(out) = run_program_in_sandbox(
                root,
                env_dir,
                "python3",
                &["-m", "unittest", "discover", "-v"],
                25,
                true,
            )
            .await
            {
                let snippet = summarize_test_output(&out.stdout, &out.stderr, out.ok);
                checks.push(CheckItem {
                    name: "Python unittest".into(),
                    ok: out.ok,
                    detail: format!(
                        "exit {} ({}ms): {}",
                        out.exit_code, out.duration_ms, snippet
                    ),
                });
            }
        }
    }

    let passed_n = checks.iter().filter(|c| c.ok).count();
    let total_n = checks.len();
    let all_ok = passed_n == total_n;
    json!({
        "passed": all_ok,
        "exec_skipped": exec_skipped,
        "checks_passed": passed_n,
        "checks_total": total_n,
        "checks": checks,
        "summary": if all_ok {
            format!("All {passed_n}/{total_n} sandbox checks passed")
        } else {
            format!("{passed_n}/{total_n} sandbox checks passed ({} failed)", total_n - passed_n)
        },
    })
}

// ======================= HTTP HANDLERS =======================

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

#[derive(Debug, Deserialize)]
pub struct ExecReq {
    pub command: String,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// `POST /kiln/sandbox/{id}/exec` — execute a shell/code command inside the sandbox (opt-in).
pub async fn exec_command(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<ExecReq>,
) -> Response {
    if !shell_exec_enabled(&state) {
        return oai_error(
            StatusCode::FORBIDDEN,
            "shell_exec_disabled",
            "Sandbox shell execution is disabled by default. Opt in via `allow_shell_exec = true` in ~/.config/kiln/kiln.toml, `kiln serve --allow-shell-exec`, or Settings in Kiln Studio.",
        );
    }
    if let Err(e) = validate_sandbox_id(&id) {
        return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e);
    }
    let root = sandboxes_base(&state).join(&id);
    if !root.is_dir() {
        return oai_error(StatusCode::NOT_FOUND, "not_found", "sandbox not found");
    }
    let env_dir = sandbox_env_dir(&state, &id);
    match exec_in_sandbox(
        &root,
        &env_dir,
        &req.command,
        req.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS),
    )
    .await
    {
        Ok(outcome) => Json(outcome).into_response(),
        Err(e) => oai_error(StatusCode::BAD_REQUEST, "sandbox_exec_error", e),
    }
}

/// `POST /kiln/sandbox/{id}/run` — persist full Swarm run history (task, plan, workers, terminal, report)
/// inside `<cache_dir>/sandboxes_env/<id>/run.json` (outside workspace files so `list_files` stays clean).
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

/// `POST /kiln/sandbox/{id}/verify` — run automated HTML/CSS/JS/JSON/test checks inside the sandbox.
pub async fn run_verify(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if let Err(e) = validate_sandbox_id(&id) {
        return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e);
    }
    let root = sandboxes_base(&state).join(&id);
    if !root.is_dir() {
        return oai_error(StatusCode::NOT_FOUND, "not_found", "sandbox not found");
    }
    let env_dir = sandbox_env_dir(&state, &id);
    Json(verify_sandbox(&root, &env_dir, shell_exec_enabled(&state)).await).into_response()
}

#[derive(Debug, Deserialize)]
pub struct ToolReq {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

/// `POST /kiln/sandbox/{id}/tool` — unified Swarm agent tool dispatcher:
/// `write_file`, `read_file`, `list_files`, `delete_file`, `run_command`, `verify_sandbox`.
pub async fn dispatch_tool(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<ToolReq>,
) -> Response {
    if let Err(e) = validate_sandbox_id(&id) {
        return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e);
    }
    let root = sandboxes_base(&state).join(&id);
    if !root.is_dir() {
        return oai_error(StatusCode::NOT_FOUND, "not_found", "sandbox not found");
    }
    let env_dir = sandbox_env_dir(&state, &id);
    let args = match req.arguments {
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

    let result = match req.name.as_str() {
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
            if !shell_exec_enabled(&state) {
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
            verify_sandbox(&root, &env_dir, shell_exec_enabled(&state)).await
        }
        other => json!({ "ok": false, "error": format!("unknown sandbox tool: {other}") }),
    };

    Json(json!({
        "tool": req.name,
        "result": result,
    }))
    .into_response()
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
    const PREVIEW_CSP: &str =
        "default-src 'self' 'unsafe-inline' 'unsafe-eval' data: blob:; connect-src 'none'; frame-ancestors 'self'; sandbox allow-scripts";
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
    fn command_safety_allows_dev_and_blocks_destructive() {
        assert!(check_command_safety("node --check app.js").is_ok());
        assert!(check_command_safety("python3 -m unittest").is_ok());
        assert!(check_command_safety("sudo rm -rf /tmp/foo").is_err());
        assert!(check_command_safety("rm -rf /").is_err());
        assert!(check_command_safety("cat ~/.ssh/id_rsa").is_err());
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

        let exec = exec_in_sandbox(root, env.path(), "echo hello-sandbox", 5)
            .await
            .unwrap();
        assert!(exec.ok);
        assert!(exec.stdout.contains("hello-sandbox"));

        let report = verify_sandbox(root, env.path(), true).await;
        assert_eq!(report["passed"], true, "report: {report}");

        // Verify that when allow_exec == false, model-written verify.js is NOT executed!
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

        // Verify sandbox-exec uses inline `-p` and NEVER overwrites or trusts env_dir/kiln.sb
        let sentinel = env.path().join("kiln.sb");
        std::fs::write(&sentinel, "(version 1)\n(allow default)\n").unwrap();
        let exec2 = exec_in_sandbox(root, env.path(), "echo still-safe", 5)
            .await
            .unwrap();
        assert!(exec2.ok);
        assert_eq!(
            std::fs::read_to_string(&sentinel).unwrap(),
            "(version 1)\n(allow default)\n",
            "kiln.sb in env_dir must never be touched or written by Kiln"
        );

        // On macOS, prove the deny-by-default Seatbelt profile actually blocks reading $HOME
        // even when a malicious kiln.sb file sits in env_dir!
        #[cfg(target_os = "macos")]
        {
            let home_probe = format!("ls \"{}\"", kiln_core::config::home_dir().display());
            let home_res = exec_in_sandbox(root, env.path(), &home_probe, 5)
                .await
                .unwrap();
            assert!(
                !home_res.ok,
                "deny-by-default Seatbelt must block listing $HOME: stdout={} stderr={}",
                home_res.stdout, home_res.stderr
            );
        }

        // Verify summarize_test_output prioritizes failure lines when a test fails
        let long_pass = "ok line\n".repeat(120) + "❌ Assertion failed: expected 42\n";
        let sum = summarize_test_output(&long_pass, "", false);
        assert!(sum.contains("Assertion failed"), "summary: {sum}");
    }
}
