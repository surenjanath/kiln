# kiln — Fast Multi-Agent Local LLM Server

A single Rust binary that serves your existing Ollama & Hugging Face GGUF models in place (zero copies) behind drop-in **OpenAI (`/v1/*`)**, **Ollama (`/api/*`)**, and **Anthropic (`/v1/messages`)** APIs — engineered specifically to stop multi-agent prompt-cache thrashing.

![Kiln Studio chat with a local qwen2.5:3b model](docs/images/chat.png)

**[Watch the walkthrough (1:45)](https://www.reddit.com/r/SideProject/comments/1y8w8yz/i_built_kiln_a_local_llm_server_in_rust_that/)** · **[Download the latest release](https://github.com/surenjanath/kiln/releases/latest)** · [See more screenshots](#screenshots)

## Why kiln exists

1. **Zero prompt-cache thrashing (`SlotRouter`)**: Every conversation is pinned to its own `id_slot` by hashing its root (`tools + system + first user message`). Interleaved agents stay on their own slots instead of evicting each other's KV cache on every turn.
2. **Single-flight shared-prefix prefill + versioned NVMe KV cache**: When parallel agents share a long system prompt, tool schema, or workspace context, Kiln prefills that prefix **once**, persists the exact KV/SSM checkpoint to `~/.cache/kiln/slots/` (versioned per model file + `llama.cpp` build + KV config, with LRU disk-size capping), and restores it into other slots in milliseconds.
3. **True continuous batching (`-np 4 --kv-unified`)**: Parallel subagents run simultaneously on a shared unified KV pool instead of queuing serially.
4. **Fast loading & right-sized memory**:
   - `-fit off --no-warmup --load-mode mmap` + `--prio 2 --prio-batch 2` + GPU `--mmproj-offload`.
   - Hybrid SSM/DeltaNet-aware KV estimation (`full_attention_interval`) + architecture-aware `f16`/`q8_0`/`q4_0` KV selection.
5. **Agent-first thinking control**: Defaults to `--reasoning off` so thinking models emit direct tool calls without exhausting `max_tokens` in `<think>` blocks, while supporting per-request opt-in via `think: true` or `reasoning_effort`.

## Benchmarks (Apples-to-Apples vs Matched Ollama)

Measured on Apple M1 Max (64 GB, AC power) across **3 runs (median / p90)** on `ornith:35b` (21.2 GB, 100% GPU), with Ollama explicitly matched to Kiln's parallelism, KV quantization, context length, and flash attention (`OLLAMA_NUM_PARALLEL=4 OLLAMA_KV_CACHE_TYPE=q8_0 OLLAMA_CONTEXT_LENGTH=16384 OLLAMA_FLASH_ATTENTION=1`):

| Workload (`ornith:35b`, 3 runs) | Matched Ollama 0.40.18 (median / p90) | Kiln (median / p90) | Speedup |
|---|---:|---:|---:|
| Single stream (300 tok) | 42.1 / 51.7 tok/s | **52.1 / 58.9 tok/s** | **1.24×** |
| 4 parallel agents (1 turn, 1,200 tok) | 72.0 / 72.4 tok/s | **85.0 / 87.9 tok/s** | **1.18×** |
| 2 agents × 6 turns (~8k shared, cold) | 56.07s / 62.99s | **23.54s / 23.74s** | **2.38× faster** |
| 2 agents × 6 turns (~8k shared, warm) | 23.32s / 23.77s | **6.31s / 6.59s** | **3.70× faster** |
| **4 agents × 6 turns (24 turns, cold)** | **110.63s / 115.26s** | **29.06s / 34.46s** | **3.81× faster** |
| **4 agents × 6 turns (24 turns, warm)** | **38.29s / 39.06s** | **11.13s / 11.24s** | **3.44× faster** |

Single-turn parallel throughput is close once Ollama is tuned (`1.18×`). The **3.4×–3.8×** speedup on multi-agent swarms comes directly from Kiln's per-conversation `id_slot` pinning, single-flight shared-prefix prefill, and persistent NVMe KV cache. See [bench/RESULTS.md](bench/RESULTS.md) for raw per-run data and reproduce with one command:

```bash
OLLAMA_NUM_PARALLEL=4 OLLAMA_KV_CACHE_TYPE=q8_0 OLLAMA_CONTEXT_LENGTH=16384 OLLAMA_FLASH_ATTENTION=1 ollama serve
python3 bench/bench.py --model ornith:35b --runs 3 \
  --kiln http://127.0.0.1:11435 --ollama http://127.0.0.1:11434
```

## Quick start

### Requirements
- Rust toolchain (`cargo`), only if you build from source
- `llama.cpp` (`brew install llama.cpp` — minimum build `5000`; `kiln doctor` verifies exact flags & version)
- Existing GGUF models in `~/.ollama/models`, `~/.cache/huggingface/hub`, or custom folders in `~/.config/kiln/kiln.toml`

### Download

Install `llama.cpp` first, then download the latest version for your system from [GitHub Releases](https://github.com/surenjanath/kiln/releases/latest):

- **macOS (Apple Silicon and Intel):** unzip it and move `Kiln.app` to `/Applications`. If macOS blocks the app the first time, right-click it and choose **Open**.
- **Linux x64:** extract it, put `kiln` on your `PATH`, then run `kiln serve`.
- **Windows x64:** unzip it, then run `kiln.exe serve`.

Kiln Studio opens at `http://127.0.0.1:11435/`.

### Build from source

```bash
# Full build (inference server + Kiln Studio web UI & MCP)
cargo build --release

# Minimal auditable inference-only server (no web UI, sandbox, RAG, or MCP)
cargo build --release --no-default-features

# Start alongside Ollama (defaults to 127.0.0.1:11435, zero model copies)
./target/release/kiln serve --preload ornith:35b
```

Point any OpenAI, Ollama, or Anthropic client at Kiln:
- **OpenAI Chat Completions**: `http://127.0.0.1:11435/v1`
- **OpenAI Responses API**: `http://127.0.0.1:11435/v1/responses`
- **Ollama**: `http://127.0.0.1:11435`
- **Anthropic Messages**: `http://127.0.0.1:11435/v1/messages`
- **Prometheus metrics**: `http://127.0.0.1:11435/metrics`

## Security

See [SECURITY.md](SECURITY.md) for the complete security model:
- **Per-installation auth token** (`~/.config/kiln/token`, mode `0600`) required on `/kiln/*` and `/mcp`.
- **No wildcard CORS** (`Access-Control-Allow-Origin: *` removed); strict `Host` & `Origin` validation blocks cross-origin attacks and DNS rebinding.
- **Opt-in sandbox shell execution** (`allow_shell_exec = false` by default); on macOS, opted-in commands run inside kernel-enforced `/usr/bin/sandbox-exec` (network denied, writes jailed to sandbox, credentials unreadable).
- **SSRF protection** blocking loopback, RFC1918 private, link-local, and cloud metadata IPs in `web_fetch` and URL ingestion.

## Optional Kiln Studio & macOS Menu Bar App

The default `studio` feature bundles the modular **Kiln Studio** web workbench (Chat, Autonomous 4-Stage Deep Research, Custom Gems, Local BM25 Knowledge Base, Sandboxed Swarm, Model Arena, Model Tuner & HF GGUF Downloader, and native MCP server) plus `Kiln.app` (`./scripts/build-macos-app.sh`). See [docs/STUDIO.md](docs/STUDIO.md) for the full feature guide.

### Screenshots

Taken in Kiln 0.18.1 using a demo profile and `qwen2.5:3b`.

**Dashboard:** memory use, cache reuse, speed and live slots. This follows a short demo with two agents sharing a long prompt, so the 99% hit rate isn't a benchmark result. It doesn't count the first time Kiln processed the shared prompt.

![Kiln Studio dashboard showing memory use, cache hit rate, decode speed and live slots](docs/images/dashboard.png)

**Swarm:** splits a task between up to four workers, then checks the results. It's shown here before a task starts.

![Kiln Studio Swarm diagram with an orchestrator, four workers and a verifier](docs/images/swarm.png)

**Gems:** custom assistants with their own instructions, tools and reference files.

![Kiln Studio Gem editor with the Coding Partner Gem open](docs/images/gems.png)

## CLI commands

```bash
kiln doctor                           # verify llama-server min build, flags, GPU, memory, models
kiln list [--all]                     # list servable models (--all shows non-GGUF reasons)
kiln show ornith:35b                  # inspect GGUF metadata, profile & exact llama-server args
kiln serve [--port 11435] [--preload ornith:35b] [--allow-shell-exec]
kiln run ornith:35b "Explain Rust lifetimes" [--think]
kiln warm ornith:35b                  # parallel NVMe page-cache prefetch + GPU load
kiln ps                               # live slots, RSS, cache hit %, tok/s
kiln top                              # live terminal monitor
kiln chat [model]                     # chat in the terminal
kiln alias set gpt-4o ornith:35b      # use another name for a local model
kiln stop ornith:35b                  # unload a model
kiln bench ornith:35b --against ollama
kiln ui / kiln app / kiln about / kiln update / kiln install
```

## Configuration (`~/.config/kiln/kiln.toml`)

```toml
[server]
host = "127.0.0.1"
port = 11435
keep_alive = "10m"
memory_budget_gb = 48
max_disk_cache_gb = 8.0      # LRU cap on ~/.cache/kiln/slots
allow_shell_exec = false     # opt-in for sandbox shell execution
default_model = "ornith:35b"
preload = ["ornith:35b"]
model_dirs = ["~/models"]

[models."ornith:35b"]
parallel = 4
ctx_per_slot = 16384
kv_type = "q8_0"             # q8_0 | q4_0 | f16
spec_type = "ngram-map-k4v"  # ngram-map-k4v | draft-mtp | draft-simple | none
reasoning = "off"            # off | on | auto
```

## Architecture

- `crates/kiln-core`: GGUF metadata reader (hybrid SSM/DeltaNet aware), Ollama/HF/folder registry, memory-aware profiler, parallel OS page-cache prefetcher, versioned & size-capped `SlotRouter` + NVMe KV cache, BM25 RAG store, and `llama-server` supervisor.
- `crates/kiln-api`: Axum HTTP server providing OpenAI/Ollama/Anthropic APIs, Prometheus `/metrics`, security middleware (`Host`/`Origin`/token/SSRF), and the optional `studio` feature.
- `crates/kiln`: Single-binary CLI (`main.rs` + `ops.rs`).
