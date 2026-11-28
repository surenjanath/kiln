//! Sandbox command execution with OS-level process jailing:
//! - **macOS**: deny-by-default Apple Seatbelt (`/usr/bin/sandbox-exec -p <profile>`)
//! - **Linux**: Bubblewrap (`bwrap`) with `--unshare-net`, `--ro-bind /usr /usr`, writable sandbox dir only
//! - **Windows** (or Linux without `bwrap`): shell execution is refused cleanly (never falls back to unsandboxed `sh`/`cmd`).

use super::{
    sandbox_env_dir, sandboxes_base, truncate_output, validate_sandbox_id, DEFAULT_TIMEOUT_SECS,
    MAX_TIMEOUT_SECS,
};
use crate::{oai_error, AppState};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use std::path::{Path as StdPath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::Command;

/// Check whether a kernel/OS process jail is available on the current host.
/// Returns the backend identifier (`"macos-seatbelt"` or `"linux-bwrap"`) or an actionable refusal error.
pub fn os_sandbox_available() -> Result<&'static str, String> {
    #[cfg(target_os = "macos")]
    {
        if StdPath::new("/usr/bin/sandbox-exec").is_file() {
            return Ok("macos-seatbelt");
        }
        Err("macOS /usr/bin/sandbox-exec is unavailable on this host".into())
    }
    #[cfg(target_os = "linux")]
    {
        if find_bwrap().is_some() {
            return Ok("linux-bwrap");
        }
        Err(
            "Linux sandbox shell execution requires bubblewrap (`bwrap`); install it (e.g. `sudo apt install bubblewrap` or `sudo dnf install bubblewrap`) before enabling allow_shell_exec"
                .into(),
        )
    }
    #[cfg(target_os = "windows")]
    {
        Err(
            "Sandbox shell execution is unavailable on Windows because no OS-level process sandbox is implemented yet"
                .into(),
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err("Sandbox shell execution requires macOS Seatbelt or Linux bubblewrap (bwrap)".into())
    }
}

/// Locate the `bwrap` (bubblewrap) executable on Linux (`PATH`, `/usr/bin/bwrap`, `/bin/bwrap`).
pub fn find_bwrap() -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("bwrap");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    for fixed in ["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap"] {
        let p = PathBuf::from(fixed);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Construct Bubblewrap (`bwrap`) CLI arguments providing a read-only system root (`/usr`, `/bin`, `/lib*`),
/// isolated network (`--unshare-net`), fresh `/tmp`, and write access ONLY to `root` and `env_dir`.
pub fn bwrap_args(
    canon_root: &StdPath,
    canon_env: &StdPath,
    program: &str,
    args: &[&str],
) -> Vec<String> {
    let root_s = canon_root.to_string_lossy().replace('\\', "/");
    let env_s = canon_env.to_string_lossy().replace('\\', "/");
    let tmp_s = format!("{env_s}/tmp");
    let mut out: Vec<String> = vec![
        "--die-with-parent".into(),
        "--new-session".into(),
        "--unshare-net".into(),
        "--unshare-pid".into(),
        "--ro-bind".into(),
        "/usr".into(),
        "/usr".into(),
        "--ro-bind-try".into(),
        "/bin".into(),
        "/bin".into(),
        "--ro-bind-try".into(),
        "/sbin".into(),
        "/sbin".into(),
        "--ro-bind-try".into(),
        "/lib".into(),
        "/lib".into(),
        "--ro-bind-try".into(),
        "/lib64".into(),
        "/lib64".into(),
        "--ro-bind-try".into(),
        "/etc/alternatives".into(),
        "/etc/alternatives".into(),
        "--ro-bind-try".into(),
        "/etc/ld.so.cache".into(),
        "/etc/ld.so.cache".into(),
        "--ro-bind-try".into(),
        "/etc/ld.so.conf".into(),
        "/etc/ld.so.conf".into(),
        "--ro-bind-try".into(),
        "/etc/ld.so.conf.d".into(),
        "/etc/ld.so.conf.d".into(),
        "--proc".into(),
        "/proc".into(),
        "--dev".into(),
        "/dev".into(),
        "--tmpfs".into(),
        "/tmp".into(),
        "--bind".into(),
        root_s.clone(),
        root_s.clone(),
        "--bind".into(),
        env_s.clone(),
        env_s.clone(),
        "--chdir".into(),
        root_s.clone(),
        "--setenv".into(),
        "HOME".into(),
        env_s,
        "--setenv".into(),
        "TMPDIR".into(),
        tmp_s.clone(),
        "--setenv".into(),
        "TEMP".into(),
        tmp_s,
        "--setenv".into(),
        "KILN_SANDBOX".into(),
        root_s,
        "--setenv".into(),
        "CI".into(),
        "true".into(),
        "--".into(),
        program.into(),
    ];
    for a in args {
        out.push((*a).to_string());
    }
    out
}

/// Guardrail check blocking host-destructive or privilege-escalation commands while allowing
/// normal developer runtimes (node, python3, cargo, npm, pytest, etc.).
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

#[derive(Debug, Clone, Serialize)]
pub struct ExecOutcome {
    pub ok: bool,
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
}

/// Whether sandbox shell execution is explicitly opted-in AND backed by a supported OS jail.
pub fn shell_exec_enabled(st: &AppState) -> bool {
    let opted_in = st.sup.config_snapshot().server.allow_shell_exec
        || std::env::var("KILN_ALLOW_SHELL_EXEC")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    opted_in && os_sandbox_available().is_ok()
}

fn build_jailed_command(
    root: &StdPath,
    env_dir: &StdPath,
    program: &str,
    args: &[&str],
    require_jail: bool,
) -> Result<Command, String> {
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon_env = std::fs::canonicalize(env_dir).unwrap_or_else(|_| env_dir.to_path_buf());

    #[cfg(target_os = "macos")]
    {
        if StdPath::new("/usr/bin/sandbox-exec").is_file() {
            let profile = crate::security::macos_seatbelt_profile(
                &canon_root,
                &canon_env,
                &kiln_core::config::home_dir(),
            );
            let mut c = Command::new("/usr/bin/sandbox-exec");
            c.arg("-p").arg(profile).arg("--").arg(program).args(args);
            return Ok(c);
        }
        if require_jail {
            return Err(os_sandbox_available().err().unwrap_or_default());
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(bwrap) = find_bwrap() {
            let bargs = bwrap_args(&canon_root, &canon_env, program, args);
            let mut c = Command::new(bwrap);
            c.args(bargs);
            return Ok(c);
        }
        if require_jail {
            return Err(os_sandbox_available().err().unwrap_or_default());
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (&canon_root, &canon_env);
        if require_jail {
            return Err(os_sandbox_available().err().unwrap_or_default());
        }
    }

    let mut c = Command::new(program);
    c.args(args);
    Ok(c)
}

pub(super) async fn run_program_in_sandbox(
    root: &StdPath,
    env_dir: &StdPath,
    program: &str,
    args: &[&str],
    timeout_secs: u64,
    require_jail: bool,
) -> Result<ExecOutcome, String> {
    let _ = std::fs::create_dir_all(env_dir.join("tmp"));
    let timeout_dur = Duration::from_secs(timeout_secs.clamp(1, MAX_TIMEOUT_SECS));
    let mut cmd = build_jailed_command(root, env_dir, program, args, require_jail)?;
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

/// Execute a shell command inside an OS-jailed sandbox (macOS Seatbelt `-p` or Linux `bwrap`).
/// Refuses cleanly if the platform lacks a supported OS jail.
pub async fn exec_in_sandbox(
    root: &StdPath,
    env_dir: &StdPath,
    command: &str,
    timeout_secs: u64,
) -> Result<ExecOutcome, String> {
    os_sandbox_available()?;
    check_command_safety(command)?;
    run_program_in_sandbox(
        root,
        env_dir,
        "/bin/sh",
        &["-c", command],
        timeout_secs,
        true,
    )
    .await
}

#[derive(Debug, Deserialize)]
pub struct ExecReq {
    pub command: String,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// `POST /kiln/sandbox/{id}/exec` — execute a shell/code command inside the jailed sandbox (opt-in).
pub async fn exec_command(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<ExecReq>,
) -> Response {
    if let Err(reason) = os_sandbox_available() {
        return oai_error(StatusCode::FORBIDDEN, "sandbox_unavailable", reason);
    }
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
