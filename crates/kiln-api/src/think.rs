//! Thinking / reasoning control mapping (R12) for both OpenAI and Ollama dialects.
//!
//! kiln starts llama-server with `--reasoning off` by default so thinking models (Qwen3.5, Ornith,
//! Gemma 4, gpt-oss) don't burn the entire reply budget on hidden reasoning before a tool call.
//! Any request can opt in per-call via Ollama's `think: true | "low" | "medium" | "high"` or
//! OpenAI's `reasoning_effort: "low" | "medium" | "high"`, or explicitly disable it via
//! `think: false` or `reasoning_effort: "none"`.

use serde_json::{json, Map, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThinkMode {
    Off,
    On(Option<String>),
}

/// Extract a thinking preference from an Ollama `think` field or OpenAI `reasoning_effort` field.
pub fn parse_think(val: &Value) -> Option<ThinkMode> {
    match val {
        Value::Bool(false) => Some(ThinkMode::Off),
        Value::Bool(true) => Some(ThinkMode::On(None)),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "" => None,
            "false" | "off" | "none" | "0" => Some(ThinkMode::Off),
            "true" | "on" | "1" => Some(ThinkMode::On(None)),
            lvl => Some(ThinkMode::On(Some(lvl.to_string()))),
        },
        _ => None,
    }
}

/// Apply `ThinkMode` onto an outbound llama-server `/v1/chat/completions` JSON object.
pub fn apply_to_openai_body(obj: &mut Map<String, Value>, mode: Option<ThinkMode>) {
    // Always remove Ollama's non-standard `think` field if present on an OpenAI request.
    let inline_think = obj.remove("think").and_then(|v| parse_think(&v));
    let inline_effort = obj.get("reasoning_effort").and_then(parse_think);
    let effective = mode.or(inline_think).or(inline_effort);

    let Some(m) = effective else { return };

    match m {
        ThinkMode::Off => {
            obj.insert("reasoning_budget".into(), json!(0));
            obj.remove("reasoning_effort");
            set_template_kwarg(obj, "enable_thinking", json!(false));
        }
        ThinkMode::On(level) => {
            obj.insert("reasoning_budget".into(), json!(-1));
            set_template_kwarg(obj, "enable_thinking", json!(true));
            if let Some(lvl) = level {
                obj.insert("reasoning_effort".into(), json!(lvl));
            }
        }
    }
}

fn set_template_kwarg(obj: &mut Map<String, Value>, key: &str, val: Value) {
    let entry = obj
        .entry("chat_template_kwargs")
        .or_insert_with(|| json!({}));
    if let Some(map) = entry.as_object_mut() {
        map.insert(key.to_string(), val);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_think_true_and_false() {
        let mut req = json!({"model": "ornith:35b", "think": true, "messages": []});
        apply_to_openai_body(req.as_object_mut().unwrap(), None);
        assert!(req.get("think").is_none());
        assert_eq!(req["chat_template_kwargs"]["enable_thinking"], json!(true));
        assert_eq!(req["reasoning_budget"], json!(-1));

        let mut req2 = json!({"model": "ornith:35b", "reasoning_effort": "none", "messages": []});
        apply_to_openai_body(req2.as_object_mut().unwrap(), None);
        assert_eq!(
            req2["chat_template_kwargs"]["enable_thinking"],
            json!(false)
        );
        assert_eq!(req2["reasoning_budget"], json!(0));
        assert!(req2.get("reasoning_effort").is_none());
    }

    #[test]
    fn maps_reasoning_effort_level() {
        let mut req = json!({"model": "gpt-oss:20b", "messages": []});
        apply_to_openai_body(req.as_object_mut().unwrap(), parse_think(&json!("high")));
        assert_eq!(req["chat_template_kwargs"]["enable_thinking"], json!(true));
        assert_eq!(req["reasoning_effort"], json!("high"));
        assert_eq!(req["reasoning_budget"], json!(-1));
    }
}
