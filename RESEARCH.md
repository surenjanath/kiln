# Prior art: has anyone built a faster Ollama?

Researched 2026-11-26. Most sources are project READMEs and blogs; vendor speed claims are marked as claims.

## Short answer

Yes, in parts, and mostly on **MLX** rather than llama.cpp. On the llama.cpp side, people run `llama-server` as is and put **llama-swap** in front of it for Ollama-style model switching. Nobody found combines what kiln targets: **Ollama's API as a drop-in + Ollama's existing model store + agent-tuned serving (parallel slots, prefix-cache affinity, speculative decoding, thinking off) + measured results.**

## Why Ollama is slow for agents (confirmed)

- Ollama defaults to `OLLAMA_NUM_PARALLEL=1`, so it queues requests one at a time. Our baseline shows it: 4 parallel requests = 42.1 tok/s total, the same as one stream (`bench/BASELINE.md`).
- Single user: Ollama, LM Studio and llama.cpp are within about 10% of each other, because all three run llama.cpp underneath. The gap is concurrency and caching, not kernels.
- Blog figures (secondary, not verified): vLLM about 485 tok/s total vs Ollama about 148 at 10 users; Ollama flat at about 41 tok/s at 128 concurrent requests.

## What exists

### llama.cpp-based
| project | what it is | gap vs kiln |
|---|---|---|
| `llama-server` (llama.cpp) | the engine: slots, continuous batching, prompt cache, speculative decoding (`draft-mtp`, `ngram-mod`) | one model per process, OpenAI API only, flags to tune by hand |
| [llama-swap](https://github.com/mostlygeek/llama-swap) (Go) | proxy in front of llama-server: starts the backend named in `model`, stops others, TTL unload, YAML config, groups of concurrent models; also vLLM and other backends | OpenAI API only (no Ollama dialect), no Ollama model store, no agent tuning, you write the flags |
| [llama.rs](https://github.com/delfianto/llama.rs) (Rust) | launcher and proxy for llama.cpp with a subset of the Ollama API plus OpenAI | the README says single model, not a complete Ollama replacement |
| Paddler (Rust, llama.cpp load balancer with slot awareness) | did not appear in searches; **unverified** | check before M3 (slot affinity) |

### MLX-based (Apple silicon)
| project | claims (vendor) |
|---|---|
| [Rapid-MLX](https://github.com/raullenchai/Rapid-MLX) (formerly vLLM-MLX) | up to 4× faster than mlx-lm on the same weights; radix prefix cache saved to disk; OpenAI + Anthropic APIs; focused on tool calling for coding agents |
| [vllm-mlx](https://github.com/waybarrios/vllm-mlx) | continuous batching, paged KV cache, prefix caching, SSD-tiered cache; OpenAI + Anthropic APIs |
| [oMLX](https://omlx.ai/) | paged KV cache persisted to SSD; agent time-to-first-token 30–90 s → under 5 s; 3.7× throughput at batch 8 |
| [mlx-serve](https://github.com/JaySNL/mlx-serve) | no Python; ~1.6× throughput at 4-way parallel |
| [mlxcel](https://blog.kubesimplify.com/mlxcel-rust-native-inference-engine-tested-on-m1-max) (Rust) | continuous batching, prefix caching, speculative decoding, KV compression; benchmarked on an M1 Max |
| [vllm-metal](https://vllm.ai/blog/2026-09-22-vllm-metal-v0-28-0) | vLLM on Apple silicon via a plugin; concurrent serving |

### Other engines
- [mistral.rs](https://github.com/EricLBuehler/mistral.rs): a pure-Rust engine with an OpenAI-compatible server. No Ollama API found.
- LM Studio: added concurrent batching; on Apple silicon it batches on MLX (per one comparison, Ollama's MLX runner serves one request at a time).

## Independent evidence

[SiliconBench](https://arxiv.org/abs/2609.19169) ([code](https://github.com/WindChimeRan/SiliconBench)) audits nine Apple-silicon serving stacks: llama.cpp, MLX LM, mistral.rs, vllm-metal, vllm-mlx, oMLX, Ollama, Transformers and SGLang, on Qwen3, Qwen3.5 and Gemma 4. Findings reported so far:
- **only three stacks pass its completion, fidelity and model-coverage gates.** Reliability is the real gap, not peak speed;
- vllm-metal more than doubles throughput from 1 to 16 concurrent requests (Qwen3-0.6B);
- two stacks complete every request only by pushing memory to the limit as throughput falls.

Read its result tables before M1: which three pass, and how llama.cpp ranks under concurrency.

## What this means for kiln

1. **Don't write an engine.** The kernels and batching exist (llama.cpp, and the MLX servers). kiln's value is the layer nobody has: Ollama drop-in + model-store reuse + agent tuning + reliability.
2. **Two backends, not one.** On a Mac, the strongest speed claims are on MLX, and the user's best fast models are MLX-format (`qwen3.6:35b-a3b-mxfp8`, `gemma4:26b-mlx`), which llama.cpp cannot load. Plan: llama-server for GGUF (M1), an MLX backend (Rapid-MLX, vllm-mlx or mlx-lm) for MLX models (move up from "Later").
3. **Benchmark the competition in M0**, with the same `bench.py`: llama-server as is, llama-swap, and one MLX server, against the Ollama baseline. If an existing tool already wins, kiln can wrap it instead of re-solving it.
4. **Reliability is a feature.** SiliconBench shows most stacks fail fidelity or completion gates. kiln's acceptance tests should check correct output and complete requests (tool calls, long contexts) under concurrency, not only tok/s.
