//! Direct Hugging Face GGUF inspector & streaming background downloader (`POST /kiln/hf/pull`).
//!
//! Downloads `.gguf` files directly into the standard Hugging Face cache layout
//! (`~/.cache/huggingface/hub/models--<org>--<repo>/snapshots/main/<file>`) so Kiln's
//! `Registry::scan` discovers them immediately with zero copies or extra configuration.

use crate::{oai_error, AppState};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use kiln_core::config::home_dir;
use kiln_core::Registry;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::io::AsyncWriteExt;

static PULL_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize)]
pub struct PullStatus {
    pub id: String,
    pub repo: String,
    pub filename: String,
    pub model_name: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: f64,
    pub status: String, // "downloading" | "done" | "error" | "cancelled"
    pub error: Option<String>,
    pub dest: String,
}

struct PullEntry {
    info: PullStatus,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
pub struct PullManager {
    entries: Mutex<HashMap<String, PullEntry>>,
}

impl PullManager {
    pub fn list(&self) -> Vec<PullStatus> {
        let g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<PullStatus> = g.values().map(|e| e.info.clone()).collect();
        out.sort_by(|a, b| b.id.cmp(&a.id));
        out
    }

    pub fn cancel(&self, id: &str) -> bool {
        let mut g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = g.get_mut(id) {
            e.cancel.store(true, Ordering::SeqCst);
            if e.info.status == "downloading" {
                e.info.status = "cancelled".into();
            }
            return true;
        }
        false
    }

    fn insert(&self, info: PullStatus, cancel: Arc<AtomicBool>) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(info.id.clone(), PullEntry { info, cancel });
    }

    fn update<F: FnOnce(&mut PullStatus)>(&self, id: &str, f: F) {
        if let Some(e) = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(id)
        {
            f(&mut e.info);
        }
    }
}

pub fn validate_repo(repo: &str) -> Result<(&str, &str), String> {
    let trimmed = repo.trim();
    let (org, name) = trimmed
        .split_once('/')
        .ok_or_else(|| "repo must be in 'org/model' format".to_string())?;
    let ok_seg = |s: &str| {
        !s.is_empty()
            && s.len() <= 120
            && !s.contains("..")
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if !ok_seg(org) || !ok_seg(name) {
        return Err(format!("invalid Hugging Face repo id: {repo:?}"));
    }
    Ok((org, name))
}

pub fn validate_gguf_filename(fname: &str) -> Result<String, String> {
    let cleaned = fname.trim().replace('\\', "/");
    if cleaned.is_empty()
        || cleaned.starts_with('/')
        || cleaned.contains("..")
        || cleaned.contains('\0')
    {
        return Err(format!("invalid filename: {fname:?}"));
    }
    if !cleaned.to_lowercase().ends_with(".gguf") {
        return Err("only .gguf files can be pulled directly".into());
    }
    Ok(cleaned)
}

/// Extract a readable quantization tag (e.g. Q4_K_M, IQ4_XS, Q8_0, BF16) from a GGUF filename.
pub fn extract_quant_tag(fname: &str) -> String {
    let upper = fname.to_uppercase();
    for pat in [
        "Q4_K_XL", "Q4_K_M", "Q4_K_S", "Q5_K_M", "Q5_K_S", "Q6_K_XL", "Q6_K_L", "Q6_K", "Q8_K_XL",
        "Q8_0", "Q3_K_XL", "Q3_K_M", "Q3_K_L", "Q3_K_S", "Q2_K_XL", "Q2_K", "IQ4_XS", "IQ4_NL",
        "IQ3_M", "IQ3_XS", "IQ2_M", "BF16", "F16", "MXFP4",
    ] {
        if upper.contains(pat) {
            return pat.to_string();
        }
    }
    if upper.contains("MMPROJ") {
        return "MMPROJ".to_string();
    }
    "GGUF".to_string()
}

#[derive(Deserialize)]
pub struct RepoQuery {
    pub repo: String,
}

/// `GET /kiln/hf/files?repo=<org/name>` — list downloadable `.gguf` files in a Hugging Face repo.
pub async fn list_repo_files(
    State(st): State<Arc<AppState>>,
    Query(q): Query<RepoQuery>,
) -> Response {
    let (org, name) = match validate_repo(&q.repo) {
        Ok(v) => v,
        Err(e) => return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e),
    };
    let url = format!("https://huggingface.co/api/models/{org}/{name}/tree/main?recursive=1");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .user_agent(format!("kiln/{}", crate::VERSION))
        .build()
        .unwrap_or_else(|_| st.client.clone());

    let resp = match client.get(&url).send().await {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            return oai_error(
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                format!("Hugging Face returned HTTP {}", r.status()),
            )
        }
        Err(e) => {
            return oai_error(
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                format!("Hugging Face request failed: {e}"),
            )
        }
    };
    let items: Vec<Value> = resp.json().await.unwrap_or_default();
    let budget = st.sup.budget();
    let mut files: Vec<Value> = items
        .into_iter()
        .filter_map(|it| {
            let path = it["path"].as_str()?;
            if !path.to_lowercase().ends_with(".gguf") {
                return None;
            }
            let size = it["lfs"]["size"]
                .as_u64()
                .or_else(|| it["size"].as_u64())
                .unwrap_or(0);
            let quant = extract_quant_tag(path);
            let is_mmproj = path.to_lowercase().contains("mmproj");
            let fits = size == 0 || (size as f64 * 1.18) < budget as f64;
            Some(json!({
                "path": path,
                "size": size,
                "size_gb": (size as f64) / 1e9,
                "quant": quant,
                "is_mmproj": is_mmproj,
                "fits": fits,
            }))
        })
        .collect();

    files.sort_by(|a, b| {
        let am = a["is_mmproj"].as_bool().unwrap_or(false);
        let bm = b["is_mmproj"].as_bool().unwrap_or(false);
        am.cmp(&bm).then_with(|| {
            a["size"]
                .as_u64()
                .unwrap_or(0)
                .cmp(&b["size"].as_u64().unwrap_or(0))
        })
    });

    Json(json!({
        "repo": format!("{org}/{name}"),
        "budget_gb": (budget as f64) / 1e9,
        "files": files,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct PullReq {
    pub repo: String,
    pub filename: String,
}

/// `POST /kiln/hf/pull` — start a streaming background GGUF download directly into the HF hub cache.
pub async fn start_pull(State(st): State<Arc<AppState>>, Json(req): Json<PullReq>) -> Response {
    let (org, name) = match validate_repo(&req.repo) {
        Ok(v) => (v.0.to_string(), v.1.to_string()),
        Err(e) => return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e),
    };
    let filename = match validate_gguf_filename(&req.filename) {
        Ok(f) => f,
        Err(e) => return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e),
    };

    let hub_root: PathBuf = st
        .roots
        .hf_cache
        .clone()
        .unwrap_or_else(|| home_dir().join(".cache/huggingface/hub"));
    let snap_dir = hub_root
        .join(format!("models--{org}--{name}"))
        .join("snapshots")
        .join("main");
    let dest = snap_dir.join(&filename);
    if let Some(parent) = dest.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return oai_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "io_error",
                format!("mkdir {}: {e}", parent.display()),
            );
        }
    }

    let seq = PULL_SEQ.fetch_add(1, Ordering::Relaxed);
    let id = format!("pull-{seq}");
    let stem = filename
        .strip_suffix(".gguf")
        .or_else(|| filename.strip_suffix(".GGUF"))
        .unwrap_or(&filename);
    let model_name = format!("hf:{org}/{name}/{stem}");
    let info = PullStatus {
        id: id.clone(),
        repo: format!("{org}/{name}"),
        filename: filename.clone(),
        model_name,
        downloaded_bytes: 0,
        total_bytes: 0,
        speed_bps: 0.0,
        status: "downloading".into(),
        error: None,
        dest: dest.to_string_lossy().into_owned(),
    };
    let cancel = Arc::new(AtomicBool::new(false));
    st.pulls.insert(info.clone(), cancel.clone());

    let url = format!("https://huggingface.co/{org}/{name}/resolve/main/{filename}");
    let st_bg = st.clone();
    let id_bg = id.clone();

    tokio::spawn(async move {
        let part = PathBuf::from(format!("{}.part", dest.display()));
        let client = reqwest::Client::builder()
            .user_agent(format!("kiln/{}", crate::VERSION))
            .build()
            .unwrap_or_else(|_| st_bg.client.clone());

        let resp = match client.get(&url).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                st_bg.pulls.update(&id_bg, |p| {
                    p.status = "error".into();
                    p.error = Some(format!("HTTP {} from Hugging Face", r.status()));
                });
                return;
            }
            Err(e) => {
                st_bg.pulls.update(&id_bg, |p| {
                    p.status = "error".into();
                    p.error = Some(format!("download failed: {e}"));
                });
                return;
            }
        };

        let total = resp.content_length().unwrap_or(0);
        st_bg.pulls.update(&id_bg, |p| p.total_bytes = total);

        let mut file = match tokio::fs::File::create(&part).await {
            Ok(f) => f,
            Err(e) => {
                st_bg.pulls.update(&id_bg, |p| {
                    p.status = "error".into();
                    p.error = Some(format!("create file failed: {e}"));
                });
                return;
            }
        };

        let mut stream = resp.bytes_stream();
        let t0 = Instant::now();
        let mut last_tick = Instant::now();
        let mut downloaded: u64 = 0;

        while let Some(chunk) = stream.next().await {
            if cancel.load(Ordering::SeqCst) {
                drop(file);
                let _ = tokio::fs::remove_file(&part).await;
                st_bg
                    .pulls
                    .update(&id_bg, |p| p.status = "cancelled".into());
                return;
            }
            match chunk {
                Ok(bytes) => {
                    if let Err(e) = file.write_all(&bytes).await {
                        drop(file);
                        let _ = tokio::fs::remove_file(&part).await;
                        st_bg.pulls.update(&id_bg, |p| {
                            p.status = "error".into();
                            p.error = Some(format!("disk write failed: {e}"));
                        });
                        return;
                    }
                    downloaded += bytes.len() as u64;
                    if last_tick.elapsed().as_millis() >= 250 {
                        last_tick = Instant::now();
                        let secs = t0.elapsed().as_secs_f64().max(0.05);
                        let bps = downloaded as f64 / secs;
                        st_bg.pulls.update(&id_bg, |p| {
                            p.downloaded_bytes = downloaded;
                            p.speed_bps = bps;
                        });
                    }
                }
                Err(e) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(&part).await;
                    st_bg.pulls.update(&id_bg, |p| {
                        p.status = "error".into();
                        p.error = Some(format!("stream error: {e}"));
                    });
                    return;
                }
            }
        }

        let _ = file.flush().await;
        drop(file);
        if let Err(e) = tokio::fs::rename(&part, &dest).await {
            st_bg.pulls.update(&id_bg, |p| {
                p.status = "error".into();
                p.error = Some(format!("finalize failed: {e}"));
            });
            return;
        }

        // Rescan registry immediately so the downloaded model appears in UI & APIs
        let fresh = Registry::scan(&st_bg.roots);
        *st_bg.registry.write().await = fresh;

        let secs = t0.elapsed().as_secs_f64().max(0.05);
        st_bg.pulls.update(&id_bg, |p| {
            p.downloaded_bytes = downloaded;
            if p.total_bytes == 0 {
                p.total_bytes = downloaded;
            }
            p.speed_bps = downloaded as f64 / secs;
            p.status = "done".into();
        });
    });

    Json(json!({ "pull": info })).into_response()
}

/// `GET /kiln/hf/pulls` — list active & recent Hugging Face GGUF downloads.
pub async fn list_pulls(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({ "pulls": st.pulls.list() }))
}

/// `DELETE /kiln/hf/pulls/{id}` — cancel an in-flight download.
pub async fn cancel_pull(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> Json<Value> {
    let ok = st.pulls.cancel(&id);
    Json(json!({ "id": id, "cancelled": ok }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_hf_repos_and_gguf_names() {
        assert_eq!(
            validate_repo("unsloth/Qwen3-8B-GGUF").unwrap(),
            ("unsloth", "Qwen3-8B-GGUF")
        );
        assert!(validate_repo("badrepo").is_err());
        assert!(validate_repo("../etc/passwd").is_err());
        assert!(validate_gguf_filename("model-Q4_K_M.gguf").is_ok());
        assert!(validate_gguf_filename("../evil.gguf").is_err());
        assert!(validate_gguf_filename("readme.md").is_err());
    }

    #[test]
    fn extracts_quant_tags() {
        assert_eq!(extract_quant_tag("Qwen3-8B-Q4_K_M.gguf"), "Q4_K_M");
        assert_eq!(extract_quant_tag("llama-IQ4_XS.gguf"), "IQ4_XS");
        assert_eq!(extract_quant_tag("mmproj-BF16.gguf"), "BF16");
    }
}
