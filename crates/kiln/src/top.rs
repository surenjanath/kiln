//! Interactive CLI tools:
//! - `kiln top`   — live `htop`-style ANSI terminal monitor (memory bar, slots, KV/Radix/Embed/Response caches, tok/s, recent traces)
//! - `kiln chat`  — multi-turn interactive streaming terminal chat REPL
//! - `kiln alias` — list, set, or remove custom `[aliases]` in `~/.config/kiln/kiln.toml`

use anyhow::{Context, Result};
use futures_util::StreamExt;
use kiln_core::config::{home_dir, Config};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::Path;
use std::time::Duration;

fn read_auth_token() -> Option<String> {
    if let Ok(t) = std::env::var("KILN_AUTH_TOKEN") {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    let path = Config::auth_token_path(&home_dir());
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn bar(ratio: f64, width: usize) -> String {
    let filled = ((ratio.clamp(0.0, 1.0)) * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    format!("[{}{}]", "█".repeat(filled), "░".repeat(empty))
}

/// `kiln top` — live ANSI terminal monitor refreshing every `interval_ms`.
pub async fn top_cmd(url: &str, interval_ms: u64, once: bool) -> Result<()> {
    let base = url.trim_end_matches('/');
    let tok = read_auth_token();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;

    loop {
        let mut req_st = client.get(format!("{base}/kiln/status"));
        let mut req_tr = client.get(format!("{base}/kiln/traces"));
        if let Some(ref t) = tok {
            req_st = req_st.bearer_auth(t);
            req_tr = req_tr.bearer_auth(t);
        }

        let st: Value = match req_st.send().await {
            Ok(r) if r.status().is_success() => r.json().await.unwrap_or_default(),
            Ok(r) => {
                anyhow::bail!("GET {base}/kiln/status returned HTTP {}", r.status());
            }
            Err(e) => {
                anyhow::bail!("cannot reach Kiln at {base}: {e} (start with `kiln serve`)");
            }
        };
        let traces: Vec<Value> = match req_tr.send().await {
            Ok(r) if r.status().is_success() => r
                .json::<Value>()
                .await
                .ok()
                .and_then(|v| v.get("traces").and_then(Value::as_array).cloned())
                .unwrap_or_default(),
            _ => vec![],
        };

        if !once {
            print!("\x1b[2J\x1b[H");
        }
        let ver = st.get("version").and_then(Value::as_str).unwrap_or("?");
        let up = st.get("uptime_secs").and_then(Value::as_u64).unwrap_or(0);
        let rss = st
            .get("memory_rss_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0) as f64
            / 1e9;
        let budget = st
            .get("memory_budget_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(1) as f64
            / 1e9;
        let mem_ratio = if budget > 0.0 { rss / budget } else { 0.0 };
        let servable = st
            .get("models_servable")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let ec = st.get("embed_cache");
        let rc = st.get("response_cache");

        println!(
            "\x1b[1;33m🔥 KILN TOP\x1b[0m  v{ver}  │  {base}  │  uptime {}m {}s  │  {servable} models ready",
            up / 60,
            up % 60
        );
        println!(
            "Memory  {}  {rss:.1} / {budget:.1} GB ({:.0}%)",
            bar(mem_ratio, 26),
            mem_ratio * 100.0
        );
        println!(
            "Caches  Embed LRU: {}/{} hits ({} entries)  │  Response Cache: {}/{} hits ({} entries)",
            ec.and_then(|v| v.get("hits")).and_then(Value::as_u64).unwrap_or(0),
            ec.and_then(|v| v.get("hits")).and_then(Value::as_u64).unwrap_or(0)
                + ec.and_then(|v| v.get("misses")).and_then(Value::as_u64).unwrap_or(0),
            ec.and_then(|v| v.get("entries")).and_then(Value::as_u64).unwrap_or(0),
            rc.and_then(|v| v.get("hits")).and_then(Value::as_u64).unwrap_or(0),
            rc.and_then(|v| v.get("hits")).and_then(Value::as_u64).unwrap_or(0)
                + rc.and_then(|v| v.get("misses")).and_then(Value::as_u64).unwrap_or(0),
            rc.and_then(|v| v.get("entries")).and_then(Value::as_u64).unwrap_or(0),
        );
        println!("{}", "─".repeat(86));
        println!("\x1b[1mLOADED BACKENDS & LIVE SLOTS\x1b[0m");
        let loaded = st
            .get("loaded")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if loaded.is_empty() {
            println!("  (no models currently loaded — send a request or run `kiln warm <model>`)");
        } else {
            for b in &loaded {
                let name = b.get("model").and_then(Value::as_str).unwrap_or("?");
                let port = b.get("port").and_then(Value::as_u64).unwrap_or(0);
                let brss = b.get("rss_bytes").and_then(Value::as_u64).unwrap_or(0) as f64 / 1e9;
                let t = b.get("telemetry");
                let kv_pct = t
                    .and_then(|x| x.get("cache_hit_rate"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    * 100.0;
                let tps = t
                    .and_then(|x| x.get("avg_decode_tps"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let sh = t
                    .and_then(|x| x.get("slot_session_hits"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let rh = t
                    .and_then(|x| x.get("radix_prefix_hits"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let dh = t
                    .and_then(|x| x.get("disk_cache_hits"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                println!(
                    "  \x1b[1;36m{name}\x1b[0m  :{port}  {brss:.1} GB  │  KV \x1b[32m{kv_pct:.1}%\x1b[0m (slot:{sh} radix:{rh} disk:{dh})  │  \x1b[33m{tps:.1} tok/s\x1b[0m"
                );
                if let Some(slots) = b.get("slots").and_then(Value::as_array) {
                    print!("    Slots: ");
                    for s in slots {
                        let sid = s.get("id").and_then(Value::as_u64).unwrap_or(0);
                        let busy = s.get("busy").and_then(Value::as_bool).unwrap_or(false);
                        let pinned = s
                            .get("has_session")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if busy {
                            print!("\x1b[1;31m[#{sid} GEN]\x1b[0m ");
                        } else if pinned {
                            print!("\x1b[32m[#{sid} PIN]\x1b[0m ");
                        } else {
                            print!("\x1b[90m[#{sid} ---]\x1b[0m ");
                        }
                    }
                    println!();
                }
            }
        }
        if let Some(swarms) = st.get("active_swarms").and_then(Value::as_array) {
            if !swarms.is_empty() {
                println!("{}", "─".repeat(86));
                println!("\x1b[1mACTIVE SWARM RUNS\x1b[0m");
                for sw in swarms {
                    let id = sw.get("id").and_then(Value::as_str).unwrap_or("?");
                    let status = sw.get("status").and_then(Value::as_str).unwrap_or("?");
                    let r = sw.get("round").and_then(Value::as_u64).unwrap_or(1);
                    let mr = sw.get("max_rounds").and_then(Value::as_u64).unwrap_or(1);
                    let bb = sw.get("blackboard").and_then(Value::as_u64).unwrap_or(0);
                    let task = sw.get("task").and_then(Value::as_str).unwrap_or("");
                    println!("  \x1b[1;35m{id}\x1b[0m  [{status}]  Round {r}/{mr}  │  Blackboard: {bb}  │  {task}");
                }
            }
        }
        println!("{}", "─".repeat(86));
        println!(
            "\x1b[1mRECENT TRACES\x1b[0m  (ID   MODEL                      ENGINE      KV%     SPEED     WALL)"
        );
        if traces.is_empty() {
            println!("  (no requests recorded yet)");
        } else {
            for tr in traces.iter().take(8) {
                let id = tr.get("id").and_then(Value::as_u64).unwrap_or(0);
                let m = tr.get("model").and_then(Value::as_str).unwrap_or("?");
                let m_short: String = m.chars().take(24).collect();
                let eng = tr.get("backend").and_then(Value::as_str).unwrap_or("?");
                let kv = tr
                    .get("cache_hit_pct")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let tps = tr.get("tps").and_then(Value::as_f64).unwrap_or(0.0);
                let wall = tr.get("wall_ms").and_then(Value::as_u64).unwrap_or(0);
                println!(
                    "  #{id:<3} {m_short:<25} {eng:<10} {kv:5.1}%  {tps:6.1} t/s  {wall:>5}ms"
                );
            }
        }
        if once {
            return Ok(());
        }
        println!("\n\x1b[90mPress Ctrl+C to quit · refreshing every {interval_ms}ms\x1b[0m");
        let _ = std::io::stdout().flush();
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(interval_ms.max(250))) => {}
            _ = tokio::signal::ctrl_c() => {
                println!("\nBye.");
                return Ok(());
            }
        }
    }
}

/// `kiln chat <model>` — interactive multi-turn streaming terminal REPL.
pub async fn chat_cmd(model: &str, url: &str, system: Option<String>, think: bool) -> Result<()> {
    let base = url.trim_end_matches('/');
    let client = reqwest::Client::builder().no_proxy().build()?;
    let mut active_model = model.to_string();
    let mut use_think = think;
    let mut messages: Vec<Value> = vec![];
    if let Some(sys) = system.filter(|s| !s.trim().is_empty()) {
        messages.push(json!({"role": "system", "content": sys}));
    }

    println!(
        "\x1b[1;33m🔥 Kiln Chat\x1b[0m  model=\x1b[1m{active_model}\x1b[0m  server={base}\nCommands: /clear  /model <name>  /think  /exit\n"
    );
    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        print!("\x1b[1;36myou>\x1b[0m ");
        std::io::stdout().flush()?;
        line.clear();
        if stdin.lock().read_line(&mut line)? == 0 {
            break;
        }
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        if matches!(input, "/exit" | "/quit" | "exit" | "quit") {
            break;
        }
        if input == "/clear" {
            messages.retain(|m| m.get("role").and_then(Value::as_str) == Some("system"));
            println!("(conversation cleared)");
            continue;
        }
        if input == "/think" {
            use_think = !use_think;
            println!("(thinking mode: {})", if use_think { "ON" } else { "OFF" });
            continue;
        }
        if let Some(next_m) = input.strip_prefix("/model ").map(str::trim) {
            if !next_m.is_empty() {
                active_model = next_m.to_string();
                println!("(switched model to {active_model})");
            }
            continue;
        }

        messages.push(json!({"role": "user", "content": input}));
        let mut body = json!({
            "model": active_model,
            "messages": messages,
            "stream": true,
        });
        if use_think {
            body["think"] = json!(true);
        }

        let resp = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&body)
            .send()
            .await
            .with_context(|| format!("POST {base}/v1/chat/completions"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let err = resp.text().await.unwrap_or_default();
            eprintln!("\x1b[31merror ({status}): {err}\x1b[0m");
            messages.pop();
            continue;
        }

        print!("\x1b[1;33mkiln>\x1b[0m ");
        std::io::stdout().flush()?;
        let mut full_reply = String::new();
        let mut buf = String::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            buf.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(nl) = buf.find('\n') {
                let raw_line = buf[..nl].trim().to_string();
                buf.drain(..=nl);
                let Some(data) = raw_line.strip_prefix("data:").map(str::trim) else {
                    continue;
                };
                if data == "[DONE]" {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(data) {
                    if let Some(delta) = v
                        .pointer("/choices/0/delta/content")
                        .and_then(Value::as_str)
                    {
                        print!("{delta}");
                        std::io::stdout().flush()?;
                        full_reply.push_str(delta);
                    }
                }
            }
        }
        println!("\n");
        messages.push(json!({"role": "assistant", "content": full_reply}));
    }
    Ok(())
}

/// `kiln alias` — manage `[aliases]` in `~/.config/kiln/kiln.toml`.
pub fn alias_cmd(
    cfg_path: &Path,
    action: &str,
    from: Option<String>,
    to: Option<String>,
) -> Result<()> {
    let mut cfg = Config::load(cfg_path)?;
    match action {
        "list" | "ls" => {
            println!("Built-in smart tiers: auto, fast, smart, code, embed");
            if cfg.aliases.is_empty() {
                println!("No custom aliases in {}", cfg_path.display());
            } else {
                println!("Custom aliases ({}):", cfg_path.display());
                for (k, v) in &cfg.aliases {
                    println!("  {k:<24} -> {v}");
                }
            }
        }
        "set" | "add" => {
            let f = from.context("usage: kiln alias set <alias> <target-model>")?;
            let t = to.context("usage: kiln alias set <alias> <target-model>")?;
            cfg.aliases.insert(f.clone(), t.clone());
            cfg.save(cfg_path)?;
            println!("Saved alias {f} -> {t} in {}", cfg_path.display());
        }
        "rm" | "remove" | "del" => {
            let f = from.context("usage: kiln alias rm <alias>")?;
            if cfg.aliases.remove(&f).is_some() {
                cfg.save(cfg_path)?;
                println!("Removed alias {f} from {}", cfg_path.display());
            } else {
                println!("Alias '{f}' not found");
            }
        }
        other => anyhow::bail!("unknown alias action '{other}' (expected: list, set, rm)"),
    }
    Ok(())
}
