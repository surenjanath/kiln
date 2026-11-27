//! Stamp git commit SHA and build timestamp into `kiln-api` for version awareness
//! (`/kiln/status`, `/kiln/update-check`, Dashboard About card, and Menu Bar).

fn main() {
    for watched in [
        "src",
        "web",
        "../../Cargo.toml",
        "../../.git/HEAD",
        "../../.git/refs/heads",
    ] {
        println!("cargo:rerun-if-changed={watched}");
    }
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    if let Some(commit) = git(&["rev-parse", "--short", "HEAD"]).filter(|c| !c.is_empty()) {
        let dirty = git(&["status", "--porcelain"]).is_some_and(|s| !s.is_empty());
        println!(
            "cargo:rustc-env=KILN_COMMIT={commit}{}",
            if dirty { " + local changes" } else { "" }
        );
    }
    if let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        println!("cargo:rustc-env=KILN_BUILT={}", now.as_secs());
    }
}
