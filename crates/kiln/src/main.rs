use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use futures_util::StreamExt;
use kiln_core::config::{home_dir, Config};
use kiln_core::{prefetch, LlamaServer, Registry, Roots, Supervisor};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    name = "kiln",
    version,
    about = "A fast local model server for AI agents (llama.cpp behind Ollama- and OpenAI-compatible APIs)"
)]
struct Cli {
    /// Config file (default ~/.config/kiln/kiln.toml, or $KILN_CONFIG).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start the server (OpenAI at /v1 and Ollama at /api on the same port).
    Serve {
        #[arg(long)]
        host: Option<String>,
        #[arg(long, short)]
        port: Option<u16>,
        /// Models to preload into GPU memory immediately on startup (repeatable).
        #[arg(long)]
        preload: Vec<String>,
    },
    /// List models found on disk (Ollama store, model_dirs, Hugging Face cache).
    List {
        /// Include models kiln cannot serve, with the reason.
        #[arg(long, short)]
        all: bool,
    },
    /// Show running backends, memory usage, cache hit rate, and decode speed.
    Ps {
        #[arg(long, default_value = "http://127.0.0.1:11435")]
        url: String,
    },
    /// Show a model's metadata, chosen profile, and the llama-server command kiln would run.
    Show { model: String },
    /// Run a prompt against a model with live streaming output.
    Run {
        model: String,
        /// Prompt text (if omitted, reads from stdin).
        prompt: Option<String>,
        /// Enable chain-of-thought reasoning for thinking models.
        #[arg(long)]
        think: bool,
        /// Maximum tokens to generate.
        #[arg(long, default_value_t = 1024)]
        max_tokens: u32,
        #[arg(long, default_value = "http://127.0.0.1:11435")]
        url: String,
    },
    /// Pre-warm a model's weights into OS page cache and optionally load it into a running kiln server.
    Warm {
        model: String,
        /// Only prefetch weights into OS page cache without loading into llama-server.
        #[arg(long)]
        disk_only: bool,
        #[arg(long, default_value = "http://127.0.0.1:11435")]
        url: String,
    },
    /// Benchmark a model on kiln (and optionally compare head-to-head against Ollama).
    Bench {
        model: String,
        /// Compare against another server (e.g. "ollama").
        #[arg(long)]
        against: Option<String>,
        #[arg(long, default_value = "http://127.0.0.1:11435")]
        url: String,
        #[arg(long, default_value = "http://127.0.0.1:11434")]
        ollama_url: String,
    },
    /// Unload a model from a running kiln server.
    Stop {
        model: String,
        #[arg(long, default_value = "http://127.0.0.1:11435")]
        url: String,
    },
    /// Open the built-in Kiln Chat & Dashboard UI in your browser.
    Ui {
        #[arg(long, default_value = "http://127.0.0.1:11435")]
        url: String,
    },
    /// Launch the macOS Menu Bar app (Kiln.app) with Fire icon.
    App,
    /// Show version, git commit, build info, and check GitHub Releases for updates.
    About,
    /// Check GitHub Releases for a newer version of kiln.
    Update,
    /// Install Kiln (copies Kiln.app to /Applications on macOS, or kiln binary to ~/.local/bin).
    Install,
    /// Check llama-server, Metal/GPU flags, memory, and models.
    Doctor,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("KILN_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let home = home_dir();
    let cfg_path = cli
        .config
        .clone()
        .unwrap_or_else(|| Config::default_path(&home));
    let config = Config::load(&cfg_path)?;
    let mut roots = Roots::default_for_home(&home);
    roots.folders = config.server.model_dirs.clone();

    let rt = tokio::runtime::Runtime::new()?;
    match cli.cmd {
        Cmd::Serve {
            host,
            port,
            preload,
        } => rt.block_on(serve(config, roots, host, port, preload)),
        Cmd::List { all } => list(&roots, all),
        Cmd::Ps { url } => rt.block_on(ps(&url)),
        Cmd::Show { model } => show(config, &roots, &model),
        Cmd::Run {
            model,
            prompt,
            think,
            max_tokens,
            url,
        } => rt.block_on(run_prompt(
            config, roots, &model, prompt, think, max_tokens, &url,
        )),
        Cmd::Warm {
            model,
            disk_only,
            url,
        } => rt.block_on(warm(&roots, &model, disk_only, &url)),
        Cmd::Bench {
            model,
            against,
            url,
            ollama_url,
        } => rt.block_on(bench_cmd(&model, against.as_deref(), &url, &ollama_url)),
        Cmd::Stop { model, url } => rt.block_on(stop(&url, &model)),
        Cmd::Ui { url } => {
            #[cfg(target_os = "macos")]
            std::process::Command::new("open").arg(&url).status()?;
            #[cfg(target_os = "linux")]
            std::process::Command::new("xdg-open").arg(&url).status()?;
            println!("Opened {url}");
            Ok(())
        }
        Cmd::App => {
            #[cfg(target_os = "macos")]
            {
                let exe_dir = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.to_path_buf()));
                let candidates = [
                    std::env::current_dir().unwrap_or_default().join("Kiln.app"),
                    PathBuf::from("/Applications/Kiln.app"),
                    exe_dir.unwrap_or_default().join("../../Kiln.app"),
                ];
                let Some(app) = candidates.into_iter().find(|p| p.exists()) else {
                    bail!("Kiln.app not found; run ./scripts/build-macos-app.sh first");
                };
                std::process::Command::new("open").arg(&app).status()?;
                println!("Launched {}", app.display());
                Ok(())
            }
            #[cfg(not(target_os = "macos"))]
            bail!("kiln app (menu bar icon) is macOS-only");
        }
        Cmd::About => rt.block_on(about_cmd(&cfg_path)),
        Cmd::Update => rt.block_on(update_cmd()),
        Cmd::Install => install_cmd(),
        Cmd::Doctor => doctor(config, &roots, &cfg_path),
    }
}

async fn serve(
    config: Config,
    roots: Roots,
    host: Option<String>,
    port: Option<u16>,
    cli_preload: Vec<String>,
) -> Result<()> {
    let host = host
        .or(config.server.host.clone())
        .unwrap_or_else(|| "127.0.0.1".into());
    let port = port.or(config.server.port).unwrap_or(11435);
    let mut preloads = config.server.preload.clone();
    preloads.extend(cli_preload);
    let llama = LlamaServer::discover(config.server.llama_server.as_deref())?;
    tracing::info!(path = %llama.path.display(), version = %llama.version, "llama-server");
    let sup = Supervisor::new(llama, config);
    let orphans = sup.reap_orphans();
    if orphans > 0 {
        tracing::warn!(
            orphans,
            "stopped llama-server processes left by a previous kiln"
        );
    }
    sup.spawn_reaper();
    let state = kiln_api::AppState::new(sup.clone(), roots);
    {
        let reg = state.registry.read().await;
        let ok = reg.models.values().filter(|m| m.servable()).count();
        tracing::info!(
            servable = ok,
            total = reg.models.len(),
            budget_gib = format!("{:.1}", sup.budget() as f64 / (1u64 << 30) as f64),
            "models discovered"
        );
    }

    // Background preload of configured models so first request has 0ms load latency.
    if !preloads.is_empty() {
        let st_pre = state.clone();
        tokio::spawn(async move {
            for name in preloads {
                match st_pre.resolve(&name).await {
                    Some(m) if m.servable() => {
                        tracing::info!(model = %m.name, "preloading model");
                        if let Err(e) = st_pre.sup.acquire(&m).await {
                            tracing::error!(model = %m.name, "preload failed: {e:#}");
                        }
                    }
                    Some(m) => {
                        tracing::warn!(model = %m.name, reason = ?m.unservable, "cannot preload")
                    }
                    None => tracing::warn!(model = %name, "preload model not found"),
                }
            }
        });
    }

    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| {
            if port == 11434 {
                format!("bind {addr} (Ollama usually owns 11434; kiln defaults to 11435)")
            } else {
                format!("bind {addr}")
            }
        })?;
    tracing::info!(
        "kiln {} listening on http://{addr} (OpenAI API: /v1 · Ollama API: /api)",
        kiln_api::VERSION
    );
    axum::serve(listener, kiln_api::router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    tracing::info!("shutting down backends");
    sup.shutdown().await;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}

fn gib(b: u64) -> String {
    format!("{:.1} GB", b as f64 / 1e9)
}

fn list(roots: &Roots, all: bool) -> Result<()> {
    let reg = Registry::scan(roots);
    let shown: Vec<_> = reg
        .models
        .values()
        .filter(|m| all || m.servable())
        .collect();
    let w = shown.iter().map(|m| m.name.len()).max().unwrap_or(4).max(4);
    println!("{:<w$} {:>9}  {:<12} STATUS", "NAME", "SIZE", "SOURCE");
    for m in shown {
        let status = m.unservable.clone().unwrap_or_else(|| "ok".into());
        println!(
            "{:<w$} {:>9}  {:<12} {}",
            m.name,
            gib(m.size),
            format!("{:?}", m.source).to_lowercase(),
            status
        );
    }
    let hidden = reg.models.values().filter(|m| !m.servable()).count();
    if !all && hidden > 0 {
        println!("({hidden} more not servable; kiln list --all shows why)");
    }
    Ok(())
}

async fn get_json(url: &str) -> Result<Value> {
    let c = reqwest::Client::builder().no_proxy().build()?;
    let r = c
        .get(url)
        .send()
        .await
        .with_context(|| format!("is kiln running? GET {url}"))?;
    Ok(r.error_for_status()?.json().await?)
}

async fn ps(url: &str) -> Result<()> {
    let s = get_json(&format!("{}/kiln/status", url.trim_end_matches('/'))).await?;
    let loaded = s["loaded"].as_array().cloned().unwrap_or_default();
    if loaded.is_empty() {
        println!("no models loaded");
        return Ok(());
    }
    let w = loaded
        .iter()
        .filter_map(|b| b["model"].as_str())
        .map(str::len)
        .max()
        .unwrap_or(4)
        .max(4);
    println!(
        "{:<w$} {:>6} {:>5} {:>7} {:>4} {:>13} {:>9} {:>7} {:>7} {:>6}",
        "NAME", "PORT", "SLOTS", "CTX", "BUSY", "SPEC", "RSS", "CACHE%", "TOK/S", "IDLE"
    );
    for b in loaded {
        let p = &b["profile"];
        let t = &b["telemetry"];
        let mem = b["rss_bytes"]
            .as_u64()
            .or_else(|| p["est_bytes"].as_u64())
            .unwrap_or(0);
        let total_ctx =
            p["parallel"].as_u64().unwrap_or(1) * p["ctx_per_slot"].as_u64().unwrap_or(0);
        let cache_pct = t["cache_hit_rate"].as_f64().unwrap_or(0.0) * 100.0;
        let tps = t["avg_decode_tps"].as_f64().unwrap_or(0.0);
        println!(
            "{:<w$} {:>6} {:>5} {:>7} {:>4} {:>13} {:>9} {:>6.1}% {:>7.1} {:>5}s",
            b["model"].as_str().unwrap_or("?"),
            b["port"],
            p["parallel"],
            total_ctx,
            b["inflight"],
            p["spec_type"].as_str().unwrap_or("?"),
            gib(mem),
            cache_pct,
            tps,
            b["idle_secs"],
        );
    }
    Ok(())
}

fn show(config: Config, roots: &Roots, name: &str) -> Result<()> {
    let reg = Registry::scan(roots);
    let Some(m) = reg.resolve(name) else {
        bail!("model {name:?} not found (kiln list --all)")
    };
    println!(
        "name:     {}\nsource:   {:?}\nsize:     {}",
        m.name,
        m.source,
        gib(m.size)
    );
    if let Some(r) = &m.unservable {
        println!("status:   not servable: {r}");
        return Ok(());
    }
    let path = m.path.as_ref().unwrap();
    println!("file:     {}", path.display());
    let meta = kiln_core::gguf::read_metadata(path)?;
    println!(
        "arch:     {}  ctx {}  layers {} (attn {})  experts {}/{}  mtp {}  think {}  template {}",
        meta.architecture().unwrap_or("?"),
        meta.context_length().map_or("?".into(), |v| v.to_string()),
        meta.block_count().map_or("?".into(), |v| v.to_string()),
        meta.attention_layers()
            .map_or("?".into(), |v| v.to_string()),
        meta.expert_used_count()
            .map_or("-".into(), |v| v.to_string()),
        meta.expert_count().map_or("-".into(), |v| v.to_string()),
        meta.mtp_layers(),
        if meta.supports_thinking() {
            "yes"
        } else {
            "no"
        },
        if meta.has_chat_template() {
            "yes"
        } else {
            "no"
        },
    );
    let llama = LlamaServer::discover(config.server.llama_server.as_deref())?;
    let sup = Supervisor::new(llama, config);
    let (p, args, dropped) = sup.command_for(m, 0)?;
    println!(
        "profile:  {} slots x {} ctx ({} unified), KV {}, spec {}, reasoning {}, est {} of {} budget",
        p.parallel,
        p.ctx_per_slot,
        p.total_ctx(),
        p.kv_type,
        p.spec_type,
        p.reasoning,
        gib(p.est_bytes),
        gib(sup.budget())
    );
    for n in &p.notes {
        println!("note:     {n}");
    }
    for d in &dropped {
        println!("dropped:  {d} (not supported by this llama-server)");
    }
    println!("command:  {} {}", sup.llama.path.display(), args.join(" "));
    Ok(())
}

async fn run_prompt(
    config: Config,
    roots: Roots,
    model: &str,
    prompt: Option<String>,
    think: bool,
    max_tokens: u32,
    url: &str,
) -> Result<()> {
    let prompt = match prompt {
        Some(p) => p,
        None => {
            use std::io::Read;
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            s.trim().to_string()
        }
    };
    if prompt.is_empty() {
        bail!("empty prompt");
    }

    let client = reqwest::Client::builder().no_proxy().build()?;
    let base = url.trim_end_matches('/');

    // Check if kiln server is already running; if not, spin up an ephemeral in-process server.
    let mut ephemeral_sup = None;
    let target_base = if client
        .get(format!("{base}/health"))
        .timeout(Duration::from_millis(500))
        .send()
        .await
        .is_ok()
    {
        base.to_string()
    } else {
        let llama = LlamaServer::discover(config.server.llama_server.as_deref())?;
        let sup = Supervisor::new(llama, config);
        let state = kiln_api::AppState::new(sup.clone(), roots);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, kiln_api::router(state)).await;
        });
        ephemeral_sup = Some(sup);
        format!("http://127.0.0.1:{port}")
    };

    let t0 = Instant::now();
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "stream": true,
        "think": think,
        "options": {"num_predict": max_tokens}
    });
    let resp = client
        .post(format!("{target_base}/api/chat"))
        .json(&body)
        .send()
        .await
        .context("request to kiln failed")?;
    if !resp.status().is_success() {
        let err = resp.text().await.unwrap_or_default();
        if let Some(sup) = ephemeral_sup {
            sup.shutdown().await;
        }
        bail!("kiln error: {err}");
    }

    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let mut in_think = false;
    let mut eval_count = 0u64;
    let mut eval_ns = 0u64;
    let mut load_ns = 0u64;

    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(nl) = buf.find('\n') {
            let line = buf[..nl].trim().to_string();
            buf.drain(..=nl);
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(th) = v["message"]["thinking"].as_str().filter(|s| !s.is_empty()) {
                if !in_think {
                    eprintln!("\x1b[2m<think>");
                    in_think = true;
                }
                eprint!("{th}");
                let _ = std::io::stderr().flush();
            }
            if let Some(c) = v["message"]["content"].as_str().filter(|s| !s.is_empty()) {
                if in_think {
                    eprintln!("\n</think>\x1b[0m");
                    in_think = false;
                }
                print!("{c}");
                let _ = std::io::stdout().flush();
            }
            if v["done"] == true {
                eval_count = v["eval_count"].as_u64().unwrap_or(0);
                eval_ns = v["eval_duration"].as_u64().unwrap_or(0);
                load_ns = v["load_duration"].as_u64().unwrap_or(0);
            }
        }
    }
    if in_think {
        eprintln!("\n</think>\x1b[0m");
    }
    println!();
    let tps = if eval_ns > 0 {
        eval_count as f64 / (eval_ns as f64 / 1e9)
    } else {
        0.0
    };
    eprintln!(
        "\x1b[2m[{eval_count} tok · {tps:.1} tok/s · {:.2}s wall · load {:.2}s]\x1b[0m",
        t0.elapsed().as_secs_f64(),
        load_ns as f64 / 1e9
    );

    if let Some(sup) = ephemeral_sup {
        sup.shutdown().await;
    }
    Ok(())
}

async fn warm(roots: &Roots, name: &str, disk_only: bool, url: &str) -> Result<()> {
    let client = reqwest::Client::builder().no_proxy().build()?;
    let base = url.trim_end_matches('/');
    if !disk_only
        && client
            .get(format!("{base}/health"))
            .timeout(Duration::from_millis(500))
            .send()
            .await
            .is_ok()
    {
        let r: Value = client
            .post(format!("{base}/kiln/warm"))
            .json(&json!({"model": name, "prefetch": true, "load": true}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        println!(
            "{}: prefetched in {} ms ({:.2} GB/s), backend loaded in {} ms",
            r["model"].as_str().unwrap_or(name),
            r["prefetch_ms"],
            r["prefetch_gbps"].as_f64().unwrap_or(0.0),
            r["load_ms"]
        );
        return Ok(());
    }
    let reg = Registry::scan(roots);
    let Some(m) = reg.resolve(name) else {
        bail!("model {name:?} not found")
    };
    let Some(path) = &m.path else {
        bail!("model {} is not servable: {:?}", m.name, m.unservable)
    };
    let stats = prefetch::warm_file(path, 4)?;
    println!(
        "{}: warmed {} into OS page cache in {:.2}s ({:.2} GB/s)",
        m.name,
        gib(stats.bytes),
        stats.elapsed.as_secs_f64(),
        stats.gb_per_sec()
    );
    Ok(())
}

struct BenchResult {
    a_tps: f64,
    b_tps: f64,
    c_wall_cold: f64,
    c_wall_warm: f64,
    d_tps: f64,
    tool_ok: bool,
}

async fn run_suite(client: &reqwest::Client, base_v1: &str, model: &str) -> Result<BenchResult> {
    let chat = |msgs: Value, max_tokens: u32, tools: Option<Value>| {
        let client = client.clone();
        let url = format!("{base_v1}/chat/completions");
        let model = model.to_string();
        async move {
            let mut body = json!({
                "model": model,
                "messages": msgs,
                "max_tokens": max_tokens,
                "temperature": 0
            });
            if let Some(t) = tools {
                body["tools"] = t;
            }
            let t0 = Instant::now();
            let r: Value = client
                .post(&url)
                .json(&body)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let dt = t0.elapsed().as_secs_f64();
            let ct = r["usage"]["completion_tokens"].as_u64().unwrap_or(0);
            Ok::<(f64, u64, Value), anyhow::Error>((dt, ct, r))
        }
    };

    // Warm load
    let _ = chat(json!([{"role": "user", "content": "hi"}]), 5, None).await?;

    // A: single stream
    let (dt_a, ct_a, _) = chat(
        json!([{"role": "user", "content": "Write a Python function that parses European money strings like '€1.234,50', with 4 tests."}]),
        300,
        None,
    )
    .await?;
    let a_tps = ct_a as f64 / dt_a;

    // B: 4 parallel agents
    let tb = Instant::now();
    let futs = (0..4).map(|i| {
        chat(
            json!([{"role": "user", "content": format!("Task {i}: write a Python function #{i} that validates an order row, with tests.")}]),
            300,
            None,
        )
    });
    let rs_b = futures_util::future::try_join_all(futs).await?;
    let wall_b = tb.elapsed().as_secs_f64();
    let tot_b: u64 = rs_b.iter().map(|r| r.1).sum();
    let b_tps = tot_b as f64 / wall_b;

    // C: 2 agents x 6 turns on shared ~8k-token prompt (run once cold, once warm)
    let mut rows = String::from("Data file:\n");
    for i in 0..250 {
        rows.push_str(&format!(
            "O{i:04},2026-05-{:02},C{:03},\"€{},{:02}\",EUR,completed\n",
            i % 28 + 1,
            i % 50,
            (i * 7) % 2000,
            i % 100
        ));
    }

    let run_c = |offset: usize| {
        let rows = rows.clone();
        let client = client.clone();
        let base_v1 = base_v1.to_string();
        let model = model.to_string();
        async move {
            let tc = Instant::now();
            let futs = (0..2).map(|a| {
                let rows = rows.clone();
                let client = client.clone();
                let url = format!("{base_v1}/chat/completions");
                let model = model.clone();
                async move {
                    let mut msgs = vec![
                        json!({"role": "system", "content": "You are a data agent."}),
                        json!({"role": "user", "content": format!("{rows}Agent {}: summarize step by step.", a + offset)}),
                    ];
                    for turn in 0..6 {
                        let body = json!({"model": model, "messages": msgs, "max_tokens": 60, "temperature": 0});
                        let _: Value = client.post(&url).json(&body).send().await?.error_for_status()?.json().await?;
                        msgs.push(json!({"role": "assistant", "content": format!("(turn {turn} notes)")}));
                        msgs.push(json!({"role": "user", "content": format!("Continue with step {}. Observation: row O{turn:04} ok.", turn + 1)}));
                    }
                    Ok::<(), anyhow::Error>(())
                }
            });
            futures_util::future::try_join_all(futs).await?;
            Ok::<f64, anyhow::Error>(tc.elapsed().as_secs_f64())
        }
    };
    let c_wall_cold = run_c(0).await?;
    let c_wall_warm = run_c(10).await?;

    // D: Agentic code-edit (tests speculative decoding acceptance!)
    let sample_code = r#"
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    if s == "-1" || s.eq_ignore_ascii_case("inf") {
        return Ok(Duration::MAX);
    }
    let mut total = 0f64;
    let mut num = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() || c == '.' { num.push(c); continue; }
        let n: f64 = num.parse()?;
        num.clear();
        total += n * match c { 's' => 1.0, 'm' => 60.0, 'h' => 3600.0, _ => bail!("bad unit") };
    }
    Ok(Duration::from_secs_f64(total))
}
"#
    .repeat(4);
    let (dt_d, ct_d, _) = chat(
        json!([{"role": "user", "content": format!("Here is code:\n```rust\n{sample_code}\n```\nRewrite `parse_duration` cleanly adding support for days (`d`) while keeping all existing structure intact.")}]),
        300,
        None,
    )
    .await?;
    let d_tps = ct_d as f64 / dt_d;

    // E: Tool call fidelity check
    let tools = json!([{
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "Read a file from disk",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}
        }
    }]);
    let (_, _, tr) = chat(
        json!([
            {"role": "system", "content": "You are a coding agent. Always invoke read_file when asked to read a file."},
            {"role": "user", "content": "Read Cargo.toml now."}
        ]),
        128,
        Some(tools),
    )
    .await?;
    let tool_ok = tr["choices"][0]["message"]["tool_calls"]
        .as_array()
        .is_some_and(|a| !a.is_empty());

    Ok(BenchResult {
        a_tps,
        b_tps,
        c_wall_cold,
        c_wall_warm,
        d_tps,
        tool_ok,
    })
}

async fn bench_cmd(model: &str, against: Option<&str>, url: &str, ollama_url: &str) -> Result<()> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(600))
        .build()?;
    let kiln_v1 = format!("{}/v1", url.trim_end_matches('/'));
    println!("Benchmarking {model} on kiln ({kiln_v1})...");
    let kr = run_suite(&client, &kiln_v1, model).await?;

    if against.is_some_and(|a| a.eq_ignore_ascii_case("ollama")) {
        // Unload kiln first so both get full GPU/RAM fairly!
        let _ = client
            .post(format!("{}/kiln/stop", url.trim_end_matches('/')))
            .json(&json!({"model": model}))
            .send()
            .await;
        tokio::time::sleep(Duration::from_secs(1)).await;

        let ol_v1 = format!("{}/v1", ollama_url.trim_end_matches('/'));
        println!("Benchmarking {model} on Ollama ({ol_v1})...");
        let or = run_suite(&client, &ol_v1, model).await?;

        println!("\n=== kiln vs Ollama ({model}) ===");
        println!(
            "{:<28} {:>12} {:>12} {:>10}",
            "SCENARIO", "OLLAMA", "KILN", "SPEEDUP"
        );
        println!(
            "{:<28} {:>9.1} t/s {:>9.1} t/s {:>9.2}x",
            "A. Single stream",
            or.a_tps,
            kr.a_tps,
            kr.a_tps / or.a_tps.max(0.1)
        );
        println!(
            "{:<28} {:>9.1} t/s {:>9.1} t/s {:>9.2}x",
            "B. 4 parallel agents",
            or.b_tps,
            kr.b_tps,
            kr.b_tps / or.b_tps.max(0.1)
        );
        println!(
            "{:<28} {:>10.1} s {:>10.1} s {:>9.2}x",
            "C. 2x6 agent loop (cold)",
            or.c_wall_cold,
            kr.c_wall_cold,
            or.c_wall_cold / kr.c_wall_cold.max(0.01)
        );
        println!(
            "{:<28} {:>10.1} s {:>10.1} s {:>9.2}x",
            "C. 2x6 agent loop (warm)",
            or.c_wall_warm,
            kr.c_wall_warm,
            or.c_wall_warm / kr.c_wall_warm.max(0.01)
        );
        println!(
            "{:<28} {:>9.1} t/s {:>9.1} t/s {:>9.2}x",
            "D. Agentic code edit",
            or.d_tps,
            kr.d_tps,
            kr.d_tps / or.d_tps.max(0.1)
        );
        println!(
            "{:<28} {:>12} {:>12}",
            "E. Tool call round-trip", or.tool_ok, kr.tool_ok
        );
    } else {
        println!("\n=== kiln benchmark ({model}) ===");
        println!("A. Single stream          : {:6.1} tok/s", kr.a_tps);
        println!("B. 4 parallel agents      : {:6.1} tok/s total", kr.b_tps);
        println!("C. 2x6 agent loop (cold)  : {:6.2}s wall", kr.c_wall_cold);
        println!("C. 2x6 agent loop (warm)  : {:6.2}s wall", kr.c_wall_warm);
        println!("D. Agentic code edit      : {:6.1} tok/s", kr.d_tps);
        println!(
            "E. Tool call round-trip   : {}",
            if kr.tool_ok { "PASS" } else { "FAIL" }
        );
    }
    Ok(())
}

async fn stop(url: &str, model: &str) -> Result<()> {
    let c = reqwest::Client::builder().no_proxy().build()?;
    let r: Value = c
        .post(format!("{}/kiln/stop", url.trim_end_matches('/')))
        .json(&json!({"model": model}))
        .send()
        .await
        .context("is kiln running?")?
        .json()
        .await?;
    println!(
        "{}: {}",
        r["model"].as_str().unwrap_or(model),
        if r["stopped"] == true {
            "stopped"
        } else {
            "was not loaded"
        }
    );
    Ok(())
}

fn doctor(config: Config, roots: &Roots, cfg_path: &std::path::Path) -> Result<()> {
    println!(
        "config:       {} ({})",
        cfg_path.display(),
        if cfg_path.exists() {
            "found"
        } else {
            "not present, using defaults"
        }
    );
    match LlamaServer::discover(config.server.llama_server.as_deref()) {
        Ok(l) => {
            println!("llama-server: {} (version {})", l.path.display(), l.version);
            for f in [
                "--kv-unified",
                "--cache-reuse",
                "--cache-ram",
                "--spec-type",
                "--slot-save-path",
                "--jinja",
                "--no-warmup",
                "-fit",
                "--ctx-checkpoints",
                "--reasoning",
            ] {
                println!("  {f:<20} {}", if l.supports(f) { "ok" } else { "MISSING" });
            }
        }
        Err(e) => println!("llama-server: NOT FOUND: {e:#}"),
    }
    let mem = kiln_core::profile::total_memory().unwrap_or(0);
    let sup_budget = config
        .server
        .memory_budget_gb
        .map(|g| (g * (1u64 << 30) as f64) as u64)
        .unwrap_or_else(kiln_core::profile::default_budget);
    println!(
        "memory:       {} total, budget {}",
        gib(mem),
        gib(sup_budget)
    );
    let reg = Registry::scan(roots);
    let ok = reg.models.values().filter(|m| m.servable()).count();
    println!(
        "models:       {ok} servable, {} not servable",
        reg.models.len() - ok
    );
    if let Some(o) = &roots.ollama {
        println!("ollama store: {}", o.display());
    }
    Ok(())
}

async fn about_cmd(cfg_path: &std::path::Path) -> Result<()> {
    let ver = env!("CARGO_PKG_VERSION");
    let commit = option_env!("KILN_COMMIT").unwrap_or("unknown");
    let built = option_env!("KILN_BUILT").unwrap_or("unknown");
    println!("Kiln v{ver}");
    println!("commit:     {commit}");
    println!("built:      {built} (unix epoch)");
    println!(
        "platform:   {}/{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("repository: https://github.com/{}", kiln_api::version::REPO);
    println!("config:     {}", cfg_path.display());
    let st = kiln_api::version::check_github_latest().await;
    if st.update_available {
        println!(
            "update:     v{} available -> {}",
            st.latest.as_deref().unwrap_or("?"),
            st.release_url
        );
    } else if let Some(latest) = st.latest {
        println!("update:     up to date (latest release: v{latest})");
    } else {
        println!("update:     {} ({})", st.status, st.release_url);
    }
    Ok(())
}

async fn update_cmd() -> Result<()> {
    let st = kiln_api::version::check_github_latest().await;
    println!("Current version: v{}", st.current);
    if st.update_available {
        println!(
            "New release available: v{}\nDownload: {}\n\nUpdating replaces only the program binary / Kiln.app; your config, Gems, and cache stay intact.",
            st.latest.as_deref().unwrap_or("?"),
            st.release_url
        );
    } else if let Some(latest) = st.latest {
        println!("Kiln is up to date (latest release: v{latest}).");
    } else {
        println!("Status: {} ({})", st.status, st.release_url);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

fn install_cmd() -> Result<()> {
    let ver = env!("CARGO_PKG_VERSION");
    let exe = std::env::current_exe().context("cannot determine current executable")?;

    #[cfg(target_os = "macos")]
    {
        // If running inside Kiln.app or next to ./Kiln.app, install the whole .app bundle to /Applications (or ~/Applications).
        let bundle_from_exe = exe
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .filter(|p| p.extension().is_some_and(|e| e == "app"))
            .map(PathBuf::from);
        let cwd_bundle = std::env::current_dir()
            .ok()
            .map(|d| d.join("Kiln.app"))
            .filter(|p| p.exists());
        if let Some(src_app) = bundle_from_exe.or(cwd_bundle) {
            let dst_dir = if std::fs::OpenOptions::new()
                .write(true)
                .open("/Applications")
                .is_ok()
                || std::fs::metadata("/Applications").is_ok()
            {
                let probe = PathBuf::from("/Applications/.kiln-write-test");
                if std::fs::create_dir(&probe).is_ok() {
                    let _ = std::fs::remove_dir(&probe);
                    PathBuf::from("/Applications")
                } else {
                    home_dir().join("Applications")
                }
            } else {
                home_dir().join("Applications")
            };
            std::fs::create_dir_all(&dst_dir)?;
            let dst_app = dst_dir.join("Kiln.app");
            if src_app.canonicalize().ok() == dst_app.canonicalize().ok() {
                println!("Kiln v{ver} is already installed at {}.", dst_app.display());
                return Ok(());
            }
            if dst_app.exists() {
                std::fs::remove_dir_all(&dst_app)?;
            }
            copy_dir_recursive(&src_app, &dst_app)?;
            println!(
                "Installed Kiln v{ver} to {}.\nYour ~/.config/kiln (settings & Gems) and ~/.cache/kiln were preserved.",
                dst_app.display()
            );
            return Ok(());
        }
    }

    let bin_dir = home_dir().join(".local").join("bin");
    std::fs::create_dir_all(&bin_dir)?;
    let bin_name = if cfg!(windows) { "kiln.exe" } else { "kiln" };
    let dst = bin_dir.join(bin_name);
    if exe.canonicalize().ok() == dst.canonicalize().ok() {
        println!("Kiln v{ver} is already installed at {}.", dst.display());
        return Ok(());
    }
    std::fs::copy(&exe, &dst)?;
    println!(
        "Installed Kiln v{ver} to {}.\nYour ~/.config/kiln (settings & Gems) and ~/.cache/kiln were preserved.",
        dst.display()
    );
    Ok(())
}
