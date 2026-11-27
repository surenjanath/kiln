#!/usr/bin/env python3
"""
Autonomous 4-Agent Parallel Website Builder powered by Kiln + ornith:35b.
Stress-tests Kiln's parallel slots, NVMe shared-prefix caching, and OpenAI tool calling
by having 4 specialist AI agents collaborate concurrently to build a big multi-page website.
"""
import concurrent.futures as cf
import json
import os
import sys
import time
import urllib.request

BASE = os.environ.get("KILN_URL", "http://127.0.0.1:11435")
MODEL = os.environ.get("KILN_MODEL", "ornith:35b")
OUT_DIR = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "demo-website"))
os.makedirs(OUT_DIR, exist_ok=True)

SHARED_SPEC = """
# SHARED DESIGN SYSTEM & ARCHITECTURE SPECIFICATION — EmberCloud (Built by Kiln + ornith:35b)
You are part of a 4-agent parallel engineering swarm building **EmberCloud**, a flagship multi-page website for a next-generation Local & Edge AI Compute Platform.

## Required Files in `demo-website/`
1. `styles.css` — Shared dark-first obsidian & ember-fire design system (responsive, zero external CSS frameworks).
2. `index.html` — Rich flagship landing & interactive workbench page linking `styles.css` and `app.js` and `docs.html`.
3. `app.js` — Full interactive logic (benchmark switcher, pricing calculator, live API playground with OpenAI/Ollama/Anthropic tabs + optional live fetch to `http://127.0.0.1:11435/v1/chat/completions`, FAQ/docs tabs, copy buttons).
4. `docs.html` — Full technical documentation & API reference page linking `styles.css` and `index.html`.

## Shared Color & Typography Contract (MUST MATCH ACROSS ALL FILES)
- Background: `--bg: #0b0908`, `--surface: #15110f`, `--card: #1d1714`, `--border: #312722`
- Accent Fire Palette: `--fire-gold: #ffd166`, `--fire-orange: #ff6b2b`, `--fire-red: #d62828`, `--ok: #34d399`
- Text: `--text: #f7f2ec`, `--muted: #a99e95`
- Fonts: system sans-serif + monospace for code/metrics.

## Shared DOM IDs & Class Names Contract (MUST MATCH BETWEEN index.html, styles.css, app.js)
- Header nav: `.site-header`, `.nav-links`, `.brand-logo` (inline fire SVG!)
- Hero: `.hero`, `.hero-stats` (with `.stat-card`), `.btn-primary`, `.btn-secondary`
- Features bento grid: `#features`, `.bento-grid`, `.feature-card`
- Interactive Benchmark Section: `#benchmarks`, select `#bench-workload` (options: `swarm4`, `loop2x6`, `parallel4`, `single`), container `#bench-bars` (JS populates animated comparison bars for EmberCloud/Kiln vs Ollama Legacy!)
- Interactive Live API Playground: `#playground`, tab buttons `.api-tab[data-api="openai"|"ollama"|"anthropic"]`, `<pre id="api-code">`, button `#btn-copy-code`, input `#live-prompt`, button `#btn-test-live`, output `<pre id="live-output">`
- Interactive Pricing Calculator: `#pricing`, checkbox `#billing-annual`, range slider `#gpu-slider` (1..16), display `#gpu-count`, price elements `#price-pro`, `#price-cluster`, `#savings-badge`
- Architecture Explorer: `#architecture`, `.arch-grid`, `.arch-step`
- FAQ: `#faq`, `<details class="faq-item">`
- Footer: `.site-footer`
- Docs page (`docs.html`): `.docs-layout`, `.docs-sidebar`, `.docs-content`, `.endpoint-table`, `.code-block`

## Rules
- ALWAYS call `write_file` to save your complete, production-quality file. Never output truncated placeholders or `// TODO`.
- Keep all HTML semantic, accessible, self-contained (zero broken CDN links), and visually impressive.
"""

TOOLS = [
    {
        "type": "function",
        "function": {
            "name": "write_file",
            "description": "Write complete file contents inside demo-website/",
            "parameters": {
                "type": "object",
                "properties": {
                    "filename": {"type": "string", "description": "Relative filename like index.html, styles.css, app.js, or docs.html"},
                    "content": {"type": "string", "description": "Full file contents"}
                },
                "required": ["filename", "content"]
            }
        }
    },
    {
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "Read an existing file inside demo-website/",
            "parameters": {
                "type": "object",
                "properties": {"filename": {"type": "string"}},
                "required": ["filename"]
            }
        }
    },
    {
        "type": "function",
        "function": {
            "name": "list_files",
            "description": "List files currently written in demo-website/",
            "parameters": {"type": "object", "properties": {}}
        }
    }
]


def call_kiln(messages, tools=TOOLS, max_tokens=3600):
    body = {
        "model": MODEL,
        "messages": messages,
        "temperature": 0.5,
        "top_p": 0.95,
        "top_k": 20,
        "presence_penalty": 0.3,
        "max_tokens": max_tokens,
    }
    if tools:
        body["tools"] = tools
    req = urllib.request.Request(
        f"{BASE}/v1/chat/completions",
        json.dumps(body).encode(),
        {"content-type": "application/json"},
    )
    t0 = time.time()
    with urllib.request.urlopen(req, timeout=300) as resp:
        data = json.load(resp)
    return data, time.time() - t0


def exec_tool(name, args):
    if name == "write_file":
        fn = os.path.basename(args.get("filename", "out.txt"))
        content = args.get("content", "")
        path = os.path.join(OUT_DIR, fn)
        with open(path, "w", encoding="utf-8") as f:
            f.write(content)
        return f"Wrote {fn} ({len(content)} bytes, {content.count(chr(10))+1} lines)"
    if name == "read_file":
        fn = os.path.basename(args.get("filename", ""))
        path = os.path.join(OUT_DIR, fn)
        if not os.path.isfile(path):
            return f"File not found: {fn}"
        return open(path, encoding="utf-8").read()
    if name == "list_files":
        return ", ".join(sorted(os.listdir(OUT_DIR))) or "(empty)"
    return f"Unknown tool: {name}"


def extract_fenced(text):
    import re
    m = re.search(r"```[a-zA-Z0-9_-]*\n([\s\S]*?)```", text)
    return m.group(1).strip() if m else text.strip()


def run_agent(agent_name, task_prompt, target_file=None):
    msgs = [
        {"role": "system", "content": SHARED_SPEC},
        {"role": "user", "content": task_prompt},
    ]
    total_gen = 0
    total_cached = 0
    total_prompt = 0
    written = []
    t_start = time.time()

    for turn in range(3):
        # Emit large HTML/CSS directly in a single fenced block (avoids JSON double-escaping overhead),
        # while still using write_file tool calls whenever the model invokes them.
        use_tools = TOOLS if target_file is None else None
        data, dt = call_kiln(msgs, tools=use_tools, max_tokens=3600)
        choice = data["choices"][0]
        msg = choice["message"]
        ti = data.get("timings", {})
        gen = ti.get("predicted_n") or data.get("usage", {}).get("completion_tokens", 0)
        cn = ti.get("cache_n", 0)
        pn = ti.get("prompt_n", 0)
        total_gen += gen
        total_cached += cn
        total_prompt += pn + cn

        tcs = msg.get("tool_calls") or []
        if not tcs:
            if target_file and msg.get("content"):
                content = extract_fenced(msg["content"])
                res = exec_tool("write_file", {"filename": target_file, "content": content})
                written.append(target_file)
                print(f"  [{agent_name}] wrote {target_file} => {res} ({dt:.2f}s, {gen} tok, cache {cn}/{cn+pn})", flush=True)
            else:
                print(f"  [{agent_name}] turn {turn+1} done ({dt:.2f}s, {gen} tok, cache {cn}/{cn+pn})", flush=True)
            break

        msgs.append(msg)
        for tc in tcs:
            fn = tc["function"]["name"]
            raw_args = tc["function"].get("arguments", "{}")
            try:
                args = json.loads(raw_args) if isinstance(raw_args, str) else raw_args
            except json.JSONDecodeError as e:
                res = f"Tool arguments JSON error ({e}); keep concise and call write_file again."
                print(f"  [{agent_name}] turn {turn+1} JSON retry ({e})", flush=True)
                msgs.append({"role": "tool", "tool_call_id": tc.get("id", "c0"), "content": res})
                continue
            res = exec_tool(fn, args)
            if fn == "write_file":
                written.append(args.get("filename"))
            print(f"  [{agent_name}] turn {turn+1} -> {fn}({args.get('filename','')}) => {res} ({dt:.2f}s, {gen} tok, cache {cn}/{cn+pn})", flush=True)
            msgs.append({"role": "tool", "tool_call_id": tc.get("id", "c0"), "content": res})

    return {
        "agent": agent_name,
        "wall": time.time() - t_start,
        "gen": total_gen,
        "cached": total_cached,
        "prompt": total_prompt,
        "written": written,
    }


def main():
    print(f"=== Kiln Multi-Agent Website Builder ({MODEL} @ {BASE}) ===")
    # Ensure model is loaded
    urllib.request.urlopen(urllib.request.Request(
        f"{BASE}/kiln/warm",
        json.dumps({"model": MODEL, "prefetch": False, "load": True}).encode(),
        {"content-type": "application/json"},
    ), timeout=120).read()

    tasks = [
        (
            "Agent-CSS",
            "Write `styles.css` using `write_file`. Make it a complete, ultra-polished obsidian-and-fire dark design system (~220+ lines) styling EVERY class and ID in the specification: `.site-header`, `.brand-logo`, `.nav-links`, `.hero`, `.hero-stats`, `.stat-card`, `.bento-grid`, `.feature-card`, `#benchmarks`, `.bench-row`, `.bench-bar-track`, `.bench-bar-fill`, `#playground`, `.api-tab`, `.api-tab.active`, `#api-code`, `#live-output`, `#pricing`, `.pricing-grid`, `.price-card`, `.price-card.featured`, `.arch-grid`, `.arch-step`, `.faq-item`, `.site-footer`, AND `.docs-layout`, `.docs-sidebar`, `.docs-content`, `.endpoint-table`, `.code-block`. Include smooth hover glows, gradients, glassmorphism header, and mobile responsive rules.",
        ),
        (
            "Agent-HTML",
            "Write `index.html` using `write_file`. Build a rich, complete flagship landing page (~220+ lines) for EmberCloud linking `styles.css`, `app.js`, and `docs.html`. Include: sticky `.site-header` with inline fire SVG `.brand-logo` and links to Features, Benchmarks, Playground, Pricing, and Docs (`docs.html`); impactful `.hero` with headline, dual CTAs, and 4 `.stat-card`s (10.0x Swarm Speedup, 99.7% KV Cache Hit, 1.58s 35B Load, -4.6 GB RAM); `#features` 6-card `.bento-grid`; `#benchmarks` with `#bench-workload` dropdown (`swarm4`, `loop2x6`, `parallel4`, `single`) and `#bench-bars` container; `#playground` with `.api-tab` buttons (`openai`, `ollama`, `anthropic`), `<pre id='api-code'>`, `#btn-copy-code`, plus a Live Test box (`#live-prompt`, `#btn-test-live`, `<pre id='live-output'>`); `#pricing` with `#billing-annual` toggle, `#gpu-slider` (1-16), `#gpu-count`, `#savings-badge`, and 3 pricing tiers (`#price-pro`, `#price-cluster`); `#architecture` 4-step pipeline; `#faq` 5 `<details class='faq-item'>`; and `.site-footer`.",
        ),
        (
            "Agent-JS",
            "Write `app.js` using `write_file`. Implement ALL interactive behavior cleanly with zero external dependencies (~160+ lines): (1) Benchmark dataset for `swarm4`, `loop2x6`, `parallel4`, `single` rendering animated horizontal comparison bars in `#bench-bars` with speedup badges on load and on `#bench-workload` change; (2) API Playground switching `.api-tab` (`openai`, `ollama`, `anthropic`) updating `#api-code` with realistic curl/fetch examples targeting `http://127.0.0.1:11435`, `#btn-copy-code` clipboard copy with feedback, and `#btn-test-live` sending a real `fetch('http://127.0.0.1:11435/v1/chat/completions', ...)` with `#live-prompt` and streaming/showing reply + latency in `#live-output`; (3) Pricing calculator reacting to `#billing-annual` and `#gpu-slider` updating `#gpu-count`, `#price-pro`, `#price-cluster`, `#savings-badge`; (4) Smooth scroll + subtle entrance reveal. Guard all DOM lookups safely.",
        ),
        (
            "Agent-Docs",
            "Write `docs.html` using `write_file`. Build a comprehensive, clean Technical Documentation & API Reference page (~180+ lines) for EmberCloud / Kiln linking `styles.css` and `index.html`. Include `.site-header` (with inline fire SVG `.brand-logo` and link back to `index.html`), `.docs-layout` with sticky `.docs-sidebar` (Quickstart, OpenAI API, Ollama API, Anthropic API, Prefix Caching, Performance Tuning) and rich `.docs-content` sections featuring `.endpoint-table` listing all HTTP routes, realistic `.code-block` snippets for CLI & `kiln.toml` & Python/Node SDKs, and architecture callouts.",
        ),
    ]

    file_map = {"Agent-CSS": "styles.css", "Agent-HTML": "index.html", "Agent-JS": "app.js", "Agent-Docs": "docs.html"}
    resume = "--resume" in sys.argv
    if resume:
        tasks = [t for t in tasks if not os.path.isfile(os.path.join(OUT_DIR, file_map[t[0]]))]

    t0 = time.time()
    print(f"\nPhase 1: Launching {len(tasks)} parallel ornith:35b agents concurrently...", flush=True)
    with cf.ThreadPoolExecutor(max_workers=max(1, len(tasks))) as ex:
        futs = [ex.submit(run_agent, name, prompt, file_map[name]) for name, prompt in tasks]
        results = [f.result() for f in futs]
    wall_p1 = time.time() - t0

    tot_gen = sum(r["gen"] for r in results)
    tot_cached = sum(r["cached"] for r in results)
    tot_prompt = sum(r["prompt"] for r in results)
    print(f"\n=== Phase 1 Complete in {wall_p1:.2f}s ===")
    print(f"Total tokens generated : {tot_gen} tok ({tot_gen/wall_p1:.1f} tok/s aggregate across 4 agents!)")
    print(f"Prompt cache hit rate  : {tot_cached}/{tot_prompt} ({(tot_cached/max(1,tot_prompt))*100:.1f}%)")
    print("Generated files:")
    for fn in sorted(os.listdir(OUT_DIR)):
        p = os.path.join(OUT_DIR, fn)
        if os.path.isfile(p):
            txt = open(p, encoding="utf-8").read()
            print(f"  {fn:<16} {len(txt):>6} bytes  {txt.count(chr(10))+1:>4} lines")

    # Fetch kiln status snapshot
    st = json.load(urllib.request.urlopen(f"{BASE}/kiln/status"))
    for b in st.get("loaded", []):
        if b["model"] == MODEL:
            print("\nKiln live backend telemetry:", json.dumps(b["telemetry"], indent=2))


if __name__ == "__main__":
    main()
