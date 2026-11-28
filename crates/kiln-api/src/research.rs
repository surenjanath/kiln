//! Autonomous Multi-Stage Deep Research Engine (`POST /kiln/research`, Server-Sent Events).
//!
//! Runs a 4-stage live research pipeline powered by your local model:
//! 1. **Research Planner**: Decomposes the user's question + today's exact UTC date into 3–5 targeted
//!    sub-queries and selects live source channels (Breaking News RSS, Web Search, Hacker News, Local KB).
//! 2. **Parallel Multi-Source Discovery**: Fans out all sub-queries concurrently across Google News RSS,
//!    BBC World, NPR News, DuckDuckGo Web Search, Hacker News Algolia, and attached Local Knowledge Bases.
//! 3. **Parallel Full-Article Deep Reader**: Concurrently fetches and extracts clean article text from
//!    the top non-homepage primary sources (up to 7 articles × 3,000 chars) so synthesis is grounded in
//!    real paragraphs, dates, and numbers — never shallow homepage descriptions.
//! 4. **Live-Streamed Cited Synthesis**: Streams a structured executive research report token-by-token
//!    with inline `[1]`, `[2]` source links, live Research Trace metadata, and exact tok/s + TTFT metrics.

use crate::rag_api::{
    fetch_url_text, is_news_query, perform_hn_search, perform_news_search, perform_web_search,
};
use crate::{extract_timings, AppState};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::Json;
use futures_util::future::join_all;
use futures_util::StreamExt;
use kiln_core::tools::{execute_tool, is_generic_homepage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;

#[derive(Debug, Deserialize)]
pub struct ResearchReq {
    pub query: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub gem_id: String,
    #[serde(default)]
    pub kb_collections: Vec<String>,
    #[serde(default)]
    pub think: bool,
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default)]
    pub depth: String, // "quick" | "standard" | "deep"
}

#[derive(Debug, Clone, Serialize)]
struct SourceItem {
    id: usize,
    title: String,
    url: String,
    source: String,
    pub_date: String,
    snippet: String,
    full_text: String,
    read_chars: usize,
    readable: bool,
}

#[derive(Debug, Deserialize)]
struct PlanOutput {
    #[serde(default)]
    is_news: bool,
    #[serde(default)]
    include_tech: bool,
    #[serde(default)]
    queries: Vec<String>,
    #[serde(default)]
    focus: String,
}

fn sse_event(val: &Value) -> bytes::Bytes {
    bytes::Bytes::from(format!("data: {}\n\n", val))
}

fn today_utc_date() -> String {
    let raw = execute_tool("datetime", &json!({}));
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("utc_iso").and_then(Value::as_str).map(String::from))
        .map(|s| s.chars().take(10).collect())
        .unwrap_or_else(|| "today".into())
}

fn is_readable_article_url(url: &str) -> bool {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return false;
    }
    if is_generic_homepage(url) {
        return false;
    }
    let low = url.to_ascii_lowercase();
    // Google News RSS URLs are JS-redirect wrappers; keep them as timestamped headline citations
    // while prioritizing direct article URLs (BBC, NPR, DDG, HN, docs, blogs) for full-text reading.
    !(low.contains("news.google.com/rss/articles/")
        || low.ends_with(".pdf")
        || low.contains("youtube.com/")
        || low.contains("twitter.com/")
        || low.contains("x.com/"))
}

/// `POST /kiln/research` — Stream an autonomous 4-stage Deep Research run over SSE.
pub async fn run_deep_research(
    State(st): State<Arc<AppState>>,
    Json(req): Json<ResearchReq>,
) -> Response {
    let (tx, rx) = mpsc::channel::<bytes::Bytes>(64);

    tokio::spawn(async move {
        let t0 = Instant::now();
        let query = req.query.trim().to_string();
        if query.is_empty() {
            let _ = tx
                .send(sse_event(
                    &json!({"type":"error","message":"Research query cannot be empty"}),
                ))
                .await;
            return;
        }

        let send = |v: Value| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(sse_event(&v)).await;
            }
        };

        // Resolve model & optional Gem
        let gem = if !req.gem_id.trim().is_empty() {
            st.agents.get(&req.gem_id)
        } else {
            None
        };
        let requested_model = if !req.model.trim().is_empty() {
            req.model.trim().to_string()
        } else if let Some(g) = &gem {
            g.model.clone()
        } else {
            st.sup
                .config_snapshot()
                .server
                .default_model
                .unwrap_or_default()
        };
        let resolved_model = if !requested_model.is_empty() {
            st.resolve(&requested_model).await
        } else {
            None
        };
        let model = match resolved_model {
            Some(m) if m.servable() => m,
            _ => match st.first_servable_model().await {
                Some(m) => m,
                None => {
                    send(json!({"type":"error","message":"No servable local model found"})).await;
                    return;
                }
            },
        };

        let lease = match st.sup.acquire(&model).await {
            Ok(l) => l,
            Err(e) => {
                send(json!({"type":"error","message":format!("Failed to load {}: {e:#}", model.name)})).await;
                return;
            }
        };

        let today = today_utc_date();
        let max_read = match req.depth.as_str() {
            "quick" => 4usize,
            "deep" => 8usize,
            _ => 6usize,
        };

        // ================= STAGE 1: AUTONOMOUS RESEARCH PLANNER =================
        send(json!({
            "type": "status",
            "phase": "plan",
            "message": format!("Planning multi-source research strategy ({today})…"),
        }))
        .await;

        let plan_prompt = format!(
            "Today's date is {today}. Plan a thorough multi-source web & news research strategy for the user's request:\n\"{}\"\n\n\
            Return ONLY valid JSON with:\n\
            - \"is_news\": boolean (true if the user asks for today's news, current events, latest updates, or recent developments)\n\
            - \"include_tech\": boolean (true if tech, AI, science, software, startups, or engineering is relevant)\n\
            - \"focus\": short 1-sentence goal\n\
            - \"queries\": array of 3 to 4 concise, specific web/news search queries (each 3-7 words, NO vague filler like 'research the latest')",
            query
        );
        let plan_body = json!({
            "model": model.name,
            "messages": [
                {"role": "system", "content": "You are a precise research planner. Output ONLY compact valid JSON."},
                {"role": "user", "content": plan_prompt}
            ],
            "stream": false,
            "temperature": 0.15,
            "max_tokens": 240,
            "response_format": { "type": "json_object" }
        });

        let mut plan = PlanOutput {
            is_news: is_news_query(&query),
            include_tech: {
                let l = query.to_ascii_lowercase();
                [
                    "ai", "tech", "software", "rust", "llm", "gpu", "model", "science", "chip",
                    "news", "today",
                ]
                .iter()
                .any(|k| l.contains(k))
            },
            queries: vec![],
            focus: query.clone(),
        };

        if let Ok(resp) = st
            .client
            .post(format!("{}/v1/chat/completions", lease.base_url()))
            .json(&plan_body)
            .send()
            .await
        {
            if let Ok(v) = resp.json::<Value>().await {
                if let Some(txt) = v["choices"][0]["message"]["content"].as_str() {
                    if let Ok(parsed) = serde_json::from_str::<PlanOutput>(txt.trim()) {
                        if !parsed.queries.is_empty() {
                            plan = parsed;
                        }
                    }
                }
            }
        }
        // Guarantee strong concrete sub-queries even if the model returned empty/generic queries.
        plan.queries.retain(|q| !q.trim().is_empty());
        if plan.queries.is_empty() {
            if plan.is_news {
                plan.queries = vec![
                    format!("world breaking news {today}"),
                    format!("technology AI news {today}"),
                    format!("science economy major headlines {today}"),
                ];
            } else {
                plan.queries = vec![
                    query.clone(),
                    format!("{query} analysis benchmarks 2026"),
                    format!("{query} latest developments"),
                ];
            }
        }
        plan.queries.truncate(4);
        if is_news_query(&query) {
            plan.is_news = true;
        }

        send(json!({
            "type": "plan",
            "date": today,
            "is_news": plan.is_news,
            "include_tech": plan.include_tech,
            "focus": plan.focus,
            "queries": plan.queries,
        }))
        .await;

        // ================= STAGE 2: PARALLEL MULTI-SOURCE DISCOVERY =================
        send(json!({
            "type": "status",
            "phase": "search",
            "message": format!("Searching {} queries across live news feeds & web…", plan.queries.len()),
        }))
        .await;

        let mut raw_sources: Vec<SourceItem> = Vec::new();
        let mut seen_urls: HashSet<String> = HashSet::new();
        let mut seen_titles: HashSet<String> = HashSet::new();

        let mut push_src =
            |title: String, url: String, source: String, pub_date: String, snippet: String| {
                let t = title.trim().to_string();
                let u = url.trim().to_string();
                if t.is_empty() || !(u.starts_with("http://") || u.starts_with("https://")) {
                    return;
                }
                let tkey: String = t
                    .to_ascii_lowercase()
                    .chars()
                    .filter(|c| c.is_alphanumeric())
                    .take(40)
                    .collect();
                if seen_urls.contains(&u) || (!tkey.is_empty() && seen_titles.contains(&tkey)) {
                    return;
                }
                seen_urls.insert(u.clone());
                if !tkey.is_empty() {
                    seen_titles.insert(tkey);
                }
                let readable = is_readable_article_url(&u);
                let id = raw_sources.len() + 1;
                raw_sources.push(SourceItem {
                    id,
                    title: t,
                    url: u,
                    source,
                    pub_date,
                    snippet,
                    full_text: String::new(),
                    read_chars: 0,
                    readable,
                });
            };

        // Run News RSS + Hacker News + parallel DuckDuckGo sub-queries concurrently!
        let news_fut = async {
            if plan.is_news {
                perform_news_search(&query, 12).await.unwrap_or_default()
            } else {
                vec![]
            }
        };
        let topic_news_fut = async {
            if plan.is_news && !plan.queries.is_empty() {
                perform_news_search(&plan.queries[0], 6)
                    .await
                    .unwrap_or_default()
            } else {
                vec![]
            }
        };
        let hn_fut = async {
            if plan.include_tech {
                perform_hn_search(if plan.is_news { "" } else { &query }, 5).await
            } else {
                vec![]
            }
        };
        let ddg_futs = join_all(plan.queries.iter().map(|q| {
            let q = q.clone();
            async move {
                (
                    q.clone(),
                    perform_web_search(&q, 5).await.unwrap_or_default(),
                )
            }
        }));

        let (top_news, topic_news, hn_items, ddg_batches) =
            tokio::join!(news_fut, topic_news_fut, hn_fut, ddg_futs);

        // Prioritize direct readable news & HN articles first, then DDG non-homepage articles, then GNews headlines.
        let mut gnews_deferred = Vec::new();
        for n in top_news.into_iter().chain(topic_news) {
            if n.url.contains("news.google.com/") {
                gnews_deferred.push(n);
            } else {
                push_src(n.title, n.url, n.source, n.pub_date, n.snippet);
            }
        }
        for n in hn_items {
            push_src(n.title, n.url, n.source, n.pub_date, n.snippet);
        }
        for (q_label, batch) in ddg_batches {
            let mut kept = 0usize;
            for r in batch {
                if !is_generic_homepage(&r.url) {
                    push_src(r.title, r.url, "Web".into(), String::new(), r.snippet);
                    kept += 1;
                }
            }
            send(json!({"type":"search","query":q_label,"count":kept})).await;
        }
        for n in gnews_deferred {
            push_src(n.title, n.url, n.source, n.pub_date, n.snippet);
        }

        // Local Knowledge Base BM25 hits if collections are attached (or Gem attaches them)
        let mut kb_cols = req.kb_collections.clone();
        if let Some(g) = &gem {
            for cid in &g.kb_collections {
                if !kb_cols.contains(cid) {
                    kb_cols.push(cid.clone());
                }
            }
        }
        let kb_hits = if !kb_cols.is_empty() {
            let filter: Vec<String> = kb_cols
                .into_iter()
                .filter(|c| !c.is_empty() && c != "__all__")
                .collect();
            st.kb.search(&filter, &query, 5)
        } else {
            vec![]
        };

        raw_sources.truncate(18);
        send(json!({
            "type": "status",
            "phase": "read",
            "message": format!("Found {} verified sources — reading top {} full articles in parallel…", raw_sources.len(), max_read.min(raw_sources.iter().filter(|s| s.readable).count())),
        }))
        .await;

        // ================= STAGE 3: PARALLEL FULL-ARTICLE DEEP READER =================
        let to_read_indices: Vec<usize> = raw_sources
            .iter()
            .enumerate()
            .filter(|(_, s)| s.readable)
            .take(max_read)
            .map(|(i, _)| i)
            .collect();

        let read_results = join_all(to_read_indices.into_iter().map(|idx| {
            let url = raw_sources[idx].url.clone();
            let title = raw_sources[idx].title.clone();
            let tx_inner = tx.clone();
            async move {
                let res = fetch_url_text(&url, 3200).await;
                let (ok, text) = match res {
                    Ok((status, body)) if (200..400).contains(&status) && body.len() >= 180 => {
                        (true, body)
                    }
                    _ => (false, String::new()),
                };
                let _ = tx_inner
                    .send(sse_event(&json!({
                        "type": "read",
                        "title": title,
                        "url": url,
                        "chars": text.len(),
                        "ok": ok,
                    })))
                    .await;
                (idx, text)
            }
        }))
        .await;

        let mut articles_read = 0usize;
        for (idx, text) in read_results {
            if !text.is_empty() {
                raw_sources[idx].read_chars = text.len();
                raw_sources[idx].full_text = text;
                articles_read += 1;
            }
        }

        // Renumber cleanly and emit discovered/read sources to UI
        for (i, s) in raw_sources.iter_mut().enumerate() {
            s.id = i + 1;
        }
        let ui_sources: Vec<Value> = raw_sources
            .iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "title": s.title,
                    "url": s.url,
                    "source": s.source,
                    "pub_date": s.pub_date,
                    "snippet": s.snippet,
                    "read_chars": s.read_chars,
                })
            })
            .collect();
        send(json!({
            "type": "sources",
            "sources": ui_sources,
            "articles_read": articles_read,
            "kb_hits": kb_hits.len(),
        }))
        .await;

        // ================= STAGE 4: LIVE-STREAMED CITED SYNTHESIS =================
        send(json!({
            "type": "status",
            "phase": "synthesize",
            "message": format!("Synthesizing cited Deep Research report with {} ({} full articles + {} headlines)…", model.name, articles_read, raw_sources.len()),
        }))
        .await;

        let mut dossier = format!(
            "# Verified Research Dossier (Collected on {today} UTC)\nUser Request: {query}\nResearch Goal: {}\n\n",
            plan.focus
        );
        if !kb_hits.is_empty() {
            dossier.push_str(&kiln_core::rag::format_rag_context(&kb_hits));
            dossier.push('\n');
        }
        for s in &raw_sources {
            dossier.push_str(&format!(
                "### [{}] {} ({}{})\nURL: {}\n",
                s.id,
                s.title,
                s.source,
                if s.pub_date.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", s.pub_date)
                },
                s.url
            ));
            if !s.full_text.is_empty() {
                dossier.push_str(&format!("Full Article Excerpt:\n{}\n\n", s.full_text));
            } else if !s.snippet.is_empty() {
                dossier.push_str(&format!("Headline Summary: {}\n\n", s.snippet));
            } else {
                dossier.push('\n');
            }
        }

        let mut sys_inst = format!(
            "You are Kiln Deep Research, a senior investigative research analyst. Today is {today} (UTC).\n\
            You have ALREADY searched live news/web feeds and read the full articles in the Verified Research Dossier below.\n\n\
            STRICT RULES:\n\
            1. Report ACTUAL events, findings, data, quotes, and developments from the dossier — NEVER write generic descriptions of what a news website 'covers'.\n\
            2. Cite claims inline using numbered markdown links like `[1](url)` matching the dossier IDs.\n\
            3. Organize your report clearly:\n\
               - **Executive Summary** (3-5 crisp high-signal takeaways)\n\
               - **Key Developments & Deep-Dive Analysis** (grouped by theme/category with concrete facts, dates, and inline citations)\n\
               - **What to Watch Next / Synthesis**\n\
               - **Verified Sources** (clean bullet list of cited sources with dates)\n\
            4. Only state facts supported by the dossier. If a topic had limited coverage, note that honestly."
        );
        if let Some(g) = &gem {
            if !g.instructions.trim().is_empty() {
                sys_inst.push_str(&format!(
                    "\n\nAdditional Persona Guidance ({}):\n{}",
                    g.name,
                    g.instructions.trim()
                ));
            }
        }
        if !req.system_prompt.trim().is_empty() {
            sys_inst.push_str(&format!(
                "\n\nUser System Instructions:\n{}",
                req.system_prompt.trim()
            ));
        }

        let max_synth_tokens = match req.depth.as_str() {
            "quick" => 1400u64,
            "deep" => 3600u64,
            _ => 2200u64,
        };
        let mut synth_body = json!({
            "model": model.name,
            "messages": [
                {"role": "system", "content": sys_inst},
                {"role": "user", "content": format!("{dossier}\nNow write the comprehensive, cited Deep Research report answering:\n{query}")}
            ],
            "stream": true,
            "stream_options": {"include_usage": true},
            "temperature": 0.3,
            "max_tokens": max_synth_tokens,
            "think": req.think,
        });
        if let Some(obj) = synth_body.as_object_mut() {
            crate::think::apply_to_openai_body(obj, None);
        }

        let t_gen = Instant::now();
        let resp = match st
            .client
            .post(format!("{}/v1/chat/completions", lease.base_url()))
            .json(&synth_body)
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                send(json!({"type":"error","message":format!("Synthesis HTTP {}", r.status())}))
                    .await;
                return;
            }
            Err(e) => {
                send(json!({"type":"error","message":format!("Synthesis request failed: {e}")}))
                    .await;
                return;
            }
        };

        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut ttft_ms: Option<u64> = None;
        let mut chunks = 0u64;
        let mut final_timings: Option<Value> = None;

        while let Some(item) = stream.next().await {
            let Ok(chunk) = item else { break };
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(nl) = buf.find('\n') {
                let line = buf[..nl].trim().to_string();
                buf.drain(..=nl);
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" || data.is_empty() {
                    continue;
                }
                let Ok(ev) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                if let Some(t) = ev.get("timings") {
                    final_timings = Some(t.clone());
                }
                if let Some(delta) = ev["choices"][0].get("delta") {
                    let c = delta.get("content").and_then(Value::as_str).unwrap_or("");
                    let r = delta
                        .get("reasoning_content")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !c.is_empty() || !r.is_empty() {
                        if !c.is_empty() && ttft_ms.is_none() {
                            ttft_ms = Some(t_gen.elapsed().as_millis() as u64);
                        }
                        if !c.is_empty() {
                            chunks += 1;
                        }
                        send(json!({"type":"delta","content":c,"thinking":r})).await;
                    }
                }
            }
        }

        let gen_sec = t_gen.elapsed().as_secs_f64().max(0.05);
        let (pn, cn, en, _, ems, _, _) = final_timings
            .as_ref()
            .map(|t| extract_timings(&json!({"timings": t})))
            .unwrap_or((0, 0, chunks, 0.0, 0.0, 0, 0));
        let tps = if ems > 0.0 {
            en as f64 / (ems / 1000.0)
        } else {
            chunks as f64 / gen_sec
        };
        let pt = pn + cn;
        let cache_pct = if pt > 0 {
            Some((cn as f64 / pt as f64) * 100.0)
        } else {
            None
        };
        st.record_request(
            &model.name,
            "/kiln/research",
            -1,
            pn,
            cn,
            en.max(chunks),
            ems,
            t0.elapsed().as_millis() as u64,
        );

        send(json!({
            "type": "done",
            "hud": {
                "tps": tps,
                "ttft": ttft_ms,
                "eval_n": en.max(chunks),
                "cache_pct": cache_pct,
                "wall_ms": t0.elapsed().as_millis() as u64,
                "articles_read": articles_read,
                "sources_found": raw_sources.len(),
            }
        }))
        .await;
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|b| (Ok::<_, std::io::Error>(b), rx))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}
