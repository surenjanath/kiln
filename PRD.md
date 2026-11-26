# kiln: a fast local model server for agents

**Status:** draft v1 · 2026-11-26 · owner: Surenjanath
**One line:** a single Rust binary that serves local LLMs faster than Ollama for agent workloads, by running llama.cpp's server with agent-tuned settings behind Ollama- and OpenAI-compatible APIs, so any project can switch from Ollama by changing one URL.

---

## 1. Problem

Agent frameworks (harnessmith and others) drive local models very differently from a chat app:

- **Several agents at once.** A harnessmith goal runs base attempts, improver sessions and probes in parallel. Ollama serves one request per model at a time by default, so parallel agents queue up and a "parallel" run is really serial.
- **The same long prompt, again and again.** Every agent turn re-sends the whole conversation: system prompt, tool schemas, file contents and earlier observations. Ollama keeps a single prompt-cache slot per model, so two interleaved agents keep evicting each other and the full prompt is re-read on every turn. harnessmith's testing notes record this as "prompt-cache thrash".
- **One token at a time.** Modern models ship multi-token-prediction (MTP) heads (e.g. `qwen3.6:35b-a3b-mtp-q8_0`), and agents copy a lot of text from their own context. Both allow speculative decoding, 1.5–2× faster per stream, which Ollama does not use.
- **Thinking models stall.** On Ollama, Qwen3.x and Gemma 4 think by default. A long hidden reasoning can use the whole reply budget: in a harnessmith run, a reply came back with 0 characters of answer after 1,019 of thinking.

The measured result on an M1 Max (64 GB): the fast mixture-of-experts models generate at 50–60 tok/s, but a hard data task still took 3–18 minutes through Ollama, and parallel stages ran one after another.

## 2. Goals

1. **Faster than Ollama on agent workloads**, on the same model file and the same machine (targets in §8).
2. **Drop-in replacement.** Speak Ollama's HTTP API (`/api/chat`, `/api/generate`, `/api/tags`, ...) and the OpenAI API (`/v1/chat/completions`, `/v1/models`, `/v1/embeddings`), streaming included, so existing clients work by changing only the base URL.
3. **Reuse the models already on disk.** Read Ollama's model store (`~/.ollama/models`) and Hugging Face caches directly: no re-download, no second copy.
4. **Zero tuning for the user.** Pick parallel slots, context size, KV cache, flash attention and speculative decoding per model and per machine automatically, with overrides in a config file.
5. **Reusable in any project.** A standalone binary and library, not part of harnessmith.

## 3. Non-goals (v1)

- Writing an inference engine. kiln supervises llama.cpp's `llama-server`, which already has the kernels, batching and speculative decoding.
- A model hub. `pull` may come later (§10); v1 serves models already on disk.
- MLX-format models (Ollama's `-mlx` / `mxfp8` tags). llama.cpp cannot read them. An optional MLX backend is a later milestone.
- A web UI, user accounts, or remote multi-user serving. kiln is for localhost and LAN.

## 4. Users and use cases

- **harnessmith**: add a connection with provider `openai` at `http://127.0.0.1:11435/v1`, or keep provider `ollama` pointed at kiln's Ollama-compatible port, and run several solver agents in parallel on one local model.
- **Any Ollama client** (Open WebUI, Continue, LangChain's Ollama class, scripts) points at kiln instead of `:11434`.
- **Benchmarking**: `kiln bench <model>` compares kiln and Ollama on the same file and prints the speed-up.

## 5. Functional requirements

### 5.1 Model discovery
- **R1.** List models from Ollama's store: parse `manifests/registry.ollama.ai/library/<name>/<tag>`, take the layer with media type `application/vnd.ollama.image.model`, and use the blob in `blobs/sha256-…` when it starts with the GGUF magic. Names keep Ollama's form (`gpt-oss:20b`).
- **R2.** Also list `.gguf` files from configured folders and the Hugging Face cache (`~/.cache/huggingface/hub/**.gguf`), plus split GGUFs (`-00001-of-0000N`).
- **R3.** Read each GGUF's metadata (architecture, parameter count, context length, expert count, MTP or NextN heads, chat template) without loading the weights.
- **R4.** Mark models kiln cannot serve (MLX, safetensors) as such in listings, with the reason.

### 5.2 Process supervision
- **R5.** Start one `llama-server` per loaded model on a free local port, on first request (lazy load); wait for `/health`; proxy to it.
- **R6.** Unload after an idle `keep_alive` (default 10 min, per request as in Ollama); keep total loaded size under a memory budget (default: 75% of RAM on Apple silicon); unload the least recently used model to make room.
- **R7.** Restart a crashed backend once and surface the error. Requests in flight get an error, never a hang.
- **R8.** `llama-server` path: config, then `PATH`, then known Homebrew paths. Check its version and capabilities (`--help` probe) at startup.

### 5.3 Agent-tuned defaults (the speed)
- **R9. Parallel slots.** `--parallel N` with a unified KV cache (`--kv-unified`), N = 4 by default and reduced to fit memory. Continuous batching is on.
- **R10. Prompt cache.** `--cache-reuse 256` and `--cache-ram` sized to the budget, so each agent's growing prompt reuses its KV prefix. Requests carrying the same conversation prefix are routed to the slot that holds it (llama-server's `id_slot`, or a prefix-hash affinity in kiln).
- **R11. Speculative decoding.** `--spec-type draft-mtp` when the GGUF has MTP heads; otherwise `ngram-mod` (it drafts from text already in the context, which suits agents that quote files and tool output); off when a benchmark shows no gain.
- **R12. Thinking control.** Map Ollama's `think` (false / true / level) and OpenAI's `reasoning_effort` onto the model's template; default **off** for agents, so the reply budget goes to the answer.
- **R13. Context.** Default context per slot from the model's metadata, capped by memory (e.g. 32k × 4 slots); honor `num_ctx` per request by choosing a slot profile, never by reloading the model mid-session (Ollama reloads on a `num_ctx` change).
- **R14.** Flash attention on, all layers on the GPU (`-ngl 99`), quantized KV (`q8_0`) when memory is tight.
- **R15.** Per-model overrides in `~/.config/kiln/kiln.toml` (slots, ctx, spec type, extra flags).

### 5.4 APIs
- **R16. OpenAI-compatible:** `POST /v1/chat/completions` (stream and non-stream, tools, `tool_choice`, `response_format`), `POST /v1/completions`, `POST /v1/embeddings`, `GET /v1/models`.
- **R17. Ollama-compatible:** `POST /api/chat`, `POST /api/generate` (stream as NDJSON, the default, or `stream:false`), `POST /api/embed`, `GET /api/tags`, `GET /api/ps`, `POST /api/show`, `GET /api/version`. Tool calls returned in Ollama's shape (`message.tool_calls[].function.arguments` as an object), `options` (`num_ctx`, `num_predict`, `temperature`, `top_p`, `seed`, `stop`) mapped onto llama-server's parameters.
- **R18.** Ports: Ollama-compatible on `11435` (configurable; `11434` when Ollama is not running and the user opts in), OpenAI-compatible under `/v1` on the same port.
- **R19.** `GET /kiln/status`: loaded models, slots busy and idle, cache hit rate, tokens/s, memory.

### 5.5 CLI
- `kiln serve` · `kiln list` · `kiln ps` · `kiln run <model> "<prompt>"` · `kiln stop <model>` · `kiln bench <model> [--against ollama]` · `kiln doctor` (llama-server found, version, Metal, memory, models usable).

## 6. Non-functional requirements

- **N1.** One static Rust binary (tokio, axum, reqwest with streaming). macOS arm64 first; Linux x86_64 and arm64 next; Windows after.
- **N2.** Proxy overhead under 2 ms per request and per streamed chunk; streams forwarded chunk by chunk, never buffered.
- **N3.** No network access except to localhost, unless a later `pull` is used.
- **N4.** Logs: one line per request (model, slot, prompt and cached tokens, tokens/s, speculative acceptance rate).
- **N5.** Tests: unit tests for manifest parsing, GGUF metadata, API translation (golden request/response pairs for both dialects); an integration test that serves a tiny GGUF (≤ 100 MB) end to end in CI.

## 7. Architecture

```
clients (harnessmith, Open WebUI, scripts)
        │  Ollama API (/api/*)   OpenAI API (/v1/*)
        ▼
┌──────────────── kiln (Rust, axum) ────────────────┐
│ router ─► dialect adapter (Ollama ⇄ OpenAI)        │
│        ─► scheduler: model → backend, slot affinity │
│ registry: Ollama store + GGUF dirs + HF cache       │
│ supervisor: spawn / health / idle-unload / LRU      │
│ profiler: per-model flags (slots, ctx, spec, KV)    │
└───────┬───────────────────────┬────────────────────┘
        ▼                       ▼
  llama-server :p1 (model A)   llama-server :p2 (model B)
  --parallel 4 --kv-unified --cache-reuse 256 --spec-type draft-mtp|ngram-mod
```

Crates: `kiln-core` (registry, GGUF reader, profiles, supervisor), `kiln-api` (dialect adapters), `kiln` (binary, CLI). Library use: other Rust projects can embed `kiln-core` to manage backends without the HTTP layer.

## 8. Success metrics (acceptance)

Same GGUF file, same Mac (M1 Max 64 GB), Ollama vs kiln, measured with `bench/bench.py` (included):

| scenario | target |
|---|---|
| A. single stream, tok/s | ≥ Ollama (no regression); ≥ 1.3× with MTP or ngram speculation |
| B. 4 parallel requests, total tok/s | **≥ 2× Ollama** |
| C. 2 agents × 6 turns on a growing ~8k-token prompt, wall time | **≥ 1.5× faster** |
| D. harnessmith hard data goal (k=1) with a local solver | **≥ 1.5× faster** end to end, same correctness |
| E. API compatibility | harnessmith's `ollama` and `openai` providers pass unchanged; tool calls round-trip in both dialects |

**Ollama baseline**, gpt-oss:20b on the M1 Max: measured in `bench/BASELINE.md` (filled in by the harnessmith session; see §11).

## 9. Milestones

1. **M0, prove it (1 day).** Run `llama-server` by hand with the R9–R14 flags on `gpt-oss:20b`'s Ollama blob; run `bench/bench.py` against both. Continue only if scenarios B or C beat Ollama by ≥ 1.5×. Record the winning flags.
2. **M1, OpenAI proxy (2 days).** Registry over Ollama's store (R1, R3, R4), supervisor (R5–R8), profiler defaults, `/v1/*` passthrough with streaming, `kiln serve | list | ps`.
3. **M2, Ollama dialect (2 days).** `/api/*` translation including tool calls and NDJSON streaming (R17); thinking control (R12); golden tests.
4. **M3, speed features (2 days).** Slot affinity by prompt prefix (R10), speculative-decoding auto-selection with a quick self-benchmark per model (R11), memory budget and LRU (R6), `/kiln/status`.
5. **M4, harnessmith integration (1 day).** A "kiln" quick-fill in harnessmith's Models tab, connection concurrency = slots, and scenario D measured.
6. **M5, release.** CI builds for macOS arm64 and Linux, `kiln doctor`, README.

## 10. Later

- `kiln pull` from the Ollama registry and Hugging Face (GGUF only).
- MLX backend (`mlx_lm.server`) for MLX-format models, behind the same API.
- Saved slot caches per system prompt (`--slot-save-path`): an agent framework's fixed system prompt and tool schemas would never be re-read after the first run.
- Windows support.

## 11. Open questions and risks

- **Tool-call fidelity.** llama-server's `--jinja` parsers differ by model family; R17 needs golden tests per family (gpt-oss harmony format, Qwen, Gemma).
- **MTP availability.** Only some GGUFs carry MTP heads (Ollama's `-mtp-` tags). Most will fall back to ngram speculation, whose gain on agent text must be measured (M0).
- **Memory.** 4 slots × 32k context on a 35B model may not fit beside other apps. The profiler must degrade to fewer slots or a q8 KV cache rather than swap.
- **Port and naming.** Default 11435 to sit beside Ollama; taking over 11434 is opt-in.
- **llama.cpp flag churn.** Flags change between builds (e.g. `--draft` was removed). The capability probe (R8) must adapt or explain.

## Appendix: context from harnessmith

- Thinking defaults on Ollama returned empty replies for Qwen3.6 and Gemma 4. harnessmith now sends `think: false` by default.
- Measured on the M1 Max via Ollama: gpt-oss:20b 61 tok/s generation; gemma4:26b-mlx 49 tok/s but ~12 tok/s prompt processing (18 minutes for 3 agent steps); qwen3.6:35b-a3b-mxfp8 51 tok/s generation and ~490 tok/s prompt on a 14.5k-token prompt; qwen3.8:27b (dense) 17.6 tok/s.
