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
    }
}
