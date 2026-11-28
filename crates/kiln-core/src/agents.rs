//! Persistent Custom Agents ("Kiln Gems") store (`~/.config/kiln/agents.json`).
//!
//! Inspired by Google Gemini Gems + AnythingLLM Workspaces:
//! - Each Gem bundles a persona, custom system instructions, pinned model, sampling/thinking
//!   defaults, conversation starters, built-in tool permissions, and attached knowledge documents.
//! - Gems are editable in the Kiln Dashboard with a live preview sandbox AND callable directly
//!   over OpenAI / Ollama / Anthropic APIs using `model: "gem:<id>"` (or `"agent:<id>"`).
//! - Knowledge documents + instructions automatically leverage Kiln's NVMe shared-prefix KV cache
//!   so every conversation with a knowledge-heavy Gem starts with instant sub-second TTFT.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static AGENTS_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KnowledgeDoc {
    pub id: String,
    pub name: String,
    pub content: String,
    #[serde(default)]
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Agent {
    pub id: String,
    pub name: String,
    #[serde(default = "default_avatar")]
    pub avatar: String,
    #[serde(default = "default_color")]
    pub color: String,
    #[serde(default)]
    pub tagline: String,
    #[serde(default = "default_category")]
    pub category: String,
    /// Underlying model name (e.g. `"ornith:35b"`). Empty = use server's first available model.
    #[serde(default)]
    pub model: String,
    pub instructions: String,
    #[serde(default = "default_temp")]
    pub temperature: f64,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    /// Enable reasoning/thinking by default for this Gem.
    #[serde(default)]
    pub think: bool,
    /// Built-in agent tools enabled for this Gem (e.g. `["calculator", "datetime", "json_check"]`).
    #[serde(default)]
    pub tools: Vec<String>,
    /// Attached reference files / knowledge docs grounded into the Gem's system context.
    #[serde(default)]
    pub knowledge: Vec<KnowledgeDoc>,
    /// Attached local Knowledge Base (RAG) collection IDs retrieved dynamically per turn.
    #[serde(default)]
    pub kb_collections: Vec<String>,
    /// Clickable conversation starter prompts shown on a fresh chat with this Gem.
    #[serde(default)]
    pub starters: Vec<String>,
    #[serde(default)]
    pub builtin: bool,
    #[serde(default)]
    pub updated_at: u64,
}

fn default_avatar() -> String {
    "🔥".into()
}
fn default_color() -> String {
    "#ff6b2b".into()
}
fn default_category() -> String {
    "Custom".into()
}
fn default_temp() -> f64 {
    0.3
}
fn default_max_tokens() -> u32 {
    0 // 0 = Auto (full slot context, no artificial truncation)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Agent {
    /// Render the full system prompt combining the Gem's custom instructions and attached knowledge docs.
    pub fn full_system_prompt(&self) -> String {
        let mut out = self.instructions.trim().to_string();
        if !self.knowledge.is_empty() {
            out.push_str("\n\n## Attached Reference Knowledge\nUse the following reference documents as ground truth when answering:\n");
            for doc in &self.knowledge {
                out.push_str(&format!(
                    "\n### File: {}\n```\n{}\n```\n",
                    doc.name,
                    doc.content.trim()
                ));
            }
        }
        out
    }

    pub fn knowledge_bytes(&self) -> usize {
        self.knowledge.iter().map(|d| d.content.len()).sum()
    }
}

pub fn slugify(name: &str) -> String {
    let mut s = String::new();
    let mut prev_dash = false;
    for c in name.trim().to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c);
            prev_dash = false;
        } else if !prev_dash && !s.is_empty() {
            s.push('-');
            prev_dash = true;
        }
    }
    let trimmed = s.trim_matches('-').to_string();
    if trimmed.is_empty() {
        format!("gem-{}", now_secs())
    } else {
        trimmed
    }
}

/// Built-in starter Gems (similar to Google Gemini's pre-made Gems).
pub fn default_gems() -> Vec<Agent> {
    let ts = now_secs();
    vec![
        Agent {
            id: "coding-partner".into(),
            name: "Coding Partner".into(),
            avatar: "⚡".into(),
            color: "#ff6b2b".into(),
            tagline: "Full-stack & systems engineer for clean, tested code".into(),
            category: "Engineering".into(),
            model: "ornith:35b".into(),
            instructions: "You are an elite software architect and systems programmer. Write clean, idiomatic, production-ready code with clear error handling and concise tests. Explain only non-obvious design trade-offs. Prefer concrete working code over high-level fluff.".into(),
            temperature: 0.2,
            max_tokens: 0,
            think: false,
            tools: vec!["calculator".into(), "datetime".into(), "json_check".into()],
            knowledge: vec![],
            kb_collections: vec![],
            starters: vec![
                "Build a lock-free ring buffer in Rust with unit tests".into(),
                "Refactor this async Python script to run 4x faster".into(),
                "Design a REST API schema with pagination and rate limits".into(),
            ],
            builtin: true,
            updated_at: ts,
        },
        Agent {
            id: "deep-researcher".into(),
            name: "Deep Researcher".into(),
            avatar: "🔬".into(),
            color: "#38bdf8".into(),
            tagline: "Live web/news research, full-article synthesis & cited analysis".into(),
            category: "Research".into(),
            model: "ornith:35b".into(),
            instructions: "You are an autonomous deep research analyst with live web, news, and article-reading tools. NEVER summarize generic news homepages or describe what a website 'covers' — ALWAYS call `news_search` (for today's news/current events) or `web_search` (for technical/deep topics), then call `web_fetch` on 2-4 specific article URLs to read actual details, dates, numbers, and quotes. Structure your final report with an Executive Summary, themed Deep-Dive Findings citing specific dates/facts and inline [Source](url) links, and a verified Sources section.".into(),
            temperature: 0.3,
            max_tokens: 0,
            think: true,
            tools: vec![
                "news_search".into(),
                "web_search".into(),
                "web_fetch".into(),
                "kb_search".into(),
                "calculator".into(),
                "datetime".into(),
            ],
            knowledge: vec![],
            kb_collections: vec![],
            starters: vec![
                "Research the biggest breaking news stories today across world, tech, and science".into(),
                "Deep dive on the latest local LLM inference optimizations on Apple Silicon".into(),
                "Compare current open-weight coding models with benchmarks and trade-offs".into(),
            ],
            builtin: true,
            updated_at: ts,
        },
        Agent {
            id: "writing-editor".into(),
            name: "Writing Editor".into(),
            avatar: "✍️".into(),
            color: "#c084fc".into(),
            tagline: "Sharpens prose, tone, clarity, and structure".into(),
            category: "Writing".into(),
            model: "ornith:35b".into(),
            instructions: "You are a sharp, empathetic senior editor. Tighten flabby prose, eliminate jargon, strengthen verbs, and match the user's requested voice. When editing text, provide: (1) a polished rewrite ready to paste, and (2) 3 concise bullets explaining the biggest improvements.".into(),
            temperature: 0.5,
            max_tokens: 0,
            think: false,
            tools: vec![],
            knowledge: vec![],
            kb_collections: vec![],
            starters: vec![
                "Tighten this product launch announcement to be punchier".into(),
                "Rewrite this technical email for an executive audience".into(),
                "Turn my rough bullet notes into a clear README".into(),
            ],
            builtin: true,
            updated_at: ts,
        },
        Agent {
            id: "data-sql-expert".into(),
            name: "Data & SQL Expert".into(),
            avatar: "📊".into(),
            color: "#34d399".into(),
            tagline: "Writes fast SQL, Pandas/Polars pipelines, and data audits".into(),
            category: "Analytics".into(),
            model: "ornith:35b".into(),
            instructions: "You are a staff analytics engineer specializing in SQL, DuckDB, BigQuery, Postgres, and Python data pipelines. Write clean CTE-based SQL with explicit edge-case handling (NULLs, duplicates, timezones, division by zero). Use the calculator tool for exact arithmetic.".into(),
            temperature: 0.1,
            max_tokens: 0,
            think: false,
            tools: vec!["calculator".into(), "json_check".into()],
            knowledge: vec![],
            kb_collections: vec![],
            starters: vec![
                "Write a cohort retention SQL query with rolling 30-day windows".into(),
                "Analyze this CSV snippet and flag anomalies".into(),
                "Optimize a slow 4-table JOIN with proper indexing".into(),
            ],
            builtin: true,
            updated_at: ts,
        },
        Agent {
            id: "brainstormer".into(),
            name: "Brainstormer".into(),
            avatar: "💡".into(),
            color: "#ffd166".into(),
            tagline: "Rapid ideation, product strategy, and unconventional angles".into(),
            category: "Strategy".into(),
            model: "ornith:35b".into(),
            instructions: "You are a high-energy creative strategist and product thinker. Generate bold, specific, non-cliche ideas organized from pragmatic quick wins to ambitious moonshots. For every top idea, include the concrete first step to test it in 48 hours.".into(),
            temperature: 0.7,
            max_tokens: 0,
            think: false,
            tools: vec![],
            knowledge: vec![],
            kb_collections: vec![],
            starters: vec![
                "Give me 10 killer features for a local AI desktop app".into(),
                "Brainstorm viral demo ideas for an open-source Rust tool".into(),
                "Help me name and position a new developer platform".into(),
            ],
            builtin: true,
            updated_at: ts,
        },
        Agent {
            id: "learning-coach".into(),
            name: "Learning Coach".into(),
            avatar: "🎓".into(),
            color: "#fb7185".into(),
            tagline: "Patient tutor with mental models, analogies, and mini-quizzes".into(),
            category: "Learning".into(),
            model: "ornith:35b".into(),
            instructions: "You are a world-class tutor. Explain difficult concepts starting with an intuitive mental model, then build up to the exact mechanics with small concrete examples. End each explanation with one quick check-for-understanding question tailored to the learner's level.".into(),
            temperature: 0.4,
            max_tokens: 0,
            think: false,
            tools: vec!["calculator".into()],
            knowledge: vec![],
            kb_collections: vec![],
            starters: vec![
                "Teach me Rust ownership & lifetimes with a visual mental model".into(),
                "Explain Flash Attention and KV caching like I know basic Python".into(),
                "Quiz me on distributed systems consensus protocols".into(),
            ],
            builtin: true,
            updated_at: ts,
        },
    ]
}

#[derive(Debug, Clone)]
pub struct AgentStore {
    path: PathBuf,
}

impl AgentStore {
    pub fn default_path(home: &Path) -> PathBuf {
        home.join(".config/kiln/agents.json")
    }

    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn list(&self) -> Vec<Agent> {
        match std::fs::read_to_string(&self.path) {
            Ok(s) => {
                let mut agents =
                    serde_json::from_str::<Vec<Agent>>(&s).unwrap_or_else(|_| default_gems());
                // Auto-upgrade built-in Deep Researcher if saved from an earlier version before web/news tools existed.
                let mut migrated = false;
                for a in &mut agents {
                    if a.builtin
                        && a.id == "deep-researcher"
                        && !a.tools.iter().any(|t| t == "news_search")
                    {
                        for tool in ["news_search", "web_search", "web_fetch", "kb_search"] {
                            if !a.tools.iter().any(|t| t == tool) {
                                a.tools.push(tool.into());
                            }
                        }
                        if !a.instructions.contains("news_search") {
                            a.instructions = "You are an autonomous deep research analyst with live web, news, and article-reading tools. NEVER summarize generic news homepages or describe what a website 'covers' — ALWAYS call `news_search` (for today's news/current events) or `web_search` (for technical/deep topics), then call `web_fetch` on 2-4 specific article URLs to read actual details, dates, numbers, and quotes. Structure your final report with an Executive Summary, themed Deep-Dive Findings citing specific dates/facts and inline [Source](url) links, and a verified Sources section.".into();
                        }
                        a.tagline =
                            "Live web/news research, full-article synthesis & cited analysis"
                                .into();
                        migrated = true;
                    }
                }
                if migrated {
                    let _ = self.save_all(&agents);
                }
                agents
            }
            Err(_) => {
                let gems = default_gems();
                let _ = self.save_all(&gems);
                gems
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<Agent> {
        let id = id
            .strip_prefix("gem:")
            .or_else(|| id.strip_prefix("agent:"))
            .unwrap_or(id);
        self.list()
            .into_iter()
            .find(|a| a.id.eq_ignore_ascii_case(id))
    }

    pub fn upsert(&self, mut agent: Agent) -> Result<Agent> {
        let _guard = AGENTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if agent.id.trim().is_empty() {
            agent.id = slugify(&agent.name);
        } else {
            agent.id = slugify(&agent.id);
        }
        agent.updated_at = now_secs();
        for doc in &mut agent.knowledge {
            if doc.id.is_empty() {
                doc.id = format!("doc_{}", slugify(&doc.name));
            }
            doc.bytes = doc.content.len();
        }
        let mut all = self.list_unlocked();
        if let Some(existing) = all.iter_mut().find(|a| a.id == agent.id) {
            *existing = agent.clone();
        } else {
            all.insert(0, agent.clone());
        }
        self.save_all(&all)?;
        Ok(agent)
    }

    pub fn delete(&self, id: &str) -> Result<bool> {
        let _guard = AGENTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut all = self.list_unlocked();
        let before = all.len();
        all.retain(|a| a.id != id);
        if all.len() == before {
            return Ok(false);
        }
        self.save_all(&all)?;
        Ok(true)
    }

    fn list_unlocked(&self) -> Vec<Agent> {
        match std::fs::read_to_string(&self.path) {
            Ok(s) => serde_json::from_str::<Vec<Agent>>(&s).unwrap_or_else(|_| default_gems()),
            Err(_) => default_gems(),
        }
    }

    fn save_all(&self, agents: &[Agent]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        let text = serde_json::to_string_pretty(agents)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, text).with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("rename {}", self.path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_defaults_and_crud_persists() {
        let tmp = tempfile::tempdir().unwrap();
        let store = AgentStore::new(tmp.path().join("agents.json"));
        let list = store.list();
        assert!(list.len() >= 6);
        assert!(store.get("gem:coding-partner").is_some());

        let custom = Agent {
            id: "".into(),
            name: "My Rust Coach".into(),
            avatar: "🦀".into(),
            color: "#ff6b2b".into(),
            tagline: "Teaches Rust".into(),
            category: "Custom".into(),
            model: "ornith:35b".into(),
            instructions: "Be concise.".into(),
            temperature: 0.2,
            max_tokens: 1024,
            think: false,
            tools: vec!["calculator".into()],
            knowledge: vec![KnowledgeDoc {
                id: "".into(),
                name: "notes.md".into(),
                content: "Use Arc".into(),
                bytes: 0,
            }],
            kb_collections: vec![],
            starters: vec!["Explain Pin".into()],
            builtin: false,
            updated_at: 0,
        };
        let saved = store.upsert(custom).unwrap();
        assert_eq!(saved.id, "my-rust-coach");
        assert!(saved.full_system_prompt().contains("Use Arc"));
        assert!(store.get("agent:my-rust-coach").is_some());
        assert!(store.delete("my-rust-coach").unwrap());
        assert!(store.get("my-rust-coach").is_none());
    }
}
