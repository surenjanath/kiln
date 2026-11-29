//! `~/.config/kiln/kiln.toml` (R15).
//!
//! ```toml
//! [server]
//! host = "127.0.0.1"
//! port = 11435
//! llama_server = "/opt/homebrew/bin/llama-server"
//! keep_alive = "10m"
//! memory_budget_gb = 48
//! model_dirs = ["~/models"]
//!
//! [models."gpt-oss:20b"]
//! parallel = 4
//! ctx_per_slot = 32768
//! spec_type = "none"          # none | ngram-mod | draft-mtp | ...
//! kv_type = "f16"             # f16 | q8_0
//! extra_args = ["--reasoning-effort", "low"]
//! ```

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RemoteBackendConfig {
    /// OpenAI-compatible base URL (e.g. `http://192.168.1.50:11435/v1` or `http://mac-studio.local:11435/v1`).
    pub url: String,
    /// Optional Bearer API key / Kiln token for authenticating to the remote worker.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Models exposed by this remote worker (also reachable as `remote:<name>/<model>`).
    #[serde(default)]
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct McpConnectorConfig {
    /// Streamable HTTP MCP server endpoint (e.g. `http://127.0.0.1:8123/api/mcp`).
    pub url: String,
    /// Optional Bearer API token for authenticated MCP servers.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Explicit tool allowlist for Swarm workers (empty = all tools advertised by this enabled connector).
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    /// Opt-in flag; disabled connectors are never exposed to Swarm workers.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub models: BTreeMap<String, ModelOverride>,
    /// Custom model aliases (e.g. `"gpt-4o" = "ornith:35b"`, `"claude-sonnet-4" = "qwen2.5:14b-instruct"`).
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
    /// Multi-machine LAN / remote OpenAI-compatible backends (e.g. `[remotes.macstudio]`).
    #[serde(default)]
    pub remotes: BTreeMap<String, RemoteBackendConfig>,
    /// Scoped external MCP servers whose explicitly authorized tools Swarm workers may invoke.
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpConnectorConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub llama_server: Option<PathBuf>,
    pub keep_alive: Option<String>,
    pub memory_budget_gb: Option<f64>,
    #[serde(default)]
    pub model_dirs: Vec<PathBuf>,
    /// User's chosen default model for Chat, Swarm, Gems & Arena.
    pub default_model: Option<String>,
    /// Models to warm and load immediately at server startup.
    #[serde(default)]
    pub preload: Vec<String>,
    /// Directory for backend logs and saved slot caches. Default `~/.cache/kiln`.
    pub cache_dir: Option<PathBuf>,
    /// Opt-in flag to allow sandbox shell command execution (`POST /kiln/sandbox/{id}/exec`, MCP `kiln_sandbox_exec`).
    /// Disabled by default for defense-in-depth; on macOS commands run inside kernel `sandbox-exec`.
    #[serde(default)]
    pub allow_shell_exec: bool,
    /// Require `Authorization: Bearer <token>` on `/v1/*`, `/api/*`, and `/metrics` in addition to `/kiln/*` and `/mcp`.
    /// Automatically enforced when `server.host` is bound to a non-loopback address.
    #[serde(default)]
    pub require_api_auth: bool,
    /// Extra hostnames or IP literals allowed in the `Host` / `Origin` headers (needed when binding to `0.0.0.0` or LAN).
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// Maximum disk space (GiB) for NVMe KV prefix caches under `~/.cache/kiln/slots`. Default `8.0`.
    pub max_disk_cache_gb: Option<f64>,
    /// Optional: automatically pair compatible smaller local GGUF draft models for speculative decoding.
    #[serde(default)]
    pub auto_draft: bool,
    /// Opt-in deterministic (`temperature == 0`) response LRU cache for non-streaming requests.
    #[serde(default)]
    pub response_cache: bool,
    /// Local Ollama base URL used to serve Ollama per-tensor MLX models (default `http://127.0.0.1:11434`).
    pub ollama_url: Option<String>,
    /// Optional path to Python executable with `mlx_lm` installed for HF MLX models.
    pub mlx_python: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelOverride {
    pub parallel: Option<u32>,
    pub ctx_per_slot: Option<u32>,
    pub spec_type: Option<String>,
    pub kv_type: Option<String>,
    /// Default reasoning mode for this model: "off" (default for agents), "on", or "auto".
    pub reasoning: Option<String>,
    /// Optional draft model name or GGUF path for speculative decoding (`--spec-type draft-simple`).
    pub draft_model: Option<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

impl Config {
    pub fn default_path(home: &Path) -> PathBuf {
        std::env::var_os("KILN_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config/kiln/kiln.toml"))
    }

    pub fn auth_token_path(home: &Path) -> PathBuf {
        std::env::var_os("KILN_TOKEN_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config/kiln/token"))
    }

    pub fn max_disk_cache_bytes(&self) -> u64 {
        let gb = self
            .server
            .max_disk_cache_gb
            .unwrap_or(8.0)
            .clamp(0.25, 256.0);
        (gb * (1u64 << 30) as f64) as u64
    }

    /// Load the file if it exists; a missing file means defaults.
    pub fn load(path: &Path) -> Result<Config> {
        match std::fs::read_to_string(path) {
            Ok(s) => Self::parse(&s).with_context(|| format!("in {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    pub fn parse(s: &str) -> Result<Config> {
        let mut c: Config = toml::from_str(s)?;
        if let Some(k) = &c.server.keep_alive {
            parse_duration(k).with_context(|| format!("server.keep_alive = {k:?}"))?;
        }
        let home = home_dir();
        c.server.model_dirs = c
            .server
            .model_dirs
            .iter()
            .map(|p| expand_tilde(p, &home))
            .collect();
        c.server.llama_server = c.server.llama_server.map(|p| expand_tilde(&p, &home));
        c.server.cache_dir = c.server.cache_dir.map(|p| expand_tilde(&p, &home));
        Ok(c)
    }

    pub fn keep_alive(&self) -> Duration {
        self.server
            .keep_alive
            .as_deref()
            .and_then(|k| parse_duration(k).ok())
            .unwrap_or(Duration::from_secs(600))
    }

    pub fn override_for(&self, model: &str) -> ModelOverride {
        self.models.get(model).cloned().unwrap_or_default()
    }

    pub fn resolve_alias(&self, name: &str) -> Option<&str> {
        self.aliases.get(name).map(String::as_str).or_else(|| {
            let lower = name.to_ascii_lowercase();
            self.aliases
                .iter()
                .find(|(k, _)| k.to_ascii_lowercase() == lower)
                .map(|(_, v)| v.as_str())
        })
    }

    /// Persist this configuration atomically as TOML to `path`.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        let text = toml::to_string_pretty(self)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, &text).with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("rename {}", path.display()))?;
        Ok(())
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn expand_tilde(p: &Path, home: &Path) -> PathBuf {
    match p.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => p.to_path_buf(),
    }
}

/// Ollama-style durations: "10m", "30s", "1h", "1h30m", "500ms", a bare number of seconds, or "-1"/"inf" (forever).
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    if s == "-1" || s.eq_ignore_ascii_case("inf") || s.starts_with('-') {
        return Ok(Duration::MAX);
    }
    if let Ok(n) = s.parse::<f64>() {
        return Ok(Duration::from_secs_f64(n));
    }
    let mut total = 0f64;
    let mut num = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let mut unit = c.to_string();
        while let Some(&n) = chars.peek() {
            if n.is_ascii_alphabetic() {
                unit.push(n);
                chars.next();
            } else {
                break;
            }
        }
        let n: f64 = num.parse().with_context(|| format!("bad duration {s:?}"))?;
        num.clear();
        total += n * match unit.as_str() {
            "ms" => 0.001,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => anyhow::bail!("bad duration unit {unit:?} in {s:?}"),
        };
    }
    anyhow::ensure!(num.is_empty(), "bad duration {s:?} (missing unit)");
    Ok(Duration::from_secs_f64(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("10m").unwrap(), Duration::from_secs(600));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("45").unwrap(), Duration::from_secs(45));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("-1").unwrap(), Duration::MAX);
        assert!(parse_duration("10x").is_err());
        assert!(parse_duration("5m3").is_err());
    }

    #[test]
    fn parses_file() {
        let c = Config::parse(
            r#"
[server]
port = 11500
keep_alive = "5m"
model_dirs = ["~/models"]

[models."gpt-oss:20b"]
parallel = 2
spec_type = "ngram-mod"
extra_args = ["--reasoning-effort", "low"]
"#,
        )
        .unwrap();
        assert_eq!(c.server.port, Some(11500));
        assert_eq!(c.keep_alive(), Duration::from_secs(300));
        assert!(c.server.model_dirs[0].ends_with("models"));
        assert!(!c.server.model_dirs[0].starts_with("~"));
        let o = c.override_for("gpt-oss:20b");
        assert_eq!(o.parallel, Some(2));
        assert_eq!(o.extra_args.len(), 2);
        assert_eq!(c.override_for("other"), ModelOverride::default());
    }

    #[test]
    fn rejects_typos() {
        assert!(Config::parse("[server]\nprot = 1").is_err());
        assert!(Config::parse("[server]\nkeep_alive = \"ten\"").is_err());
    }
}
