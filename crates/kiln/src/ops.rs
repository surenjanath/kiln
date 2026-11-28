//! System maintenance CLI subcommands: `kiln doctor`, `kiln about`, `kiln update`, `kiln install`.

use anyhow::{bail, Context, Result};
use kiln_core::config::{home_dir, Config};
use kiln_core::supervisor::{parse_llama_build, MIN_LLAMA_BUILD};
use kiln_core::{LlamaServer, Registry, Roots};
use std::path::Path;
#[cfg(target_os = "macos")]
use std::path::PathBuf;

fn gib(b: u64) -> String {
    format!("{:.1} GB", b as f64 / 1e9)
}

pub fn doctor(config: Config, roots: &Roots, cfg_path: &Path) -> Result<()> {
    println!(
        "config:       {} ({})",
        cfg_path.display(),
        if cfg_path.exists() {
            "found"
        } else {
            "not present, using defaults"
        }
    );
    let mut failed = false;
    match LlamaServer::discover(config.server.llama_server.as_deref()) {
        Ok(l) => {
            let build = parse_llama_build(&l.version);
            let too_old = build.is_some_and(|b| b < MIN_LLAMA_BUILD);
            println!(
                "llama-server: {} (version {}, min build {MIN_LLAMA_BUILD})",
                l.path.display(),
                l.version
            );
            if too_old {
                println!(
                    "  ERROR: build {} is older than minimum required build {MIN_LLAMA_BUILD}; upgrade llama.cpp",
                    build.unwrap_or(0)
                );
                failed = true;
            }
            for f in [
                "--kv-unified",
                "--cache-reuse",
                "--cache-ram",
                "--spec-type",
                "--slot-save-path",
                "--jinja",
                "--no-warmup",
                "-fit",
                "--ctx-checkpoints",
                "--reasoning",
            ] {
                let ok = l.supports(f);
                println!("  {f:<20} {}", if ok { "ok" } else { "MISSING" });
                if !ok {
                    failed = true;
                }
            }
        }
        Err(e) => {
            println!("llama-server: NOT FOUND: {e:#}");
            failed = true;
        }
    }
    let mem = kiln_core::profile::total_memory().unwrap_or(0);
    let sup_budget = config
        .server
        .memory_budget_gb
        .map(|g| (g * (1u64 << 30) as f64) as u64)
        .unwrap_or_else(kiln_core::profile::default_budget);
    println!(
        "memory:       {} total, budget {}",
        gib(mem),
        gib(sup_budget)
    );
    println!(
        "disk cache:   cap {:.1} GiB (versioned per model + llama.cpp build)",
        config.max_disk_cache_bytes() as f64 / (1u64 << 30) as f64
    );
    println!(
        "shell exec:   {}",
        if config.server.allow_shell_exec {
            "ENABLED (opt-in)"
        } else {
            "disabled (default)"
        }
    );
    let reg = Registry::scan(roots);
    let ok = reg.models.values().filter(|m| m.servable()).count();
    println!(
        "models:       {ok} servable, {} not servable",
        reg.models.len() - ok
    );
    if let Some(o) = &roots.ollama {
        println!("ollama store: {}", o.display());
    }
    if failed {
        bail!("kiln doctor found required dependency issues (see above)");
    }
    Ok(())
}

pub async fn about_cmd(cfg_path: &Path) -> Result<()> {
    let ver = env!("CARGO_PKG_VERSION");
    let commit = option_env!("KILN_COMMIT").unwrap_or("unknown");
    let built = option_env!("KILN_BUILT").unwrap_or("unknown");
    println!("Kiln v{ver}");
    println!("commit:     {commit}");
    println!("built:      {built} (unix epoch)");
    println!(
        "platform:   {}/{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("repository: https://github.com/{}", kiln_api::version::REPO);
    println!("config:     {}", cfg_path.display());
    let st = kiln_api::version::check_github_latest().await;
    if st.update_available {
        println!(
            "update:     v{} available -> {}",
            st.latest.as_deref().unwrap_or("?"),
            st.release_url
        );
    } else if let Some(latest) = st.latest {
        println!("update:     up to date (latest release: v{latest})");
    } else {
        println!("update:     {} ({})", st.status, st.release_url);
    }
    Ok(())
}

pub async fn update_cmd() -> Result<()> {
    let st = kiln_api::version::check_github_latest().await;
    println!("Current version: v{}", st.current);
    if st.update_available {
        println!(
            "New release available: v{}\nDownload: {}\n\nUpdating replaces only the program binary / Kiln.app; your config, Gems, and cache stay intact.",
            st.latest.as_deref().unwrap_or("?"),
            st.release_url
        );
    } else if let Some(latest) = st.latest {
        println!("Kiln is up to date (latest release: v{latest}).");
    } else {
        println!("Status: {} ({})", st.status, st.release_url);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

pub fn install_cmd() -> Result<()> {
    let ver = env!("CARGO_PKG_VERSION");
    let exe = std::env::current_exe().context("cannot determine current executable")?;

    #[cfg(target_os = "macos")]
    {
        let bundle_from_exe = exe
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .filter(|p| p.extension().is_some_and(|e| e == "app"))
            .map(PathBuf::from);
        let cwd_bundle = std::env::current_dir()
            .ok()
            .map(|d| d.join("Kiln.app"))
            .filter(|p| p.exists());
        if let Some(src_app) = bundle_from_exe.or(cwd_bundle) {
            let dst_dir = if std::fs::OpenOptions::new()
                .write(true)
                .open("/Applications")
                .is_ok()
                || std::fs::metadata("/Applications").is_ok()
            {
                let probe = PathBuf::from("/Applications/.kiln-write-test");
                if std::fs::create_dir(&probe).is_ok() {
                    let _ = std::fs::remove_dir(&probe);
                    PathBuf::from("/Applications")
                } else {
                    home_dir().join("Applications")
                }
            } else {
                home_dir().join("Applications")
            };
            std::fs::create_dir_all(&dst_dir)?;
            let dst_app = dst_dir.join("Kiln.app");
            if src_app.canonicalize().ok() == dst_app.canonicalize().ok() {
                println!("Kiln v{ver} is already installed at {}.", dst_app.display());
                return Ok(());
            }
            if dst_app.exists() {
                std::fs::remove_dir_all(&dst_app)?;
            }
            copy_dir_recursive(&src_app, &dst_app)?;
            println!(
                "Installed Kiln v{ver} to {}.\nYour ~/.config/kiln (settings & Gems) and ~/.cache/kiln were preserved.",
                dst_app.display()
            );
            return Ok(());
        }
    }

    let bin_dir = home_dir().join(".local").join("bin");
    std::fs::create_dir_all(&bin_dir)?;
    let bin_name = if cfg!(windows) { "kiln.exe" } else { "kiln" };
    let dst = bin_dir.join(bin_name);
    if exe.canonicalize().ok() == dst.canonicalize().ok() {
        println!("Kiln v{ver} is already installed at {}.", dst.display());
        return Ok(());
    }
    std::fs::copy(&exe, &dst)?;
    println!(
        "Installed Kiln v{ver} to {}.\nYour ~/.config/kiln (settings & Gems) and ~/.cache/kiln were preserved.",
        dst.display()
    );
    Ok(())
}
