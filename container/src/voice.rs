use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::VoiceConfig;
use crate::terminal_guard::base64_encode;

const OPENROUTER_CHAT_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
const GEMINI_API_BASE: &str = "https://generativelanguage.googleapis.com/v1beta/models";
const MAX_AUDIO_BYTES: u64 = 20 * 1024 * 1024;
const MIN_DURATION_SECS: f32 = 0.45;

#[derive(Debug)]
pub struct ActiveRecording {
    pub started_at: Instant,
    pub max_seconds: u32,
    pub target_stream_id: Option<String>,
    pub target_was_shell: bool,
    backend: RecordingBackend,
}

#[derive(Debug)]
enum RecordingBackend {
    Local { child: Child, path: PathBuf },
    #[cfg_attr(test, allow(dead_code))]
    MobileBridge { bridge_base: String },
}

#[derive(Debug, Clone)]
pub struct RecordedAudio {
    pub bytes: Vec<u8>,
    /// OpenRouter `input_audio.format` (`"wav"`, `"m4a"`, `"mp3"`, `"ogg"`, `"webm"`).
    pub format: String,
    /// MIME type for Gemini `inline_data.mime_type` (`"audio/wav"`, `"audio/mp4"`, ...).
    pub mime: String,
    pub duration_secs: f32,
}

impl ActiveRecording {
    pub fn elapsed_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }
}

/// Start capturing audio from either the Termux SSH bridge (when in an SSH session) or
/// the local desktop microphone (`parecord` / `pw-record` / `ffmpeg` / `rec`).
pub fn start_recording(
    max_seconds: u32,
    target_stream_id: Option<String>,
    target_was_shell: bool,
) -> Result<ActiveRecording, String> {
    #[cfg(not(test))]
    if crate::links::is_ssh_session() {
        let bridge_base = crate::links::mobile_bridge_url();
        start_mobile_bridge_recording(&bridge_base, max_seconds)?;
        return Ok(ActiveRecording {
            started_at: Instant::now(),
            max_seconds,
            target_stream_id,
            target_was_shell,
            backend: RecordingBackend::MobileBridge { bridge_base },
        });
    }

    let (child, path) = spawn_local_recorder()?;
    Ok(ActiveRecording {
        started_at: Instant::now(),
        max_seconds,
        target_stream_id,
        target_was_shell,
        backend: RecordingBackend::Local { child, path },
    })
}

#[cfg(not(test))]
fn start_mobile_bridge_recording(bridge_base: &str, max_seconds: u32) -> Result<(), String> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(3)))
            .build(),
    );
    let endpoint = format!("{}/voice/start", bridge_base.trim_end_matches('/'));
    let mut req = agent
        .post(&endpoint)
        .header("Content-Type", "application/json");
    if let Ok(tok) = std::env::var("DESK_BRIDGE_TOKEN")
        && !tok.trim().is_empty()
    {
        req = req.header("X-Desk-Token", tok.trim());
    }
    let body = serde_json::json!({ "max_seconds": max_seconds }).to_string();
    req.send(body.as_bytes()).map_err(|e| {
        format!("Phone mic bridge failed ({e}). Ensure desk-bridge & termux-microphone-record are ready.")
    })?;
    Ok(())
}

fn spawn_local_recorder() -> Result<(Child, PathBuf), String> {
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!("desk-voice-{}-{ts_ms}.wav", std::process::id()));
    let path_str = path.to_string_lossy().into_owned();

    let candidates: [(&str, Vec<String>); 4] = [
        (
            "parecord",
            vec![
                "--file-format=wav".into(),
                "--rate=16000".into(),
                "--channels=1".into(),
                path_str.clone(),
            ],
        ),
        (
            "pw-record",
            vec![
                "--rate=16000".into(),
                "--channels=1".into(),
                path_str.clone(),
            ],
        ),
        (
            "ffmpeg",
            vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-f".into(),
                "pulse".into(),
                "-i".into(),
                "default".into(),
                "-ac".into(),
                "1".into(),
                "-ar".into(),
                "16000".into(),
                "-y".into(),
                path_str.clone(),
            ],
        ),
        (
            "rec",
            vec![
                "-q".into(),
                "-r".into(),
                "16000".into(),
                "-c".into(),
                "1".into(),
                path_str,
            ],
        ),
    ];

    for (exe, args) in &candidates {
        if let Ok(child) = Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            return Ok((child, path));
        }
    }

    Err("No microphone recorder found (install pulseaudio-utils / parecord, pipewire, ffmpeg, or sox).".into())
}

/// Abort an in-progress recording and discard any temporary audio file.
pub fn cancel_recording(rec: ActiveRecording) {
    match rec.backend {
        RecordingBackend::Local { mut child, path } => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&path);
        }
        RecordingBackend::MobileBridge { bridge_base } => {
            let _ = std::thread::Builder::new()
                .name("voice-cancel".into())
                .spawn(move || {
                    let agent = ureq::Agent::new_with_config(
                        ureq::Agent::config_builder()
                            .timeout_global(Some(Duration::from_secs(2)))
                            .build(),
                    );
                    let endpoint = format!("{}/voice/cancel", bridge_base.trim_end_matches('/'));
                    let mut req = agent
                        .post(&endpoint)
                        .header("Content-Type", "application/json");
                    if let Ok(tok) = std::env::var("DESK_BRIDGE_TOKEN")
                        && !tok.trim().is_empty()
                    {
                        req = req.header("X-Desk-Token", tok.trim());
                    }
                    let _ = req.send(b"{}");
                });
        }
    }
}

/// Stop an in-progress recording cleanly, returning the captured audio bytes.
pub fn finish_recording(rec: ActiveRecording) -> Result<RecordedAudio, String> {
    let duration_secs = rec.started_at.elapsed().as_secs_f32();
    if duration_secs < MIN_DURATION_SECS {
        cancel_recording(rec);
        return Err("Recording too short (< 0.5s) — discarded.".into());
    }

    match rec.backend {
        RecordingBackend::Local { mut child, path } => {
            // Send SIGINT so parecord / pw-record / ffmpeg finalize WAV headers cleanly.
            let pid = child.id().to_string();
            let _ = Command::new("kill")
                .args(["-INT", &pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();

            let deadline = Instant::now() + Duration::from_millis(1500);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }

            let bytes = std::fs::read(&path)
                .map_err(|e| format!("Could not read recorded audio: {e}"))?;
            let _ = std::fs::remove_file(&path);
            if bytes.len() <= 44 {
                return Err("Recorded audio is empty — check your microphone.".into());
            }
            if bytes.len() as u64 > MAX_AUDIO_BYTES {
                return Err("Recording exceeded 20 MB limit.".into());
            }
            Ok(RecordedAudio {
                bytes,
                format: "wav".into(),
                mime: "audio/wav".into(),
                duration_secs,
            })
        }
        RecordingBackend::MobileBridge { bridge_base } => {
            let agent = ureq::Agent::new_with_config(
                ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(12)))
                    .build(),
            );
            let endpoint = format!("{}/voice/stop", bridge_base.trim_end_matches('/'));
            let mut req = agent
                .post(&endpoint)
                .header("Content-Type", "application/json");
            if let Ok(tok) = std::env::var("DESK_BRIDGE_TOKEN")
                && !tok.trim().is_empty()
            {
                req = req.header("X-Desk-Token", tok.trim());
            }
            let mut resp = req
                .send(b"{}")
                .map_err(|e| format!("Failed stopping phone recording: {e}"))?;
            let mime = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("audio/mp4")
                .split(';')
                .next()
                .unwrap_or("audio/mp4")
                .trim()
                .to_string();
            let format = match mime.as_str() {
                "audio/wav" | "audio/x-wav" => "wav",
                "audio/mpeg" | "audio/mp3" => "mp3",
                "audio/ogg" => "ogg",
                "audio/webm" => "webm",
                _ => "m4a",
            }
            .to_string();
            let bytes = resp
                .body_mut()
                .with_config()
                .limit(MAX_AUDIO_BYTES)
                .read_to_vec()
                .map_err(|e| format!("Failed reading phone audio: {e}"))?;
            if bytes.is_empty() {
                return Err("Phone recording was empty.".into());
            }
            Ok(RecordedAudio {
                bytes,
                format,
                mime,
                duration_secs,
            })
        }
    }
}

/// Build the multilingual code-switching transcription prompt.
pub fn build_transcription_prompt(cfg: &VoiceConfig) -> String {
    let lang = cfg.effective_language();
    let lang_line = match lang.as_str() {
        "auto" => "Transcribe the speech accurately in its original language(s). If Arabic and English are mixed, keep English words, technical terms, filenames, and code identifiers in Latin script and Arabic in natural Arabic script.",
        "en" => "Transcribe the English speech accurately, keeping technical terms, filenames, and code identifiers exact.",
        "ar-EG" | "ar" => "Transcribe the Egyptian Arabic speech accurately. Keep any English words, technical terms, filenames, and code identifiers in Latin script.",
        other => {
            return build_prompt_with_custom_lang(other, cfg.vocabulary.as_deref());
        }
    };
    finish_prompt(lang_line, cfg.vocabulary.as_deref())
}

fn build_prompt_with_custom_lang(lang: &str, vocabulary: Option<&str>) -> String {
    let line = format!(
        "Transcribe the speech accurately (language hint: {lang}). Keep technical terms, filenames, and code identifiers exact."
    );
    finish_prompt(&line, vocabulary)
}

fn finish_prompt(lang_line: &str, vocabulary: Option<&str>) -> String {
    let mut prompt = format!(
        "{lang_line}\n\
         Rules:\n\
         - Write numbers as digits and use clean natural punctuation.\n\
         - Output ONLY the exact spoken words. No preamble, no quotes, no commentary, no timestamps.\n\
         - If the audio is silent, noise-only, or contains no intelligible speech, output an empty string."
    );
    if let Some(vocab) = vocabulary.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push_str(&format!(
            "\n- Spelling hints only (do NOT invent or include these unless actually spoken): {vocab}"
        ));
    }
    prompt
}

/// Clean transcript text and apply a silence / invented-speech guard.
pub fn sanitize_transcript(raw: &str, duration_secs: f32) -> Result<String, String> {
    let trimmed = raw
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim()
        .replace(['\r', '\n'], " ");
    let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return Err("No speech detected.".into());
    }
    // Invented-speech guard: fast natural speech is ~3-4 words/sec; cap at 1 + 6 words/sec.
    if duration_secs >= 0.5 {
        let words = collapsed.split_whitespace().count();
        let max_words = 1 + (duration_secs * 6.0).ceil() as usize;
        if words > max_words && words > 12 {
            return Err("Transcript looked like hallucinated noise — discarded.".into());
        }
    }
    Ok(collapsed)
}

/// Transcribe `RecordedAudio` using the configured Gemini provider (`openrouter` or `gemini`).
pub fn transcribe_audio(audio: &RecordedAudio, cfg: &VoiceConfig) -> Result<String, String> {
    let (api_key, _) = cfg.resolved_api_key().ok_or_else(|| {
        if cfg.effective_provider() == "gemini" {
            "Set $GEMINI_API_KEY (or configure Voice API key in Alt+, -> Voice).".to_string()
        } else {
            "Set $OPENROUTER_API_KEY (or configure Voice API key in Alt+, -> Voice).".to_string()
        }
    })?;
    let prompt = build_transcription_prompt(cfg);
    let model = cfg.effective_model();
    let raw = if cfg.effective_provider() == "gemini" {
        let url = format!("{GEMINI_API_BASE}/{model}:generateContent");
        transcribe_gemini_endpoint(&url, &api_key, &prompt, audio)?
    } else {
        transcribe_openrouter_endpoint(OPENROUTER_CHAT_URL, &api_key, &model, &prompt, audio)?
    };
    sanitize_transcript(&raw, audio.duration_secs)
}

fn transcribe_openrouter_endpoint(
    endpoint: &str,
    api_key: &str,
    model: &str,
    prompt: &str,
    audio: &RecordedAudio,
) -> Result<String, String> {
    let b64 = base64_encode(&audio.bytes);
    let body = serde_json::json!({
        "model": model,
        "temperature": 0.0,
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": prompt },
                {
                    "type": "input_audio",
                    "input_audio": {
                        "data": b64,
                        "format": audio.format,
                    }
                }
            ]
        }]
    });
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(45)))
            .build(),
    );
    let mut resp = agent
        .post(endpoint)
        .header("Authorization", &format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .header("X-Title", "Agent Desk")
        .send(body.to_string().as_bytes())
        .map_err(|e| format!("OpenRouter transcription failed: {e}"))?;
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Failed reading OpenRouter response: {e}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("Invalid OpenRouter JSON: {e}"))?;
    let content = json
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    Ok(content.to_string())
}

fn transcribe_gemini_endpoint(
    endpoint: &str,
    api_key: &str,
    prompt: &str,
    audio: &RecordedAudio,
) -> Result<String, String> {
    let b64 = base64_encode(&audio.bytes);
    let body = serde_json::json!({
        "contents": [{
            "parts": [
                { "text": prompt },
                {
                    "inline_data": {
                        "mime_type": audio.mime,
                        "data": b64,
                    }
                }
            ]
        }],
        "generationConfig": {
            "temperature": 0.0
        }
    });
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(45)))
            .build(),
    );
    let mut resp = agent
        .post(endpoint)
        .header("x-goog-api-key", api_key)
        .header("Content-Type", "application/json")
        .send(body.to_string().as_bytes())
        .map_err(|e| format!("Gemini transcription failed: {e}"))?;
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Failed reading Gemini response: {e}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("Invalid Gemini JSON: {e}"))?;
    let content = json
        .pointer("/candidates/0/content/parts/0/text")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    Ok(content.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn builds_code_switching_prompt_and_guards_invented_speech() {
        let cfg = VoiceConfig {
            vocabulary: Some("Desk, Tailscale, tmux".into()),
            ..Default::default()
        };
        let prompt = build_transcription_prompt(&cfg);
        assert!(prompt.contains("Latin script"));
        assert!(prompt.contains("Spelling hints only"));
        assert!(prompt.contains("Desk, Tailscale, tmux"));

        assert_eq!(
            sanitize_transcript("  \"افتح ملف config.rs على Tailscale\" \n", 3.0).unwrap(),
            "افتح ملف config.rs على Tailscale"
        );
        assert!(sanitize_transcript("   \n ", 2.0).is_err());
        // 1-second clip with 20 hallucinated words is rejected.
        let hallucinated = "one ".repeat(20);
        assert!(sanitize_transcript(&hallucinated, 1.0).is_err());
    }

    #[test]
    fn transcribes_via_openrouter_and_gemini_endpoints() {
        let audio = RecordedAudio {
            bytes: vec![0x52, 0x49, 0x46, 0x46, 1, 2, 3, 4],
            format: "wav".into(),
            mime: "audio/wav".into(),
            duration_secs: 2.0,
        };

        // 1) OpenRouter response shape
        let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
        let p1 = l1.local_addr().unwrap().port();
        let t1 = std::thread::spawn(move || {
            let (mut s, _) = l1.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let body = r#"{"choices":[{"message":{"content":"fix the bug in voice.rs"}}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).unwrap();
        });
        let out1 = transcribe_openrouter_endpoint(
            &format!("http://127.0.0.1:{p1}"),
            "sk-or-test",
            "google/gemini-2.5-flash-lite",
            "Transcribe",
            &audio,
        )
        .unwrap();
        t1.join().unwrap();
        assert_eq!(out1, "fix the bug in voice.rs");

        // 2) Direct Gemini response shape
        let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let p2 = l2.local_addr().unwrap().port();
        let t2 = std::thread::spawn(move || {
            let (mut s, _) = l2.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let body = r#"{"candidates":[{"content":{"parts":[{"text":"شغل التست على main"}]}}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).unwrap();
        });
        let out2 = transcribe_gemini_endpoint(
            &format!("http://127.0.0.1:{p2}"),
            "AIza-test",
            "Transcribe",
            &audio,
        )
        .unwrap();
        t2.join().unwrap();
        assert_eq!(out2, "شغل التست على main");
    }
}
