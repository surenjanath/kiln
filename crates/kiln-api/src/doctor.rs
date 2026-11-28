//! Dependency auto-detection, host hardware inventory, and 1-click self-healing fixes
//! (inspired by Harnessmith's Doctor & PortalControl's System/Toolbox checks).

use axum::extract::State;
use axum::Json;
use kiln_core::config::{home_dir, Config};
use kiln_core::{profile, slot_cache, LlamaServer};
use serde::Deserialize;
use serde_json::{json, Value};
#[cfg(target_os = "macos")]
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use crate::AppState;

fn cmd_exists(name: &str) -> Option<String> {
    let finder = if cfg!(windows) { "where" } else { "which" };
    let out = Command::new(finder).arg(name).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn cmd_first_line(bin: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(bin).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Detect GPU / hardware accelerator cleanly across macOS, Linux, and Windows.
pub fn detect_accelerator() -> Value {
    if cfg!(target_os = "macos") {
        let chip = cmd_first_line("sysctl", &["-n", "machdep.cpu.brand_string"])
            .unwrap_or_else(|| "Apple Silicon".to_string());
        let gpu_cores = cmd_first_line("sh", &["-c", "system_profiler SPDisplaysDataType 2>/dev/null | awk -F': ' '/Total Number of Cores/{print $2; exit}'"]);
        let metal = chip.contains("Apple") || cfg!(target_arch = "aarch64");
        return json!({
            "backend": if metal { "Metal (Unified Memory)" } else { "CPU" },
            "device": chip,
            "gpu_cores": gpu_cores,
            "unified_memory": metal,
        });
    }
    if let Some(gpu) = cmd_first_line(
        "nvidia-smi",
        &["--query-gpu=name,memory.total", "--format=csv,noheader"],
    ) {
        return json!({
            "backend": "CUDA",
            "device": gpu,
            "unified_memory": false,
        });
    }
    if cmd_exists("rocminfo").is_some() {
        return json!({
            "backend": "ROCm",
            "device": "AMD GPU",
            "unified_memory": false,
        });
    }
    if cmd_exists("vulkaninfo").is_some() {
        return json!({
            "backend": "Vulkan",
            "device": "Vulkan GPU",
            "unified_memory": false,
        });
    }
    json!({
        "backend": "CPU",
        "device": format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH),
        "unified_memory": false,
    })
}

/// Detailed host & runtime info for the About page and system diagnostics.
pub async fn system_info(State(st): State<Arc<AppState>>) -> Json<Value> {
    let home = home_dir();
    let cfg_path = Config::default_path(&home);
    let agents_path = kiln_core::AgentStore::default_path(&home);
    let cache_dir = st.sup.cache_dir();
    let mem_total = profile::total_memory().unwrap_or(0);
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let hostname = cmd_first_line("hostname", &[]).unwrap_or_else(|| "localhost".to_string());
    let os_version = if cfg!(target_os = "macos") {
        cmd_first_line("sw_vers", &["-productVersion"])
            .map(|v| format!("macOS {v}"))
            .unwrap_or_else(|| "macOS".to_string())
    } else if cfg!(target_os = "linux") {
        cmd_first_line("uname", &["-sr"]).unwrap_or_else(|| "Linux".to_string())
    } else {
        std::env::consts::OS.to_string()
    };
    let accel = detect_accelerator();
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string());
    let reg = st.registry.read().await;
    let servable = reg.models.values().filter(|m| m.servable()).count();
    let total_models = reg.models.len();
    let backends = st.sup.status().await;

    Json(json!({
        "build": {
            "version": crate::version::VERSION,
            "author": "Surenjanath Singh",
            "homepage": "https://github.com/surenjanath/kiln",
            "repo": crate::version::REPO,
            "releases_url": crate::version::RELEASES_URL,
            "commit": crate::version::COMMIT,
            "built_at": crate::version::built_at(),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "llama_server_version": st.sup.llama.version,
            "llama_server_path": st.sup.llama.path,
        },
        "machine": {
            "hostname": hostname,
            "os_version": os_version,
            "cpus": cpus,
            "mem_total_bytes": mem_total,
            "mem_budget_bytes": st.sup.budget(),
            "accelerator": accel,
        },
        "runtime": {
            "pid": std::process::id(),
            "uptime_secs": st.started.elapsed().as_secs(),
            "models_servable": servable,
            "models_total": total_models,
            "loaded_backends": backends.len(),
            "gems_count": st.agents.list().len(),
        },
        "files": {
            "executable": exe,
            "config": cfg_path,
            "config_exists": cfg_path.exists(),
            "agents": agents_path,
            "cache_dir": cache_dir,
            "slot_cache_dir": cache_dir.join("slots"),
            "ollama_store": st.roots.ollama,
            "hf_cache": st.roots.hf_cache,
        }
    }))
}

fn check_row(
    id: &str,
    name: &str,
    status: &str,
    detail: impl Into<String>,
    fix: Option<(&str, &str)>,
) -> Value {
    json!({
        "id": id,
        "name": name,
        "status": status,
        "detail": detail.into(),
        "fix": fix.map(|(fid, label)| json!({"id": fid, "label": label})),
    })
}

/// `GET /kiln/doctor` — auto-detect dependencies, GPU backend, model stores, config & caches.
pub async fn run_doctor(State(st): State<Arc<AppState>>) -> Json<Value> {
    let home = home_dir();
    let cfg_path = Config::default_path(&home);
    let brew = cmd_exists("brew");
    let ollama_bin = cmd_exists("ollama");
    let accel = detect_accelerator();

    let mut checks: Vec<Value> = Vec::new();

    // 1. llama-server & required fast flags
    let required_flags = [
        "--kv-unified",
        "--cache-reuse",
        "--spec-type",
        "--slot-save-path",
        "-fit",
        "--no-warmup",
        "--ctx-checkpoints",
        "--reasoning",
    ];
    let missing_flags: Vec<&str> = required_flags
        .iter()
        .copied()
        .filter(|f| !st.sup.llama.supports(f))
        .collect();
    let build_num = kiln_core::supervisor::parse_llama_build(&st.sup.llama.version);
    let min_build = kiln_core::supervisor::MIN_LLAMA_BUILD;
    let too_old = build_num.is_some_and(|b| b < min_build);
    if too_old {
        checks.push(check_row(
            "llama_server",
            "llama.cpp (llama-server)",
            "fail",
            format!(
                "v{} (build {}) is below minimum required build {min_build} — upgrade llama.cpp",
                st.sup.llama.version,
                build_num.unwrap_or(0)
            ),
            brew.as_ref()
                .map(|_| ("upgrade_llama_cpp", "Upgrade via Homebrew")),
        ));
    } else if missing_flags.is_empty() {
        checks.push(check_row(
            "llama_server",
            "llama.cpp (llama-server)",
            "ok",
            format!(
                "{} · v{} (min build {min_build}) · all {} fast-agent flags supported",
                st.sup.llama.path.display(),
                st.sup.llama.version,
                required_flags.len()
            ),
            None,
        ));
    } else {
        checks.push(check_row(
            "llama_server",
            "llama.cpp (llama-server)",
            "fail",
            format!(
                "v{} missing {} required flags: {}",
                st.sup.llama.version,
                missing_flags.len(),
                missing_flags.join(", ")
            ),
            brew.as_ref()
                .map(|_| ("upgrade_llama_cpp", "Upgrade via Homebrew")),
        ));
    }

    // 2. GPU / Accelerator auto-detection
    let backend = accel["backend"].as_str().unwrap_or("CPU");
    let device = accel["device"].as_str().unwrap_or("Unknown");
    let gpu_cores = accel["gpu_cores"]
        .as_str()
        .map(|c| format!(" · {c} GPU cores"))
        .unwrap_or_default();
    let mem_gb = profile::total_memory().unwrap_or(0) as f64 / (1u64 << 30) as f64;
    let budget_gb = st.sup.budget() as f64 / (1u64 << 30) as f64;
    checks.push(check_row(
        "accelerator",
        "GPU & Memory Auto-Detect",
        if backend == "CPU" { "warn" } else { "ok" },
        format!("{backend} · {device}{gpu_cores} · {mem_gb:.0} GB RAM (budget {budget_gb:.1} GB)"),
        None,
    ));

    // 3. Ollama store & side-by-side compatibility
    let reg = st.registry.read().await;
    let servable = reg.models.values().filter(|m| m.servable()).count();
    let unservable = reg.models.len().saturating_sub(servable);
    let ollama_running = st
        .client
        .get("http://127.0.0.1:11434/api/version")
        .timeout(std::time::Duration::from_millis(350))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success());
    let ollama_detail = match &st.roots.ollama {
        Some(p) if p.exists() => format!(
            "{} · {} servable GGUF ({} non-GGUF) · Ollama daemon {}",
            p.display(),
            servable,
            unservable,
            if ollama_running {
                "running on :11434 (coexists cleanly)"
            } else if ollama_bin.is_some() {
                "installed (idle)"
            } else {
                "not running"
            }
        ),
        _ => format!("No ~/.ollama/models folder found · {servable} local GGUF models discovered"),
    };
    checks.push(check_row(
        "model_stores",
        "Zero-Copy Model Stores (Ollama & HF)",
        if servable > 0 { "ok" } else { "warn" },
        ollama_detail,
        Some(("rescan_models", "Rescan Stores")),
    ));

    // 4. Config file (`~/.config/kiln/kiln.toml`)
    checks.push(check_row(
        "config",
        "Kiln Configuration (kiln.toml)",
        if cfg_path.exists() { "ok" } else { "info" },
        if cfg_path.exists() {
            format!("{} (loaded)", cfg_path.display())
        } else {
            format!(
                "{} not created yet (using tuned auto-defaults)",
                cfg_path.display()
            )
        },
        (!cfg_path.exists()).then_some(("init_config", "Create Default kiln.toml")),
    ));

    // 5. Custom Gems store
    let gems_count = st.agents.list().len();
    let agents_path = kiln_core::AgentStore::default_path(&home);
    checks.push(check_row(
        "gems",
        "Kiln Gems / Custom Agents",
        "ok",
        format!("{gems_count} Gems ready at {}", agents_path.display()),
        None,
    ));

    // 6. NVMe KV Prefix Cache
    let slot_dir = st.sup.cache_dir().join("slots");
    let cache_files = slot_cache::list_disk_cache(&slot_dir);
    let cache_bytes: u64 = cache_files.iter().map(|f| f.bytes).sum();
    let cache_mb = cache_bytes as f64 / 1e6;
    checks.push(check_row(
        "nvme_cache",
        "NVMe Persistent KV Prefix Cache",
        if cache_mb > 4000.0 { "warn" } else { "ok" },
        format!(
            "{} cached prefix file(s) ({cache_mb:.1} MB) in {}",
            cache_files.len(),
            slot_dir.display()
        ),
        (!cache_files.is_empty()).then_some(("clear_cache", "Clear Prefix Cache")),
    ));

    // 7. Package manager & optional CLI tools
    let pm = if let Some(b) = &brew {
        format!("Homebrew detected ({b})")
    } else if let Some(w) = cmd_exists("winget") {
        format!("winget detected ({w})")
    } else if let Some(a) = cmd_exists("apt-get") {
        format!("apt detected ({a})")
    } else {
        "No system package manager detected on PATH".to_string()
    };
    checks.push(check_row(
        "package_manager",
        "Dependency Auto-Installer",
        "info",
        pm,
        None,
    ));

    // 8. macOS Menu Bar App (`Kiln.app`) installation check
    #[cfg(target_os = "macos")]
    {
        let apps_bundle = PathBuf::from("/Applications/Kiln.app");
        let user_apps_bundle = home.join("Applications/Kiln.app");
        let installed = apps_bundle.exists() || user_apps_bundle.exists();
        checks.push(check_row(
            "macos_app",
            "macOS Menu Bar App (Kiln.app)",
            if installed { "ok" } else { "info" },
            if apps_bundle.exists() {
                format!("Installed at {}", apps_bundle.display())
            } else if user_apps_bundle.exists() {
                format!("Installed at {}", user_apps_bundle.display())
            } else {
                "Running locally — not yet installed in /Applications/Kiln.app".to_string()
            },
            None,
        ));
    }

    let ok_count = checks.iter().filter(|c| c["status"] == "ok").count();
    let warn_count = checks.iter().filter(|c| c["status"] == "warn").count();
    let fail_count = checks.iter().filter(|c| c["status"] == "fail").count();

    Json(json!({
        "summary": {
            "ok": ok_count,
            "warn": warn_count,
            "fail": fail_count,
            "total": checks.len(),
        },
        "accelerator": accel,
        "checks": checks,
    }))
}

#[derive(Deserialize)]
pub struct FixReq {
    pub id: String,
}

/// `POST /kiln/doctor/fix` — apply safe 1-click self-healing fixes detected by Doctor.
pub async fn apply_fix(State(st): State<Arc<AppState>>, Json(req): Json<FixReq>) -> Json<Value> {
    match req.id.as_str() {
        "rescan_models" => {
            let fresh = kiln_core::Registry::scan(&st.roots);
            let servable = fresh.models.values().filter(|m| m.servable()).count();
            *st.registry.write().await = fresh;
            Json(
                json!({"ok": true, "id": req.id, "message": format!("Rescanned stores: {servable} servable GGUF models ready.")}),
            )
        }
        "init_config" => {
            let path = Config::default_path(&home_dir());
            let cfg = st.sup.config_snapshot();
            match cfg.save(&path) {
                Ok(()) => Json(
                    json!({"ok": true, "id": req.id, "message": format!("Created {}", path.display())}),
                ),
                Err(e) => Json(
                    json!({"ok": false, "id": req.id, "message": format!("Failed to write config: {e}")}),
                ),
            }
        }
        "clear_cache" => {
            let root = st.sup.cache_dir().join("slots");
            let (removed, bytes) = slot_cache::clear_disk_cache(&root);
            Json(
                json!({"ok": true, "id": req.id, "message": format!("Removed {removed} prefix files ({:.1} MB freed).", bytes as f64 / 1e6)}),
            )
        }
        "upgrade_llama_cpp" => {
            let Some(brew) = cmd_exists("brew") else {
                return Json(
                    json!({"ok": false, "id": req.id, "message": "Homebrew not found on PATH."}),
                );
            };
            let out = tokio::task::spawn_blocking(move || {
                Command::new(brew).args(["upgrade", "llama.cpp"]).output()
            })
            .await;
            match out {
                Ok(Ok(o)) if o.status.success() => {
                    let ver = LlamaServer::discover(None)
                        .map(|l| l.version)
                        .unwrap_or_default();
                    Json(
                        json!({"ok": true, "id": req.id, "message": format!("llama.cpp upgraded (v{ver}). Restart kiln to use the new binary.")}),
                    )
                }
                Ok(Ok(o)) => Json(
                    json!({"ok": false, "id": req.id, "message": String::from_utf8_lossy(&o.stderr).trim().to_string()}),
                ),
                _ => Json(
                    json!({"ok": false, "id": req.id, "message": "Failed to execute brew upgrade llama.cpp"}),
                ),
            }
        }
        _ => Json(
            json!({"ok": false, "id": req.id, "message": format!("Unknown fix id '{}'", req.id)}),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accelerator_detection_returns_backend_and_device() {
        let a = detect_accelerator();
        assert!(a["backend"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(a["device"].as_str().is_some_and(|s| !s.is_empty()));
    }
}
