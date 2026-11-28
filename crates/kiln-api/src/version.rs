//! Version awareness, build stamping (git commit + build time), and GitHub Releases update checker.

use axum::extract::{Query, State};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::AppState;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPO: &str = "surenjanath/kiln";
pub const RELEASES_URL: &str = "https://github.com/surenjanath/kiln/releases";
pub const COMMIT: Option<&str> = option_env!("KILN_COMMIT");
pub const BUILT_AT_STR: Option<&str> = option_env!("KILN_BUILT");

const CACHE_TTL: Duration = Duration::from_secs(15 * 60);

pub fn built_at() -> Option<u64> {
    BUILT_AT_STR.and_then(|s| s.parse::<u64>().ok())
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateStatus {
    pub current: String,
    pub commit: Option<String>,
    pub built_at: Option<u64>,
    pub os: String,
    pub arch: String,
    pub repo: String,
    pub latest: Option<String>,
    pub update_available: bool,
    pub release_url: String,
    pub release_name: Option<String>,
    pub published_at: Option<String>,
    pub checked_at: u64,
    pub status: String,
}

#[derive(Default)]
pub struct UpdateCache {
    inner: Mutex<Option<(Instant, UpdateStatus)>>,
}

impl UpdateCache {
    pub fn get_fresh(&self) -> Option<UpdateStatus> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref()
            .and_then(|(at, val)| (at.elapsed() < CACHE_TTL).then(|| val.clone()))
    }

    pub fn put(&self, val: UpdateStatus) {
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), val));
    }
}

/// Compare two SemVer strings (`"0.2.0"` vs `"0.1.0"`, stripping any leading `'v'` or pre-release suffix).
pub fn semver_gt(candidate: &str, current: &str) -> bool {
    fn parse(v: &str) -> (u64, u64, u64) {
        let clean = v.trim().trim_start_matches(['v', 'V']);
        let core = clean.split(['-', '+']).next().unwrap_or(clean);
        let mut parts = core.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
        (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
        )
    }
    parse(candidate) > parse(current)
}

pub fn build_info_json() -> Value {
    json!({
        "version": VERSION,
        "commit": COMMIT,
        "built_at": built_at(),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "repo": REPO,
        "releases_url": RELEASES_URL,
    })
}

/// Query GitHub Releases (`GET /repos/surenjanath/kiln/releases/latest`) and compare with `VERSION`.
pub async fn check_github_latest() -> UpdateStatus {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut out = UpdateStatus {
        current: VERSION.to_string(),
        commit: COMMIT.map(String::from),
        built_at: built_at(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        repo: REPO.to_string(),
        latest: None,
        update_available: false,
        release_url: RELEASES_URL.to_string(),
        release_name: None,
        published_at: None,
        checked_at: now,
        status: "up_to_date".to_string(),
    };

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .user_agent(format!("kiln/{VERSION}"))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            out.status = format!("error: {e}");
            return out;
        }
    };

    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    match client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(v) = resp.json::<Value>().await {
                let tag = v.get("tag_name").and_then(Value::as_str).unwrap_or("");
                let latest = tag.trim_start_matches(['v', 'V']).to_string();
                if !latest.is_empty() {
                    out.update_available = semver_gt(&latest, VERSION);
                    out.latest = Some(latest);
                    out.status = if out.update_available {
                        "update_available".to_string()
                    } else {
                        "up_to_date".to_string()
                    };
                }
                if let Some(u) = v.get("html_url").and_then(Value::as_str) {
                    out.release_url = u.to_string();
                }
                out.release_name = v.get("name").and_then(Value::as_str).map(String::from);
                out.published_at = v
                    .get("published_at")
                    .and_then(Value::as_str)
                    .map(String::from);
            }
        }
        Ok(resp) if resp.status().as_u16() == 404 => {
            out.status = "no_releases_yet".to_string();
        }
        Ok(resp) => {
            out.status = format!("github_http_{}", resp.status().as_u16());
        }
        Err(_) => {
            out.status = "offline".to_string();
        }
    }
    out
}

#[derive(Deserialize, Default)]
pub struct UpdateQuery {
    pub force: Option<u8>,
}

/// `GET /kiln/update-check` — returns current version, build stamp, and whether a newer GitHub Release exists.
pub async fn update_check(
    State(st): State<Arc<AppState>>,
    Query(q): Query<UpdateQuery>,
) -> Json<UpdateStatus> {
    if q.force.unwrap_or(0) == 0 {
        if let Some(cached) = st.update_cache.get_fresh() {
            return Json(cached);
        }
    }
    let res = check_github_latest().await;
    st.update_cache.put(res.clone());
    Json(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_prefixes_and_bumps() {
        assert!(semver_gt("0.2.0", "0.1.0"));
        assert!(semver_gt("v0.1.1", "0.1.0"));
        assert!(semver_gt("1.0.0", "0.99.99"));
        assert!(!semver_gt("0.1.0", "0.1.0"));
        assert!(!semver_gt("v0.1.0", "0.1.0"));
        assert!(!semver_gt("0.0.9", "0.1.0"));
    }
}
