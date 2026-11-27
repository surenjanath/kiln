# kiln Benchmark Results

**Date:** 2026-11-26  
**Machine:** Apple M1 Max (32-core GPU, 64 GB unified memory, 400 GB/s bandwidth, macOS)  
**Engines:** Ollama `0.40.18` vs `kiln 0.1.0` driving `llama.cpp 1.1.0 (build 12774)` / `ggml 1.1.1`  
**Models:** Tested directly against Ollama's GGUF blobs in `~/.ollama/models/blobs/` (in-place, zero copies). Each engine ran alone with the other engine's models unloaded so neither contended for GPU or RAM.

---

## 1. `ornith:35b` (`qwen35moe`, 34.7B / 3B active, Q4_K_M, 21.2 GB)

### Load speed & memory footprint

| Metric | Ollama 0.40.18 | kiln | Improvement |
|---|---:|---:|---:|
| Load time (warm page cache) | 2.33 s (2.66 s to 1st reply) | **1.58 s** (1.78 s to 1st reply) | **1.47× faster** |
| Load time with `--preload` | — | **0.00 s** | Instant |
| Resident memory | 27.0 GB (`ollama ps`) | **22.4 GB RSS** (`1.14 GiB` dirty footprint) | **-4.6 GB saved** |
| Context allocation | 262k single slot (f16) | 65,536 unified across 4 slots (`q8_0` KV) | 4 concurrent slots |

### Throughput & multi-agent benchmarks (`kiln bench ornith:35b --against ollama`)

| Scenario | Ollama | kiln | Speedup |
|---|---:|---:|---:|
| A. Single stream (300 tok) | 59.6 tok/s | **60.3 tok/s** | 1.01× |
| B. 4 parallel agents (1,200 tok total) | 49.2 tok/s | **99.2 tok/s** | **2.02×** |
| C. 2 agents × 6 turns, ~8k shared prompt (cold) | 60.5 s | **19.5 s** | **3.10×** |
| C. 2 agents × 6 turns, ~8k shared prompt (warm disk KV) | 37.2 s | **6.2 s** | **5.99×** |
| D. Agentic code edit | 40.3 tok/s | **42.4 tok/s** *(up to 95.6 tok/s on verbatim file edits with 86.5% draft acceptance)* | 1.05× – 2.0× |
| E. OpenAI & Ollama tool-calling round-trip | PASS | **PASS** | — |

### 4-Agent × 6-Turn Parallel Swarm (24 turns, ~8k shared context)

Simulates 4 parallel coding/data subagents inspecting the same workspace/dataset concurrently over 6 turns each:

| Run | Wall time | Speedup vs Ollama | Prompt Cache Hit Rate |
|---|---:|---:|---:|
| Ollama `0.40.18` | 96.75 s | 1.00× | — (thrashing) |
| **kiln (cold — first time seeing prefix)** | **24.69 s** | **3.92×** | 91%+ |
| **kiln (warm — NVMe disk prefix restore)** | **9.66 s** | **10.01×** | **99.7%** |

---

## 2. `gpt-oss:20b` (`gpt-oss`, MoE 4/32, 13.8 GB, bundled Harmony Jinja template)

| Scenario | Ollama | kiln | Speedup |
|---|---:|---:|---:|
| A. Single stream | 43.4 tok/s | **43.4 tok/s** | 1.00× |
| B. 4 parallel agents | 40.6 tok/s | **77.1 tok/s** | **1.90×** |
| C. 2 agents × 6 turns (cold) | 32.4 s | **29.8 s** | **1.09×** |
| C. 2 agents × 6 turns (warm) | 22.0 s | **19.3 s** | **1.14×** |
| D. Agentic code edit | 35.3 tok/s | **38.0 tok/s** | **1.08×** |
| E. Tool call round-trip | PASS | **PASS** | — |

---

## 3. Why each optimization mattered

1. **Upgrading `llama.cpp` 10520 → 1.1.0 (`ggml 1.1.1`)**: Unlocked +25–68% Metal kernel throughput on `qwen35moe` (batch-4 decode jumped from 77.9 → 101.0 tok/s; batch-8 hit 130.5 tok/s).
2. **`-fit off --no-warmup --load-mode mmap`**: Eliminated `llama-server`'s double context allocation and startup warmup pass, dropping `ornith:35b` load time from 2.41 s → **1.58 s**.
3. **Hybrid SSM/DeltaNet-aware KV estimation + `q8_0` KV**: Correctly accounting for `qwen35moe.full_attention_interval = 4` (only 10 of 40 layers allocate KV cache) + `q8_0` KV cut `ornith:35b` RSS from 27 GB → **22.4 GB** (and `ornith:9b` estimated memory from 23.6 GB → **7.7 GB**).
4. **Prefix-hash `id_slot` pinning + single-flight shared-prefix NVMe cache (`--slot-save-path`)**: Eliminated Ollama's prompt-cache thrash completely. Turning 24 interleaved 8k-token turns from 96.75 s into **9.66 s (10.01× faster)** with a **99.7% cache hit rate**.
5. **Default `--reasoning off` + per-request `think` / `reasoning_effort`**: Prevented thinking models from burning hundreds of hidden tokens on simple tool calls while preserving full opt-in reasoning.
