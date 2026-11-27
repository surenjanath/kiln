//! Empirical micro-benchmarking for the Model Tuner (`POST /kiln/benchmark/tune`).
//!
//! Runs `llama-bench -o json` across candidate KV cache / Flash Attention / speculative profiles
//! for any installed GGUF model, computes exact memory footprint, ranks them by decode `tok/s`,
//! and returns selectable 1-click presets for the Tune modal.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kiln_core::config::ModelOverride;
use kiln_core::{gguf, profile};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use crate::{oai_error, AppState};

#[derive(Deserialize)]
pub struct BenchTuneReq {
    pub model: String,
    /// Optional quick mode (shorter prompt/gen tokens for fast sweeps on 20B+ models).
    #[serde(default)]
    pub quick: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchCandidate {
    pub id: String,
    pub label: String,
    pub note: String,
    pub pp_tps: f64,
    pub tg_tps: f64,
    pub est_gb: f64,
    pub winner: bool,
    pub settings: CandidateSettings,
}

#[derive(Debug, Clone, Serialize)]
pub struct CandidateSettings {
    pub parallel: u32,
    pub ctx_per_slot: u32,
    pub kv_type: String,
    pub spec_type: String,
    pub reasoning: String,
    pub extra_args: Vec<String>,
}

/// Locate `llama-bench` next to `llama-server` or on PATH.
pub fn find_llama_bench(llama_server_path: &Path) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "llama-bench.exe"
    } else {
        "llama-bench"
    };
    if let Some(dir) = llama_server_path.parent() {
        let sibling = dir.join(bin_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let cand = dir.join(bin_name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Parse `llama-bench -o json` stdout and extract `(pp_tps, tg_tps)`.
pub fn parse_bench_json(raw: &str) -> Option<(f64, f64)> {
    let start = raw.find('[')?;
    let end = raw.rfind(']')?;
    if end <= start {
        return None;
    }
    let arr: Vec<Value> = serde_json::from_str(&raw[start..=end]).ok()?;
    let mut pp = 0.0f64;
    let mut tg = 0.0f64;
    for row in arr {
        let n_prompt = row.get("n_prompt").and_then(Value::as_u64).unwrap_or(0);
        let n_gen = row.get("n_gen").and_then(Value::as_u64).unwrap_or(0);
        let ts = row.get("avg_ts").and_then(Value::as_f64).unwrap_or(0.0);
        if n_prompt > 0 && n_gen == 0 {
            pp = ts;
        } else if n_gen > 0 && n_prompt == 0 {
            tg = ts;
        }
    }
    if pp > 0.0 || tg > 0.0 {
        Some((pp, tg))
    } else {
        None
    }
}

fn run_single_bench(
    bench_bin: &Path,
    model_path: &Path,
    kv: &str,
    fa: bool,
    n_prompt: u32,
    n_gen: u32,
) -> Option<(f64, f64)> {
    let mut cmd = Command::new(bench_bin);
    cmd.args([
        "-m",
        &model_path.display().to_string(),
        "-ngl",
        "99",
        "-p",
        &n_prompt.to_string(),
        "-n",
        &n_gen.to_string(),
        "-r",
        "1",
        "-fa",
        if fa { "1" } else { "0" },
        "-ctk",
        kv,
        "-ctv",
        kv,
        "-o",
        "json",
    ]);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_bench_json(&String::from_utf8_lossy(&out.stdout))
}

/// `POST /kiln/benchmark/tune` — benchmark candidate KV / Flash-Attention / slot configs for a model.
pub async fn benchmark_tune(
    State(st): State<Arc<AppState>>,
    Json(req): Json<BenchTuneReq>,
) -> Response {
    let t0 = Instant::now();
    let Some(model) = st.resolve(&req.model).await else {
        return oai_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("model '{}' not found", req.model),
        );
    };
    let Some(model_path) = model.path.clone() else {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!(
                "model '{}' is not servable: {}",
                model.name,
                model.unservable.as_deref().unwrap_or("unknown")
            ),
        );
    };
    let Some(bench_bin) = find_llama_bench(&st.sup.llama.path) else {
        return oai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "llama-bench binary not found alongside llama-server (install llama.cpp)",
        );
    };

    // Unload currently running backends so GPU bandwidth and unified RAM are clean during benchmark.
    let loaded = st.sup.status().await;
    for b in &loaded {
        st.sup.stop(&b.model).await;
    }

    let meta = gguf::read_metadata(&model_path).unwrap_or_default();
    let budget = st.sup.budget();
    let is_moe = meta.expert_count().unwrap_or(0) > 0;
    let is_ssm = meta.is_hybrid_ssm();
    let can_quant_kv = meta.supports_quantized_kv();
    let has_mtp = meta.mtp_layers() > 0;
    let model_gb = model.size as f64 / 1e9;
    let quick = req.quick.unwrap_or(model.size >= 12_000_000_000);
    let (n_prompt, n_gen) = if quick { (128, 24) } else { (256, 32) };

    struct Spec {
        id: &'static str,
        label: &'static str,
        note: &'static str,
        kv: &'static str,
        fa: bool,
        spec_type: &'static str,
        parallel_override: Option<u32>,
    }

    let mut plan: Vec<Spec> = vec![Spec {
        id: "f16-fa",
        label: "f16 KV · Flash Attn ON",
        note: "Zero KV dequant overhead — highest precision, best on small/medium dense models",
        kv: "f16",
        fa: true,
        spec_type: if has_mtp {
            "draft-mtp"
        } else if is_moe {
            "ngram-map-k4v"
        } else {
            "none"
        },
        parallel_override: None,
    }];

    if can_quant_kv {
        plan.push(Spec {
            id: "q8-fa",
            label: "q8_0 KV · Flash Attn ON",
            note: "Balanced — cuts KV memory ~47%, often fastest on MoE / Hybrid SSM / 20B+ models",
            kv: "q8_0",
            fa: true,
            spec_type: if has_mtp {
                "draft-mtp"
            } else if is_moe {
                "ngram-map-k4v"
            } else {
                "none"
            },
            parallel_override: None,
        });
        plan.push(Spec {
            id: "q4-fa",
            label: "q4_0 KV · Flash Attn ON",
            note: "Lowest RAM footprint — maximizes concurrent slots & long context windows",
            kv: "q4_0",
            fa: true,
            spec_type: if has_mtp {
                "draft-mtp"
            } else if is_moe {
                "ngram-map-k4v"
            } else {
                "none"
            },
            parallel_override: None,
        });
    }

    plan.push(Spec {
        id: "f16-nofa",
        label: "f16 KV · Flash Attn OFF",
        note: "Tests standard attention kernels in case Flash Attention is slower on this arch",
        kv: "f16",
        fa: false,
        spec_type: "none",
        parallel_override: None,
    });

    let model_clone = model.clone();
    let results = tokio::task::spawn_blocking(move || {
        let mut out: Vec<BenchCandidate> = Vec::new();
        for s in plan {
            let Some((pp_tps, tg_tps)) =
                run_single_bench(&bench_bin, &model_path, s.kv, s.fa, n_prompt, n_gen)
            else {
                continue;
            };
            let ov = ModelOverride {
                parallel: s.parallel_override,
                kv_type: Some(s.kv.to_string()),
                spec_type: Some(s.spec_type.to_string()),
                extra_args: if s.fa {
                    vec![]
                } else {
                    vec!["-fa".into(), "off".into()]
                },
                ..Default::default()
            };
            let prof = profile::choose(&meta, &model_clone, &ov, budget);
            out.push(BenchCandidate {
                id: s.id.to_string(),
                label: s.label.to_string(),
                note: s.note.to_string(),
                pp_tps: (pp_tps * 10.0).round() / 10.0,
                tg_tps: (tg_tps * 10.0).round() / 10.0,
                est_gb: ((prof.est_bytes as f64 / 1e9) * 10.0).round() / 10.0,
                winner: false,
                settings: CandidateSettings {
                    parallel: prof.parallel,
                    ctx_per_slot: prof.ctx_per_slot,
                    kv_type: prof.kv_type,
                    spec_type: prof.spec_type,
                    reasoning: prof.reasoning,
                    extra_args: ov.extra_args,
                },
            });
        }
        // Sort fastest decode speed first
        out.sort_by(|a, b| {
            b.tg_tps
                .partial_cmp(&a.tg_tps)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if let Some(first) = out.first_mut() {
            first.winner = true;
        }
        out
    })
    .await
    .unwrap_or_default();

    let insight = if is_moe {
        format!(
            "MoE model ({model_gb:.1} GB total, sparse experts active per token) — scales well to 4 parallel slots and pairs nicely with q8_0 KV + ngram-map-k4v."
        )
    } else if model.size >= 14_000_000_000 {
        format!(
            "Dense {model_gb:.1} GB model ({}) — the GPU reads all {model_gb:.1} GB of weights on every token. Pick the fastest profile below (or pair a small same-family draft model in the Draft Model box for extra decode speed).",
            if is_ssm { "Hybrid SSM" } else { "full attention" }
        )
    } else {
        format!(
            "Dense {model_gb:.1} GB model — native f16 KV with no n-gram speculation is typically fastest unless memory is tight."
        )
    };

    Json(json!({
        "model": model.name,
        "elapsed_ms": t0.elapsed().as_millis() as u64,
        "insight": insight,
        "results": results,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_llama_bench_json_output() {
        let sample = r#"[
          {"n_prompt": 128, "n_gen": 0, "avg_ts": 312.5},
          {"n_prompt": 0, "n_gen": 32, "avg_ts": 64.2}
        ]"#;
        assert_eq!(parse_bench_json(sample), Some((312.5, 64.2)));
    }
}
