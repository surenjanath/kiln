//! OpenAI-compatible Local Voice API:
//! - `POST /v1/audio/speech`         — local Text-to-Speech (macOS native `/usr/bin/say` + `afconvert`,
//!   or Linux `espeak-ng` / `piper`), returning WAV/AIFF/M4A audio bytes.
//! - `POST /v1/audio/transcriptions` — local Speech-to-Text (`whisper-cli` / `whisper` / Python `faster_whisper`).
//! - `GET  /kiln/audio/capabilities` — probe available local TTS & STT engines and voices.

use crate::oai_error;
use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::process::Command;

fn find_bin(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for name in names {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn map_macos_voice(voice: &str) -> &str {
    match voice.trim().to_ascii_lowercase().as_str() {
        "" | "alloy" | "nova" | "shimmer" | "samantha" => "Samantha",
        "echo" | "onyx" | "daniel" => "Daniel",
        "fable" | "karen" => "Karen",
        "moira" => "Moira",
        "rishi" => "Rishi",
        "tessa" => "Tessa",
        _ => voice.trim(),
    }
}

/// `GET /kiln/audio/capabilities` — inspect installed local TTS/STT engines.
pub async fn capabilities() -> Json<Value> {
    let tts_engine = if cfg!(target_os = "macos") && PathBuf::from("/usr/bin/say").is_file() {
        Some("macos-say")
    } else if find_bin(&["piper"]).is_some() {
        Some("piper")
    } else if find_bin(&["espeak-ng", "espeak"]).is_some() {
        Some("espeak-ng")
    } else {
        None
    };

    let stt_engine = if find_bin(&["whisper-cli", "whisper-cpp"]).is_some() {
        Some("whisper.cpp")
    } else if find_bin(&["whisper"]).is_some() {
        Some("whisper-cli")
    } else if find_bin(&["python3"]).is_some() {
        // Check if faster_whisper is importable quickly.
        let ok = Command::new("python3")
            .args(["-c", "import faster_whisper"])
            .output()
            .await
            .is_ok_and(|o| o.status.success());
        ok.then_some("faster-whisper")
    } else {
        None
    };

    Json(json!({
        "tts": {
            "available": tts_engine.is_some(),
            "engine": tts_engine,
            "voices": ["alloy", "echo", "fable", "onyx", "nova", "shimmer"],
            "formats": ["wav", "aiff", "m4a"],
        },
        "stt": {
            "available": stt_engine.is_some(),
            "engine": stt_engine,
            "install_hint": "brew install whisper-cpp  (or: pip install faster-whisper)",
        }
    }))
}

#[derive(Deserialize)]
pub struct SpeechReq {
    #[serde(default)]
    pub model: Option<String>,
    pub input: String,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub response_format: Option<String>,
    #[serde(default)]
    pub speed: Option<f64>,
}

/// `POST /v1/audio/speech` — OpenAI-compatible local Text-to-Speech.
pub async fn v1_audio_speech(Json(req): Json<SpeechReq>) -> Response {
    let text = req.input.trim();
    if text.is_empty() {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "input text cannot be empty",
        );
    }
    if text.len() > 16_000 {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "input text exceeds 16,000 characters",
        );
    }
    let fmt = req
        .response_format
        .as_deref()
        .unwrap_or("wav")
        .to_ascii_lowercase();
    let speed = req.speed.unwrap_or(1.0).clamp(0.5, 2.5);
    let voice = req.voice.as_deref().unwrap_or("alloy");

    let Ok(tmp) = tempfile::tempdir() else {
        return oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "io_error",
            "failed to create temp directory for audio synthesis",
        );
    };

    #[cfg(target_os = "macos")]
    {
        if !PathBuf::from("/usr/bin/say").is_file() {
            return oai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "tts_unavailable",
                "/usr/bin/say not available",
            );
        }
        let aiff_path = tmp.path().join("speech.aiff");
        let rate = (185.0 * speed).round() as u32;
        let mac_voice = map_macos_voice(voice);
        let status = Command::new("/usr/bin/say")
            .args([
                "-v",
                mac_voice,
                "-r",
                &rate.to_string(),
                "-o",
                &aiff_path.to_string_lossy(),
                "--",
                text,
            ])
            .status()
            .await;
        let ok = match status {
            Ok(s) if s.success() && aiff_path.is_file() => true,
            _ => {
                // Retry with system default voice if custom voice name isn't installed.
                Command::new("/usr/bin/say")
                    .args([
                        "-r",
                        &rate.to_string(),
                        "-o",
                        &aiff_path.to_string_lossy(),
                        "--",
                        text,
                    ])
                    .status()
                    .await
                    .is_ok_and(|s| s.success() && aiff_path.is_file())
            }
        };
        if !ok {
            return oai_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "tts_error",
                "macOS say synthesis failed",
            );
        }

        let (final_path, mime) = match fmt.as_str() {
            "aiff" | "aif" => (aiff_path, "audio/aiff"),
            "m4a" | "aac" | "mp4" => {
                let out = tmp.path().join("speech.m4a");
                let conv = Command::new("/usr/bin/afconvert")
                    .args([
                        "-f",
                        "m4af",
                        "-d",
                        "aac",
                        &aiff_path.to_string_lossy(),
                        &out.to_string_lossy(),
                    ])
                    .status()
                    .await;
                if conv.is_ok_and(|s| s.success() && out.is_file()) {
                    (out, "audio/mp4")
                } else {
                    (aiff_path, "audio/aiff")
                }
            }
            _ => {
                // Default WAV (16-bit PCM, universally playable in browsers & OpenAI SDKs).
                let out = tmp.path().join("speech.wav");
                let conv = Command::new("/usr/bin/afconvert")
                    .args([
                        "-f",
                        "WAVE",
                        "-d",
                        "LEI16@22050",
                        &aiff_path.to_string_lossy(),
                        &out.to_string_lossy(),
                    ])
                    .status()
                    .await;
                if conv.is_ok_and(|s| s.success() && out.is_file()) {
                    (out, "audio/wav")
                } else {
                    (aiff_path, "audio/aiff")
                }
            }
        };

        let Ok(bytes) = tokio::fs::read(&final_path).await else {
            return oai_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "io_error",
                "failed to read synthesized audio",
            );
        };
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header("x-kiln-tts-engine", "macos-say")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| Response::new(Body::empty()))
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (voice, fmt);
        if let Some(espeak) = find_bin(&["espeak-ng", "espeak"]) {
            let wav_path = tmp.path().join("speech.wav");
            let rate = (170.0 * speed).round() as u32;
            let ok = Command::new(espeak)
                .args([
                    "-s",
                    &rate.to_string(),
                    "-w",
                    &wav_path.to_string_lossy(),
                    "--",
                    text,
                ])
                .status()
                .await
                .is_ok_and(|s| s.success() && wav_path.is_file());
            if ok {
                if let Ok(bytes) = tokio::fs::read(&wav_path).await {
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "audio/wav")
                        .header("x-kiln-tts-engine", "espeak-ng")
                        .body(Body::from(bytes))
                        .unwrap_or_else(|_| Response::new(Body::empty()));
                }
            }
        }
        oai_error(
            StatusCode::NOT_IMPLEMENTED,
            "tts_unavailable",
            "No local TTS engine found. On Linux install `espeak-ng` (apt install espeak-ng).",
        )
    }
}

/// Extract audio payload bytes from either raw audio request body or a simple multipart/form-data upload.
fn extract_audio_bytes(headers: &HeaderMap, body: &Bytes) -> Vec<u8> {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !ct.to_ascii_lowercase().starts_with("multipart/form-data") {
        return body.to_vec();
    }
    let Some(boundary) = ct
        .split("boundary=")
        .nth(1)
        .map(|b| b.split(';').next().unwrap_or(b).trim().trim_matches('"'))
    else {
        return body.to_vec();
    };
    let delim = format!("--{boundary}").into_bytes();
    let raw = body.as_ref();
    // Find part containing `name="file"` and extract bytes after `\r\n\r\n` until next boundary.
    let mut pos = 0;
    while let Some(rel) = find_subslice(&raw[pos..], &delim) {
        let part_start = pos + rel + delim.len();
        if part_start >= raw.len() {
            break;
        }
        let next = find_subslice(&raw[part_start..], &delim)
            .map(|n| part_start + n)
            .unwrap_or(raw.len());
        let part = &raw[part_start..next];
        if let Some(hdr_end) = find_subslice(part, b"\r\n\r\n") {
            let hdrs = String::from_utf8_lossy(&part[..hdr_end]);
            if hdrs.contains("name=\"file\"") || hdrs.contains("filename=") {
                let mut payload = &part[hdr_end + 4..];
                if payload.ends_with(b"\r\n") {
                    payload = &payload[..payload.len() - 2];
                }
                return payload.to_vec();
            }
        }
        pos = next;
    }
    body.to_vec()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// `POST /v1/audio/transcriptions` — OpenAI Whisper-compatible local Speech-to-Text.
pub async fn v1_audio_transcriptions(headers: HeaderMap, body: Bytes) -> Response {
    let audio = extract_audio_bytes(&headers, &body);
    if audio.is_empty() {
        return oai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "empty audio payload (send raw WAV/MP3 bytes or multipart form with field `file`)",
        );
    }
    let Ok(tmp) = tempfile::tempdir() else {
        return oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "io_error",
            "failed to create temp directory",
        );
    };
    let in_path = tmp.path().join("input.wav");
    if tokio::fs::write(&in_path, &audio).await.is_err() {
        return oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "io_error",
            "failed to write temp audio file",
        );
    }

    // 1. Try `whisper-cli` (whisper.cpp) if installed alongside a local ggml-whisper model.
    if let Some(wbin) = find_bin(&["whisper-cli", "whisper-cpp"]) {
        if let Some(model_path) = find_whisper_ggml_model() {
            if let Ok(out) = Command::new(wbin)
                .args([
                    "-m",
                    &model_path.to_string_lossy(),
                    "-f",
                    &in_path.to_string_lossy(),
                    "--no-timestamps",
                ])
                .output()
                .await
            {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    return Json(json!({ "text": text, "engine": "whisper.cpp" })).into_response();
                }
            }
        }
    }

    // 2. Try Python `faster_whisper` (auto-uses cached HF `Systran/faster-whisper-base`!).
    if let Some(py) = find_bin(&["python3"]) {
        let script = "import sys; from faster_whisper import WhisperModel; m = WhisperModel('base', compute_type='int8'); segs, _ = m.transcribe(sys.argv[1]); print(' '.join(s.text.strip() for s in segs))";
        if let Ok(out) = Command::new(py)
            .args(["-c", script, &in_path.to_string_lossy()])
            .output()
            .await
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                return Json(json!({ "text": text, "engine": "faster-whisper" })).into_response();
            }
        }
    }

    oai_error(
        StatusCode::NOT_IMPLEMENTED,
        "stt_unavailable",
        "No local Whisper STT engine found. Install whisper.cpp (`brew install whisper-cpp`) or `pip install faster-whisper`.",
    )
}

fn find_whisper_ggml_model() -> Option<PathBuf> {
    if let Some(env_p) = std::env::var_os("KILN_WHISPER_MODEL").map(PathBuf::from) {
        if env_p.is_file() {
            return Some(env_p);
        }
    }
    let home = kiln_core::config::home_dir();
    for dir in [
        home.join(".cache/whisper"),
        home.join(".local/share/whisper"),
        PathBuf::from("/opt/homebrew/share/whisper-cpp"),
    ] {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.extension().and_then(|s| s.to_str()) == Some("bin")
                    && p.file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.contains("ggml"))
                {
                    return Some(p);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_openai_voices_and_extracts_multipart_audio() {
        assert_eq!(map_macos_voice("alloy"), "Samantha");
        assert_eq!(map_macos_voice("onyx"), "Daniel");

        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            header::CONTENT_TYPE,
            "multipart/form-data; boundary=----KilnBound"
                .parse()
                .unwrap(),
        );
        let body = Bytes::from_static(
            b"------KilnBound\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFFDATA\r\n------KilnBound--\r\n",
        );
        assert_eq!(extract_audio_bytes(&hdrs, &body), b"RIFFDATA");
    }
}
