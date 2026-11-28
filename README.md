# kiln — A Fast Local Model Server for AI Agents

A single Rust binary that serves your existing Ollama & Hugging Face GGUF models **up to 10× faster** and with **less memory** than Ollama on multi-turn, multi-agent workloads — behind drop-in **OpenAI (`/v1/*`)** and **Ollama (`/api/*`)** HTTP APIs.

## Why kiln is faster than Ollama for AI agents

1. **Zero prompt-cache thrashing (`SlotRouter`)**: Every conversation is pinned to its own `id_slot` by hashing its root (`tools + system + first user message`). Interleaved agents hit **99.7%** KV/SSM cache instead of evicting each other on every turn.
2. **Single-flight shared-prefix prefill + persistent NVMe KV cache**: When multiple agents share a long system prompt, tool schema, or workspace/file context, kiln prefills the shared prefix **once**, persists the exact KV/SSM checkpoint to `~/.cache/kiln/slots/`, and restores it into other slots (and future sessions!) in **~70 ms** instead of re-prefilling 8k–32k tokens.
3. **True continuous batching (`-np 4 --kv-unified`)**: Parallel subagents run simultaneously instead of queuing serially behind Ollama's single slot.
4. **Fast loading & lower memory**:
   - `-fit off --no-warmup --load-mode mmap` loads `ornith:35b` (21.2 GB) in **~1.58 s** (or **0 ms** with `--preload`).
   - Hybrid SSM/DeltaNet-aware KV estimation (`full_attention_interval`) + `q8_0` quantized KV cache (degrades to `q4_0` when tight) + right-sized unified KV pool saves **4.6–17 GB RAM** compared to Ollama (`ornith:35b`: ~22.4 GB RSS / 1.14 GiB dirty footprint vs Ollama's 27 GB).
5. **Speculative decoding (`ngram-map-k4v` / `draft-mtp` / `draft-simple`)**: Automatically uses `draft-mtp` on models with MTP heads, optional external draft models (`draft_model`), or tuned `ngram-map-k4v` for agentic code edits and structured tool calls.
6. **Agent-first thinking control**: Disables default runaway reasoning (`--reasoning off`) so thinking models (`ornith:35b`, Qwen3.5, Gemma 4, gpt-oss) emit direct tool calls instead of exhausting `max_tokens` in `<think>` blocks — while still allowing per-request opt-in via `think: true` or `reasoning_effort: "high"`.

## Measured results (Apple M1 Max, 64 GB, same GGUF blobs)

See [bench/RESULTS.md](bench/RESULTS.md) for full methodology and logs.

### `ornith:35b` (`qwen35moe`, Q4_K_M, 21.2 GB)

| Scenario | Ollama 0.40.18 | **kiln** | Speedup |
|---|---:|---:|---:|
| Model load (warm page cache) | 2.33 s | **1.58 s** (0.00 s `--preload`) | **1.47×** |
| Resident memory | 27.0 GB | **22.4 GB RSS** (1.14 GiB dirty) | **-4.6 GB** |
| A. Single stream | 59.6 tok/s | **60.3 tok/s** | 1.01× |
| B. 4 parallel agents | 49.2 tok/s | **99.2 tok/s** | **2.02×** |
| C. 2 agents × 6 turns (8k ctx, cold) | 60.5 s | **19.5 s** | **3.10×** |
| C. 2 agents × 6 turns (8k ctx, warm disk KV) | 37.2 s | **6.2 s** | **5.99×** |
| **4-agent × 6-turn swarm (24 turns, 8k ctx, cold)** | 96.75 s | **24.69 s** | **3.92×** |
| **4-agent × 6-turn swarm (24 turns, 8k ctx, warm)** | 96.75 s | **9.66 s** | **10.01×** |
| Prompt cache hit rate (swarm) | — | **99.7%** | — |
| Tool-calling round-trip (OpenAI & Ollama) | PASS | **PASS** | — |

## Quick start

### Requirements
- Rust toolchain (`cargo`)
- `llama.cpp` (`brew install llama.cpp` or `brew upgrade llama.cpp` — v1.1.0+ recommended for Apple Silicon Metal speedups)
- Existing models in `~/.ollama/models`, `~/.cache/huggingface/hub`, or custom folders in `~/.config/kiln/kiln.toml`

### Build & run

```bash
cargo build --release
```

Start kiln alongside Ollama (defaults to port `11435`, reading your Ollama models directly with zero copies):

```bash
# Start server and immediately preload ornith:35b for 0ms first-request latency
./target/release/kiln serve --preload ornith:35b
```

## Built-in Kiln Studio Web UI (Custom Gems / Agents) & macOS Menu Bar App (`Kiln.app`)

- **Kiln Studio (`http://127.0.0.1:11435/`)**: Modular web workbench (`crates/kiln-api/web/`) embedded directly in the `kiln` binary — inspired by Google Gemini Gems, LM Studio, Open WebUI, and AnythingLLM:
  - **Autonomous 4-Stage Deep Research (`🔬 Deep Research` / `/research`, `POST /kiln/research`)**: Multi-step local Deep Research pipeline — (1) decomposes your question + today's UTC date into targeted sub-queries, (2) searches **Google News RSS, BBC World, NPR News, Hacker News, DuckDuckGo, and local Knowledge Bases in parallel**, (3) fetches & reads **4–8 full primary-source articles concurrently** (filtering out generic homepages), and (4) streams a deeply cited executive report with an expandable **Research Trace**, clickable source pills, and **1-click `📚 Save to KB`**.
  - **Custom AI Agents ("Kiln Gems")**: Create, customize, and save specialized local AI agents (stored in `~/.config/kiln/agents.json`) with **✨ Generate / Update Gem with AI** (describe a Gem using any installed model), **✨ Magic Enhance**, **drag-and-drop Knowledge Files**, **Attached Local RAG Knowledge Bases**, **built-in local tools** (`news_search`, `web_search`, `web_fetch`, `kb_search`, `calculator`, `datetime`, `json_check` with an 8-turn live tool loop), starter prompts, 1-click **NVMe Prefix Cache Pre-Warming**, and a **right-hand Live Test Sandbox**.
  - **Local Knowledge Base & BM25 RAG Studio (`📚 Knowledge` tab, `~/.config/kiln/kb/`)**: AnythingLLM-style private document collections with zero external database — upload markdown, code, text, JSON, or CSV files, or **ingest live web URLs**, auto-chunked and indexed with sub-millisecond **BM25F retrieval** (`POST /kiln/kb/query`), live search tester, clickable **📚 Source Citations** in Chat, and automatic RAG grounding for Custom Gems (`gem:<id>`).
  - **Native Model Context Protocol (MCP) Server (`POST /mcp`)**: Streamable HTTP MCP JSON-RPC 2.0 server built straight into Kiln — plug Claude Desktop, Cursor, Windsurf, VS Code, or Antigravity into your local models (`kiln_chat`), Knowledge Bases (`kiln_kb_search`), privacy-friendly web search (`kiln_web_search`, `kiln_web_fetch`), isolated sandboxes (`kiln_sandbox_exec`), and live resources (`kiln://models`, `kiln://gems`, `kiln://kb`, `kiln://status`) with 1-click MCP config copy in the Dashboard.
  - **Sandboxed Code-Executing Swarm Studio (`Swarm` tab)**: Give 1 **Orchestrator** a real engineering task → it defines a shared interface contract, spins up an **isolated per-run Sandbox environment** (`~/.cache/kiln/sandboxes/<id>/`), prefills the shared brief into Kiln's KV cache once, fans out `1–4` parallel code-executing workers (`write_file`, `patch_file`, `read_file`, `list_files`, `run_command`), runs automated **QA Verification & Self-Healing Tests**, persists full **Run History** for replay, and renders outputs right inside the **Live Sandbox Workspace** (`Live Preview`, `Files`, and interactive `Terminal`). Includes **✨ Enhance Task**, Smart Speed Advisor, `Depth` selector, **live `MM:SS.d` Stopwatch Timer**, and an **interactive animated SVG Architecture Diagram**.
  - **Pro Chat Studio, Live Web Grounding, Structured JSON Mode & Multi-Turn Arena Leaderboard**: 8 curated themes, **server-side synced Chat History (`~/.config/kiln/chats.json`)** with full-text search & JSON Import/Export, **1-click `🌐 Web` Search Grounding** (zero-API-key DuckDuckGo with clickable citations), **`{ } JSON` Grammar-Constrained Structured Output** (`json_object` & custom `json_schema`), persistent **★ Default Model**, **Split-Screen Live Artifact & Code Canvas** with inline **▶ Run in Sandbox**, **Multi-Turn Model Arena** with speed-winner badges & **Local Leaderboard**, **⑂ Fork**, **⚡ Swarm** handoff, **🔊 TTS**, and `⌘K` Quick Switcher.
  - **Live Dashboard, Per-Model Tuner with ⚡ Auto-Benchmark & Draft-Model Speculative Decoding, & Direct HF GGUF Downloader**: Live RSS memory gauge, `tok/s` SVG sparkline, Live Slots visualizer, **⚡ Unload All**, **Smart Draft-Model Pairing** (highlights same-family small draft models for 1.4–1.7× speculative decoding speedup), `--prio-batch 2` high-priority prefill threads, GPU `--mmproj-offload`, live **⚡ Benchmark Settings** (`POST /kiln/benchmark/tune`), and **Direct Hugging Face GGUF Quantization Inspector & Streaming Downloader**.
- **Native macOS Menu Bar App (`Kiln.app`) with Fire Icon**: Sits cleanly in your macOS menu bar just like Ollama's tray app (`LSUIElement = true`) with a custom vector Fire icon (glows brighter while generating), auto-manages `kiln serve`, shows live RSS / cache hit % / tok/s, lets you 1-click load/unload any installed model, and has a **Gems / Agents** submenu to pre-warm and open any Gem straight in Kiln Studio.

```bash
# Build Kiln.app (with Retina Fire AppIcon.icns) and launch it in your menu bar:
./scripts/build-macos-app.sh
open ./Kiln.app          # or: ./target/release/kiln app
```

- **Point any AI agent or client at kiln**:
  - **OpenAI-compatible** (Codex, OpenCode, Cursor, Continue, harnessmith, LangChain, OpenAI SDK): `http://127.0.0.1:11435/v1`
  - **Ollama-compatible** (Open WebUI, LangChain `ChatOllama`, Ollama SDKs): `http://127.0.0.1:11435`
  - **Anthropic-compatible** (Claude SDK / Anthropic Messages API): `http://127.0.0.1:11435/v1/messages`

## CLI commands

```bash
kiln doctor                           # verify llama-server flags, Metal, memory, models
kiln list [--all]                     # list servable models (--all shows MLX/unservable reasons)
kiln show ornith:35b                  # inspect GGUF metadata, memory profile & exact command
kiln serve [--port 11435] [--preload ornith:35b]
kiln ui                               # open Kiln Studio in browser
kiln app                              # launch Kiln.app macOS menu bar icon
kiln about                            # show version, git commit, build info & update status
kiln update                           # check GitHub Releases for newer versions
kiln install                          # install Kiln.app to /Applications (or CLI to ~/.local/bin)
kiln run ornith:35b "Explain Rust lifetimes" [--think]
kiln warm ornith:35b                  # parallel NVMe page-cache prefetch + GPU load
kiln ps                               # live slots, RSS memory, cache hit %, tok/s
kiln stop ornith:35b                  # unload a model
kiln bench ornith:35b --against ollama
```

## Configuration (`~/.config/kiln/kiln.toml`)

```toml
[server]
host = "127.0.0.1"
port = 11435
keep_alive = "10m"
memory_budget_gb = 48
preload = ["ornith:35b"]
model_dirs = ["~/models"]

[models."ornith:35b"]
parallel = 4
ctx_per_slot = 16384        # 4 * 16384 = 65536 unified KV pool
kv_type = "q8_0"            # q8_0 | q4_0 | f16
spec_type = "ngram-map-k4v" # ngram-map-k4v | draft-mtp | draft-simple | none
reasoning = "off"           # off | on | auto (overridable per request)
# draft_model = "/path/to/small-draft.gguf"
```

## Releases, Versioning & Updating

Kiln uses a **version-aware CI & release pipeline** (`.github/workflows/ci.yml` and `.github/workflows/release.yml`):

- **Single source of truth**: `version` in root `Cargo.toml` is compiled into the CLI (`kiln about`, `kiln --version`), stamped with git commit SHA + build timestamp via `build.rs`, embedded into `Kiln.app/Contents/Info.plist`, exposed via `GET /kiln/status` and `GET /kiln/version`, and checked against GitHub Releases via `GET /kiln/update-check` (and in both Kiln Studio and the macOS Fire Menu Bar app).
- **Automated cross-platform releases**: Bump `version` in `Cargo.toml` and push to `main`. GitHub Actions verifies all tests, builds **macOS Universal (`Kiln.app` for Apple Silicon & Intel)**, **Linux x64**, and **Windows x64** binaries with SHA-256 checksums, and publishes GitHub Release `v<version>`. Pushes that do not change `version` skip release builds when all platform downloads already exist (and automatically retry any missing platform asset).
- **Updating safely**: Run `kiln install` or replace `/Applications/Kiln.app` with the new download — your `~/.config/kiln/kiln.toml`, custom Gems (`~/.config/kiln/agents.json`), and NVMe KV cache (`~/.cache/kiln/`) are preserved.

## Architecture

- `crates/kiln-core`: GGUF metadata reader (hybrid SSM/DeltaNet aware), Ollama/HF/folder registry, memory-aware profiler, parallel OS page-cache prefetcher, prefix-aware `SlotRouter` + persistent NVMe KV cache, and `llama-server` process supervisor.
- `crates/kiln-api`: Axum HTTP server providing OpenAI (`/v1/*`), Ollama (`/api/*`), thinking control mapping, chunk-by-chunk SSE/NDJSON streaming, and `/kiln/status` telemetry.
- `crates/kiln`: Single-binary CLI (`serve`, `run`, `warm`, `bench`, `list`, `ps`, `show`, `stop`, `doctor`).
