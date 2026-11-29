//! Automated multi-layer sandbox verification (HTML structure, local asset links, CSS brace balance,
//! JSON validation, parse-only `node --check`, and opt-in jailed JS/Python test execution).

use super::exec::{run_program_in_sandbox, shell_exec_enabled};
use super::files::{list_sandbox_files_sync, SandboxFileEntry};
use super::{safe_join, sandbox_env_dir, sandboxes_base, validate_sandbox_id};
use crate::{oai_error, AppState};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path as StdPath;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize)]
pub struct CheckItem {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

pub(super) fn summarize_test_output(stdout: &str, stderr: &str, ok: bool) -> String {
    let combined = format!("{}\n{}", stdout.trim(), stderr.trim())
        .trim()
        .to_string();
    if combined.is_empty() {
        return String::new();
    }
    let limit = if ok { 420 } else { 1400 };
    if combined.chars().count() <= limit {
        return combined;
    }
    if ok {
        let tail: String = combined
            .chars()
            .rev()
            .take(limit)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        format!("…{tail}")
    } else {
        let fail_lines: Vec<&str> = combined
            .lines()
            .filter(|l| {
                let low = l.to_lowercase();
                l.contains('❌')
                    || l.contains('✗')
                    || low.contains("fail")
                    || low.contains("error")
                    || low.contains("assert")
                    || low.contains("exception")
                    || low.contains("missing")
            })
            .take(20)
            .collect();
        let tail: String = combined
            .chars()
            .rev()
            .take(700)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if fail_lines.is_empty() {
            format!("…{tail}")
        } else {
            format!("Failures:\n{}\n\nTail:\n…{}", fail_lines.join("\n"), tail)
                .chars()
                .take(limit)
                .collect()
        }
    }
}

fn extract_attr_values(html: &str, attr: &str) -> Vec<String> {
    let mut out = Vec::new();
    let needle = format!("{attr}=");
    let lower = html.to_lowercase();
    let bytes = html.as_bytes();
    let mut idx = 0;
    while let Some(pos) = lower[idx..].find(&needle) {
        let start = idx + pos + needle.len();
        if start >= bytes.len() {
            break;
        }
        let quote = bytes[start];
        if quote == b'"' || quote == b'\'' {
            let val_start = start + 1;
            if let Some(end_off) = html[val_start..].find(quote as char) {
                out.push(html[val_start..val_start + end_off].trim().to_string());
                idx = val_start + end_off + 1;
                continue;
            }
        }
        idx = start + 1;
    }
    out
}

fn is_local_asset_ref(u: &str) -> bool {
    let u = u.trim();
    if u.is_empty()
        || u.starts_with('#')
        || u.starts_with("http://")
        || u.starts_with("https://")
        || u.starts_with("//")
        || u.starts_with("data:")
        || u.starts_with("mailto:")
        || u.starts_with("tel:")
        || u.starts_with("javascript:")
    {
        return false;
    }
    let clean = u.split(['?', '#']).next().unwrap_or("");
    let lower = clean.to_lowercase();
    lower.ends_with(".css")
        || lower.ends_with(".js")
        || lower.ends_with(".mjs")
        || lower.ends_with(".svg")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".webp")
        || lower.ends_with(".json")
}

/// Automated multi-layer verification inside a sandbox:
/// HTML validity, local CSS/JS asset link resolution, CSS brace balance, JSON parsing,
/// `node --check` on every `.js`/`.mjs`, and (only when `allow_exec` is explicitly enabled)
/// OS-jailed execution of `test.mjs`/`test.js`/`test_*.py`.
pub async fn verify_sandbox(root: &StdPath, env_dir: &StdPath, allow_exec: bool) -> Value {
    let files = list_sandbox_files_sync(root);
    let mut checks: Vec<CheckItem> = Vec::new();

    if files.is_empty() {
        return json!({
            "passed": false,
            "checks_passed": 0,
            "checks_total": 1,
            "checks": [{"name": "Sandbox files", "ok": false, "detail": "No files exist in sandbox yet"}],
            "summary": "Sandbox is empty",
        });
    }

    checks.push(CheckItem {
        name: "Workspace files".into(),
        ok: true,
        detail: format!(
            "{} files ({})",
            files.len(),
            files
                .iter()
                .take(8)
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    });

    // 1. HTML structure & local asset link verification
    for hf in files.iter().filter(|f| f.ext == "html" || f.ext == "htm") {
        let full = root.join(&hf.path);
        if let Ok(html) = std::fs::read_to_string(&full) {
            let low = html.to_lowercase();
            let has_structure =
                low.contains("<html") && low.contains("<body") && low.contains("</html>");
            checks.push(CheckItem {
                name: format!("HTML structure ({})", hf.path),
                ok: has_structure,
                detail: if has_structure {
                    format!("Valid HTML document ({} bytes)", html.len())
                } else {
                    "Missing <html>, <body>, or closing </html> tag".into()
                },
            });

            let mut missing_assets = Vec::new();
            let parent = full.parent().unwrap_or(root);
            for attr in ["href", "src"] {
                for raw in extract_attr_values(&html, attr) {
                    if !is_local_asset_ref(&raw) {
                        continue;
                    }
                    let clean = raw
                        .split(['?', '#'])
                        .next()
                        .unwrap_or("")
                        .trim_start_matches("./")
                        .trim_start_matches('/');
                    if clean.is_empty() {
                        continue;
                    }
                    let candidate = if raw.starts_with('/') {
                        safe_join(root, clean)
                    } else {
                        safe_join(parent, clean).or_else(|_| safe_join(root, clean))
                    };
                    if candidate.map(|p| !p.exists()).unwrap_or(true) {
                        missing_assets.push(raw);
                    }
                }
            }
            checks.push(CheckItem {
                name: format!("Local assets ({})", hf.path),
                ok: missing_assets.is_empty(),
                detail: if missing_assets.is_empty() {
                    "All linked CSS/JS/media assets exist".into()
                } else {
                    format!("Missing referenced files: {}", missing_assets.join(", "))
                },
            });
        }
    }

    // 2. CSS brace balance
    for cf in files.iter().filter(|f| f.ext == "css") {
        if let Ok(text) = std::fs::read_to_string(root.join(&cf.path)) {
            let open = text.chars().filter(|&c| c == '{').count();
            let close = text.chars().filter(|&c| c == '}').count();
            let ok = open > 0 && open == close;
            checks.push(CheckItem {
                name: format!("CSS syntax ({})", cf.path),
                ok,
                detail: if ok {
                    format!("{} bytes, {} balanced rule blocks", text.len(), open)
                } else {
                    format!("Unbalanced braces: {{ = {open}, }} = {close}")
                },
            });
        }
    }

    // 3. JSON validation
    for jf in files.iter().filter(|f| f.ext == "json") {
        if let Ok(text) = std::fs::read_to_string(root.join(&jf.path)) {
            match serde_json::from_str::<Value>(&text) {
                Ok(_) => checks.push(CheckItem {
                    name: format!("JSON valid ({})", jf.path),
                    ok: true,
                    detail: format!("{} bytes parsed cleanly", text.len()),
                }),
                Err(e) => checks.push(CheckItem {
                    name: format!("JSON valid ({})", jf.path),
                    ok: false,
                    detail: format!("JSON syntax error: {e}"),
                }),
            }
        }
    }

    // 4. JS/MJS syntax check via `node --check` (parse-only; never executes script code)
    let js_files: Vec<&SandboxFileEntry> = files
        .iter()
        .filter(|f| f.ext == "js" || f.ext == "mjs" || f.ext == "cjs")
        .collect();
    if !js_files.is_empty() {
        let mut bad = Vec::new();
        let mut checked = Vec::new();
        let mut node_missing = false;
        for jf in &js_files {
            // `node --check` is parse-only; run inside OS jail when available, without failing if absent on Windows/CI.
            match run_program_in_sandbox(root, env_dir, "node", &["--check", &jf.path], 10, false)
                .await
            {
                Ok(out) if out.ok => checked.push(jf.path.clone()),
                Ok(out) => {
                    let msg = out.stderr.trim();
                    bad.push(format!(
                        "{}: {}",
                        jf.path,
                        msg.lines().take(3).collect::<Vec<_>>().join(" | ")
                    ));
                }
                Err(_) => {
                    node_missing = true;
                    break;
                }
            }
        }
        if !node_missing {
            checks.push(CheckItem {
                name: "JS syntax (node --check)".into(),
                ok: bad.is_empty(),
                detail: if bad.is_empty() {
                    format!("Passed: {}", checked.join(", "))
                } else {
                    bad.join("; ")
                },
            });
        }
    }

    // 5. Run automated JS/Python test scripts ONLY when allow_shell_exec is explicitly enabled & jailed
    let js_tests: Vec<&SandboxFileEntry> = files
        .iter()
        .filter(|f| {
            let n = f.path.to_lowercase();
            (n.ends_with(".mjs") || n.ends_with(".js"))
                && (n.contains("test") || n.contains("spec") || n.contains("verify"))
        })
        .collect();
    let py_tests: Vec<&SandboxFileEntry> = files
        .iter()
        .filter(|f| {
            let n = f.path.to_lowercase();
            n.ends_with(".py") && (n.starts_with("test_") || n.contains("/test_"))
        })
        .collect();
    let py_verifiers: Vec<&SandboxFileEntry> = files
        .iter()
        .filter(|f| {
            let n = f.path.to_lowercase();
            let base = n.rsplit('/').next().unwrap_or(&n);
            n.ends_with(".py")
                && (base.starts_with("verify_")
                    || base.starts_with("prove_")
                    || base.starts_with("solve_")
                    || base.starts_with("check_"))
        })
        .collect();
    let lean_files: Vec<&SandboxFileEntry> = files.iter().filter(|f| f.ext == "lean").collect();

    let mut exec_skipped = false;
    if !allow_exec {
        if !js_tests.is_empty()
            || !py_tests.is_empty()
            || !py_verifiers.is_empty()
            || !lean_files.is_empty()
        {
            exec_skipped = true;
            checks.push(CheckItem {
                name: "Test & proof script execution".into(),
                ok: true,
                detail:
                    "Skipped executing model-written test/proof scripts (allow_shell_exec is disabled)"
                        .into(),
            });
        }
    } else {
        for tf in &js_tests {
            match run_program_in_sandbox(root, env_dir, "node", &[&tf.path], 20, true).await {
                Ok(out) => {
                    let snippet = summarize_test_output(&out.stdout, &out.stderr, out.ok);
                    checks.push(CheckItem {
                        name: format!("Run {}", tf.path),
                        ok: out.ok,
                        detail: if snippet.is_empty() {
                            format!("exit {} ({}ms)", out.exit_code, out.duration_ms)
                        } else {
                            format!(
                                "exit {} ({}ms): {}",
                                out.exit_code, out.duration_ms, snippet
                            )
                        },
                    });
                }
                Err(e) => checks.push(CheckItem {
                    name: format!("Run {}", tf.path),
                    ok: false,
                    detail: e,
                }),
            }
        }

        if !py_tests.is_empty() {
            match run_program_in_sandbox(
                root,
                env_dir,
                "python3",
                &["-m", "unittest", "discover", "-v"],
                25,
                true,
            )
            .await
            {
                Ok(out) => {
                    let snippet = summarize_test_output(&out.stdout, &out.stderr, out.ok);
                    checks.push(CheckItem {
                        name: "Python unittest".into(),
                        ok: out.ok,
                        detail: format!(
                            "exit {} ({}ms): {}",
                            out.exit_code, out.duration_ms, snippet
                        ),
                    });
                }
                Err(e) => checks.push(CheckItem {
                    name: "Python unittest".into(),
                    ok: false,
                    detail: e,
                }),
            }
        }

        for pf in &py_verifiers {
            match run_program_in_sandbox(root, env_dir, "python3", &[&pf.path], 30, true).await {
                Ok(out) => {
                    let snippet = summarize_test_output(&out.stdout, &out.stderr, out.ok);
                    checks.push(CheckItem {
                        name: format!("Run {}", pf.path),
                        ok: out.ok,
                        detail: if snippet.is_empty() {
                            format!("exit {} ({}ms)", out.exit_code, out.duration_ms)
                        } else {
                            format!(
                                "exit {} ({}ms): {}",
                                out.exit_code, out.duration_ms, snippet
                            )
                        },
                    });
                }
                Err(e) => checks.push(CheckItem {
                    name: format!("Run {}", pf.path),
                    ok: false,
                    detail: e,
                }),
            }
        }

        for lf in &lean_files {
            // Static completeness check: a Lean proof containing `sorry` or `admit` is incomplete!
            let src = std::fs::read_to_string(root.join(&lf.path)).unwrap_or_default();
            let has_sorry = src
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|tok| matches!(tok, "sorry" | "admit"));
            if has_sorry {
                checks.push(CheckItem {
                    name: format!("Lean proof ({})", lf.path),
                    ok: false,
                    detail: "Incomplete proof: contains `sorry` or `admit` placeholder".into(),
                });
                continue;
            }
            match run_program_in_sandbox(root, env_dir, "lean", &[&lf.path], 45, true).await {
                Ok(out) => {
                    let snippet = summarize_test_output(&out.stdout, &out.stderr, out.ok);
                    checks.push(CheckItem {
                        name: format!("Lean kernel ({})", lf.path),
                        ok: out.ok,
                        detail: if out.ok {
                            format!("Formal kernel verified cleanly ({}ms)", out.duration_ms)
                        } else {
                            format!("exit {}: {}", out.exit_code, snippet)
                        },
                    });
                }
                Err(e) => checks.push(CheckItem {
                    name: format!("Lean kernel ({})", lf.path),
                    ok: false,
                    detail: format!("lean unavailable or failed: {e}"),
                }),
            }
        }
    }

    let passed_n = checks.iter().filter(|c| c.ok).count();
    let total_n = checks.len();
    let all_ok = passed_n == total_n;
    json!({
        "passed": all_ok,
        "exec_skipped": exec_skipped,
        "checks_passed": passed_n,
        "checks_total": total_n,
        "checks": checks,
        "summary": if all_ok {
            format!("All {passed_n}/{total_n} sandbox checks passed")
        } else {
            format!("{passed_n}/{total_n} sandbox checks passed ({} failed)", total_n - passed_n)
        },
    })
}

/// `POST /kiln/sandbox/{id}/verify` — run automated HTML/CSS/JS/JSON/test checks inside the sandbox.
pub async fn run_verify(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    if let Err(e) = validate_sandbox_id(&id) {
        return oai_error(StatusCode::BAD_REQUEST, "invalid_request_error", e);
    }
    let root = sandboxes_base(&state).join(&id);
    if !root.is_dir() {
        return oai_error(StatusCode::NOT_FOUND, "not_found", "sandbox not found");
    }
    let env_dir = sandbox_env_dir(&state, &id);
    Json(verify_sandbox(&root, &env_dir, shell_exec_enabled(&state)).await).into_response()
}
