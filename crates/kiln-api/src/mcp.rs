//! Native Model Context Protocol (MCP) Server over Streamable HTTP (`POST /mcp`).
//!
//! Speaks JSON-RPC 2.0 MCP (`2025-03-26` / `2024-11-05`) so Claude Desktop, Cursor, Windsurf,
//! Antigravity, VS Code, or any MCP client can plug directly into Kiln to use:
//! - Local GGUF models & Custom Gems (`kiln_list_models`, `kiln_chat`)
//! - Local BM25 Knowledge Base RAG (`kiln_kb_search`)
//! - Privacy-friendly Web Search & URL Fetch (`kiln_web_search`, `kiln_web_fetch`)
//! - Isolated Code Sandbox Execution (`kiln_sandbox_exec`)
//! - Live Server Telemetry (`kiln_status`)
//!
//! Plus read-only MCP Resources (`kiln://models`, `kiln://gems`, `kiln://kb`, `kiln://status`).

use crate::{rag_api, sandbox, AppState};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::sync::Arc;

const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

fn rpc_ok(id: Value, result: Value) -> Response {
    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    }))
    .into_response()
}

fn rpc_err(id: Value, code: i64, message: impl Into<String>) -> Response {
    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    }))
    .into_response()
}

fn tool_text(text: String, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}

pub fn mcp_tool_definitions() -> Value {
    json!([
        {
            "name": "kiln_list_models",
            "description": "List all local servable GGUF models and Custom Gems available in Kiln, including sizes, architectures, and loaded status.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "kiln_chat",
            "description": "Send a prompt to any local GGUF model or Custom Gem (e.g. 'ornith:35b' or 'gem:coding-partner') running on Kiln.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "model": { "type": "string", "description": "Model name or gem:<id> (omit to use Kiln's default model)" },
                    "prompt": { "type": "string", "description": "User prompt to send to the model" },
                    "system": { "type": "string", "description": "Optional system instruction override" },
                    "temperature": { "type": "number", "description": "Sampling temperature (default 0.3)" },
                    "max_tokens": { "type": "integer", "description": "Maximum tokens to generate (default 2048)" }
                },
                "required": ["prompt"]
            }
        },
        {
            "name": "kiln_kb_search",
            "description": "Search Kiln's local Knowledge Base (RAG) collections with BM25 retrieval and return top matching document chunks with citations.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query" },
                    "collection": { "type": "string", "description": "Optional collection ID (omit to search all collections)" },
                    "top_k": { "type": "integer", "description": "Max chunks to return (default 5)" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "kiln_web_search",
            "description": "Run a live privacy-friendly DuckDuckGo web search and return titles, URLs, and snippets.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query" },
                    "limit": { "type": "integer", "description": "Max results (1-8, default 5)" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "kiln_news_search",
            "description": "Fetch live breaking news headlines, publication dates, summaries, and article URLs from BBC, NPR, Google News, and Hacker News.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Topic to search (or empty for top headlines today)" },
                    "limit": { "type": "integer", "description": "Max stories (1-15, default 8)" }
                }
            }
        },
        {
            "name": "kiln_web_fetch",
            "description": "Fetch an http:// or https:// URL and extract clean readable text (stripping HTML/scripts/styles).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "URL to fetch" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "kiln_sandbox_exec",
            "description": "Execute a safe shell command or script inside an isolated temporary Kiln sandbox directory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Command to execute (e.g. 'python3 -c \"print(2**32)\"')" },
                    "filename": { "type": "string", "description": "Optional file to write into the sandbox before running" },
                    "content": { "type": "string", "description": "Optional file contents if filename is set" }
                },
                "required": ["command"]
            }
        },
        {
            "name": "kiln_status",
            "description": "Inspect Kiln server health, loaded models, GPU RAM usage, KV prefix cache hit rate, and default model.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }
    ])
}

pub fn mcp_resource_definitions() -> Value {
    json!([
        {
            "uri": "kiln://models",
            "name": "Local Models",
            "description": "All discovered GGUF models in Ollama, Hugging Face, and custom directories.",
            "mimeType": "application/json"
        },
        {
            "uri": "kiln://gems",
            "name": "Custom Gems",
            "description": "All configured Kiln Gems (custom AI agents).",
            "mimeType": "application/json"
        },
        {
            "uri": "kiln://kb",
            "name": "Knowledge Base Collections",
            "description": "All local RAG Knowledge Base collections.",
            "mimeType": "application/json"
        },
        {
            "uri": "kiln://status",
            "name": "Kiln Server Status",
            "description": "Live memory, loaded backends, and server telemetry.",
            "mimeType": "application/json"
        }
    ])
}

/// `POST /mcp` — Streamable HTTP MCP JSON-RPC 2.0 endpoint.
pub async fn handle_mcp(State(st): State<Arc<AppState>>, Json(body): Json<Value>) -> Response {
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let method = body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications (no id) get 202 Accepted cleanly per MCP Streamable HTTP spec.
    if method.starts_with("notifications/") {
        return StatusCode::ACCEPTED.into_response();
    }

    match method {
        "initialize" => rpc_ok(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false }
                },
                "serverInfo": {
                    "name": "kiln",
                    "version": crate::VERSION,
                }
            }),
        ),
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, json!({ "tools": mcp_tool_definitions() })),
        "resources/list" => rpc_ok(id, json!({ "resources": mcp_resource_definitions() })),
        "resources/read" => {
            let uri = params
                .get("uri")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match read_resource(&st, uri).await {
                Ok(text) => rpc_ok(
                    id,
                    json!({
                        "contents": [{
                            "uri": uri,
                            "mimeType": "application/json",
                            "text": text
                        }]
                    }),
                ),
                Err(msg) => rpc_err(id, -32602, msg),
            }
        }
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = call_tool(&st, name, &args).await;
            rpc_ok(id, result)
        }
        _ => rpc_err(id, -32601, format!("Method not found: {method}")),
    }
}

async fn read_resource(st: &Arc<AppState>, uri: &str) -> Result<String, String> {
    match uri {
        "kiln://models" => {
            let reg = st.registry.read().await;
            let loaded: std::collections::HashSet<String> =
                st.sup.status().await.into_iter().map(|b| b.model).collect();
            let list: Vec<Value> = reg
                .models
                .values()
                .filter(|m| m.servable())
                .map(|m| {
                    json!({
                        "name": m.name,
                        "size_gb": (m.size as f64 / 1e9 * 100.0).round() / 100.0,
                        "has_vision": m.projector.is_some(),
                        "loaded": loaded.contains(&m.name),
                    })
                })
                .collect();
            Ok(serde_json::to_string_pretty(&json!({ "models": list })).unwrap_or_default())
        }
        "kiln://gems" => {
            let gems = st.agents.list();
            Ok(serde_json::to_string_pretty(&json!({ "gems": gems })).unwrap_or_default())
        }
        "kiln://kb" => {
            let cols = st.kb.list();
            Ok(serde_json::to_string_pretty(&json!({ "collections": cols })).unwrap_or_default())
        }
        "kiln://status" => {
            let loaded = st.sup.status().await;
            let cfg = st.sup.config_snapshot();
            Ok(serde_json::to_string_pretty(&json!({
                "version": crate::VERSION,
                "default_model": cfg.server.default_model,
                "loaded_count": loaded.len(),
                "loaded": loaded,
            }))
            .unwrap_or_default())
        }
        _ => Err(format!("Unknown resource URI: {uri}")),
    }
}

async fn call_tool(st: &Arc<AppState>, name: &str, args: &Value) -> Value {
    match name {
        "kiln_list_models" => match read_resource(st, "kiln://models").await {
            Ok(models_json) => {
                let gems: Vec<String> = st
                    .agents
                    .list()
                    .into_iter()
                    .map(|g| format!("gem:{} ({})", g.id, g.name))
                    .collect();
                tool_text(
                    format!("{models_json}\n\nCustom Gems: {}", gems.join(", ")),
                    false,
                )
            }
            Err(e) => tool_text(e, true),
        },
        "kiln_status" => match read_resource(st, "kiln://status").await {
            Ok(s) => tool_text(s, false),
            Err(e) => tool_text(e, true),
        },
        "kiln_kb_search" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let top_k = args.get("top_k").and_then(Value::as_u64).unwrap_or(5) as usize;
            let cols: Vec<String> = args
                .get("collection")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|s| vec![s.trim().to_string()])
                .unwrap_or_default();
            let hits = st.kb.search(&cols, query, top_k);
            if hits.is_empty() {
                tool_text(
                    "No matching chunks found in local Knowledge Base.".into(),
                    false,
                )
            } else {
                tool_text(kiln_core::rag::format_rag_context(&hits), false)
            }
        }
        "kiln_web_search" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(5) as usize;
            match rag_api::perform_web_search(query, limit).await {
                Ok(results) => {
                    if results.is_empty() {
                        tool_text("No web search results found.".into(), false)
                    } else {
                        let out = results
                            .iter()
                            .enumerate()
                            .map(|(i, r)| {
                                format!("{}. {} ({})\n   {}", i + 1, r.title, r.url, r.snippet)
                            })
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        tool_text(out, false)
                    }
                }
                Err(e) => tool_text(e, true),
            }
        }
        "kiln_news_search" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(8) as usize;
            match rag_api::perform_news_search(query, limit).await {
                Ok(items) if items.is_empty() => tool_text("No news stories found.".into(), false),
                Ok(items) => {
                    let out = items
                        .iter()
                        .enumerate()
                        .map(|(i, n)| {
                            format!(
                                "{}. [{} · {}] {}\n   {}\n   {}",
                                i + 1,
                                n.source,
                                n.pub_date,
                                n.title,
                                n.url,
                                n.snippet
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    tool_text(out, false)
                }
                Err(e) => tool_text(e, true),
            }
        }
        "kiln_web_fetch" => {
            let url = args.get("url").and_then(Value::as_str).unwrap_or("");
            match rag_api::fetch_url_text(url, 12_000).await {
                Ok((status, body)) => tool_text(format!("HTTP {status} ({url}):\n{body}"), false),
                Err(e) => tool_text(e, true),
            }
        }
        "kiln_sandbox_exec" => {
            if !sandbox::shell_exec_enabled(st) {
                return tool_text(
                    "Sandbox shell execution is disabled by default for security. Enable `allow_shell_exec = true` in ~/.config/kiln/kiln.toml or run `kiln serve --allow-shell-exec`.".into(),
                    true,
                );
            }
            let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
            if cmd.trim().is_empty() {
                return tool_text("command is required".into(), true);
            }
            let sb_id = format!(
                "mcp-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() % 1_000_000)
            );
            let dir = match sandbox::ensure_temp_sandbox(st, &sb_id) {
                Ok(d) => d,
                Err(e) => return tool_text(format!("sandbox create error: {e}"), true),
            };
            if let (Some(fname), Some(content)) = (
                args.get("filename").and_then(Value::as_str),
                args.get("content").and_then(Value::as_str),
            ) {
                if !fname.trim().is_empty() {
                    if let Ok(target) = sandbox::safe_join(&dir, fname) {
                        if let Some(p) = target.parent() {
                            let _ = std::fs::create_dir_all(p);
                        }
                        let _ = std::fs::write(target, content);
                    }
                }
            }
            let env_dir = st.sup.cache_dir().join("sandboxes_env").join(&sb_id);
            let _ = std::fs::create_dir_all(&env_dir);
            let outcome = sandbox::exec_in_sandbox(&dir, &env_dir, cmd, 30).await;
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&env_dir);
            match outcome {
                Ok(res) => {
                    let txt = format!(
                        "exit_code: {}\nstdout:\n{}\nstderr:\n{}",
                        res.exit_code, res.stdout, res.stderr
                    );
                    tool_text(txt, res.exit_code != 0)
                }
                Err(e) => tool_text(format!("sandbox exec error: {e}"), true),
            }
        }
        "kiln_chat" => {
            let prompt = args.get("prompt").and_then(Value::as_str).unwrap_or("");
            if prompt.trim().is_empty() {
                return tool_text("prompt is required".into(), true);
            }
            let req_model = args
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .or_else(|| st.sup.config_snapshot().server.default_model)
                .unwrap_or_default();
            let resolved = if req_model.is_empty() {
                st.first_servable_model().await.map(|m| (m, None))
            } else {
                st.resolve_with_agent(&req_model).await
            };
            let Some((model, agent)) = resolved else {
                return tool_text(format!("model '{req_model}' not found"), true);
            };
            let lease = match st.sup.acquire(&model).await {
                Ok(l) => l,
                Err(e) => return tool_text(format!("backend error: {e:#}"), true),
            };
            let mut msgs = Vec::new();
            if let Some(sys) = args
                .get("system")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                msgs.push(json!({"role": "system", "content": sys}));
            }
            msgs.push(json!({"role": "user", "content": prompt}));
            let mut payload = json!({
                "model": model.name,
                "messages": msgs,
                "stream": false,
                "temperature": args.get("temperature").and_then(Value::as_f64).unwrap_or(0.3),
                "max_tokens": args.get("max_tokens").and_then(Value::as_u64).unwrap_or(2048),
            });
            if let Some(ag) = agent.as_ref() {
                crate::agents_api::apply_agent_to_openai_req(&mut payload, ag, &model.name);
            }
            let url = format!("{}/v1/chat/completions", lease.base_url());
            match st.client.post(&url).json(&payload).send().await {
                Ok(resp) if resp.status().is_success() => {
                    let v: Value = resp.json().await.unwrap_or_default();
                    let content = v["choices"][0]["message"]["content"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    tool_text(content, false)
                }
                Ok(resp) => tool_text(format!("upstream HTTP {}", resp.status()), true),
                Err(e) => tool_text(format!("inference failed: {e}"), true),
            }
        }
        _ => tool_text(format!("Unknown MCP tool: {name}"), true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_schemas_define_tools_and_resources() {
        let tools = mcp_tool_definitions();
        let arr = tools.as_array().unwrap();
        assert!(arr.len() >= 7);
        assert!(arr.iter().any(|t| t["name"] == "kiln_chat"));
        assert!(arr.iter().any(|t| t["name"] == "kiln_kb_search"));
        assert!(arr.iter().any(|t| t["name"] == "kiln_sandbox_exec"));

        let res = mcp_resource_definitions();
        assert_eq!(res.as_array().unwrap().len(), 4);
    }
}
