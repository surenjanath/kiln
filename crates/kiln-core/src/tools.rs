//! Built-in safe local tools for Kiln Gems (Custom Agents) + Hugging Face GGUF discovery helpers.
//!
//! Enables custom Gems in the Kiln Chat UI (and via API) to execute fast, deterministic local
//! tools: exact math expression evaluation, live UTC/local date & time, JSON validation/formatting,
//! and safe hardware/model inspection.

use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

/// OpenAI-format tool definitions for enabled built-in Gem tool names.
pub fn tool_definitions(enabled: &[String]) -> Vec<Value> {
    let mut out = vec![];
    for name in enabled {
        match name.as_str() {
            "calculator" => out.push(json!({
                "type": "function",
                "function": {
                    "name": "calculator",
                    "description": "Evaluate an arithmetic math expression accurately (supports +, -, *, /, %, ^, parentheses).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "expression": { "type": "string", "description": "Math expression, e.g. '(128 * 4096) / 1024'" }
                        },
                        "required": ["expression"]
                    }
                }
            })),
            "datetime" => out.push(json!({
                "type": "function",
                "function": {
                    "name": "datetime",
                    "description": "Get the current system date, time, and Unix timestamp.",
                    "parameters": { "type": "object", "properties": {} }
                }
            })),
            "json_check" => out.push(json!({
                "type": "function",
                "function": {
                    "name": "json_check",
                    "description": "Validate and pretty-print a JSON string.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "input": { "type": "string", "description": "Raw JSON text to validate" }
                        },
                        "required": ["input"]
                    }
                }
            })),
            "web_fetch" => out.push(json!({
                "type": "function",
                "function": {
                    "name": "web_fetch",
                    "description": "Fetch readable text content from an http:// or https:// web URL or JSON API.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "url": { "type": "string", "description": "The http:// or https:// URL to fetch" }
                        },
                        "required": ["url"]
                    }
                }
            })),
            "web_search" => out.push(json!({
                "type": "function",
                "function": {
                    "name": "web_search",
                    "description": "Search the live web (DuckDuckGo) and return top titles, URLs, and snippets.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": { "type": "string", "description": "Search query string" },
                            "limit": { "type": "integer", "description": "Max results (1-8, default 5)" }
                        },
                        "required": ["query"]
                    }
                }
            })),
            "news_search" => out.push(json!({
                "type": "function",
                "function": {
                    "name": "news_search",
                    "description": "Fetch live breaking news headlines, publication dates, summaries, and direct article URLs (Google News, BBC, NPR, Hacker News). Use this for today's news or recent events.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": { "type": "string", "description": "Topic to search (or empty / 'top' for today's top breaking headlines)" },
                            "limit": { "type": "integer", "description": "Max news articles (1-12, default 8)" }
                        }
                    }
                }
            })),
            "kb_search" => out.push(json!({
                "type": "function",
                "function": {
                    "name": "kb_search",
                    "description": "Search Kiln's local Knowledge Base collections using BM25 retrieval.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": { "type": "string", "description": "Search query" },
                            "collection": { "type": "string", "description": "Optional collection ID (omit to search all collections)" },
                            "top_k": { "type": "integer", "description": "Max excerpts to return (default 4)" }
                        },
                        "required": ["query"]
                    }
                }
            })),
            _ => {}
        }
    }
    out
}

/// Execute a built-in Gem tool safely and return a string result.
pub fn execute_tool(name: &str, args: &Value) -> String {
    match name {
        "calculator" => {
            let expr = args.get("expression").and_then(Value::as_str).unwrap_or("");
            match eval_math(expr) {
                Ok(v) => {
                    if (v.fract()).abs() < 1e-12 && v.abs() < 1e15 {
                        format!("{}", v.round() as i64)
                    } else {
                        format!("{v:.6}")
                            .trim_end_matches('0')
                            .trim_end_matches('.')
                            .to_string()
                    }
                }
                Err(e) => format!("Math error: {e}"),
            }
        }
        "datetime" => {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()) as i64;
            let z = secs.div_euclid(86400) + 719468;
            let era = z.div_euclid(146097);
            let doe = (z - era * 146097) as u64;
            let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
            let y = yoe as i64 + era * 400;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            let y = if m <= 2 { y + 1 } else { y };
            let rem = secs.rem_euclid(86400);
            let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
            json!({
                "utc_iso": format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z"),
                "unix_timestamp": secs
            })
            .to_string()
        }
        "json_check" => {
            let raw = args.get("input").and_then(Value::as_str).unwrap_or("");
            match serde_json::from_str::<Value>(raw) {
                Ok(v) => format!(
                    "Valid JSON:\n{}",
                    serde_json::to_string_pretty(&v).unwrap_or_default()
                ),
                Err(e) => format!("Invalid JSON: {e}"),
            }
        }
        _ => format!("Unknown built-in tool: {name}"),
    }
}

/// Safe recursive-descent arithmetic parser (`+`, `-`, `*`, `/`, `%`, `^`, unary `-`, parens).
pub fn eval_math(input: &str) -> Result<f64, String> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;

    fn skip_ws(b: &[u8], p: &mut usize) {
        while *p < b.len() && b[*p].is_ascii_whitespace() {
            *p += 1;
        }
    }
    fn parse_expr(b: &[u8], p: &mut usize) -> Result<f64, String> {
        let mut lhs = parse_term(b, p)?;
        loop {
            skip_ws(b, p);
            if *p >= b.len() {
                break;
            }
            match b[*p] {
                b'+' => {
                    *p += 1;
                    lhs += parse_term(b, p)?;
                }
                b'-' => {
                    *p += 1;
                    lhs -= parse_term(b, p)?;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }
    fn parse_term(b: &[u8], p: &mut usize) -> Result<f64, String> {
        let mut lhs = parse_power(b, p)?;
        loop {
            skip_ws(b, p);
            if *p >= b.len() {
                break;
            }
            match b[*p] {
                b'*' => {
                    *p += 1;
                    lhs *= parse_power(b, p)?;
                }
                b'/' => {
                    *p += 1;
                    let r = parse_power(b, p)?;
                    if r == 0.0 {
                        return Err("division by zero".into());
                    }
                    lhs /= r;
                }
                b'%' => {
                    *p += 1;
                    let r = parse_power(b, p)?;
                    if r == 0.0 {
                        return Err("modulo by zero".into());
                    }
                    lhs %= r;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }
    fn parse_power(b: &[u8], p: &mut usize) -> Result<f64, String> {
        let base = parse_unary(b, p)?;
        skip_ws(b, p);
        if *p < b.len() && b[*p] == b'^' {
            *p += 1;
            let exp = parse_power(b, p)?;
            return Ok(base.powf(exp));
        }
        Ok(base)
    }
    fn parse_unary(b: &[u8], p: &mut usize) -> Result<f64, String> {
        skip_ws(b, p);
        if *p < b.len() && b[*p] == b'-' {
            *p += 1;
            return Ok(-parse_unary(b, p)?);
        }
        if *p < b.len() && b[*p] == b'+' {
            *p += 1;
            return parse_unary(b, p);
        }
        parse_primary(b, p)
    }
    fn parse_primary(b: &[u8], p: &mut usize) -> Result<f64, String> {
        skip_ws(b, p);
        if *p >= b.len() {
            return Err("unexpected end of expression".into());
        }
        if b[*p] == b'(' {
            *p += 1;
            let v = parse_expr(b, p)?;
            skip_ws(b, p);
            if *p >= b.len() || b[*p] != b')' {
                return Err("missing closing parenthesis".into());
            }
            *p += 1;
            return Ok(v);
        }
        let start = *p;
        while *p < b.len() && (b[*p].is_ascii_digit() || b[*p] == b'.' || b[*p] == b'_') {
            *p += 1;
        }
        if *p == start {
            return Err(format!("unexpected character '{}'", b[*p] as char));
        }
        let num_str = std::str::from_utf8(&b[start..*p])
            .unwrap_or("")
            .replace('_', "");
        num_str
            .parse::<f64>()
            .map_err(|_| format!("invalid number '{num_str}'"))
    }

    let val = parse_expr(bytes, &mut pos)?;
    skip_ws(bytes, &mut pos);
    if pos < bytes.len() {
        return Err(format!("unexpected trailing input '{}'", &input[pos..]));
    }
    Ok(val)
}

/// Strip HTML tags, `<script>`, and `<style>` blocks into clean readable text for LLM tools.
pub fn html_to_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let bytes = raw.as_bytes();
    let lower = raw.to_lowercase();
    let mut i = 0;
    let mut last_ws = true;
    while i < bytes.len() && out.len() < max_chars {
        if bytes[i] == b'<' {
            if lower[i..].starts_with("<script") {
                if let Some(end) = lower[i..].find("</script>") {
                    i += end + 9;
                    continue;
                }
            } else if lower[i..].starts_with("<style") {
                if let Some(end) = lower[i..].find("</style>") {
                    i += end + 8;
                    continue;
                }
            }
            if let Some(close) = raw[i..].find('>') {
                i += close + 1;
                if !last_ws {
                    out.push(' ');
                    last_ws = true;
                }
                continue;
            }
        }
        let ch = raw[i..].chars().next().unwrap_or(' ');
        i += ch.len_utf8();
        if ch.is_whitespace() {
            if !last_ws {
                out.push(' ');
                last_ws = true;
            }
        } else {
            out.push(ch);
            last_ws = false;
        }
    }
    out.trim().to_string()
}

#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct WebSearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct NewsItem {
    pub title: String,
    pub url: String,
    pub pub_date: String,
    pub source: String,
    pub snippet: String,
}

fn strip_cdata(s: &str) -> &str {
    let t = s.trim();
    t.strip_prefix("<![CDATA[")
        .and_then(|x| x.strip_suffix("]]>"))
        .unwrap_or(t)
}

fn extract_xml_tag(block: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let Some(start) = block.find(&open) else {
        return String::new();
    };
    let rest = &block[start + open.len()..];
    let Some(gt) = rest.find('>') else {
        return String::new();
    };
    let inner = &rest[gt + 1..];
    let Some(end) = inner.find(&close) else {
        return String::new();
    };
    decode_html_entities(strip_cdata(&inner[..end]))
}

/// Parse standard RSS 2.0 XML (`<item>...</item>`) into clean timestamped `NewsItem` records.
pub fn parse_rss_items(xml: &str, default_source: &str, limit: usize) -> Vec<NewsItem> {
    let limit = limit.clamp(1, 25);
    let mut out = Vec::new();
    let mut rest = xml;
    while out.len() < limit {
        let Some(start) = rest.find("<item") else {
            break;
        };
        let after_start = &rest[start..];
        let Some(end) = after_start.find("</item>") else {
            break;
        };
        let block = &after_start[..end + 7];
        rest = &after_start[end + 7..];

        let title = html_to_text(&extract_xml_tag(block, "title"), 240);
        let url = extract_xml_tag(block, "link").trim().to_string();
        let pub_date = extract_xml_tag(block, "pubDate").trim().to_string();
        let raw_src = html_to_text(&extract_xml_tag(block, "source"), 80);
        let source = if raw_src.is_empty() {
            default_source.to_string()
        } else {
            raw_src
        };
        let raw_desc = extract_xml_tag(block, "description");
        let snippet = html_to_text(&raw_desc, 360);

        if !title.is_empty() && (url.starts_with("http://") || url.starts_with("https://")) {
            out.push(NewsItem {
                title,
                url,
                pub_date,
                source,
                snippet,
            });
        }
    }
    out
}

/// Returns true if a URL is just a root domain or generic section landing page (not a specific article).
pub fn is_generic_homepage(url: &str) -> bool {
    let trimmed = url
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let path = match trimmed.find('/') {
        Some(idx) => trimmed[idx..].trim_matches('/'),
        None => return true,
    };
    if path.is_empty() {
        return true;
    }
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() == 1
        && matches!(
            segs[0],
            "news"
                | "world"
                | "tech"
                | "technology"
                | "science"
                | "business"
                | "politics"
                | "latest"
                | "home"
        )
    {
        return true;
    }
    if segs.len() == 2
        && matches!(
            segs[0],
            "sections" | "section" | "category" | "topic" | "topics"
        )
    {
        return true;
    }
    false
}

fn decode_html_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse DuckDuckGo HTML search results (`https://html.duckduckgo.com/html/?q=...`) in pure Rust.
pub fn parse_ddg_html(html: &str, limit: usize) -> Vec<WebSearchResult> {
    let limit = limit.clamp(1, 10);
    let mut results = Vec::new();
    let mut rest = html;
    let marker = "class=\"result__a\"";
    while results.len() < limit {
        let Some(pos) = rest.find(marker) else {
            break;
        };
        // Find opening <a ...> around result__a
        let prefix = &rest[..pos];
        let a_start = prefix.rfind("<a ").unwrap_or(pos);
        let after_a = &rest[a_start..];
        let Some(tag_end) = after_a.find('>') else {
            break;
        };
        let open_tag = &after_a[..tag_end];
        let after_tag = &after_a[tag_end + 1..];
        let Some(a_close) = after_tag.find("</a>") else {
            break;
        };
        let raw_title = &after_tag[..a_close];
        let title = decode_html_entities(&html_to_text(raw_title, 200));

        // Extract href="..."
        let mut url = String::new();
        if let Some(hp) = open_tag.find("href=\"") {
            let hrest = &open_tag[hp + 6..];
            if let Some(hend) = hrest.find('"') {
                let raw_href = decode_html_entities(&hrest[..hend]);
                if let Some(uddg) = raw_href.find("uddg=") {
                    let tail = &raw_href[uddg + 5..];
                    let end = tail.find('&').unwrap_or(tail.len());
                    url = percent_decode(&tail[..end]);
                } else if raw_href.starts_with("//") {
                    url = format!("https:{raw_href}");
                } else {
                    url = raw_href;
                }
            }
        }

        // Look ahead for result__snippet before the next result__a
        let tail = &after_tag[a_close + 4..];
        let window_end = tail.find(marker).unwrap_or(tail.len());
        let window = &tail[..window_end];
        let mut snippet = String::new();
        if let Some(sp) = window.find("result__snippet") {
            let srest = &window[sp..];
            if let Some(gt) = srest.find('>') {
                let inner = &srest[gt + 1..];
                let send = inner
                    .find("</a>")
                    .or_else(|| inner.find("</div>"))
                    .or_else(|| inner.find("</span>"))
                    .unwrap_or(inner.len().min(500));
                snippet = decode_html_entities(&html_to_text(&inner[..send], 360));
            }
        }

        if !title.is_empty() && (url.starts_with("http://") || url.starts_with("https://")) {
            results.push(WebSearchResult {
                title,
                url,
                snippet,
            });
        }
        rest = tail;
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_math_and_tools() {
        assert_eq!(eval_math("(128 * 4096) / 1024").unwrap(), 512.0);
        assert_eq!(eval_math("2 ^ 10 + 24").unwrap(), 1048.0);
        assert!(eval_math("1 / 0").is_err());
        assert_eq!(
            execute_tool("calculator", &json!({"expression": "17 * 23"})),
            "391"
        );
        assert!(
            execute_tool("json_check", &json!({"input": "{\"a\":1}"})).starts_with("Valid JSON")
        );
        let txt = html_to_text(
            "<html><style>body{color:red}</style><body><h1>Hello</h1><script>evil()</script><p>Kiln!</p></body></html>",
            200,
        );
        assert_eq!(txt, "Hello Kiln!");

        let sample_ddg = r#"<div class="result"><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fkiln&amp;rut=1">Kiln <b>Local</b> Server</a><a class="result__snippet">Fast Rust local LLM server &amp; studio.</a></div>"#;
        let parsed = parse_ddg_html(sample_ddg, 5);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].title, "Kiln Local Server");
        assert_eq!(parsed[0].url, "https://example.com/kiln");
        assert_eq!(parsed[0].snippet, "Fast Rust local LLM server & studio.");

        let sample_rss = r#"<rss><channel><item><title><![CDATA[Major AI Breakthrough Today]]></title><link>https://www.bbc.co.uk/news/articles/test123</link><pubDate>Fri, 27 Nov 2026 20:00:00 GMT</pubDate><source>BBC</source><description><![CDATA[<p>Researchers announced a 2x faster kernel.</p>]]></description></item></channel></rss>"#;
        let news = parse_rss_items(sample_rss, "Feed", 5);
        assert_eq!(news.len(), 1);
        assert_eq!(news[0].title, "Major AI Breakthrough Today");
        assert_eq!(news[0].source, "BBC");
        assert!(news[0].snippet.contains("2x faster kernel"));
        assert!(is_generic_homepage("https://www.cnn.com/"));
        assert!(is_generic_homepage(
            "https://www.npr.org/sections/research-news/"
        ));
        assert!(!is_generic_homepage(
            "https://www.bbc.co.uk/news/articles/c8wy5p4gdnwvo"
        ));
    }
}
