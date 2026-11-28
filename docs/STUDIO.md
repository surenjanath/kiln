# Kiln Studio Guide (Optional `studio` Feature)

Kiln ships with an embedded web workbench (**Kiln Studio**, enabled by default via the `studio` Cargo feature) at `http://127.0.0.1:11435/` plus a native macOS Menu Bar app (`Kiln.app`).

To build a minimal, auditable inference-only server without any Studio endpoints or web assets:

```bash
cargo build --release --no-default-features
```

## Studio Capabilities

- **Pro Chat Studio & Live Artifact Canvas (`💬 Chat`)**: 8 curated color themes, server-synced chat history (`~/.config/kiln/chats.json`) with full-text search & JSON import/export, persistent **★ Default Model**, Split-Screen Live Artifact Canvas with sandboxed HTML/SVG preview, Slash Commands (`/`), **1-click `🌐 Web` Search Grounding**, **`{ } JSON` Grammar-Constrained Output** (`response_format`), **⑂ Fork**, **🔊 TTS**, and `⌘K` Quick Switcher.
- **Autonomous 4-Stage Deep Research (`🔬 Deep Research` / `/research`, `POST /kiln/research`)**: Decomposes your prompt + today's UTC date into targeted sub-queries, searches Google News RSS, BBC World, NPR News, Hacker News, DuckDuckGo, and attached Knowledge Bases in parallel, reads 4–8 full primary-source articles concurrently, and streams a cited report with an expandable Research Trace and 1-click **📚 Save to KB**.
- **Custom Agents ("Kiln Gems", `✨ Gems`)**: Persistent custom personas (`~/.config/kiln/agents.json`) with **✨ Generate / Update Gem with AI**, attached reference files & RAG Knowledge Bases, built-in tools (`news_search`, `web_search`, `web_fetch`, `kb_search`, `calculator`, `datetime`, `json_check`), 1-click NVMe prefix pre-warming, and virtual `gem:<id>` API models.
- **Local Knowledge Base & BM25 RAG (`📚 Knowledge`, `~/.config/kiln/kb/`)**: Zero-dependency private document collections — drag-and-drop markdown/code/text/JSON/CSV files or ingest public web URLs, auto-chunked with sub-millisecond BM25F retrieval and inline source citations.
- **Sandboxed Code-Executing Swarm Studio (`⚡ Swarm`)**: 1 Orchestrator → 1–4 parallel workers sharing one prefilled KV prefix, isolated per-run workspaces (`~/.cache/kiln/sandboxes/`), automated QA checks, persistent Run History, live stopwatch timer, and animated SVG architecture diagram. Shell execution is **opt-in** (`allow_shell_exec = true` in `kiln.toml` or Settings) and jailed via macOS `sandbox-exec` (no network, sandbox-only writes).
- **Multi-Turn Model Arena & Local Leaderboard (`⚔️ Arena`)**: Side-by-side streaming comparisons with follow-up turns, speed-winner badges, voting, and a local leaderboard.
- **Live Dashboard, Model Tuner & Direct HF GGUF Downloader (`📊 Dashboard`)**: Real-time RSS/KV/tok/s telemetry, 1-click **⚡ Unload All**, **⚡ Benchmark Settings** (`POST /kiln/benchmark/tune`), smart same-family Draft-Model speculative decoding picker, Dependency Doctor, and Hugging Face GGUF quantization inspector & streaming downloader.
- **Native MCP Server (`POST /mcp`)**: Authenticated Streamable HTTP JSON-RPC 2.0 MCP server exposing `kiln_list_models`, `kiln_chat`, `kiln_kb_search`, `kiln_news_search`, `kiln_web_search`, `kiln_web_fetch`, `kiln_sandbox_exec` (opt-in), `kiln_status`, and `kiln://*` resources.
- **macOS Menu Bar App (`Kiln.app`)**: Native Swift tray icon (`LSUIElement = true`) that reads `~/.config/kiln/token`, manages `kiln serve`, and offers 1-click model load/unload & Gem launch.
