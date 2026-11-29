//! Smart Model Router & Custom Alias Resolver.
//!
//! Supports:
//! - Custom user `[aliases]` in `kiln.toml` (e.g. `gpt-4o = "ornith:35b"`), so clients hardcoded
//!   to OpenAI/Anthropic model IDs work seamlessly against local GGUF models.
//! - Built-in smart virtual models:
//!   - `"fast"`  — smallest fast servable chat model (1–6 GB preferred)
//!   - `"smart"` — configured `default_model`, else best MoE / largest chat model within budget
//!   - `"code"`  — best coding-oriented servable model (fallback `"smart"`)
//!   - `"embed"` — best servable embedding model
//!   - `"auto"`  — dynamically routes simple/short prompts to `"fast"` and complex, tool-using,
//!     coding, reasoning, or long-context prompts to `"smart"`.

use crate::config::Config;
use crate::gguf;
use crate::registry::{Model, Registry};
use serde_json::Value;

pub const VIRTUAL_TIERS: &[&str] = &["auto", "fast", "smart", "code", "embed"];

#[derive(Debug, Clone)]
pub struct RouteMatch {
    pub model: Model,
    pub requested: String,
    pub routed_via: Option<String>,
}

/// Inspect a chat/responses JSON request and decide whether it needs the `"smart"` tier
/// or can be answered much faster by the `"fast"` tier.
pub fn request_needs_smart(req: &Value) -> bool {
    // Tools, structured JSON schema, or explicit reasoning always prefer the smart model.
    if req
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return true;
    }
    if req.get("response_format").is_some()
        || req.get("reasoning_effort").is_some()
        || req.get("reasoning").is_some()
        || req.get("think").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }

    let mut total_chars = 0usize;
    let mut msg_count = 0usize;
    let mut has_code_or_complex = false;

    let scan_text = |s: &str, total: &mut usize, complex: &mut bool| {
        *total += s.len();
        if s.contains("```") || s.contains("fn ") || s.contains("def ") || s.contains("class ") {
            *complex = true;
        }
        let lower = s.to_ascii_lowercase();
        for kw in [
            "architect",
            "refactor",
            "benchmark",
            "algorithm",
            "prove ",
            "debug",
            "security audit",
            "sql",
            "step by step",
            "analyze",
            "implement",
        ] {
            if lower.contains(kw) {
                *complex = true;
                break;
            }
        }
    };

    if let Some(inst) = req.get("instructions").and_then(Value::as_str) {
        scan_text(inst, &mut total_chars, &mut has_code_or_complex);
    }
    if let Some(sys) = req.get("system").and_then(Value::as_str) {
        scan_text(sys, &mut total_chars, &mut has_code_or_complex);
    }
    if let Some(prompt) = req.get("prompt").and_then(Value::as_str) {
        scan_text(prompt, &mut total_chars, &mut has_code_or_complex);
    }
    if let Some(input) = req.get("input") {
        if let Some(s) = input.as_str() {
            scan_text(s, &mut total_chars, &mut has_code_or_complex);
        } else if let Some(arr) = input.as_array() {
            msg_count += arr.len();
            for item in arr {
                if let Some(c) = item.get("content").and_then(Value::as_str) {
                    scan_text(c, &mut total_chars, &mut has_code_or_complex);
                }
            }
        }
    }
    if let Some(msgs) = req.get("messages").and_then(Value::as_array) {
        msg_count += msgs.len();
        for m in msgs {
            if let Some(c) = m.get("content").and_then(Value::as_str) {
                scan_text(c, &mut total_chars, &mut has_code_or_complex);
            } else if m.get("content").and_then(Value::as_array).is_some() {
                // Multimodal image/structured content -> smart model.
                has_code_or_complex = true;
            }
        }
    }

    has_code_or_complex || total_chars >= 1200 || msg_count >= 6
}

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

fn is_embedding_model(m: &Model) -> bool {
    let lower = m.name.to_ascii_lowercase();
    if lower.contains("embed") || lower.contains("bge-") || lower.contains("rerank") {
        return true;
    }
    let Some(path) = m.path.as_deref() else {
        return false;
    };
    // Cache GGUF header inspection per file path so smart routing (`embed`, `auto`, `fast`, `smart`)
    // never re-opens 15+ multi-GB GGUF files on every request (~50ms -> <0.01ms!).
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&v) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(path) {
        return v;
    }
    let is_emb = gguf::read_metadata(path)
        .ok()
        .is_some_and(|meta| meta.is_embedding() || meta.is_reranker());
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(path.to_path_buf(), is_emb);
    is_emb
}

fn is_auto_routable(m: &Model) -> bool {
    m.servable() && m.backend == crate::registry::BackendKind::LlamaCpp && !is_embedding_model(m)
}

fn pick_fast(reg: &Registry) -> Option<Model> {
    let mut chat: Vec<&Model> = reg
        .models
        .values()
        .filter(|m| is_auto_routable(m))
        .collect();
    if chat.is_empty() {
        return None;
    }
    // Prefer practical small chat models (>= 400 MB so 260K toy GGUFs aren't chosen over 1B–3B).
    let practical: Vec<&Model> = chat
        .iter()
        .copied()
        .filter(|m| m.size >= 400_000_000)
        .collect();
    let pool = if practical.is_empty() {
        &mut chat
    } else {
        let mut p = practical;
        p.sort_by_key(|m| m.size);
        return p.first().map(|m| (*m).clone());
    };
    pool.sort_by_key(|m| m.size);
    pool.first().map(|m| (*m).clone())
}

fn pick_smart(reg: &Registry, cfg: &Config, budget_bytes: u64) -> Option<Model> {
    if let Some(def) = cfg.server.default_model.as_deref() {
        if let Some(m) = reg
            .resolve(def)
            .filter(|m| m.servable() && !is_embedding_model(m))
        {
            return Some(m.clone());
        }
    }
    let mut chat: Vec<&Model> = reg
        .models
        .values()
        .filter(|m| is_auto_routable(m) && m.size <= budget_bytes)
        .collect();
    if chat.is_empty() {
        chat = reg
            .models
            .values()
            .filter(|m| is_auto_routable(m))
            .collect();
    }
    // Prefer MoE / larger capable models within memory budget.
    chat.sort_by_key(|b| std::cmp::Reverse(b.size));
    chat.first().map(|m| (*m).clone())
}

fn pick_code(reg: &Registry, cfg: &Config, budget_bytes: u64) -> Option<Model> {
    let mut coders: Vec<&Model> = reg
        .models
        .values()
        .filter(|m| {
            if !is_auto_routable(m) || m.size > budget_bytes {
                return false;
            }
            let l = m.name.to_ascii_lowercase();
            l.contains("coder")
                || l.contains("code")
                || l.contains("qwen")
                || l.contains("deepseek")
                || l.contains("ornith")
        })
        .collect();
    coders.sort_by(|a, b| {
        let a_explicit = a.name.to_ascii_lowercase().contains("code");
        let b_explicit = b.name.to_ascii_lowercase().contains("code");
        b_explicit
            .cmp(&a_explicit)
            .then_with(|| b.size.cmp(&a.size))
    });
    coders
        .first()
        .map(|m| (*m).clone())
        .or_else(|| pick_smart(reg, cfg, budget_bytes))
}

fn pick_embed(reg: &Registry) -> Option<Model> {
    let mut embs: Vec<&Model> = reg
        .models
        .values()
        .filter(|m| m.servable() && is_embedding_model(m))
        .collect();
    embs.sort_by(|a, b| {
        let a_nomic = a.name.to_ascii_lowercase().contains("nomic");
        let b_nomic = b.name.to_ascii_lowercase().contains("nomic");
        b_nomic.cmp(&a_nomic).then_with(|| a.size.cmp(&b.size))
    });
    embs.first().map(|m| (*m).clone())
}

/// Resolve a requested model name using custom `[aliases]`, built-in smart tiers
/// (`auto`, `fast`, `smart`, `code`, `embed`), or direct registry lookup.
pub fn resolve_model_with_routing(
    name: &str,
    req: Option<&Value>,
    reg: &Registry,
    cfg: &Config,
    budget_bytes: u64,
) -> Option<RouteMatch> {
    let trimmed = name.trim();
    // 1. Custom user alias in kiln.toml `[aliases]`.
    if let Some(target) = cfg.resolve_alias(trimmed) {
        if let Some(m) = reg.resolve(target).filter(|m| m.servable()) {
            return Some(RouteMatch {
                model: m.clone(),
                requested: trimmed.to_string(),
                routed_via: Some(format!("alias:{trimmed}")),
            });
        }
    }

    // 2. Direct exact/prefix registry match takes precedence over virtual names if a real model
    // happens to share the name.
    if let Some(m) = reg.resolve(trimmed) {
        return Some(RouteMatch {
            model: m.clone(),
            requested: trimmed.to_string(),
            routed_via: None,
        });
    }

    // 2b. Remote worker routing (`remote:<worker>/<model>` or configured model in `[remotes]`).
    if let Some(rest) = trimmed.strip_prefix("remote:") {
        if let Some((worker, rmodel)) = rest.split_once('/') {
            if let Some(rc) = cfg.remotes.get(worker) {
                return Some(RouteMatch {
                    model: Model {
                        name: rmodel.to_string(),
                        source: crate::registry::Source::Remote,
                        backend: crate::registry::BackendKind::Remote,
                        path: None,
                        remote_url: Some(rc.url.clone()),
                        remote_api_key: rc.api_key.clone(),
                        projector: None,
                        params: None,
                        system: None,
                        template: None,
                        size: 0,
                        digest: String::new(),
                        modified: None,
                        unservable: None,
                    },
                    requested: trimmed.to_string(),
                    routed_via: Some(format!("remote:{worker}")),
                });
            }
        }
    }
    for (worker, rc) in &cfg.remotes {
        if rc.models.iter().any(|m| m == trimmed) {
            return Some(RouteMatch {
                model: Model {
                    name: trimmed.to_string(),
                    source: crate::registry::Source::Remote,
                    backend: crate::registry::BackendKind::Remote,
                    path: None,
                    remote_url: Some(rc.url.clone()),
                    remote_api_key: rc.api_key.clone(),
                    projector: None,
                    params: None,
                    system: None,
                    template: None,
                    size: 0,
                    digest: String::new(),
                    modified: None,
                    unservable: None,
                },
                requested: trimmed.to_string(),
                routed_via: Some(format!("remote:{worker}")),
            });
        }
    }

    // 3. Built-in smart virtual tiers.
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "fast" | "kiln:fast" => pick_fast(reg).map(|m| RouteMatch {
            model: m,
            requested: trimmed.to_string(),
            routed_via: Some("tier:fast".into()),
        }),
        "smart" | "kiln:smart" => pick_smart(reg, cfg, budget_bytes).map(|m| RouteMatch {
            model: m,
            requested: trimmed.to_string(),
            routed_via: Some("tier:smart".into()),
        }),
        "code" | "kiln:code" => pick_code(reg, cfg, budget_bytes).map(|m| RouteMatch {
            model: m,
            requested: trimmed.to_string(),
            routed_via: Some("tier:code".into()),
        }),
        "embed" | "kiln:embed" => pick_embed(reg).map(|m| RouteMatch {
            model: m,
            requested: trimmed.to_string(),
            routed_via: Some("tier:embed".into()),
        }),
        "auto" | "kiln:auto" => {
            let needs_smart = req.is_some_and(request_needs_smart);
            let picked = if needs_smart {
                pick_smart(reg, cfg, budget_bytes).or_else(|| pick_fast(reg))
            } else {
                pick_fast(reg).or_else(|| pick_smart(reg, cfg, budget_bytes))
            };
            picked.map(|m| RouteMatch {
                model: m,
                requested: trimmed.to_string(),
                routed_via: Some(if needs_smart {
                    "auto:smart".into()
                } else {
                    "auto:fast".into()
                }),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Source;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn mk(name: &str, size_gb: u64) -> Model {
        Model {
            name: name.into(),
            source: Source::Ollama,
            backend: crate::registry::BackendKind::LlamaCpp,
            path: Some(PathBuf::from(format!("/tmp/{name}.gguf"))),
            remote_url: None,
            remote_api_key: None,
            projector: None,
            params: None,
            system: None,
            template: None,
            size: size_gb * 1_000_000_000,
            digest: String::new(),
            modified: None,
            unservable: None,
        }
    }

    fn sample_reg() -> Registry {
        let mut models = BTreeMap::new();
        for m in [
            mk("qwen2.5:3b", 2),
            mk("ornith:35b", 21),
            mk("qwen2.5-coder:14b", 9),
            mk("nomic-embed-text:latest", 1),
        ] {
            models.insert(m.name.clone(), m);
        }
        Registry { models }
    }

    #[test]
    fn resolves_aliases_and_virtual_tiers() {
        let reg = sample_reg();
        let mut cfg = Config::default();
        cfg.aliases.insert("gpt-4o".into(), "ornith:35b".into());
        let budget = 48 * (1u64 << 30);

        let r = resolve_model_with_routing("gpt-4o", None, &reg, &cfg, budget).unwrap();
        assert_eq!(r.model.name, "ornith:35b");
        assert_eq!(r.routed_via.as_deref(), Some("alias:gpt-4o"));

        let fast = resolve_model_with_routing("fast", None, &reg, &cfg, budget).unwrap();
        assert_eq!(fast.model.name, "qwen2.5:3b");

        let smart = resolve_model_with_routing("smart", None, &reg, &cfg, budget).unwrap();
        assert_eq!(smart.model.name, "ornith:35b");

        let code = resolve_model_with_routing("code", None, &reg, &cfg, budget).unwrap();
        assert_eq!(code.model.name, "qwen2.5-coder:14b");

        let embed = resolve_model_with_routing("embed", None, &reg, &cfg, budget).unwrap();
        assert_eq!(embed.model.name, "nomic-embed-text:latest");
    }

    #[test]
    fn auto_router_classifies_simple_vs_complex_prompts() {
        let reg = sample_reg();
        let cfg = Config::default();
        let budget = 48 * (1u64 << 30);

        let simple = json!({"messages": [{"role": "user", "content": "Capital of France?"}]});
        let r1 = resolve_model_with_routing("auto", Some(&simple), &reg, &cfg, budget).unwrap();
        assert_eq!(r1.model.name, "qwen2.5:3b");
        assert_eq!(r1.routed_via.as_deref(), Some("auto:fast"));

        let complex = json!({
            "messages": [{"role": "user", "content": "Refactor this Rust async trait ```rust\nfn main() {}\n```"}],
        });
        let r2 = resolve_model_with_routing("auto", Some(&complex), &reg, &cfg, budget).unwrap();
        assert_eq!(r2.model.name, "ornith:35b");
        assert_eq!(r2.routed_via.as_deref(), Some("auto:smart"));

        let with_tools = json!({
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "search"}}]
        });
        let r3 = resolve_model_with_routing("auto", Some(&with_tools), &reg, &cfg, budget).unwrap();
        assert_eq!(r3.model.name, "ornith:35b");
        assert_eq!(r3.routed_via.as_deref(), Some("auto:smart"));
    }
}
