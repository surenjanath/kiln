# kiln Benchmark Methodology & Results

**Date:** 2026-11-27  
**Machine:** Apple M1 Max (32-core GPU, 64 GB unified memory, 400 GB/s bandwidth, macOS, AC power)  
**Engines verified on host:** `ollama --version` → `0.40.18` vs `kiln` driving `llama.cpp 1.1.0 (build 12774)` / `ggml 1.1.1`  
**Models:** Tested directly against Ollama's GGUF blobs in `~/.ollama/models/blobs/` (in-place, zero copies). Each engine ran alone with the other engine's models unloaded so neither contended for GPU or RAM.

---

## Fair Matched-Config Comparison (`--runs 3`, Median & p90)

Both engines were configured identically for an apples-to-apples comparison on `ornith:35b` (`qwen35moe`, 34.7B / 3B active, Q4_K_M, 21.2 GB, 100% GPU):
- **Matched Ollama (`0.40.18`)**: `OLLAMA_NUM_PARALLEL=4 OLLAMA_KV_CACHE_TYPE=q8_0 OLLAMA_CONTEXT_LENGTH=16384 OLLAMA_FLASH_ATTENTION=1 ollama serve` (verified via `ollama ps`: `21 GB`, `100% GPU`, `16384` ctx)
- **Kiln (`v0.13.1+`)**: Default out-of-the-box profile (4 parallel slots, `q8_0` KV, `16384` ctx/slot = `65536` unified pool, `SlotRouter` pinning, single-flight prefix prefill + NVMe KV cache)
- **Both COLD and WARM runs measured separately for BOTH engines** across 3 iterations via:
  ```bash
  OLLAMA_NUM_PARALLEL=4 OLLAMA_KV_CACHE_TYPE=q8_0 OLLAMA_CONTEXT_LENGTH=16384 OLLAMA_FLASH_ATTENTION=1 ollama serve
  python3 bench/bench.py --model ornith:35b --runs 3 \
    --kiln http://127.0.0.1:11435 --ollama http://127.0.0.1:11434 \
    --json-out bench/latest.json
  ```

| Scenario (`ornith:35b`, 3 runs) | Matched Ollama 0.40.18 (median / p90) | Kiln (median / p90) | Speedup (median) |
|---|---:|---:|---:|
| **A. Single stream** (300 tok) | 42.1 / 51.7 tok/s | **52.1 / 58.9 tok/s** | **1.24×** |
| **B. 4 parallel agents** (1,200 tok, 1 turn) | 72.0 / 72.4 tok/s | **85.0 / 87.9 tok/s** | **1.18×** |
| **C. 2 agents × 6 turns** (~8k shared, cold) | 56.07s / 62.99s | **23.54s / 23.74s** | **2.38× faster** |
| **C. 2 agents × 6 turns** (~8k shared, warm) | 23.32s / 23.77s | **6.31s / 6.59s** | **3.70× faster** |
| **D. 4 agents × 6 turns** (24 turns, cold) | 110.63s / 115.26s | **29.06s / 34.46s** | **3.81× faster** |
| **D. 4 agents × 6 turns** (24 turns, warm) | 38.29s / 39.06s | **11.13s / 11.24s** | **3.44× faster** |

### Raw per-run numbers (`runs = 3`)

- **Kiln**:
  - A Single stream (tok/s): `[58.91, 51.56, 52.06]`
  - B 4 parallel (tok/s): `[61.05, 87.87, 84.99]`
  - C 2×6 cold (s): `[23.74, 23.54, 22.79]` · warm (s): `[6.11, 6.59, 6.31]`
  - D 4×6 cold (s): `[29.06, 34.46, 29.02]` · warm (s): `[10.48, 11.24, 11.13]`
- **Matched Ollama 0.40.18**:
  - A Single stream (tok/s): `[51.69, 42.11, 41.18]`
  - B 4 parallel (tok/s): `[72.35, 71.35, 72.00]`
  - C 2×6 cold (s): `[55.40, 56.07, 62.99]` · warm (s): `[22.99, 23.32, 23.77]`
  - D 4×6 cold (s): `[107.74, 110.63, 115.26]` · warm (s): `[39.06, 36.88, 38.29]`

### Key Takeaways

1. **Single-turn 4-parallel gap shrinks to 1.18× when Ollama is configured with `OLLAMA_NUM_PARALLEL=4` + `q8_0` KV** (from 2.0× against stock 1-slot Ollama) — as expected when both engines run 4-way continuous batching on the same `llama.cpp` backend.
2. **Multi-agent interleaved swarms stay 2.4×–3.8× faster on Kiln (both cold AND warm)** because of Kiln's actual architectural differences:
   - **Per-conversation `id_slot` pinning (`SlotRouter`)** prevents interleaved agents from evicting each other's KV cache on every turn.
   - **Single-flight shared-prefix prefill + NVMe KV cache** prefills the shared ~8k context once and restores it into sibling slots in milliseconds instead of re-prefilling per agent.

---

## Historical Reference: Initial Single-Run vs Stock Ollama 0.40.18

For comparison against out-of-the-box stock Ollama defaults (`1 slot`, `f16` KV, `262k` ctx, 27.0 GB resident):

| Metric (`ornith:35b`, stock Ollama) | Stock Ollama (1 slot, f16) | Kiln (4 slots, q8_0) |
|---|---:|---:|
| Load time (warm page cache) | 2.33 s | **1.58 s** |
| Resident memory | 27.0 GB | **22.4 GB RSS** |
| B. 4 parallel agents (single turn) | 49.2 tok/s | **99.2 tok/s** |

### `gpt-oss:20b` (`gpt-oss`, MoE 4/32, 13.8 GB, bundled Harmony Jinja template)

| Scenario | Stock Ollama 0.40.18 | Kiln |
|---|---:|---:|
| A. Single stream | 43.4 tok/s | **43.4 tok/s** |
| B. 4 parallel agents | 40.6 tok/s | **77.1 tok/s** |
| C. 2 agents × 6 turns (cold / warm) | 32.4 s / 22.0 s | **29.8 s / 19.3 s** |
| D. Agentic code edit | 35.3 tok/s | **38.0 tok/s** |
| E. Tool-calling round-trip | PASS | **PASS** |
