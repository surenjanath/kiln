# kiln Benchmark Methodology & Results

**Date:** 2026-11-26 (methodology updated 2026-11-27)  
**Machine:** Apple M1 Max (32-core GPU, 64 GB unified memory, 400 GB/s bandwidth, macOS)  
**Engines verified on host:** `ollama --version` → `0.40.18` vs `kiln` driving `llama.cpp 1.1.0 (build 12774)` / `ggml 1.1.1`  
**Models:** Tested directly against Ollama's GGUF blobs in `~/.ollama/models/blobs/` (in-place, zero copies). Each engine ran alone with the other engine's models unloaded so neither contended for GPU or RAM.

---

## Important Methodology Disclosure (Stock Ollama vs Matched Config)

The initial measurements below compared **Kiln's out-of-the-box agent defaults** (4 parallel slots, `q8_0` KV cache, 65,536 unified context pool, prefix-hash `id_slot` pinning, NVMe prefix cache) against **Ollama's stock defaults** (single slot, `f16` KV cache, 262k context).

- Part of the **memory** and **parallel-batch** difference comes from Ollama's stock defaults (`f16` KV + 1 slot). When comparing throughput strictly on equal footing, start Ollama with matched settings:
  ```bash
  OLLAMA_NUM_PARALLEL=4 OLLAMA_KV_CACHE_TYPE=q8_0 ollama serve
  ```
- In the original single-run 4×6 swarm table below, Ollama's `96.75 s` figure was measured **once (cold)** and reused as the reference baseline for both Kiln cold and Kiln warm rows; Ollama's own warm-repeat swarm time was not separately measured in that first run.
- **Reproduce fair multi-run median & p90 numbers with one command** (measures both COLD and WARM runs for BOTH Kiln and Ollama separately across `--runs 3`):
  ```bash
  python3 bench/bench.py --model ornith:35b --runs 3 \
    --kiln http://127.0.0.1:11435 --ollama http://127.0.0.1:11434 \
    --json-out bench/latest.json
  ```

---

## Initial Single-Run Measurements (vs Stock Ollama 0.40.18)

### 1. `ornith:35b` (`qwen35moe`, 34.7B / 3B active, Q4_K_M, 21.2 GB)

| Metric | Stock Ollama 0.40.18 (1 slot, f16, 262k ctx) | Kiln (4 slots, q8_0, 64k unified) | Notes |
|---|---:|---:|---|
| Load time (warm page cache) | 2.33 s (2.66 s to 1st reply) | **1.58 s** (1.78 s to 1st reply) | `-fit off --no-warmup --load-mode mmap` |
| Resident memory | 27.0 GB (`ollama ps`) | **22.4 GB RSS** (`1.14 GiB` dirty) | `q8_0` KV + 64k unified pool vs Ollama 262k `f16` |
| A. Single stream (300 tok) | 59.6 tok/s | **60.3 tok/s** | Parity on single stream |
| B. 4 parallel agents (1,200 tok) | 49.2 tok/s *(stock 1 slot)* | **99.2 tok/s** *(4 slots)* | Re-run with `OLLAMA_NUM_PARALLEL=4` for matched comparison |
| C. 2 agents × 6 turns (~8k shared, cold) | 60.5 s | **19.5 s** | Slot pinning eliminates prompt-cache thrash |
| C. 2 agents × 6 turns (~8k shared, warm) | 37.2 s | **6.2 s** | Persistent NVMe prefix restore |
| D. 4 agents × 6 turns (24 turns, cold) | 96.75 s *(cold baseline)* | **24.69 s** | Single-flight prefix prefill + 4 pinned slots |
| D. 4 agents × 6 turns (24 turns, warm) | *(see `bench/bench.py` for Ollama warm)* | **9.66 s** | **99.7%** prompt cache hit rate |

### 2. `gpt-oss:20b` (`gpt-oss`, MoE 4/32, 13.8 GB, bundled Harmony Jinja template)

| Scenario | Stock Ollama 0.40.18 | Kiln |
|---|---:|---:|
| A. Single stream | 43.4 tok/s | **43.4 tok/s** |
| B. 4 parallel agents | 40.6 tok/s | **77.1 tok/s** |
| C. 2 agents × 6 turns (cold / warm) | 32.4 s / 22.0 s | **29.8 s / 19.3 s** |
| D. Agentic code edit | 35.3 tok/s | **38.0 tok/s** |
| E. Tool-calling round-trip | PASS | **PASS** |
