//! Model discovery (R1, R2, R4): Ollama's store, extra GGUF folders and the Hugging Face cache.

use crate::gguf;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const MT_MODEL: &str = "application/vnd.ollama.image.model";
const MT_PROJECTOR: &str = "application/vnd.ollama.image.projector";
const MT_TENSOR: &str = "application/vnd.ollama.image.tensor";
const MT_PARAMS: &str = "application/vnd.ollama.image.params";
const MT_SYSTEM: &str = "application/vnd.ollama.image.system";
const MT_TEMPLATE: &str = "application/vnd.ollama.image.template";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Ollama,
    Folder,
    HuggingFace,
    Remote,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    #[default]
    LlamaCpp,
    /// Ollama per-tensor MLX/safetensors model served via Ollama's native Apple Silicon MLX runtime.
    OllamaMlx,
    /// Hugging Face MLX directory served via `mlx_lm.server`.
    MlxLm,
    /// Remote OpenAI-compatible Kiln/vLLM/Ollama worker configured under `[remotes]` in `kiln.toml`.
    Remote,
}

#[derive(Debug, Clone, Serialize)]
pub struct Model {
    /// Name clients use: `gpt-oss:20b`, `user/model:tag`, or `hf:org/repo/file.gguf`.
    pub name: String,
    pub source: Source,
    /// Which serving engine powers this model (`llama_cpp`, `ollama_mlx`, `mlx_lm`, or `remote`).
    pub backend: BackendKind,
    /// Path to the GGUF (first shard for split files) or HF MLX snapshot directory.
    pub path: Option<PathBuf>,
    /// Optional remote OpenAI base URL (for `BackendKind::Remote`).
    pub remote_url: Option<String>,
    /// Optional remote bearer API key (never serialized to HTTP responses).
    #[serde(skip_serializing)]
    pub remote_api_key: Option<String>,
    /// Vision projector (Ollama `image.projector` layer), passed as `--mmproj`.
    pub projector: Option<PathBuf>,
    /// Ollama `params` layer (default options such as stop, temperature), if any.
    pub params: Option<PathBuf>,
    pub system: Option<PathBuf>,
    pub template: Option<PathBuf>,
    pub size: u64,
    /// Ollama manifest digest, or empty.
    pub digest: String,
    pub modified: Option<std::time::SystemTime>,
    /// Why kiln cannot serve this model (missing blob, corrupt file, ...).
    pub unservable: Option<String>,
}

impl Model {
    pub fn servable(&self) -> bool {
        if self.unservable.is_some() {
            return false;
        }
        match self.backend {
            BackendKind::LlamaCpp | BackendKind::MlxLm => self.path.is_some(),
            BackendKind::OllamaMlx => true,
            BackendKind::Remote => self.remote_url.is_some(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Registry {
    pub models: BTreeMap<String, Model>,
}

#[derive(Debug, Clone)]
pub struct Roots {
    pub ollama: Option<PathBuf>,
    pub folders: Vec<PathBuf>,
    pub hf_cache: Option<PathBuf>,
}

impl Roots {
    pub fn default_for_home(home: &Path) -> Self {
        let ollama = std::env::var_os("OLLAMA_MODELS")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".ollama/models"));
        let hf = std::env::var_os("HF_HUB_CACHE")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HF_HOME").map(|h| PathBuf::from(h).join("hub")))
            .unwrap_or_else(|| home.join(".cache/huggingface/hub"));
        Roots {
            ollama: Some(ollama),
            folders: vec![],
            hf_cache: Some(hf),
        }
    }
}

impl Registry {
    pub fn scan(roots: &Roots) -> Registry {
        let mut models = BTreeMap::new();
        if let Some(root) = &roots.ollama {
            for m in scan_ollama(root) {
                models.insert(m.name.clone(), m);
            }
        }
        for dir in &roots.folders {
            for m in scan_gguf_dir(dir, Source::Folder, |p| file_model_name(dir, p)) {
                models.entry(m.name.clone()).or_insert(m);
            }
        }
        if let Some(hf) = &roots.hf_cache {
            for m in scan_hf(hf) {
                models.entry(m.name.clone()).or_insert(m);
            }
        }
        Registry { models }
    }

    /// Resolve a client-supplied name: exact, then `:latest`, then a unique `name:*` prefix match.
    pub fn resolve(&self, name: &str) -> Option<&Model> {
        let name = name.trim();
        if let Some(m) = self.models.get(name) {
            return Some(m);
        }
        if !name.contains(':') {
            if let Some(m) = self.models.get(&format!("{name}:latest")) {
                return Some(m);
            }
            let prefix = format!("{name}:");
            let mut hits = self.models.values().filter(|m| m.name.starts_with(&prefix));
            if let (Some(m), None) = (hits.next(), hits.next()) {
                return Some(m);
            }
        }
        // Allow a fully qualified Ollama name, e.g. registry.ollama.ai/library/gpt-oss:20b.
        let short = name
            .strip_prefix("registry.ollama.ai/")
            .map(|s| s.strip_prefix("library/").unwrap_or(s));
        short.filter(|s| *s != name).and_then(|s| self.resolve(s))
    }
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(default)]
    layers: Vec<Layer>,
    #[serde(default)]
    format: Option<String>,
}

#[derive(Deserialize)]
struct Layer {
    #[serde(rename = "mediaType")]
    media_type: String,
    digest: String,
    #[serde(default)]
    size: u64,
}

fn blob_path(root: &Path, digest: &str) -> PathBuf {
    root.join("blobs").join(digest.replace(':', "-"))
}

/// Ollama model name from a manifest path relative to `manifests/`: host/namespace/model/tag.
pub fn ollama_name(rel: &Path) -> Option<String> {
    let parts: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
    let [host, ns, model, tag] = parts.as_slice() else {
        return None;
    };
    Some(match (*host, *ns) {
        ("registry.ollama.ai", "library") => format!("{model}:{tag}"),
        ("registry.ollama.ai", ns) => format!("{ns}/{model}:{tag}"),
        (host, ns) => format!("{host}/{ns}/{model}:{tag}"),
    })
}

pub fn scan_ollama(root: &Path) -> Vec<Model> {
    let manifests = root.join("manifests");
    let mut out = vec![];
    for path in walk(&manifests, 4) {
        let Ok(rel) = path.strip_prefix(&manifests) else {
            continue;
        };
        let Some(name) = ollama_name(rel) else {
            continue;
        };
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let modified = fs::metadata(&path).and_then(|m| m.modified()).ok();
        let digest = sha256_hex(text.as_bytes());
        match serde_json::from_str::<Manifest>(&text) {
            Ok(man) => out.push(from_manifest(root, name, man, digest, modified)),
            Err(e) => out.push(Model {
                unservable: Some(format!("unreadable manifest: {e}")),
                ..empty(name, Source::Ollama, digest, modified)
            }),
        }
    }
    out
}

fn empty(
    name: String,
    source: Source,
    digest: String,
    modified: Option<std::time::SystemTime>,
) -> Model {
    Model {
        name,
        source,
        backend: BackendKind::LlamaCpp,
        path: None,
        remote_url: None,
        remote_api_key: None,
        projector: None,
        params: None,
        system: None,
        template: None,
        size: 0,
        digest,
        modified,
        unservable: None,
    }
}

fn from_manifest(
    root: &Path,
    name: String,
    man: Manifest,
    digest: String,
    modified: Option<std::time::SystemTime>,
) -> Model {
    let mut m = empty(name, Source::Ollama, digest, modified);
    let find = |mt: &str| man.layers.iter().find(|l| l.media_type == mt);
    let existing = |l: &Layer| Some(blob_path(root, &l.digest)).filter(|p| p.exists());
    m.size = man.layers.iter().map(|l| l.size).sum();
    m.projector = find(MT_PROJECTOR).and_then(existing);
    m.params = find(MT_PARAMS).and_then(existing);
    m.system = find(MT_SYSTEM).and_then(existing);
    m.template = find(MT_TEMPLATE).and_then(existing);
    match find(MT_MODEL) {
        Some(layer) => {
            let p = blob_path(root, &layer.digest);
            if !p.exists() {
                m.unservable = Some(format!("model blob {} is missing", layer.digest));
            } else if !gguf::is_gguf(&p) {
                m.unservable = Some("model blob is not GGUF".into());
            } else {
                m.path = Some(p);
            }
        }
        None => {
            let fmt = man.format.as_deref().unwrap_or("");
            if man.layers.iter().any(|l| l.media_type == MT_TENSOR) {
                // Ollama native Apple Silicon MLX / per-tensor safetensors model!
                // Kiln serves it seamlessly through the local Ollama MLX runtime (:11434).
                m.backend = BackendKind::OllamaMlx;
            } else if !fmt.is_empty() && fmt != "gguf" {
                m.unservable = Some(format!("format {fmt} is not GGUF"));
            } else {
                m.unservable = Some("manifest has no model layer".into());
            }
        }
    }
    m
}

/// `.gguf` files in a folder tree. Split models are listed once, by their first shard.
fn scan_gguf_dir(dir: &Path, source: Source, name_of: impl Fn(&Path) -> String) -> Vec<Model> {
    let mut out = vec![];
    for p in walk(dir, 8) {
        let Some(fname) = p.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        if !fname.to_ascii_lowercase().ends_with(".gguf") {
            continue;
        }
        let shard = split_shard(fname);
        if matches!(shard, Some((n, _)) if n != 1) {
            continue;
        }
        if fname.contains("mmproj") {
            continue; // vision projectors are not models
        }
        let meta = fs::metadata(&p).ok();
        let mut size = meta.as_ref().map_or(0, |m| m.len());
        if let Some((_, total)) = shard {
            size = (1..=total)
                .filter_map(|i| {
                    let f = fname.replace(
                        &format!("-00001-of-{total:05}"),
                        &format!("-{i:05}-of-{total:05}"),
                    );
                    fs::metadata(p.with_file_name(f)).ok().map(|m| m.len())
                })
                .sum();
        }
        let mut m = empty(
            name_of(&p),
            source.clone(),
            String::new(),
            meta.and_then(|m| m.modified().ok()),
        );
        m.size = size;
        m.projector = find_mmproj(&p);
        if gguf::is_gguf(&p) {
            m.path = Some(p);
        } else {
            m.unservable = Some("file does not start with the GGUF magic".into());
        }
        out.push(m);
    }
    out
}

/// A sibling `*mmproj*.gguf` next to a model file.
fn find_mmproj(model: &Path) -> Option<PathBuf> {
    let dir = model.parent()?;
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|f| f.to_str())
                .is_some_and(|f| f.contains("mmproj") && f.ends_with(".gguf"))
        })
}

/// `name-00001-of-00003.gguf` -> Some((1, 3)).
pub fn split_shard(fname: &str) -> Option<(u32, u32)> {
    let stem = fname
        .strip_suffix(".gguf")
        .or_else(|| fname.strip_suffix(".GGUF"))?;
    let (rest, total) = stem.rsplit_once("-of-")?;
    let (_, idx) = rest.rsplit_once('-')?;
    if idx.len() != 5 || total.len() != 5 {
        return None;
    }
    Some((idx.parse().ok()?, total.parse().ok()?))
}

fn file_model_name(dir: &Path, p: &Path) -> String {
    let rel = p
        .strip_prefix(dir)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/");
    let stem = rel.strip_suffix(".gguf").unwrap_or(&rel);
    let stem = match split_shard(&format!("{stem}.gguf")) {
        Some((_, total)) => stem
            .trim_end_matches(&format!("-00001-of-{total:05}"))
            .to_string(),
        None => stem.to_string(),
    };
    format!("file:{stem}")
}

/// Hugging Face hub cache: models--org--repo/snapshots/<rev>/**.gguf, newest snapshot only.
fn scan_hf(hub: &Path) -> Vec<Model> {
    let mut out = vec![];
    let Ok(entries) = fs::read_dir(hub) else {
        return out;
    };
    for e in entries.flatten() {
        let dname = e.file_name().to_string_lossy().into_owned();
        let Some(repo) = dname.strip_prefix("models--") else {
            continue;
        };
        let repo = repo.replacen("--", "/", 1);
        let snaps = e.path().join("snapshots");
        let newest = fs::read_dir(&snaps)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .max_by_key(|s| s.metadata().and_then(|m| m.modified()).ok());
        let Some(snap) = newest else { continue };
        let snap = snap.path();
        let ggufs = scan_gguf_dir(&snap, Source::HuggingFace, |p| {
            let base = file_model_name(&snap, p);
            format!("hf:{repo}/{}", base.trim_start_matches("file:"))
        });
        if !ggufs.is_empty() {
            out.extend(ggufs);
        } else if let Some(mlx) = scan_hf_mlx_dir(&snap, &repo) {
            out.push(mlx);
        }
    }
    out
}

/// Detect a Hugging Face MLX safetensors snapshot directory (`config.json` + `*.safetensors` + MLX marker).
fn scan_hf_mlx_dir(snap: &Path, repo: &str) -> Option<Model> {
    let cfg_path = snap.join("config.json");
    if !cfg_path.is_file() {
        return None;
    }
    let repo_lower = repo.to_ascii_lowercase();
    let cfg_text = fs::read_to_string(&cfg_path).ok()?;
    let is_mlx = repo_lower.contains("mlx")
        || cfg_text.contains("\"quantization\"")
        || cfg_text.contains("mlx");
    if !is_mlx {
        return None;
    }
    let mut size = 0u64;
    let mut has_weights = false;
    for ent in fs::read_dir(snap).ok()?.flatten() {
        let p = ent.path();
        if p.extension().and_then(|x| x.to_str()) == Some("safetensors") {
            has_weights = true;
            if let Ok(md) = fs::metadata(&p) {
                size += md.len();
            }
        }
    }
    if !has_weights {
        return None;
    }
    let modified = fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
    let mut m = empty(
        format!("mlx:{repo}"),
        Source::HuggingFace,
        String::new(),
        modified,
    );
    m.backend = BackendKind::MlxLm;
    m.path = Some(snap.to_path_buf());
    m.size = size;
    Some(m)
}

/// Files under `dir`, at most `depth` levels deep, following symlinks (HF snapshots are symlinks).
fn walk(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut out = vec![];
    let Ok(rd) = fs::read_dir(dir) else {
        return out;
    };
    let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.file_name()
            .is_some_and(|f| f.to_string_lossy().starts_with('.'))
        {
            continue;
        }
        if p.is_dir() {
            if depth > 1 {
                out.extend(walk(&p, depth - 1));
            }
        } else if p.is_file() {
            out.push(p);
        }
    }
    out
}

/// Small dependency-free SHA-256 (manifest digests, as Ollama reports in /api/tags).
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bitlen = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend(bitlen.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            let b = i * 4;
            *slot = u32::from_be_bytes([chunk[b], chunk[b + 1], chunk[b + 2], chunk[b + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [
                t1.wrapping_add(t2),
                v[0],
                v[1],
                v[2],
                v[3].wrapping_add(t1),
                v[4],
                v[5],
                v[6],
            ];
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(v[i]);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::build::{gguf, V};

    fn write(p: &Path, data: &[u8]) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }

    fn manifest(layers: &[(&str, &str, u64)]) -> String {
        let ls: Vec<_> = layers
            .iter()
            .map(|(mt, d, s)| serde_json::json!({"mediaType": mt, "digest": d, "size": s}))
            .collect();
        serde_json::json!({"schemaVersion": 2, "layers": ls}).to_string()
    }

    fn store() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        let model = gguf(&[("general.architecture", V::Str("gpt-oss"))]);
        write(&r.join("blobs/sha256-aaa"), &model);
        write(&r.join("blobs/sha256-ppp"), br#"{"stop":["<|end|>"]}"#);
        write(
            &r.join("manifests/registry.ollama.ai/library/gpt-oss/20b"),
            manifest(&[(MT_MODEL, "sha256:aaa", 100), (MT_PARAMS, "sha256:ppp", 20)]).as_bytes(),
        );
        write(
            &r.join("manifests/registry.ollama.ai/library/gemma4/26b-mlx"),
            manifest(&[(MT_TENSOR, "sha256:t1", 5), (MT_TENSOR, "sha256:t2", 5)]).as_bytes(),
        );
        write(
            &r.join("manifests/registry.ollama.ai/library/broken/latest"),
            manifest(&[(MT_MODEL, "sha256:missing", 1)]).as_bytes(),
        );
        write(&r.join("blobs/sha256-zzz"), b"PK\x03\x04 not gguf");
        write(
            &r.join("manifests/registry.ollama.ai/someone/zipped/latest"),
            manifest(&[(MT_MODEL, "sha256:zzz", 1)]).as_bytes(),
        );
        write(
            &r.join("manifests/hf.co/org/repo/Q4_K_M"),
            manifest(&[(MT_MODEL, "sha256:aaa", 100)]).as_bytes(),
        );
        t
    }

    #[test]
    fn names() {
        assert_eq!(
            ollama_name(Path::new("registry.ollama.ai/library/gpt-oss/20b")).unwrap(),
            "gpt-oss:20b"
        );
        assert_eq!(
            ollama_name(Path::new("registry.ollama.ai/user/m/latest")).unwrap(),
            "user/m:latest"
        );
        assert_eq!(
            ollama_name(Path::new("hf.co/org/repo/Q4_K_M")).unwrap(),
            "hf.co/org/repo:Q4_K_M"
        );
        assert!(ollama_name(Path::new("too/short")).is_none());
    }

    #[test]
    fn scans_ollama_store() {
        let t = store();
        let reg = Registry::scan(&Roots {
            ollama: Some(t.path().into()),
            folders: vec![],
            hf_cache: None,
        });
        let g = &reg.models["gpt-oss:20b"];
        assert!(g.servable(), "{:?}", g.unservable);
        assert_eq!(
            g.path.as_deref(),
            Some(t.path().join("blobs/sha256-aaa").as_path())
        );
        assert!(g.params.is_some());
        assert_eq!(g.size, 120);

        let mlx = &reg.models["gemma4:26b-mlx"];
        assert!(mlx.servable());
        assert_eq!(mlx.backend, BackendKind::OllamaMlx);
        assert!(reg.models["broken:latest"]
            .unservable
            .as_ref()
            .unwrap()
            .contains("missing"));
        assert!(reg.models["someone/zipped:latest"]
            .unservable
            .as_ref()
            .unwrap()
            .contains("not GGUF"));
        assert!(reg.models["hf.co/org/repo:Q4_K_M"].servable());
    }

    #[test]
    fn resolves_names() {
        let t = store();
        let reg = Registry::scan(&Roots {
            ollama: Some(t.path().into()),
            folders: vec![],
            hf_cache: None,
        });
        assert_eq!(reg.resolve("gpt-oss:20b").unwrap().name, "gpt-oss:20b");
        assert_eq!(reg.resolve("gpt-oss").unwrap().name, "gpt-oss:20b"); // unique tag
        assert_eq!(reg.resolve("broken").unwrap().name, "broken:latest");
        assert_eq!(
            reg.resolve("registry.ollama.ai/library/gpt-oss:20b")
                .unwrap()
                .name,
            "gpt-oss:20b"
        );
        assert!(reg.resolve("nope").is_none());
    }

    #[test]
    fn scans_folders_and_splits() {
        let t = tempfile::tempdir().unwrap();
        let g = gguf(&[("general.architecture", V::Str("llama"))]);
        write(&t.path().join("a/tiny.gguf"), &g);
        write(&t.path().join("big-00001-of-00002.gguf"), &g);
        write(&t.path().join("big-00002-of-00002.gguf"), b"second shard");
        write(&t.path().join("a/mmproj-tiny.gguf"), &g);
        let reg = Registry::scan(&Roots {
            ollama: None,
            folders: vec![t.path().into()],
            hf_cache: None,
        });
        let names: Vec<_> = reg.models.keys().cloned().collect();
        assert_eq!(names, vec!["file:a/tiny", "file:big"]);
        assert!(reg.models["file:a/tiny"].projector.is_some());
        assert_eq!(reg.models["file:big"].size, g.len() as u64 + 12);
    }

    #[test]
    fn scans_hf_cache() {
        let t = tempfile::tempdir().unwrap();
        let g = gguf(&[("general.architecture", V::Str("qwen3"))]);
        write(
            &t.path()
                .join("models--Qwen--Qwen3-0.6B-GGUF/snapshots/abc/Qwen3-0.6B-Q8_0.gguf"),
            &g,
        );
        let reg = Registry::scan(&Roots {
            ollama: None,
            folders: vec![],
            hf_cache: Some(t.path().into()),
        });
        assert!(reg.models["hf:Qwen/Qwen3-0.6B-GGUF/Qwen3-0.6B-Q8_0"].servable());
    }

    #[test]
    fn shards() {
        assert_eq!(split_shard("m-00001-of-00003.gguf"), Some((1, 3)));
        assert_eq!(split_shard("m-00002-of-00003.gguf"), Some((2, 3)));
        assert_eq!(split_shard("m-Q4_K_M.gguf"), None);
    }

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
