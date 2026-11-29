//! Minimal GGUF metadata reader (R3). Reads the header and key/value section only,
//! never the tensor data, so it is fast even on multi-GB files.

use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::Path;

pub const MAGIC: &[u8; 4] = b"GGUF";

/// A metadata value. Arrays are not kept in memory (tokenizer vocabularies are huge);
/// only their element count is recorded.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    U64(u64),
    I64(i64),
    F64(f64),
    Bool(bool),
    Str(String),
    Array { len: u64 },
}

impl Value {
    pub fn as_u64(&self) -> Option<u64> {
        match *self {
            Value::U64(v) => Some(v),
            Value::I64(v) if v >= 0 => Some(v as u64),
            Value::F64(v) if v >= 0.0 => Some(v as u64),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Metadata {
    pub version: u32,
    pub tensor_count: u64,
    pub kv: BTreeMap<String, Value>,
}

impl Metadata {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.kv.get(key)
    }
    pub fn architecture(&self) -> Option<&str> {
        self.get("general.architecture").and_then(Value::as_str)
    }
    /// `<arch>.<suffix>` as an integer.
    pub fn arch_u64(&self, suffix: &str) -> Option<u64> {
        let arch = self.architecture()?;
        self.get(&format!("{arch}.{suffix}"))
            .and_then(Value::as_u64)
    }
    pub fn context_length(&self) -> Option<u64> {
        self.arch_u64("context_length")
    }
    pub fn block_count(&self) -> Option<u64> {
        self.arch_u64("block_count")
    }
    pub fn expert_count(&self) -> Option<u64> {
        self.arch_u64("expert_count")
    }
    pub fn expert_used_count(&self) -> Option<u64> {
        self.arch_u64("expert_used_count")
    }
    /// Multi-token-prediction / NextN heads usable by `--spec-type draft-mtp`.
    pub fn mtp_layers(&self) -> u64 {
        self.arch_u64("nextn_predict_layers").unwrap_or(0)
    }
    pub fn has_chat_template(&self) -> bool {
        self.get("tokenizer.chat_template").is_some()
    }
    pub fn chat_template(&self) -> Option<&str> {
        self.get("tokenizer.chat_template").and_then(Value::as_str)
    }
    pub fn size_label(&self) -> Option<&str> {
        self.get("general.size_label").and_then(Value::as_str)
    }
    /// Full-attention layer interval for hybrid SSM/DeltaNet models (e.g. 4 for Qwen3.5: 1 in 4 layers).
    pub fn full_attention_interval(&self) -> Option<u64> {
        self.arch_u64("full_attention_interval")
    }
    /// True if the model has recurrent / SSM / DeltaNet layers alongside attention.
    pub fn is_hybrid_ssm(&self) -> bool {
        self.arch_u64("ssm.state_size").is_some()
            || self.full_attention_interval().is_some_and(|i| i > 1)
    }
    /// Number of transformer layers that actually allocate a KV cache.
    pub fn attention_layers(&self) -> Option<u64> {
        let layers = self.block_count()?;
        match self.full_attention_interval() {
            Some(iv) if iv > 1 => Some((layers / iv).max(1)),
            _ => Some(layers),
        }
    }
    /// Fixed per-slot recurrent state bytes for hybrid SSM/DeltaNet architectures.
    pub fn ssm_state_bytes_per_slot(&self) -> u64 {
        let Some(layers) = self.block_count() else {
            return 0;
        };
        let Some(state_size) = self.arch_u64("ssm.state_size") else {
            return 0;
        };
        let inner = self
            .arch_u64("ssm.inner_size")
            .or_else(|| self.arch_u64("embedding_length"))
            .unwrap_or(2048);
        let conv = self.arch_u64("ssm.conv_kernel").unwrap_or(4);
        let attn = self.attention_layers().unwrap_or(0);
        let ssm_layers = layers.saturating_sub(attn);
        // f32 recurrent state matrix + conv buffer per SSM layer
        ssm_layers * (inner * state_size * 4 + inner * conv * 4)
    }
    /// Whether this model/template supports reasoning/thinking tokens.
    pub fn supports_thinking(&self) -> bool {
        if let Some(tpl) = self.chat_template() {
            if tpl.contains("enable_thinking")
                || tpl.contains("<think>")
                || tpl.contains("reasoning_effort")
            {
                return true;
            }
        }
        matches!(
            self.architecture(),
            Some(
                "qwen3" | "qwen3moe" | "qwen35" | "qwen35moe" | "gemma4" | "gpt-oss" | "deepseek2"
            )
        )
    }
    /// Human-readable quantization level from `general.file_type` (for `/api/tags` and `/api/show`).
    pub fn quantization_label(&self) -> Option<&'static str> {
        let ft = self.get("general.file_type").and_then(Value::as_u64)?;
        Some(match ft {
            0 => "F32",
            1 => "F16",
            2 => "Q4_0",
            3 => "Q4_1",
            7 => "Q8_0",
            8 => "Q5_0",
            9 => "Q5_1",
            10 => "Q2_K",
            11 => "Q3_K_S",
            12 => "Q3_K_M",
            13 => "Q3_K_L",
            14 => "Q4_K_S",
            15 => "Q4_K_M",
            16 => "Q5_K_S",
            17 => "Q5_K_M",
            18 => "Q6_K",
            19 => "IQ2_XXS",
            20 => "IQ2_XS",
            21 => "Q2_K_S",
            22 => "IQ3_XS",
            23 => "IQ3_XXS",
            24 => "IQ1_S",
            25 => "IQ4_NL",
            26 => "IQ3_S",
            27 => "IQ3_M",
            28 => "IQ2_S",
            29 => "IQ2_M",
            30 => "IQ4_XS",
            31 => "IQ1_M",
            32 => "BF16",
            36 => "TQ1_0",
            37 => "TQ2_0",
            38 => "MXFP4",
            _ => "GGUF",
        })
    }
    /// Embedding-only models (BERT family, or a pooling type set).
    pub fn is_embedding(&self) -> bool {
        matches!(
            self.architecture(),
            Some(
                "bert"
                    | "nomic-bert"
                    | "nomic-bert-moe"
                    | "jina-bert-v2"
                    | "t5encoder"
                    | "modern-bert"
            )
        ) || self.arch_u64("pooling_type").is_some_and(|p| p > 0)
    }
    /// Cross-encoder reranker models (`pooling_type == 4` rank, or reranker name/architecture).
    pub fn is_reranker(&self) -> bool {
        if self.arch_u64("pooling_type") == Some(4) {
            return true;
        }
        self.name()
            .is_some_and(|n| n.to_ascii_lowercase().contains("rerank"))
    }
    /// Compact tokenizer compatibility fingerprint `(model, pre, vocab_len)` used to safely pair
    /// smaller local GGUF draft models with larger target models for speculative decoding (`-md`).
    pub fn tokenizer_signature(&self) -> Option<(String, String, u64)> {
        let tok_model = self
            .get("tokenizer.ggml.model")
            .and_then(Value::as_str)?
            .to_string();
        let tok_pre = self
            .get("tokenizer.ggml.pre")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let vocab_len = match self.get("tokenizer.ggml.tokens") {
            Some(Value::Array { len }) if *len > 0 => *len,
            _ => return None,
        };
        Some((tok_model, tok_pre, vocab_len))
    }
    /// Returns true if `self` (smaller model) can safely act as a speculative decoding draft model
    /// for `target` (same exact tokenizer vocabulary + compatible architecture family).
    pub fn is_draft_compatible_with(&self, target: &Metadata) -> bool {
        if self.is_embedding()
            || self.is_reranker()
            || target.is_embedding()
            || target.is_reranker()
        {
            return false;
        }
        let (Some(a), Some(b)) = (self.tokenizer_signature(), target.tokenizer_signature()) else {
            return false;
        };
        if a != b {
            return false;
        }
        // Require compatible base family (e.g. qwen2+qwen2, qwen35+qwen35moe, llama+llama).
        match (self.architecture(), target.architecture()) {
            (Some(da), Some(ta)) => da.trim_end_matches("moe") == ta.trim_end_matches("moe"),
            _ => false,
        }
    }
    /// Estimated f16 KV-cache bytes per token of context (hybrid SSM aware).
    pub fn kv_bytes_per_token(&self) -> Option<u64> {
        let layers = self.attention_layers()?;
        let heads = self.arch_u64("attention.head_count")?;
        let kv_heads = self.arch_u64("attention.head_count_kv").unwrap_or(heads);
        let embd = self.arch_u64("embedding_length")?;
        let k_dim = self
            .arch_u64("attention.key_length")
            .unwrap_or(embd / heads.max(1));
        let v_dim = self.arch_u64("attention.value_length").unwrap_or(k_dim);
        Some(layers * kv_heads * (k_dim + v_dim) * 2)
    }
    /// True if head dimensions are multiples of 32 (required by ggml q8_0/q4_0 KV cache blocks).
    pub fn supports_quantized_kv(&self) -> bool {
        let Some(heads) = self.arch_u64("attention.head_count").filter(|&h| h > 0) else {
            return false;
        };
        let Some(embd) = self.arch_u64("embedding_length") else {
            return false;
        };
        let k_dim = self
            .arch_u64("attention.key_length")
            .unwrap_or(embd / heads);
        let v_dim = self.arch_u64("attention.value_length").unwrap_or(k_dim);
        k_dim >= 32 && k_dim.is_multiple_of(32) && v_dim >= 32 && v_dim.is_multiple_of(32)
    }
    pub fn name(&self) -> Option<&str> {
        self.get("general.name").and_then(Value::as_str)
    }
}

/// True if the file starts with the GGUF magic.
pub fn is_gguf(path: &Path) -> bool {
    let mut buf = [0u8; 4];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok()
        && &buf == MAGIC
}

pub fn read_metadata(path: &Path) -> Result<Metadata> {
    let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut r = BufReader::with_capacity(1 << 16, f);
    parse(&mut r).with_context(|| format!("parse GGUF header of {}", path.display()))
}

pub fn parse<R: Read + Seek>(r: &mut R) -> Result<Metadata> {
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        bail!("not a GGUF file");
    }
    let version = read_u32(r)?;
    if !(1..=3).contains(&version) {
        bail!("unsupported GGUF version {version}");
    }
    let (tensor_count, kv_count) = if version == 1 {
        (read_u32(r)? as u64, read_u32(r)? as u64)
    } else {
        (read_u64(r)?, read_u64(r)?)
    };
    if kv_count > 1_000_000 {
        bail!("implausible metadata count {kv_count}");
    }
    let mut kv = BTreeMap::new();
    for _ in 0..kv_count {
        let key = read_string(r, version)?;
        let ty = read_u32(r)?;
        let value = read_value(r, ty, version)?;
        kv.insert(key, value);
    }
    Ok(Metadata {
        version,
        tensor_count,
        kv,
    })
}

fn read_value<R: Read + Seek>(r: &mut R, ty: u32, version: u32) -> Result<Value> {
    Ok(match ty {
        0 => Value::U64(read_n::<1, _>(r)?[0] as u64),
        1 => Value::I64(read_n::<1, _>(r)?[0] as i8 as i64),
        2 => Value::U64(u16::from_le_bytes(read_n(r)?) as u64),
        3 => Value::I64(i16::from_le_bytes(read_n(r)?) as i64),
        4 => Value::U64(read_u32(r)? as u64),
        5 => Value::I64(i32::from_le_bytes(read_n(r)?) as i64),
        6 => Value::F64(f32::from_le_bytes(read_n(r)?) as f64),
        7 => Value::Bool(read_n::<1, _>(r)?[0] != 0),
        8 => Value::Str(read_string(r, version)?),
        9 => {
            let elem = read_u32(r)?;
            let len = read_len(r, version)?;
            skip_array(r, elem, len, version)?;
            Value::Array { len }
        }
        10 => Value::U64(read_u64(r)?),
        11 => Value::I64(i64::from_le_bytes(read_n(r)?)),
        12 => Value::F64(f64::from_le_bytes(read_n(r)?)),
        _ => bail!("unknown GGUF value type {ty}"),
    })
}

fn skip_array<R: Read + Seek>(r: &mut R, elem: u32, len: u64, version: u32) -> Result<()> {
    let fixed = match elem {
        0 | 1 | 7 => Some(1),
        2 | 3 => Some(2),
        4..=6 => Some(4),
        10..=12 => Some(8),
        _ => None,
    };
    if let Some(sz) = fixed {
        r.seek_relative((len * sz) as i64)?;
        return Ok(());
    }
    for _ in 0..len {
        match elem {
            8 => {
                let n = read_len(r, version)?;
                r.seek_relative(n as i64)?;
            }
            9 => {
                let inner = read_u32(r)?;
                let n = read_len(r, version)?;
                skip_array(r, inner, n, version)?;
            }
            _ => bail!("unknown GGUF array element type {elem}"),
        }
    }
    Ok(())
}

fn read_n<const N: usize, R: Read>(r: &mut R) -> Result<[u8; N]> {
    let mut b = [0u8; N];
    r.read_exact(&mut b)?;
    Ok(b)
}
fn read_u32<R: Read>(r: &mut R) -> Result<u32> {
    Ok(u32::from_le_bytes(read_n(r)?))
}
fn read_u64<R: Read>(r: &mut R) -> Result<u64> {
    Ok(u64::from_le_bytes(read_n(r)?))
}
fn read_len<R: Read>(r: &mut R, version: u32) -> Result<u64> {
    if version == 1 {
        Ok(read_u32(r)? as u64)
    } else {
        read_u64(r)
    }
}
fn read_string<R: Read>(r: &mut R, version: u32) -> Result<String> {
    let n = read_len(r, version)?;
    if n > 64 << 20 {
        bail!("string too long ({n} bytes)");
    }
    let mut b = vec![0u8; n as usize];
    r.read_exact(&mut b)?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}

/// Test helper: build a GGUF v3 header from key/value pairs.
#[cfg(test)]
pub(crate) mod build {
    pub enum V<'a> {
        U32(u32),
        Str(&'a str),
        StrArray(&'a [&'a str]),
        F32Array(&'a [f32]),
    }
    fn s(out: &mut Vec<u8>, x: &str) {
        out.extend((x.len() as u64).to_le_bytes());
        out.extend(x.as_bytes());
    }
    pub fn gguf(kvs: &[(&str, V)]) -> Vec<u8> {
        let mut o = b"GGUF".to_vec();
        o.extend(3u32.to_le_bytes());
        o.extend(0u64.to_le_bytes());
        o.extend((kvs.len() as u64).to_le_bytes());
        for (k, v) in kvs {
            s(&mut o, k);
            match v {
                V::U32(x) => {
                    o.extend(4u32.to_le_bytes());
                    o.extend(x.to_le_bytes());
                }
                V::Str(x) => {
                    o.extend(8u32.to_le_bytes());
                    s(&mut o, x);
                }
                V::StrArray(xs) => {
                    o.extend(9u32.to_le_bytes());
                    o.extend(8u32.to_le_bytes());
                    o.extend((xs.len() as u64).to_le_bytes());
                    for x in *xs {
                        s(&mut o, x);
                    }
                }
                V::F32Array(xs) => {
                    o.extend(9u32.to_le_bytes());
                    o.extend(6u32.to_le_bytes());
                    o.extend((xs.len() as u64).to_le_bytes());
                    for x in *xs {
                        o.extend(x.to_le_bytes());
                    }
                }
            }
        }
        o
    }
}

#[cfg(test)]
mod tests {
    use super::build::{gguf, V};
    use super::*;
    use std::io::Cursor;

    fn sample() -> Vec<u8> {
        gguf(&[
            ("general.architecture", V::Str("qwen3moe")),
            ("general.name", V::Str("Test Model")),
            (
                "tokenizer.ggml.tokens",
                V::StrArray(&["a", "bb", "<|im_start|>"]),
            ),
            ("tokenizer.ggml.scores", V::F32Array(&[0.1, 0.2, 0.3])),
            ("qwen3moe.context_length", V::U32(40960)),
            ("qwen3moe.block_count", V::U32(48)),
            ("qwen3moe.embedding_length", V::U32(2048)),
            ("qwen3moe.attention.head_count", V::U32(32)),
            ("qwen3moe.attention.head_count_kv", V::U32(4)),
            ("qwen3moe.attention.key_length", V::U32(128)),
            ("qwen3moe.expert_count", V::U32(128)),
            ("qwen3moe.expert_used_count", V::U32(8)),
            ("qwen3moe.nextn_predict_layers", V::U32(1)),
            ("tokenizer.chat_template", V::Str("{{ messages }}")),
        ])
    }

    #[test]
    fn parses_metadata_and_skips_arrays() {
        let m = parse(&mut Cursor::new(sample())).unwrap();
        assert_eq!(m.version, 3);
        assert_eq!(m.architecture(), Some("qwen3moe"));
        assert_eq!(m.name(), Some("Test Model"));
        assert_eq!(
            m.get("tokenizer.ggml.tokens"),
            Some(&Value::Array { len: 3 })
        );
        assert_eq!(
            m.get("tokenizer.ggml.scores"),
            Some(&Value::Array { len: 3 })
        );
        assert_eq!(m.context_length(), Some(40960));
        assert_eq!(m.expert_count(), Some(128));
        assert_eq!(m.expert_used_count(), Some(8));
        assert_eq!(m.mtp_layers(), 1);
        assert!(m.has_chat_template());
        assert!(!m.is_embedding());
        // 48 layers * 4 kv heads * (128 + 128) dims * 2 bytes
        assert_eq!(m.kv_bytes_per_token(), Some(48 * 4 * 256 * 2));
    }

    #[test]
    fn rejects_non_gguf() {
        assert!(parse(&mut Cursor::new(b"PK\x03\x04rest".to_vec())).is_err());
    }

    #[test]
    fn rejects_truncated() {
        let mut b = sample();
        b.truncate(b.len() - 5);
        assert!(parse(&mut Cursor::new(b)).is_err());
    }

    #[test]
    fn embedding_detection() {
        let b = gguf(&[("general.architecture", V::Str("nomic-bert"))]);
        assert!(parse(&mut Cursor::new(b)).unwrap().is_embedding());
    }

    #[test]
    fn draft_compatibility_checks_tokenizer_and_family() {
        let target = parse(&mut Cursor::new(gguf(&[
            ("general.architecture", V::Str("qwen35moe")),
            ("tokenizer.ggml.model", V::Str("gpt2")),
            ("tokenizer.ggml.pre", V::Str("qwen2")),
            ("tokenizer.ggml.tokens", V::StrArray(&["a", "b", "c"])),
        ])))
        .unwrap();
        let good_draft = parse(&mut Cursor::new(gguf(&[
            ("general.architecture", V::Str("qwen35")),
            ("tokenizer.ggml.model", V::Str("gpt2")),
            ("tokenizer.ggml.pre", V::Str("qwen2")),
            ("tokenizer.ggml.tokens", V::StrArray(&["a", "b", "c"])),
        ])))
        .unwrap();
        let wrong_vocab = parse(&mut Cursor::new(gguf(&[
            ("general.architecture", V::Str("qwen35")),
            ("tokenizer.ggml.model", V::Str("gpt2")),
            ("tokenizer.ggml.pre", V::Str("qwen2")),
            ("tokenizer.ggml.tokens", V::StrArray(&["a", "b"])),
        ])))
        .unwrap();
        let wrong_arch = parse(&mut Cursor::new(gguf(&[
            ("general.architecture", V::Str("llama")),
            ("tokenizer.ggml.model", V::Str("gpt2")),
            ("tokenizer.ggml.pre", V::Str("qwen2")),
            ("tokenizer.ggml.tokens", V::StrArray(&["a", "b", "c"])),
        ])))
        .unwrap();
        assert!(good_draft.is_draft_compatible_with(&target));
        assert!(!wrong_vocab.is_draft_compatible_with(&target));
        assert!(!wrong_arch.is_draft_compatible_with(&target));
    }
}
