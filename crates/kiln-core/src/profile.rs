//! Agent-tuned llama-server flags per model and machine (R9–R14).
//!
//! Defaults are grounded in M1 Max measurements on `ornith:35b` and `gpt-oss:20b`:
//! - Fast load: `-fit off --no-warmup --load-mode mmap` (cuts 35B startup from ~2.7s to ~1.6s).
//! - Low memory: `q8_0` KV cache by default (halves KV RAM, degrades to `q4_0` if tight),
//!   hybrid SSM/DeltaNet-aware memory estimation, and a right-sized unified KV pool (`--kv-unified`).
//! - Agent speed: 4 parallel slots, `--ctx-checkpoints 32 --checkpoint-min-step 256` for hybrid
//!   prefix reuse, `--no-cache-idle-slots` so slot pinning + disk save/restore stay deterministic,
//!   `ngram-map-k4v` speculative decoding (up to +49% on code edits, `draft-mtp` when MTP heads exist),
//!   and `-rea off` so thinking models don't burn the reply budget before tool calls (still
//!   toggleable per request via `think: true` or `reasoning_effort`).

use crate::config::ModelOverride;
use crate::gguf::Metadata;
use crate::registry::Model;
use serde::Serialize;
use std::path::Path;

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;
pub const DEFAULT_PARALLEL: u32 = 4;
/// Default context budget per slot in the unified KV pool (4 * 16k = 64k unified pool).
/// With `--kv-unified`, a single agent can use up to the full 64k pool while 4 parallel agents
/// share it dynamically without over-allocating unused KV RAM.
pub const DEFAULT_CTX_PER_SLOT: u32 = 16384;
pub const MIN_CTX_PER_SLOT: u32 = 4096;
/// Compute buffers and other runtime overhead beyond weights + KV: 256 MiB + 8% of weights, at most 1.5 GiB.
fn overhead(weights: u64) -> u64 {
    (256 * MIB + weights * 8 / 100).min(GIB + GIB / 2)
}
const DEFAULT_CACHE_RAM_MIB: u64 = 4096;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Profile {
    pub parallel: u32,
    pub ctx_per_slot: u32,
    /// KV cache type: "q8_0" (default), "q4_0", or "f16".
    pub kv_type: String,
    pub spec_type: String,
    /// Reasoning mode passed to `--reasoning`: "off" (default for agents), "on", or "auto".
    pub reasoning: String,
    pub hybrid_ssm: bool,
    pub embedding: bool,
    pub reranker: bool,
    /// Host prompt cache for evicted slot prefixes (MiB).
    pub cache_ram_mib: u64,
    /// Estimated resident bytes: weights + KV + SSM state + overhead.
    pub est_bytes: u64,
    /// Why the defaults were reduced, if they were.
    pub notes: Vec<String>,
}

impl Profile {
    pub fn total_ctx(&self) -> u64 {
        self.parallel as u64 * self.ctx_per_slot as u64
    }
}

fn kv_quant_bytes(f16_bytes: u64, kv_type: &str) -> u64 {
    match kv_type {
        "q8_0" => f16_bytes * 34 / 64,
        "q4_0" | "iq4_nl" => f16_bytes * 18 / 64,
        "q4_1" => f16_bytes * 20 / 64,
        "q5_0" => f16_bytes * 22 / 64,
        "q5_1" => f16_bytes * 24 / 64,
        "f32" => f16_bytes * 2,
        _ => f16_bytes,
    }
}

/// Pick slots, context, KV type, and speculation that fit in `budget` bytes alongside the weights.
pub fn choose(meta: &Metadata, model: &Model, ov: &ModelOverride, budget: u64) -> Profile {
    let weights = model.size;
    let overhead = overhead(weights);
    let embedding = meta.is_embedding();
    let reranker = meta.is_reranker();
    let hybrid_ssm = meta.is_hybrid_ssm();
    let is_moe = meta.expert_count().unwrap_or(0) > 0;
    let mut notes = vec![];
    let model_ctx = meta
        .context_length()
        .unwrap_or(DEFAULT_CTX_PER_SLOT as u64)
        .min(u32::MAX as u64) as u32;
    let default_ctx = if embedding {
        model_ctx.min(8192)
    } else {
        model_ctx.min(DEFAULT_CTX_PER_SLOT)
    };
    let default_parallel = DEFAULT_PARALLEL;
    let mut parallel = ov.parallel.unwrap_or(default_parallel).max(1);
    let mut ctx = ov.ctx_per_slot.unwrap_or(default_ctx).max(256);
    // Avoid over-allocating unified KV cache beyond a heavy dense model's native context window
    // (e.g. a 14B 32K dense model doesn't benefit from a 64K KV pool and saves ~4 GB VRAM).
    if !embedding
        && !hybrid_ssm
        && weights >= 6 * GIB
        && model_ctx >= 32768
        && ov.ctx_per_slot.is_none()
        && (parallel as u64 * ctx as u64) > model_ctx as u64
    {
        let capped = (model_ctx / parallel).max(MIN_CTX_PER_SLOT);
        if capped < ctx {
            ctx = capped;
            notes.push(format!(
                "ctx/slot aligned to native {model_ctx} unified pool ({ctx}/slot)"
            ));
        }
    }
    // Choose KV cache quantization automatically based on architecture physics:
    // - MoE / large (>=14 GiB) models: default to q8_0 KV (saves 3.5–6 GB RAM and is faster on 27B+ SSM/MoE).
    // - Small/medium dense models (<14 GiB): default to native f16 KV when it fits in budget (eliminates
    //   22–32% Metal q8_0 KV dequant overhead), degrading f16 -> q8_0 -> q4_0 only when memory is tight.
    let can_quant_kv = !embedding && meta.supports_quantized_kv();
    let prefer_q8_kv = can_quant_kv && (is_moe || weights >= 14 * GIB);
    let mut kv_type = ov.kv_type.clone().unwrap_or_else(|| {
        if prefer_q8_kv {
            "q8_0".into()
        } else {
            "f16".into()
        }
    });
    let per_tok = meta.kv_bytes_per_token().unwrap_or(0);
    let ssm_per_slot = meta.ssm_state_bytes_per_slot();
    let kv_and_ssm = |p: u32, c: u32, t: &str| {
        let kv = kv_quant_bytes(per_tok * p as u64 * c as u64, t);
        let ssm = ssm_per_slot * p as u64;
        kv + ssm
    };
    let fits = |p, c, t: &str| weights + kv_and_ssm(p, c, t) + overhead <= budget;

    // Degrade in order of least harm: q8_0 -> q4_0 KV, then fewer slots, then shorter context.
    if !fits(parallel, ctx, &kv_type) && ov.kv_type.is_none() && can_quant_kv {
        if kv_type == "f16" {
            kv_type = "q8_0".into();
            notes.push("KV cache quantized to q8_0 to fit memory".into());
        }
        if !fits(parallel, ctx, &kv_type) && kv_type == "q8_0" {
            kv_type = "q4_0".into();
            notes.push("KV cache quantized to q4_0 to fit memory".into());
        }
    }
    if ov.parallel.is_none() {
        while parallel > 1 && !fits(parallel, ctx, &kv_type) {
            parallel -= 1;
        }
        if parallel < default_parallel {
            notes.push(format!("slots reduced to {parallel} to fit memory"));
        }
    }
    if ov.ctx_per_slot.is_none() {
        let before = ctx;
        while ctx > MIN_CTX_PER_SLOT && !fits(parallel, ctx, &kv_type) {
            ctx = (ctx / 2).max(MIN_CTX_PER_SLOT);
        }
        if ctx < before {
            notes.push(format!("context per slot reduced to {ctx} to fit memory"));
        }
    }
    if !fits(parallel, ctx, &kv_type) {
        notes.push(format!(
            "estimated {:.1} GiB exceeds the {:.1} GiB budget",
            (weights + kv_and_ssm(parallel, ctx, &kv_type) + overhead) as f64 / GIB as f64,
            budget as f64 / GIB as f64
        ));
    }

    let spec_type = ov.spec_type.clone().unwrap_or_else(|| {
        if embedding {
            "none".into()
        } else if ov.draft_model.is_some() {
            "draft-simple".into()
        } else if meta.mtp_layers() > 0 {
            "draft-mtp".into()
        } else if is_moe {
            // MoE models have low active-layer cost, so ngram-map-k4v gives ~1.5x–2.0x speedup on
            // code edits with <1% overhead on prose. On dense models, verifying rejected n-gram
            // drafts costs 30–55% throughput, so default to "none" unless explicitly opted in.
            "ngram-map-k4v".into()
        } else {
            "none".into()
        }
    });
    let reasoning = ov.reasoning.clone().unwrap_or_else(|| {
        if embedding {
            "auto".into()
        } else {
            "off".into()
        }
    });
    let est_bytes = weights + kv_and_ssm(parallel, ctx, &kv_type) + overhead;
    let spare_mib = budget.saturating_sub(est_bytes) / MIB;
    let cache_ram_mib = if embedding {
        0
    } else {
        DEFAULT_CACHE_RAM_MIB.min(spare_mib / 2)
    };
    Profile {
        parallel,
        ctx_per_slot: ctx,
        kv_type,
        spec_type,
        reasoning,
        hybrid_ssm,
        embedding,
        reranker,
        cache_ram_mib,
        est_bytes,
        notes,
    }
}

/// llama-server arguments for a model and profile. Port and host are added by the supervisor.
pub fn args(
    model: &Model,
    alias: &str,
    p: &Profile,
    ov: &ModelOverride,
    slot_dir: Option<&Path>,
    draft_path: Option<&Path>,
) -> Vec<String> {
    let mut a: Vec<String> = vec![];
    let mut push = |xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
    let path = model.path.as_ref().expect("servable model has a path");
    push(&["-m", &path.to_string_lossy(), "--alias", alias]);
    // Fast load + full GPU offload + Flash Attention + zero-copy mmap + high decode & batch priority
    push(&[
        "-ngl",
        "99",
        "-fa",
        "on",
        "-fit",
        "off",
        "--no-warmup",
        "--load-mode",
        "mmap",
        "--prio",
        "2",
        "--prio-batch",
        "2",
    ]);
    push(&["--no-webui", "--metrics", "--offline"]);
    push(&[
        "-np",
        &p.parallel.to_string(),
        "--kv-unified",
        "-c",
        &p.total_ctx().to_string(),
    ]);
    if p.embedding || p.reranker {
        // Non-causal models need the whole input in one ubatch.
        let ub = p.ctx_per_slot.to_string();
        if p.reranker {
            push(&["--reranking", "--embeddings", "-b", &ub, "-ub", &ub]);
        } else {
            push(&["--embeddings", "-b", &ub, "-ub", &ub]);
        }
    } else {
        push(&[
            "--jinja",
            "-b",
            "2048",
            "-ub",
            "2048",
            "--cache-reuse",
            "256",
        ]);
        push(&["--cache-ram", &p.cache_ram_mib.to_string()]);
        // Keep slots resident for deterministic prefix-hash slot pinning and disk save/restore.
        // Large dense Hybrid SSM models (e.g. 27B Qwen3.5/3.8) have ~150 MiB recurrent states per
        // checkpoint, so use lighter checkpointing (4 checkpoints / 2048 min step) to eliminate
        // multi-turn memory copy stalls while keeping fast prefix reuse.
        let is_heavy_dense_ssm = p.hybrid_ssm && p.spec_type == "none" && model.size >= 14 * GIB;
        push(&[
            "--no-cache-idle-slots",
            "--ctx-checkpoints",
            if is_heavy_dense_ssm { "4" } else { "16" },
            "--checkpoint-min-step",
            if is_heavy_dense_ssm { "2048" } else { "1024" },
        ]);
        push(&["--spec-type", &p.spec_type]);
        if p.spec_type == "ngram-map-k4v" {
            // Draft up to 16 tokens only after 2 hits to avoid 48-token false-positive verification stalls.
            push(&[
                "--spec-ngram-map-k4v-size-m",
                "16",
                "--spec-ngram-map-k4v-min-hits",
                "2",
            ]);
        }
        if let Some(dp) = draft_path {
            push(&[
                "-md",
                &dp.to_string_lossy(),
                "-ngld",
                "99",
                "--spec-draft-n-max",
                "8",
                "--spec-draft-p-min",
                "0.4",
            ]);
        }
        if p.reasoning != "auto" {
            push(&["--reasoning", &p.reasoning]);
        }
        if let Some(dir) = slot_dir {
            push(&["--slot-save-path", &dir.to_string_lossy()]);
        }
    }
    if p.kv_type != "f16" {
        push(&["-ctk", &p.kv_type, "-ctv", &p.kv_type]);
    }
    if let Some(mm) = &model.projector {
        push(&["--mmproj", &mm.to_string_lossy(), "--mmproj-offload"]);
    }
    a.extend(ov.extra_args.iter().cloned());
    a
}

/// A Jinja chat template for models whose GGUF carries none (e.g. Ollama's gpt-oss blob keeps
/// its template in a separate Go-template layer). Returns (file name, template).
pub fn fallback_template(meta: &Metadata) -> Option<(&'static str, &'static str)> {
    if meta.has_chat_template() || meta.is_embedding() {
        return None;
    }
    match meta.architecture()? {
        "gpt-oss" => Some(("gpt-oss.jinja", include_str!("../templates/gpt-oss.jinja"))),
        _ => None,
    }
}

/// Default memory budget: 75% of RAM (Apple silicon shares it between CPU and GPU).
pub fn default_budget() -> u64 {
    total_memory().map(|m| m / 4 * 3).unwrap_or(16 * GIB)
}

pub fn total_memory() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let s = std::fs::read_to_string("/proc/meminfo").ok()?;
        let kb: u64 = s
            .lines()
            .find(|l| l.starts_with("MemTotal:"))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()?;
        Some(kb * 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::{
        build::{gguf, V},
        parse,
    };
    use crate::registry::Source;
    use std::io::Cursor;

    fn meta(arch: &str, extra: &[(&str, u32)]) -> Metadata {
        let keys: Vec<(String, u32)> = [
            ("context_length", 131072),
            ("block_count", 24),
            ("embedding_length", 2880),
            ("attention.head_count", 64),
            ("attention.head_count_kv", 8),
            ("attention.key_length", 64),
        ]
        .iter()
        .chain(extra)
        .map(|(k, v)| (format!("{arch}.{k}"), *v))
        .collect();
        let mut kvs = vec![("general.architecture", V::Str(arch))];
        kvs.extend(keys.iter().map(|(k, v)| (k.as_str(), V::U32(*v))));
        parse(&mut Cursor::new(gguf(&kvs))).unwrap()
    }

    fn model(size: u64) -> Model {
        Model {
            name: "gpt-oss:20b".into(),
            source: Source::Ollama,
            backend: crate::registry::BackendKind::LlamaCpp,
            path: Some("/m/blob".into()),
            remote_url: None,
            remote_api_key: None,
            projector: None,
            params: None,
            system: None,
            template: None,
            size,
            digest: String::new(),
            modified: None,
            unservable: None,
        }
    }

    #[test]
    fn fast_agent_defaults_on_a_big_machine() {
        let p = choose(
            &meta("gpt-oss", &[("expert_count", 32)]),
            &model(13 * GIB),
            &ModelOverride::default(),
            48 * GIB,
        );
        assert_eq!(
            (p.parallel, p.ctx_per_slot, p.kv_type.as_str()),
            (4, 16384, "q8_0")
        );
        assert_eq!(p.spec_type, "ngram-map-k4v");
        assert_eq!(p.reasoning, "off");
        assert!(p.notes.is_empty(), "{:?}", p.notes);
        let a = args(
            &model(13 * GIB),
            "gpt-oss:20b",
            &p,
            &ModelOverride::default(),
            None,
            None,
        )
        .join(" ");
        assert!(a.contains("-np 4 --kv-unified -c 65536"), "{a}");
        assert!(a.contains("--spec-type ngram-map-k4v"), "{a}");
        assert!(a.contains("-fit off --no-warmup"), "{a}");
        assert!(a.contains("-ctk q8_0 -ctv q8_0"), "{a}");
        assert!(a.contains("--reasoning off"), "{a}");
        assert!(a.contains("--checkpoint-min-step 1024"), "{a}");
    }

    #[test]
    fn dense_models_prefer_f16_kv_and_no_ngram_for_speed() {
        let p = choose(
            &meta("qwen2", &[("block_count", 48), ("context_length", 32768)]),
            &model(9 * GIB),
            &ModelOverride::default(),
            48 * GIB,
        );
        assert_eq!(p.kv_type, "f16");
        assert_eq!(p.spec_type, "none");
        assert_eq!(p.parallel, 4);
    }

    #[test]
    fn hybrid_ssm_kv_estimation_saves_memory() {
        let m = meta(
            "qwen35moe",
            &[
                ("block_count", 40),
                ("context_length", 262144),
                ("expert_count", 256),
                ("attention.head_count", 16),
                ("attention.head_count_kv", 2),
                ("attention.key_length", 256),
                ("attention.value_length", 256),
                ("full_attention_interval", 4),
                ("ssm.state_size", 128),
                ("ssm.inner_size", 4096),
                ("ssm.conv_kernel", 4),
            ],
        );
        assert!(m.is_hybrid_ssm());
        assert_eq!(m.attention_layers(), Some(10));
        let p = choose(&m, &model(21 * GIB), &ModelOverride::default(), 48 * GIB);
        // 21 GiB weights + ~1.0 GiB q8 KV (96k) + ~0.4 GiB SSM + 1.5 GiB overhead < 25 GiB!
        assert!(
            p.est_bytes < 26 * GIB,
            "est_bytes = {:.2} GiB",
            p.est_bytes as f64 / GIB as f64
        );
        assert_eq!(p.parallel, 4);
        assert_eq!(p.kv_type, "q8_0");
    }

    #[test]
    fn degrades_to_q4_then_slots_to_fit() {
        let p = choose(
            &meta("gpt-oss", &[]),
            &model(13 * GIB),
            &ModelOverride::default(),
            16 * GIB,
        );
        assert!(p.est_bytes <= 16 * GIB, "{p:?}");
        let tight = choose(
            &meta("gpt-oss", &[]),
            &model(13 * GIB),
            &ModelOverride::default(),
            15 * GIB,
        );
        assert!(
            tight.kv_type == "q4_0" || tight.parallel < 4 || tight.ctx_per_slot < 16384,
            "{tight:?}"
        );
        assert!(tight.est_bytes <= 15 * GIB, "{tight:?}");
    }

    #[test]
    fn overrides_win() {
        let ov = ModelOverride {
            parallel: Some(2),
            ctx_per_slot: Some(8192),
            spec_type: Some("none".into()),
            kv_type: Some("f16".into()),
            reasoning: Some("on".into()),
            draft_model: None,
            extra_args: vec!["--reasoning-effort".into(), "low".into()],
        };
        let p = choose(&meta("gpt-oss", &[]), &model(13 * GIB), &ov, 48 * GIB);
        assert_eq!(
            (
                p.parallel,
                p.ctx_per_slot,
                p.spec_type.as_str(),
                p.kv_type.as_str()
            ),
            (2, 8192, "none", "f16")
        );
        let a = args(&model(13 * GIB), "x", &p, &ov, None, None);
        assert_eq!(&a[a.len() - 2..], ["--reasoning-effort", "low"]);
        assert!(!a.contains(&"-ctk".to_string()));
    }

    #[test]
    fn mtp_enables_draft_mtp() {
        let p = choose(
            &meta("qwen35moe", &[("nextn_predict_layers", 1)]),
            &model(20 * GIB),
            &Default::default(),
            48 * GIB,
        );
        assert_eq!(p.spec_type, "draft-mtp");
    }

    #[test]
    fn gpt_oss_without_template_gets_harmony() {
        let (name, t) = fallback_template(&meta("gpt-oss", &[])).unwrap();
        assert_eq!(name, "gpt-oss.jinja");
        assert!(t.contains("<|start|>assistant"));
        assert!(fallback_template(&meta("llama", &[])).is_none());
    }

    #[test]
    fn small_model_context_respected() {
        let p = choose(
            &meta("llama", &[("context_length", 8192)]),
            &model(GIB),
            &Default::default(),
            48 * GIB,
        );
        assert_eq!(p.ctx_per_slot, 8192);
    }
}
