#!/usr/bin/env python3
"""
Reproducible multi-run benchmark for Kiln vs Ollama (or any OpenAI-compatible server).

Usage (single command):
  # Fair matched-config Ollama comparison (start Ollama with OLLAMA_NUM_PARALLEL=4 OLLAMA_KV_CACHE_TYPE=q8_0):
  python3 bench/bench.py --model ornith:35b --runs 3 \
      --kiln http://127.0.0.1:11435 --ollama http://127.0.0.1:11434

Reports median & p90 across `--runs` iterations for:
  A. Single stream (300 tok)
  B. 4 parallel agents (1,200 tok total)
  C. 2 interleaved agents x 6 turns (~8k shared context), COLD and WARM measured for BOTH engines
  D. 4 interleaved agents x 6 turns (24 turns, ~8k shared context), COLD and WARM measured for BOTH engines
"""

import argparse
import concurrent.futures as cf
import json
import os
import statistics
import subprocess
import sys
import time
import urllib.request


def percentile(vals, p):
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return s[idx]


def load_kiln_token():
    if os.environ.get("KILN_AUTH_TOKEN"):
        return os.environ["KILN_AUTH_TOKEN"].strip()
    path = os.path.expanduser("~/.config/kiln/token")
    try:
        return open(path).read().strip()
    except OSError:
        return ""


def http_json(url, payload=None, method=None, headers=None, timeout=900):
    hdrs = {"content-type": "application/json"}
    if headers:
        hdrs.update(headers)
    data = json.dumps(payload).encode() if payload is not None else None
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method or ("POST" if data else "GET"))
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)


def chat(base_v1, model, msgs, max_tokens=200):
    body = {"model": model, "messages": msgs, "max_tokens": max_tokens, "temperature": 0}
    t0 = time.perf_counter()
    r = http_json(base_v1 + "/chat/completions", body)
    dt = time.perf_counter() - t0
    u = r.get("usage", {})
    return dt, u.get("completion_tokens", 0), u.get("prompt_tokens", 0)


def build_shared_ctx(run_salt):
    header = f"Dataset Run {run_salt}:\n"
    rows = [
        f"O{i:04d},2026-05-{i % 28 + 1:02d},C{i % 50:03d},\"€{i * 7 % 2000},{i % 100:02d}\",EUR,completed"
        for i in range(250)
    ]
    return header + "\n".join(rows)


def run_swarm(base_v1, model, agents, turns, ctx):
    def worker(a):
        msgs = [
            {"role": "system", "content": "You are a concise data analysis agent."},
            {"role": "user", "content": ctx + f"\nAgent {a}: summarize anomalies step by step."},
        ]
        for turn in range(turns):
            chat(base_v1, model, msgs, max_tokens=60)
            msgs.append({"role": "assistant", "content": f"(turn {turn} notes)"})
            msgs.append({"role": "user", "content": f"Continue with step {turn + 1}. Observation: row O{turn:04d} ok."})

    t0 = time.perf_counter()
    with cf.ThreadPoolExecutor(agents) as ex:
        list(ex.map(worker, range(agents)))
    return time.perf_counter() - t0


def bench_engine(name, base_url, model, runs, kiln_token=""):
    base_v1 = base_url.rstrip("/") + "/v1"
    print(f"\n=== Benchmarking {name} ({base_v1}) · model={model} · runs={runs} ===", flush=True)
    # Warm load
    chat(base_v1, model, [{"role": "user", "content": "hi"}], max_tokens=5)

    a_tps, b_tps = [], []
    c_cold, c_warm = [], []
    d_cold, d_warm = [], []

    for r in range(1, runs + 1):
        print(f"  Run {r}/{runs}...", flush=True)
        # A: Single stream
        dt, ct, _ = chat(
            base_v1,
            model,
            [{"role": "user", "content": "Write a Python function that parses European money strings like '€1.234,50', with 4 tests."}],
            max_tokens=300,
        )
        a_tps.append(ct / max(dt, 0.01))

        # B: 4 parallel agents
        t0 = time.perf_counter()
        with cf.ThreadPoolExecutor(4) as ex:
            rs = list(
                ex.map(
                    lambda i: chat(
                        base_v1,
                        model,
                        [{"role": "user", "content": f"Task {i}: write a Python function #{i} that validates an order row, with tests."}],
                        max_tokens=300,
                    ),
                    range(4),
                )
            )
        wall = time.perf_counter() - t0
        b_tps.append(sum(x[1] for x in rs) / max(wall, 0.01))

        # C: 2 agents x 6 turns (fresh salted context = COLD, then repeat same context = WARM)
        ctx_c = build_shared_ctx(f"{name}-C-{int(time.time())}-{r}")
        c_cold.append(run_swarm(base_v1, model, 2, 6, ctx_c))
        c_warm.append(run_swarm(base_v1, model, 2, 6, ctx_c))

        # D: 4 agents x 6 turns (24 turns: fresh salted context = COLD, then repeat same context = WARM)
        ctx_d = build_shared_ctx(f"{name}-D-{int(time.time())}-{r}")
        d_cold.append(run_swarm(base_v1, model, 4, 6, ctx_d))
        d_warm.append(run_swarm(base_v1, model, 4, 6, ctx_d))

    def stats(xs):
        return {"median": statistics.median(xs), "p90": percentile(xs, 90), "runs": [round(x, 2) for x in xs]}

    res = {
        "engine": name,
        "A_single_tps": stats(a_tps),
        "B_parallel4_tps": stats(b_tps),
        "C_2x6_cold_s": stats(c_cold),
        "C_2x6_warm_s": stats(c_warm),
        "D_4x6_cold_s": stats(d_cold),
        "D_4x6_warm_s": stats(d_warm),
    }
    print(f"  A Single stream      : median {res['A_single_tps']['median']:.1f} tok/s (p90 {res['A_single_tps']['p90']:.1f})")
    print(f"  B 4 parallel agents  : median {res['B_parallel4_tps']['median']:.1f} tok/s (p90 {res['B_parallel4_tps']['p90']:.1f})")
    print(f"  C 2x6 swarm (cold)   : median {res['C_2x6_cold_s']['median']:.2f}s (p90 {res['C_2x6_cold_s']['p90']:.2f}s)")
    print(f"  C 2x6 swarm (warm)   : median {res['C_2x6_warm_s']['median']:.2f}s (p90 {res['C_2x6_warm_s']['p90']:.2f}s)")
    print(f"  D 4x6 swarm (cold)   : median {res['D_4x6_cold_s']['median']:.2f}s (p90 {res['D_4x6_cold_s']['p90']:.2f}s)")
    print(f"  D 4x6 swarm (warm)   : median {res['D_4x6_warm_s']['median']:.2f}s (p90 {res['D_4x6_warm_s']['p90']:.2f}s)")
    return res


def cmd_out(cmd):
    try:
        return subprocess.check_output(cmd, stderr=subprocess.STDOUT, text=True).strip()
    except Exception:
        return "unknown"


def main():
    ap = argparse.ArgumentParser(description="Reproducible Kiln vs Ollama multi-agent benchmark")
    ap.add_argument("--model", required=True, help="Model name (e.g. ornith:35b)")
    ap.add_argument("--kiln", default="http://127.0.0.1:11435", help="Kiln server base URL")
    ap.add_argument("--ollama", default="", help="Optional Ollama base URL (e.g. http://127.0.0.1:11434)")
    ap.add_argument("--runs", type=int, default=3, help="Number of iterations per scenario (median + p90)")
    ap.add_argument("--json-out", default="", help="Optional path to save raw JSON results")
    args = ap.parse_args()

    meta = {
        "model": args.model,
        "runs": args.runs,
        "ollama_version": cmd_out(["ollama", "--version"]),
        "llama_server_version": cmd_out(["llama-server", "--version"]).splitlines()[0] if cmd_out(["llama-server", "--version"]) else "unknown",
        "env_ollama_num_parallel": os.environ.get("OLLAMA_NUM_PARALLEL", "unset (default)"),
        "env_ollama_kv_cache_type": os.environ.get("OLLAMA_KV_CACHE_TYPE", "unset (default)"),
    }
    print("Environment:", json.dumps(meta, indent=2))
    tok = load_kiln_token()
    results = {"meta": meta}

    results["kiln"] = bench_engine("kiln", args.kiln, args.model, args.runs, tok)

    if args.ollama:
        # Unload Kiln before running Ollama so neither contends for GPU RAM.
        try:
            http_json(
                args.kiln.rstrip("/") + "/kiln/stop-all",
                {},
                headers={"Authorization": f"Bearer {tok}"} if tok else None,
            )
        except Exception:
            pass
        time.sleep(1.0)
        results["ollama"] = bench_engine("ollama", args.ollama, args.model, args.runs)

    if args.json_out:
        with open(args.json_out, "w") as f:
            json.dump(results, f, indent=2)
        print(f"\nSaved raw results to {args.json_out}")


if __name__ == "__main__":
    main()
