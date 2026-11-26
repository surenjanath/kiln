# Ollama baseline

Machine: Apple M1 Max, 64 GB, macOS. Ollama 0.40.18. Model: `gpt-oss:20b` (GGUF blob in `~/.ollama/models`, llama.cpp runner). Measured with `bench.py` on 2026-11-26, Ollama's OpenAI-compatible endpoint (`http://127.0.0.1:11434/v1`), temperature 0.

```
python3 bench/bench.py http://127.0.0.1:11434/v1 gpt-oss:20b
```

| scenario | Ollama |
|---|---|
| A. single stream | 42.0 tok/s (300 tokens in 7.1 s) |
| B. 4 parallel requests | **42.1 tok/s total** (1,200 tokens in 28.5 s): the four requests ran one after another |
| C. 2 agents × 6 turns, growing ~8k-token prompt | 31.8 s wall; per turn 11.1, 3.0, 3.8, 3.7, 4.2, 4.1 s |

Reading: B shows no parallelism at all (4 parallel = 1 stream). In C, the first turn pays for the whole prompt and later turns reuse a cache, but the two agents share one slot and wait on each other.

Targets (PRD §8): B ≥ 84 tok/s total, C ≤ 21 s wall, A ≥ 42 tok/s.
