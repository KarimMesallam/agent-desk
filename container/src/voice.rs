use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::VoiceConfig;
use crate::terminal_guard::base64_encode;

const OPENROUTER_CHAT_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
const GEMINI_API_BASE: &str = "https://generativelanguage.googleapis.com/v1beta/models";
const MAX_AUDIO_BYTES: u64 = 20 * 1024 * 1024;
const MIN_DURATION_SECS: f32 = 0.45;
const MAX_SAVED_SAMPLES: usize = 5;
const MAX_VOCAB_TERMS: usize = 50;
const MAX_STDERR_BYTES: usize = 4096;

#[derive(Debug)]
pub struct ActiveRecording {
    pub started_at: Instant,
    pub max_seconds: u32,
    pub target_stream_id: Option<String>,
    pub target_project: Option<String>,
    pub target_was_shell: bool,
    backend_name: &'static str,
    device_name: String,
    backend: RecordingBackend,
}

#[derive(Debug)]
enum RecordingBackend {
    Local {
        child: Child,
        path: PathBuf,
    },
    WindowsFfmpeg {
        child: Child,
        path: PathBuf,
    },
    #[cfg_attr(test, allow(dead_code))]
    MobileBridge {
        bridge_base: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct AudioHealth {
    pub sample_rate: u32,
    pub audio_duration_secs: f32,
    pub peak_dbfs: f32,
    pub rms_dbfs: f32,
    pub clipped_pct: f32,
    pub silent: bool,
}

#[derive(Debug, Clone)]
pub struct RecordedAudio {
    /// Preprocessed audio bytes sent to the STT model (normalized 16 kHz mono WAV when ffmpeg is available).
    pub bytes: Vec<u8>,
    /// OpenRouter `input_audio.format` (`"wav"`, `"m4a"`, `"mp3"`, `"ogg"`, `"webm"`).
    pub format: String,
    /// MIME type for Gemini `inline_data.mime_type` (`"audio/wav"`, `"audio/mp4"`, ...).
    pub mime: String,
    /// Wall-clock duration measured while recording.
    pub duration_secs: f32,
    /// Unmodified raw bytes captured from the microphone (saved in the diagnostic ring buffer).
    pub raw_bytes: Vec<u8>,
    pub raw_format: String,
    pub backend: String,
    pub device: String,
    pub health: Option<AudioHealth>,
    pub gain_applied_db: f32,
    pub health_flags: Vec<String>,
    pub ffmpeg_stderr: Option<String>,
    pub project: Option<String>,
    pub stream_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TranscriptionOutcome {
    pub text: String,
    pub health_flags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceSampleMeta {
    pub id: String,
    pub created_at: String,
    pub backend: String,
    pub device: String,
    pub project: Option<String>,
    pub stream_id: Option<String>,
    pub raw_file: String,
    pub raw_bytes: usize,
    pub raw_format: String,
    pub sent_format: String,
    pub wall_duration_secs: f32,
    pub audio_duration_secs: Option<f32>,
    pub sample_rate: Option<u32>,
    pub peak_dbfs: Option<f32>,
    pub rms_dbfs: Option<f32>,
    pub clipped_pct: Option<f32>,
    pub gain_applied_db: f32,
    pub health_flags: Vec<String>,
    pub ffmpeg_stderr: Option<String>,
    pub model: String,
    pub latency_ms: u64,
    pub vocab_terms_count: usize,
    pub transcript: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectVocabCache {
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub terms: Vec<String>,
    #[serde(default)]
    pub pinned: Vec<String>,
    #[serde(default)]
    pub excluded: Vec<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

impl ActiveRecording {
    pub fn elapsed_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }
}

/// Base directory for Desk local voice state (`~/.local/state/desk` or `$DESK_STATE_DIR` / `$DESK_HOME`).
pub fn desk_state_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("DESK_STATE_DIR")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit.trim());
    }
    if let Ok(dh) = std::env::var("DESK_HOME")
        && !dh.trim().is_empty()
    {
        return PathBuf::from(dh.trim());
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg.trim()).join("desk");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".local/state/desk")
}

pub fn voice_samples_dir() -> PathBuf {
    desk_state_dir().join("voice-samples")
}

pub fn voice_vocab_dir() -> PathBuf {
    desk_state_dir().join("voice-vocab")
}

fn sanitize_slug(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn project_vocab_path(project: &str) -> PathBuf {
    voice_vocab_dir().join(format!("{}.json", sanitize_slug(project)))
}

/// Start capturing audio from the Termux SSH bridge (over SSH), Windows DirectShow `ffmpeg.exe`
/// (on WSL2, bypassing dead WSLg `RDPSource`), or local PulseAudio/PipeWire/SoX.
pub fn start_recording(
    max_seconds: u32,
    input_device: Option<&str>,
    target_stream_id: Option<String>,
    target_project: Option<String>,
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
            target_project,
            target_was_shell,
            backend_name: "mobile-bridge",
            device_name: "termux-mic".into(),
            backend: RecordingBackend::MobileBridge { bridge_base },
        });
    }

    if let Some((child, path, device_name)) = try_spawn_windows_dshow_recorder(input_device) {
        return Ok(ActiveRecording {
            started_at: Instant::now(),
            max_seconds,
            target_stream_id,
            target_project,
            target_was_shell,
            backend_name: "win-dshow",
            device_name,
            backend: RecordingBackend::WindowsFfmpeg { child, path },
        });
    }

    let (child, path, device_name) = spawn_local_recorder(input_device)?;
    Ok(ActiveRecording {
        started_at: Instant::now(),
        max_seconds,
        target_stream_id,
        target_project,
        target_was_shell,
        backend_name: "local",
        device_name,
        backend: RecordingBackend::Local { child, path },
    })
}

fn is_wsl() -> bool {
    std::env::var_os("WSL_INTEROP").is_some()
        || std::env::var_os("WSL_DISTRO_NAME").is_some()
        || std::fs::read_to_string("/proc/version")
            .map(|s| s.to_ascii_lowercase().contains("microsoft"))
            .unwrap_or(false)
}

fn find_win_ffmpeg() -> Option<String> {
    if !is_wsl() {
        return None;
    }
    if let Ok(out) = Command::new("which")
        .arg("ffmpeg.exe")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        && out.status.success()
    {
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !p.is_empty() {
            return Some(p);
        }
    }
    const CANDIDATES: &[&str] = &[
        "/mnt/c/Program Files/ffmpeg/bin/ffmpeg.exe",
        "/mnt/c/ffmpeg/bin/ffmpeg.exe",
    ];
    for c in CANDIDATES {
        if Path::new(c).is_file() {
            return Some((*c).to_string());
        }
    }
    None
}

/// Resolve native Windows `%TEMP%` once per process so `ffmpeg.exe` writes to local NTFS
/// instead of streaming live PCM over WSL2's 9p/UNC mount (which can stall under load).
fn windows_temp_dir_pair() -> Option<(String, PathBuf)> {
    static CACHE: OnceLock<Option<(String, PathBuf)>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/C", "echo", "%TEMP%"])
                .stdin(Stdio::null())
                .stderr(Stdio::null());
            if Path::new("/mnt/c").is_dir() {
                cmd.current_dir("/mnt/c");
            }
            let out = cmd.output().ok()?;
            if !out.status.success() {
                return None;
            }
            let win_dir = String::from_utf8_lossy(&out.stdout)
                .trim()
                .trim_end_matches(['\\', '/'])
                .to_string();
            if win_dir.is_empty() || win_dir.contains('%') {
                return None;
            }
            let wsl = Command::new("wslpath")
                .args(["-u", &win_dir])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !wsl.status.success() {
                return None;
            }
            let linux_dir = PathBuf::from(String::from_utf8_lossy(&wsl.stdout).trim());
            if linux_dir.is_dir() {
                Some((win_dir, linux_dir))
            } else {
                None
            }
        })
        .clone()
}

fn parse_dshow_audio_devices(stderr: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in stderr.lines() {
        let trimmed = line.trim();
        if !trimmed.ends_with("(audio)") {
            continue;
        }
        if let Some(first_q) = trimmed.find('"')
            && let Some(rest) = trimmed.get(first_q + 1..)
            && let Some(end_q) = rest.find('"')
        {
            let name = rest[..end_q].trim();
            if !name.is_empty() && !out.iter().any(|x| x == name) {
                out.push(name.to_string());
            }
        }
    }
    out
}

fn pick_auto_win_device(devices: &[String]) -> Option<String> {
    if devices.is_empty() {
        return None;
    }
    let score = |name: &str| -> i32 {
        let low = name.to_ascii_lowercase();
        let mut s = 0;
        if low.contains("mic") || low.contains("microphone") || low.contains("headset") {
            s += 20;
        }
        if low.contains("broadcast") {
            s += 5;
        }
        if low.contains("cable") || low.contains("virtual") {
            s -= 15;
        }
        if low.starts_with("line ") || low.starts_with("front line") {
            s -= 10;
        }
        s
    };
    devices.iter().max_by_key(|d| score(d)).cloned()
}

/// Discover available microphone / input device names on this host (Windows DirectShow on WSL2,
/// or PulseAudio non-monitor sources on Linux).
pub fn list_input_devices() -> Vec<String> {
    if let Some(exe) = find_win_ffmpeg() {
        let mut cmd = Command::new(&exe);
        cmd.args([
            "-hide_banner",
            "-list_devices",
            "true",
            "-f",
            "dshow",
            "-i",
            "dummy",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null());
        if Path::new("/mnt/c").is_dir() {
            cmd.current_dir("/mnt/c");
        }
        if let Ok(out) = cmd.output() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let devs = parse_dshow_audio_devices(&stderr);
            if !devs.is_empty() {
                return devs;
            }
        }
    }
    if let Ok(out) = Command::new("pactl")
        .args(["list", "short", "sources"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        return stdout
            .lines()
            .filter_map(|l| l.split('\t').nth(1))
            .filter(|name| !name.ends_with(".monitor"))
            .map(str::to_string)
            .collect();
    }
    Vec::new()
}

fn try_spawn_windows_dshow_recorder(
    input_device: Option<&str>,
) -> Option<(Child, PathBuf, String)> {
    let exe = find_win_ffmpeg()?;
    let device = match input_device
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "auto")
    {
        Some(explicit) => explicit.to_string(),
        None => {
            let devs = list_input_devices();
            pick_auto_win_device(&devs)?
        }
    };
    let ts_ms = unix_now_ms();
    let fname = format!("desk-voice-win-{}-{ts_ms}.wav", std::process::id());
    let (win_path, linux_path) = if let Some((win_tmp, linux_tmp)) = windows_temp_dir_pair() {
        (format!("{win_tmp}\\{fname}"), linux_tmp.join(&fname))
    } else {
        let lp = std::env::temp_dir().join(&fname);
        let wsl_out = Command::new("wslpath")
            .args(["-w", &lp.to_string_lossy()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !wsl_out.status.success() {
            return None;
        }
        let wp = String::from_utf8_lossy(&wsl_out.stdout).trim().to_string();
        if wp.is_empty() {
            return None;
        }
        (wp, lp)
    };

    let mut cmd = Command::new(&exe);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "warning",
        "-f",
        "dshow",
        "-audio_buffer_size",
        "50",
        "-rtbufsize",
        "64M",
        "-i",
        &format!("audio={device}"),
        "-ac",
        "1",
        "-ar",
        "16000",
        "-c:a",
        "pcm_s16le",
        "-y",
        &win_path,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    if Path::new("/mnt/c").is_dir() {
        cmd.current_dir("/mnt/c");
    }
    let child = cmd.spawn().ok()?;
    Some((child, linux_path, device))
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
    if let Ok(tok) = crate::desk_api::bridge_token()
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

fn spawn_local_recorder(input_device: Option<&str>) -> Result<(Child, PathBuf, String), String> {
    let ts_ms = unix_now_ms();
    let path = std::env::temp_dir().join(format!("desk-voice-{}-{ts_ms}.wav", std::process::id()));
    let path_str = path.to_string_lossy().into_owned();
    let explicit_dev = input_device
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "auto");

    let mut parecord_args = vec![
        "--file-format=wav".into(),
        "--rate=16000".into(),
        "--channels=1".into(),
    ];
    if let Some(dev) = explicit_dev {
        parecord_args.push(format!("--device={dev}"));
    }
    parecord_args.push(path_str.clone());

    let candidates: [(&str, Vec<String>); 4] = [
        ("parecord", parecord_args),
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
                "warning".into(),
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

    let dev_label = explicit_dev.unwrap_or("default").to_string();
    for (exe, args) in &candidates {
        if let Ok(child) = Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
        {
            return Ok((child, path, format!("{exe}:{dev_label}")));
        }
    }

    Err("No microphone recorder found (install pulseaudio-utils / parecord, pipewire, ffmpeg, or sox).".into())
}

/// Abort an in-progress recording and discard any temporary audio file.
pub fn cancel_recording(rec: ActiveRecording) {
    match rec.backend {
        RecordingBackend::Local { mut child, path }
        | RecordingBackend::WindowsFfmpeg { mut child, path } => {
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
                    if let Ok(tok) = crate::desk_api::bridge_token()
                        && !tok.trim().is_empty()
                    {
                        req = req.header("X-Desk-Token", tok.trim());
                    }
                    let _ = req.send(b"{}");
                });
        }
    }
}

fn locate_wav_fmt_and_data(bytes: &[u8]) -> Option<(u16, u32, u16, usize, usize)> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut channels = 1u16;
    let mut sample_rate = 16_000u32;
    let mut bits_per_sample = 16u16;
    let mut data_range: Option<(usize, usize)> = None;
    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        let end = pos.saturating_add(chunk_len).min(bytes.len());
        if chunk_id == b"fmt " && end - pos >= 16 {
            channels = u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]).max(1);
            sample_rate = u32::from_le_bytes([
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ])
            .max(1);
            bits_per_sample = u16::from_le_bytes([bytes[pos + 14], bytes[pos + 15]]);
        } else if chunk_id == b"data" {
            data_range = Some((pos, end));
            break;
        }
        pos = pos.saturating_add(chunk_len + (chunk_len & 1));
    }
    let (data_start, data_end) = data_range?;
    Some((channels, sample_rate, bits_per_sample, data_start, data_end))
}

/// Analyze a 16-bit PCM WAV buffer for duration, peak/RMS dBFS, clipping, and digital silence.
pub fn analyze_pcm_wav(bytes: &[u8]) -> Option<AudioHealth> {
    let (channels, sample_rate, bits_per_sample, start, end) = locate_wav_fmt_and_data(bytes)?;
    if bits_per_sample != 16 {
        return None;
    }
    let pcm = &bytes[start..end];
    if pcm.len() < 32 {
        return Some(AudioHealth {
            sample_rate,
            audio_duration_secs: 0.0,
            peak_dbfs: -96.0,
            rms_dbfs: -96.0,
            clipped_pct: 0.0,
            silent: true,
        });
    }
    let mut peak = 0u16;
    let mut clipped = 0u64;
    let mut sum_sq = 0.0f64;
    let mut sample_count = 0u64;
    for c in pcm.chunks_exact(2) {
        let s = i16::from_le_bytes([c[0], c[1]]);
        let abs = s.unsigned_abs();
        if abs > peak {
            peak = abs;
        }
        if abs >= 32_760 {
            clipped += 1;
        }
        let norm = (s as f64) / 32_768.0;
        sum_sq += norm * norm;
        sample_count += 1;
    }
    let audio_duration_secs = (sample_count as f32) / ((sample_rate as f32) * (channels as f32));
    let peak_dbfs = if peak == 0 {
        -96.0
    } else {
        (20.0 * ((peak as f64) / 32_768.0).log10()).max(-96.0) as f32
    };
    let rms = (sum_sq / (sample_count.max(1) as f64)).sqrt();
    let rms_dbfs = if rms <= 1e-6 {
        -96.0
    } else {
        (20.0 * rms.log10()).max(-96.0) as f32
    };
    let clipped_pct = ((clipped as f64) * 100.0 / (sample_count.max(1) as f64)) as f32;
    Some(AudioHealth {
        sample_rate,
        audio_duration_secs,
        peak_dbfs,
        rms_dbfs,
        clipped_pct,
        silent: peak < 120,
    })
}

/// Detect digital silence in a 16-bit PCM WAV file so silent mics never get sent to Gemini.
#[cfg(test)]
pub fn is_pcm_wav_silent(bytes: &[u8]) -> bool {
    analyze_pcm_wav(bytes).is_some_and(|h| h.silent)
}

/// Apply clean linear gain boost when audio is quiet (`-50 < peak_dbfs < -12`), targeting `-3 dBFS`
/// with a strict `+18 dB` cap so background room noise never gets over-amplified.
pub fn normalize_quiet_pcm_wav(bytes: &mut [u8], health: &AudioHealth) -> f32 {
    if health.silent || health.peak_dbfs >= -12.0 || health.peak_dbfs <= -50.0 {
        return 0.0;
    }
    let Some((_, _, bits, start, end)) = locate_wav_fmt_and_data(bytes) else {
        return 0.0;
    };
    if bits != 16 {
        return 0.0;
    }
    let gain_db = (-3.0 - health.peak_dbfs).clamp(0.0, 18.0);
    if gain_db < 1.5 {
        return 0.0;
    }
    let factor = 10.0f32.powf(gain_db / 20.0);
    for chunk in bytes[start..end].chunks_exact_mut(2) {
        let s = i16::from_le_bytes([chunk[0], chunk[1]]) as f32;
        let boosted = (s * factor).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        let le = boosted.to_le_bytes();
        chunk[0] = le[0];
        chunk[1] = le[1];
    }
    gain_db
}

pub fn compute_health_flags(
    wall_secs: f32,
    health: Option<&AudioHealth>,
    ffmpeg_stderr: Option<&str>,
) -> Vec<String> {
    let mut flags = Vec::new();
    if let Some(h) = health {
        if h.silent {
            flags.push("SILENT".into());
        } else {
            if wall_secs >= 2.0
                && h.audio_duration_secs > 0.0
                && h.audio_duration_secs < wall_secs * 0.72
            {
                flags.push("DROPPED_FRAMES".into());
            }
            if h.clipped_pct > 0.5 {
                flags.push("CLIPPING".into());
            }
            if h.peak_dbfs < -24.0 {
                flags.push("TOO_QUIET".into());
            }
        }
    }
    if ffmpeg_stderr.is_some_and(|s| !s.trim().is_empty()) {
        flags.push("FFMPEG_WARN".into());
    }
    if flags.is_empty() {
        flags.push("OK".into());
    }
    flags
}

/// Decode + apply gentle 80 Hz high-pass filter into clean 16 kHz mono PCM WAV via host `ffmpeg`.
/// Returns `None` gracefully if `ffmpeg` is unavailable or fails.
fn transcode_to_clean_wav(raw: &[u8], raw_ext: &str) -> Option<Vec<u8>> {
    let ts_ms = unix_now_ms();
    let pid = std::process::id();
    let in_path = std::env::temp_dir().join(format!("desk-voice-in-{pid}-{ts_ms}.{raw_ext}"));
    let out_path = std::env::temp_dir().join(format!("desk-voice-out-{pid}-{ts_ms}.wav"));
    std::fs::write(&in_path, raw).ok()?;
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            &in_path.to_string_lossy(),
            "-af",
            "highpass=f=80",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-c:a",
            "pcm_s16le",
            "-y",
            &out_path.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok();
    let _ = std::fs::remove_file(&in_path);
    let ok = status.is_some_and(|s| s.success());
    let wav = if ok {
        std::fs::read(&out_path).ok()
    } else {
        None
    };
    let _ = std::fs::remove_file(&out_path);
    wav.filter(|b| b.len() > 44)
}

fn read_child_stderr_bounded(child: &mut Child) -> Option<String> {
    let stderr = child.stderr.take()?;
    let mut buf = Vec::new();
    let _ = stderr.take(MAX_STDERR_BYTES as u64).read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let filtered: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with("size=")
                && !l.contains("Exiting normally")
                && !l.contains("Last message repeated")
        })
        .collect();
    if filtered.is_empty() {
        None
    } else {
        Some(filtered.join(" | "))
    }
}

#[allow(clippy::too_many_arguments)]
fn build_recorded_audio(
    raw_bytes: Vec<u8>,
    raw_format: String,
    raw_mime: String,
    wall_secs: f32,
    backend: String,
    device: String,
    ffmpeg_stderr: Option<String>,
    project: Option<String>,
    stream_id: Option<String>,
) -> Result<RecordedAudio, String> {
    // Prefer host ffmpeg high-pass + uniform 16kHz PCM WAV (improves mobile AAC consistency and
    // enables identical audio-health analysis across both desktop and phone).
    let (mut send_bytes, send_format, send_mime) =
        if let Some(clean_wav) = transcode_to_clean_wav(&raw_bytes, &raw_format) {
            (clean_wav, "wav".to_string(), "audio/wav".to_string())
        } else {
            (raw_bytes.clone(), raw_format.clone(), raw_mime)
        };

    let health = analyze_pcm_wav(&send_bytes);
    let gain_applied_db = match &health {
        Some(h) if !h.silent => normalize_quiet_pcm_wav(&mut send_bytes, h),
        _ => 0.0,
    };
    let health_flags = compute_health_flags(wall_secs, health.as_ref(), ffmpeg_stderr.as_deref());

    let audio = RecordedAudio {
        bytes: send_bytes,
        format: send_format,
        mime: send_mime,
        duration_secs: wall_secs,
        raw_bytes,
        raw_format,
        backend,
        device,
        health: health.clone(),
        gain_applied_db,
        health_flags,
        ffmpeg_stderr,
        project,
        stream_id,
    };

    if health.as_ref().is_some_and(|h| h.silent) {
        let err = "Microphone captured silence — check your mic (or run `desk voice samples`)."
            .to_string();
        if crate::config::with_config(|cfg| cfg.voice.enabled_option("save_samples")) {
            let _ = save_voice_sample(&audio, "none", 0, 0, None, Some(&err));
        }
        return Err(err);
    }

    Ok(audio)
}

/// Stop an in-progress recording cleanly, returning preprocessed audio + raw clip metadata.
pub fn finish_recording(rec: ActiveRecording) -> Result<RecordedAudio, String> {
    let duration_secs = rec.started_at.elapsed().as_secs_f32();
    if duration_secs < MIN_DURATION_SECS {
        cancel_recording(rec);
        return Err("Recording too short (< 0.5s) — discarded.".into());
    }

    let backend_label = rec.backend_name.to_string();
    let device_label = rec.device_name;
    let project = rec.target_project;
    let stream_id = rec.target_stream_id;

    match rec.backend {
        RecordingBackend::WindowsFfmpeg { mut child, path } => {
            use std::io::Write;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(b"q\n");
                let _ = stdin.flush();
            }
            let deadline = Instant::now() + Duration::from_millis(2500);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(30));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
            let ffmpeg_stderr = read_child_stderr_bounded(&mut child);
            let bytes = std::fs::read(&path)
                .map_err(|e| format!("Could not read Windows recording: {e}"))?;
            let _ = std::fs::remove_file(&path);
            if bytes.len() <= 44 {
                return Err("Recorded audio is empty — pick your mic in Alt+, → Voice.".into());
            }
            if bytes.len() as u64 > MAX_AUDIO_BYTES {
                return Err("Recording exceeded 20 MB limit.".into());
            }
            build_recorded_audio(
                bytes,
                "wav".into(),
                "audio/wav".into(),
                duration_secs,
                backend_label,
                device_label,
                ffmpeg_stderr,
                project,
                stream_id,
            )
        }
        RecordingBackend::Local { mut child, path } => {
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

            let ffmpeg_stderr = read_child_stderr_bounded(&mut child);
            let bytes =
                std::fs::read(&path).map_err(|e| format!("Could not read recorded audio: {e}"))?;
            let _ = std::fs::remove_file(&path);
            if bytes.len() <= 44 {
                return Err("Recorded audio is empty — check your microphone.".into());
            }
            if bytes.len() as u64 > MAX_AUDIO_BYTES {
                return Err("Recording exceeded 20 MB limit.".into());
            }
            build_recorded_audio(
                bytes,
                "wav".into(),
                "audio/wav".into(),
                duration_secs,
                backend_label,
                device_label,
                ffmpeg_stderr,
                project,
                stream_id,
            )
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
            if let Ok(tok) = crate::desk_api::bridge_token()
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
            let rate_hdr = resp
                .headers()
                .get("x-voice-sample-rate")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let kbps_hdr = resp
                .headers()
                .get("x-voice-bitrate-kbps")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let device = match (rate_hdr, kbps_hdr) {
                (Some(r), Some(b)) => format!("termux-aac-{r}hz-{b}kbps"),
                _ => "termux-legacy-bridge".to_string(),
            };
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
            build_recorded_audio(
                bytes,
                format,
                mime,
                duration_secs,
                backend_label,
                device,
                None,
                project,
                stream_id,
            )
        }
    }
}

/// Load cached project-specific vocabulary from `~/.local/state/desk/voice-vocab/<project>.json`.
pub fn load_project_vocab(project: &str) -> Option<ProjectVocabCache> {
    let path = project_vocab_path(project);
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Merge active project/stream names + cached project terms + global `cfg.vocabulary`,
/// deduplicated case-insensitively and hard-capped at `MAX_VOCAB_TERMS`.
pub fn resolve_effective_vocabulary(
    cfg: &VoiceConfig,
    project: Option<&str>,
    stream_id: Option<&str>,
) -> (Option<String>, usize) {
    let mut terms: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut excluded: HashSet<String> = HashSet::new();

    let proj_cache = project.and_then(load_project_vocab);
    if let Some(cache) = &proj_cache {
        for ex in &cache.excluded {
            let low = ex.trim().to_ascii_lowercase();
            if !low.is_empty() {
                excluded.insert(low);
            }
        }
    }

    let mut push_term = |raw: &str, allow_excluded: bool| {
        if terms.len() >= MAX_VOCAB_TERMS {
            return;
        }
        let clean = raw.trim().trim_matches(|c| matches!(c, '"' | '\'' | '`'));
        if clean.chars().count() < 2 {
            return;
        }
        let key = clean.to_ascii_lowercase();
        if !allow_excluded && excluded.contains(&key) {
            return;
        }
        if seen.insert(key) {
            terms.push(clean.to_string());
        }
    };

    if let Some(cache) = &proj_cache {
        for t in &cache.pinned {
            push_term(t, true);
        }
    }
    if let Some(p) = project {
        // Prefer properly-cased match from extracted terms (e.g. "AcmeApp" over slug "acmeapp").
        let preferred = proj_cache
            .as_ref()
            .and_then(|c| c.terms.iter().find(|t| t.eq_ignore_ascii_case(p)))
            .map(String::as_str)
            .unwrap_or(p);
        push_term(preferred, true);
    }
    if let Some(sid) = stream_id
        && let Some((_, name)) = sid.split_once('/')
    {
        push_term(name, true);
    }
    if let Some(cache) = &proj_cache {
        for t in &cache.terms {
            push_term(t, false);
        }
    }
    if let Some(global) = cfg.vocabulary.as_deref() {
        for piece in global.split([',', ';', '\n']) {
            push_term(piece, true);
        }
    }

    if terms.is_empty() {
        (None, 0)
    } else {
        let count = terms.len();
        (Some(terms.join(", ")), count)
    }
}

/// Build the multilingual code-switching transcription prompt (with optional project/stream vocab).
#[cfg(test)]
pub fn build_transcription_prompt(cfg: &VoiceConfig) -> String {
    build_transcription_prompt_for_context(cfg, None, None).0
}

pub fn build_transcription_prompt_for_context(
    cfg: &VoiceConfig,
    project: Option<&str>,
    stream_id: Option<&str>,
) -> (String, usize) {
    let (vocab, count) = resolve_effective_vocabulary(cfg, project, stream_id);
    let lang = cfg.effective_language();
    let lang_line = match lang.as_str() {
        "auto" => {
            "Transcribe the audio strictly verbatim in the exact language(s) spoken. Never translate any word in either direction: write every spoken English word, technical term, filename, and code identifier in Latin letters, and every spoken Arabic word in Arabic letters—even when a single Arabic word appears inside an English sentence or an English word appears inside an Arabic sentence."
        }
        "en" => {
            "Transcribe the English speech strictly verbatim, keeping technical terms, filenames, and code identifiers exact. Never paraphrase or translate."
        }
        "ar-EG" | "ar" => {
            "Transcribe the Egyptian Arabic speech strictly verbatim. Keep the speaker's exact colloquial/Egyptian words as spoken—do NOT convert them into Modern Standard Arabic (MSA) or replace them with synonyms. Keep any spoken English words, technical terms, filenames, and code identifiers in Latin letters without translating them."
        }
        other => {
            return (
                build_prompt_with_custom_lang(other, vocab.as_deref()),
                count,
            );
        }
    };
    (finish_prompt(lang_line, vocab.as_deref()), count)
}

fn build_prompt_with_custom_lang(lang: &str, vocabulary: Option<&str>) -> String {
    let line = format!(
        "Transcribe the speech strictly verbatim (language hint: {lang}). Never translate or paraphrase; keep technical terms, filenames, and code identifiers exact."
    );
    finish_prompt(&line, vocabulary)
}

fn finish_prompt(lang_line: &str, vocabulary: Option<&str>) -> String {
    let mut prompt = format!(
        "{lang_line}\n\
         Rules:\n\
         - Strict verbatim transcription: NEVER translate, NEVER paraphrase, and NEVER replace spoken words with synonyms or formal/MSA equivalents.\n\
         - Preserve colloquial/Egyptian Arabic wording exactly as spoken (do not formalize into Modern Standard Arabic).\n\
         - When software, coding, or domain terms are spoken quickly or on a phone mic, transcribe the exact intended technical spelling rather than phonetic misspellings.\n\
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

/// Keep in sync with _voice_reasoning_effort in bin/desk. Gemini 3.7/3.8 Flash
/// require reasoning and reject both "none" and "minimal".
fn voice_reasoning_effort(model: &str) -> Option<&'static str> {
    let name = model.to_ascii_lowercase();
    let name = name.strip_prefix("google/").unwrap_or(&name);
    if name.starts_with("gemini-2.5-flash") {
        Some("none")
    } else if [
        "gemini-3-flash",
        "gemini-3.1-flash",
        "gemini-3.5-flash",
        "gemini-3.6-flash",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
    {
        Some("minimal")
    } else if name.starts_with("gemini-3") || name.starts_with("gemini-4") {
        Some("low")
    } else {
        None
    }
}

/// Save raw clip + diagnostic JSON sidecar in `~/.local/state/desk/voice-samples/` and prune > 5.
pub fn save_voice_sample(
    audio: &RecordedAudio,
    model: &str,
    latency_ms: u64,
    vocab_terms_count: usize,
    transcript: Option<&str>,
    error: Option<&str>,
) -> Option<PathBuf> {
    let dir = voice_samples_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let ts_ms = unix_now_ms();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok()?;
    let id = format!("sample-{ts_ms}-{}", std::process::id());
    let ext = match audio.raw_format.as_str() {
        "wav" | "m4a" | "mp3" | "ogg" | "webm" => audio.raw_format.as_str(),
        _ => "bin",
    };
    let raw_file = format!("{id}.{ext}");
    let raw_path = dir.join(&raw_file);
    crate::persist::write_private(&raw_path, &audio.raw_bytes).ok()?;

    let meta = VoiceSampleMeta {
        id: id.clone(),
        created_at: iso_utc_now(),
        backend: audio.backend.clone(),
        device: audio.device.clone(),
        project: audio.project.clone(),
        stream_id: audio.stream_id.clone(),
        raw_file,
        raw_bytes: audio.raw_bytes.len(),
        raw_format: audio.raw_format.clone(),
        sent_format: audio.format.clone(),
        wall_duration_secs: round2(audio.duration_secs),
        audio_duration_secs: audio.health.as_ref().map(|h| round2(h.audio_duration_secs)),
        sample_rate: audio.health.as_ref().map(|h| h.sample_rate),
        peak_dbfs: audio.health.as_ref().map(|h| round1(h.peak_dbfs)),
        rms_dbfs: audio.health.as_ref().map(|h| round1(h.rms_dbfs)),
        clipped_pct: audio.health.as_ref().map(|h| round2(h.clipped_pct)),
        gain_applied_db: round1(audio.gain_applied_db),
        health_flags: audio.health_flags.clone(),
        ffmpeg_stderr: audio.ffmpeg_stderr.clone(),
        model: model.to_string(),
        latency_ms,
        vocab_terms_count,
        transcript: transcript.map(str::to_string),
        error: error.map(str::to_string),
    };
    let meta_path = dir.join(format!("{id}.json"));
    let tmp_path = dir.join(format!("{id}.json.tmp"));
    let json = serde_json::to_string_pretty(&meta).ok()?;
    crate::persist::write_private(&tmp_path, json.as_bytes()).ok()?;
    std::fs::rename(&tmp_path, &meta_path).ok()?;

    prune_old_samples(&dir, MAX_SAVED_SAMPLES);
    Some(meta_path)
}

fn prune_old_samples(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut metas: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("sample-") && n.ends_with(".json"))
        })
        .collect();
    metas.sort();
    while metas.len() > keep {
        let old = metas.remove(0);
        if let Ok(raw) = std::fs::read_to_string(&old)
            && let Ok(meta) = serde_json::from_str::<VoiceSampleMeta>(&raw)
        {
            let _ = std::fs::remove_file(dir.join(meta.raw_file));
        }
        let _ = std::fs::remove_file(old);
    }
}

/// Transcribe `RecordedAudio` with project vocabulary seeding, saving a diagnostic sample clip.
pub fn transcribe_audio_with_context(
    audio: &RecordedAudio,
    cfg: &VoiceConfig,
) -> Result<TranscriptionOutcome, String> {
    let provider = cfg.effective_provider();
    let model = cfg.effective_model();
    let api_key = if cfg.requires_api_key() {
        match cfg.resolved_api_key() {
            Some((k, _)) => Some(k),
            None => {
                let err = if provider == "gemini" {
                    "Set $GEMINI_API_KEY (or configure Voice API key in Alt+, -> Voice)."
                        .to_string()
                } else {
                    "Set $OPENROUTER_API_KEY (or configure Voice API key in Alt+, -> Voice)."
                        .to_string()
                };
                if cfg.enabled_option("save_samples") {
                    let _ = save_voice_sample(audio, &model, 0, 0, None, Some(&err));
                }
                return Err(err);
            }
        }
    } else {
        cfg.api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let t0 = Instant::now();
    let (raw_res, vocab_count) = if provider == "whisper-local" {
        let (vocab, count) =
            resolve_effective_vocabulary(cfg, audio.project.as_deref(), audio.stream_id.as_deref());
        let endpoint = cfg.effective_whisper_url();
        let lang = cfg.effective_language();
        let res = transcribe_whisper_endpoint(
            &endpoint,
            api_key.as_deref(),
            &model,
            &lang,
            vocab.as_deref().unwrap_or(""),
            audio,
        );
        (res, count)
    } else {
        let (prompt, count) = build_transcription_prompt_for_context(
            cfg,
            audio.project.as_deref(),
            audio.stream_id.as_deref(),
        );
        let key = api_key.as_deref().unwrap_or("");
        let res = if provider == "gemini" {
            let url = format!("{GEMINI_API_BASE}/{model}:generateContent");
            transcribe_gemini_endpoint(&url, key, &model, &prompt, audio)
        } else {
            transcribe_openrouter_endpoint(OPENROUTER_CHAT_URL, key, &model, &prompt, audio)
        };
        (res, count)
    };
    let latency_ms = t0.elapsed().as_millis() as u64;
    let effective_dur = audio
        .health
        .as_ref()
        .map(|h| h.audio_duration_secs.max(audio.duration_secs))
        .unwrap_or(audio.duration_secs);
    match raw_res.and_then(|raw| sanitize_transcript(&raw, effective_dur)) {
        Ok(text) => {
            if cfg.enabled_option("save_samples") {
                let _ =
                    save_voice_sample(audio, &model, latency_ms, vocab_count, Some(&text), None);
            }
            Ok(TranscriptionOutcome {
                text,
                health_flags: audio.health_flags.clone(),
            })
        }
        Err(err) => {
            if cfg.enabled_option("save_samples") {
                let _ = save_voice_sample(audio, &model, latency_ms, vocab_count, None, Some(&err));
            }
            Err(err)
        }
    }
}

/// Fire-and-forget background `desk voice vocab --ensure <project>` refresh (zero dictation lag).
pub fn spawn_ensure_project_vocab(project: &str) {
    let trimmed = project.trim();
    if trimmed.is_empty() {
        return;
    }
    let desk_bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("desk")))
        .filter(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "desk".to_string());
    let _ = Command::new(desk_bin)
        .args(["voice", "vocab", "--ensure", trimmed])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn transcribe_openrouter_endpoint(
    endpoint: &str,
    api_key: &str,
    model: &str,
    prompt: &str,
    audio: &RecordedAudio,
) -> Result<String, String> {
    let b64 = base64_encode(&audio.bytes);
    let mut body = serde_json::json!({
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
    if let Some(effort) = voice_reasoning_effort(model) {
        body["reasoning"] = serde_json::json!({ "effort": effort });
    }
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
    model: &str,
    prompt: &str,
    audio: &RecordedAudio,
) -> Result<String, String> {
    let b64 = base64_encode(&audio.bytes);
    let mut gen_cfg = serde_json::json!({ "temperature": 0.0 });
    if let Some(effort) = voice_reasoning_effort(model) {
        gen_cfg["thinkingConfig"] = match effort {
            "none" => serde_json::json!({ "thinkingBudget": 0 }),
            level => serde_json::json!({ "thinkingLevel": level.to_ascii_uppercase() }),
        };
    }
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
        "generationConfig": gen_cfg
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

fn normalize_whisper_language(language: &str) -> Option<String> {
    let trimmed = language.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return None;
    }
    let mut parts = trimmed.split(['-', '_']);
    let primary = parts.next()?;
    if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    if let Some(region) = parts.next()
        && (region.is_empty()
            || !region.bytes().all(|b| b.is_ascii_alphanumeric())
            || parts.next().is_some())
    {
        return None;
    }
    Some(primary.to_ascii_lowercase())
}

fn transcribe_whisper_endpoint(
    endpoint: &str,
    api_key: Option<&str>,
    model: &str,
    language: &str,
    vocab_prompt: &str,
    audio: &RecordedAudio,
) -> Result<String, String> {
    let boundary = format!("----desk-whisper-{}", unix_now_ms());
    let mut body: Vec<u8> = Vec::with_capacity(audio.bytes.len() + 1024);

    let push_field = |buf: &mut Vec<u8>, name: &str, value: &str| {
        buf.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        buf.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        buf.extend_from_slice(value.as_bytes());
        buf.extend_from_slice(b"\r\n");
    };

    push_field(&mut body, "model", model);
    push_field(&mut body, "response_format", "json");
    if let Some(iso) = normalize_whisper_language(language) {
        push_field(&mut body, "language", &iso);
    }
    let prompt_trimmed = vocab_prompt.trim();
    if !prompt_trimmed.is_empty() {
        push_field(&mut body, "prompt", prompt_trimmed);
    }

    let ext = match audio.format.as_str() {
        "wav" | "m4a" | "mp3" | "ogg" | "webm" => audio.format.as_str(),
        _ => "wav",
    };
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"audio.{ext}\"\r\n\
             Content-Type: {}\r\n\r\n",
            audio.mime
        )
        .as_bytes(),
    );
    body.extend_from_slice(&audio.bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(45)))
            .build(),
    );
    let mut req = agent.post(endpoint).header(
        "Content-Type",
        &format!("multipart/form-data; boundary={boundary}"),
    );
    if let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header("Authorization", &format!("Bearer {key}"));
    }
    let mut resp = req
        .send(body.as_slice())
        .map_err(|e| format!("Local Whisper transcription failed ({endpoint}): {e}"))?;
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Failed reading local Whisper response: {e}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("Invalid local Whisper JSON: {e}"))?;
    let content = ["text", "polished", "raw"]
        .into_iter()
        .find_map(|key| {
            json.get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    Ok(content.to_string())
}

fn unix_now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn iso_utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    // Howard Hinnant's days-to-civil (UTC).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f32) -> f32 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn make_pcm_wav(samples: &[i16], rate: u32) -> Vec<u8> {
        let data_bytes = (samples.len() * 2) as u32;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for &s in samples {
            wav.extend_from_slice(&s.to_le_bytes());
        }
        wav
    }

    #[test]
    fn builds_code_switching_prompt_and_guards_invented_speech() {
        let cfg = VoiceConfig {
            vocabulary: Some("Desk, Tailscale, tmux".into()),
            ..Default::default()
        };
        let prompt = build_transcription_prompt(&cfg);
        assert!(prompt.contains("Latin letters"));
        assert!(prompt.contains("NEVER translate"));
        assert!(prompt.contains("Modern Standard Arabic"));
        assert!(prompt.contains("Spelling hints only"));
        assert!(prompt.contains("Desk, Tailscale, tmux"));

        assert_eq!(
            sanitize_transcript("  \"افتح ملف config.rs على Tailscale\" \n", 3.0).unwrap(),
            "افتح ملف config.rs على Tailscale"
        );
        assert!(sanitize_transcript("   \n ", 2.0).is_err());
        let hallucinated = "one ".repeat(20);
        assert!(sanitize_transcript(&hallucinated, 1.0).is_err());

        let dshow = r#"
[dshow @ 0001] "OBS Virtual Camera" (video)
[dshow @ 0001] "CABLE Output (VB-Audio Virtual Cable)" (audio)
[dshow @ 0001] "Mic/Inst (Samson G-Track Pro)" (audio)
[dshow @ 0001] "Front Line (Realtek USB Audio)" (audio)
"#;
        let devs = parse_dshow_audio_devices(dshow);
        assert_eq!(devs.len(), 3);
        assert_eq!(
            pick_auto_win_device(&devs).as_deref(),
            Some("Mic/Inst (Samson G-Track Pro)")
        );

        let silent_wav = make_pcm_wav(&[0i16; 32], 16_000);
        assert!(is_pcm_wav_silent(&silent_wav));
        let mut audible_samples = vec![0i16; 16_000];
        for (idx, s) in audible_samples.iter_mut().enumerate() {
            *s = if idx % 2 == 0 { 1200 } else { -1200 };
        }
        let mut quiet_wav = make_pcm_wav(&audible_samples, 16_000);
        assert!(!is_pcm_wav_silent(&quiet_wav));
        let health = analyze_pcm_wav(&quiet_wav).expect("valid wav health");
        assert!((health.audio_duration_secs - 1.0).abs() < 0.02);
        assert!(health.peak_dbfs < -24.0);
        let flags = compute_health_flags(3.0, Some(&health), None);
        assert!(flags.contains(&"DROPPED_FRAMES".to_string()));
        assert!(flags.contains(&"TOO_QUIET".to_string()));

        // Quiet audio gets gently lifted toward -3 dBFS (capped at +18 dB).
        let gain = normalize_quiet_pcm_wav(&mut quiet_wav, &health);
        assert!(gain > 10.0 && gain <= 18.0);
        let boosted = analyze_pcm_wav(&quiet_wav).unwrap();
        assert!(boosted.peak_dbfs > health.peak_dbfs + 10.0);
    }

    #[test]
    fn merges_project_vocab_cache_with_dedup_excludes_and_cap() {
        let dir =
            std::env::temp_dir().join(format!("desk-voice-vocab-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let vocab_dir = dir.join("voice-vocab");
        std::fs::create_dir_all(&vocab_dir).unwrap();
        // SAFETY: unit tests run sequentially or use distinct temp dir via helper; isolate cleanly.
        let prev = std::env::var("DESK_STATE_DIR").ok();
        unsafe {
            std::env::set_var("DESK_STATE_DIR", &dir);
        }

        let mut many_terms: Vec<String> = vec![
            "AcmeApp".into(),
            "Tailscale".into(),
            "noiseword".into(),
            "LiveView".into(),
        ];
        for i in 0..70 {
            many_terms.push(format!("Term{i}"));
        }
        let cache = ProjectVocabCache {
            project: "acmeapp".into(),
            terms: many_terms,
            pinned: vec!["Alice".into(), "AcmeApp".into()],
            excluded: vec!["noiseword".into()],
            updated_at: Some("2026-12-09T23:00:00Z".into()),
        };
        std::fs::write(
            project_vocab_path("acmeapp"),
            serde_json::to_string(&cache).unwrap(),
        )
        .unwrap();

        let cfg = VoiceConfig {
            vocabulary: Some("Tailscale, Ollama".into()),
            ..Default::default()
        };
        let (merged, count) =
            resolve_effective_vocabulary(&cfg, Some("acmeapp"), Some("acmeapp/ledger"));
        let joined = merged.expect("merged vocab");
        assert_eq!(
            count, MAX_VOCAB_TERMS,
            "vocab must be hard-capped at 50 terms"
        );
        assert!(
            joined.contains("AcmeApp"),
            "properly-cased pinned/extracted term wins over slug"
        );
        assert!(joined.contains("ledger"));
        assert!(joined.contains("Alice"));
        assert!(!joined.to_ascii_lowercase().contains("noiseword"));
        // Case-insensitive deduplication: AcmeApp appears only once.
        assert_eq!(
            joined
                .split(", ")
                .filter(|t| t.eq_ignore_ascii_case("acmeapp"))
                .count(),
            1
        );

        // Verify rolling ring buffer keeps at most 5 samples.
        for n in 0..7 {
            let sample_audio = RecordedAudio {
                bytes: vec![1, 2, 3],
                format: "wav".into(),
                mime: "audio/wav".into(),
                duration_secs: 1.5,
                raw_bytes: vec![n as u8; 16],
                raw_format: "m4a".into(),
                backend: "mobile-bridge".into(),
                device: "termux-aac-44100hz-96kbps".into(),
                health: None,
                gain_applied_db: 0.0,
                health_flags: vec!["OK".into()],
                ffmpeg_stderr: None,
                project: Some("acmeapp".into()),
                stream_id: Some("acmeapp/ledger".into()),
            };
            let _ = save_voice_sample(
                &sample_audio,
                "google/gemini-3.8-flash",
                400,
                10,
                Some("ok"),
                None,
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let json_count = std::fs::read_dir(voice_samples_dir())
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
            .count();
        assert_eq!(json_count, MAX_SAVED_SAMPLES);
        use std::os::unix::fs::PermissionsExt;
        for item in std::fs::read_dir(voice_samples_dir()).unwrap().flatten() {
            assert_eq!(item.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
        assert!(!VoiceConfig::default().enabled_option("save_samples"));
        assert!(!VoiceConfig::default().enabled_option("auto_vocab"));

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DESK_STATE_DIR", v),
                None => std::env::remove_var("DESK_STATE_DIR"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn read_full_http_request(s: &mut std::net::TcpStream) -> String {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut expected_total: Option<usize> = None;
        loop {
            let n = s.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
            if expected_total.is_none()
                && let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let hdrs = String::from_utf8_lossy(&raw[..hdr_end]);
                let cl = hdrs
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                expected_total = Some(hdr_end + 4 + cl);
            }
            if let Some(tot) = expected_total
                && raw.len() >= tot
            {
                break;
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    #[test]
    fn voice_effort_respects_each_gemini_preset() {
        for (model, expected) in [
            ("google/gemini-3.8-flash", Some("low")),
            ("google/gemini-3.7-flash", Some("low")),
            ("google/gemini-3.5-flash-lite", Some("minimal")),
            ("google/gemini-2.5-flash-lite", Some("none")),
            ("gemini-3-flash-preview", Some("minimal")),
            ("gemini-2.5-flash", Some("none")),
            ("other/audio", None),
        ] {
            assert_eq!(voice_reasoning_effort(model), expected, "{model}");
        }
    }

    #[test]
    fn transcribes_via_openrouter_and_gemini_endpoints() {
        let audio = RecordedAudio {
            bytes: vec![0x52, 0x49, 0x46, 0x46, 1, 2, 3, 4],
            format: "wav".into(),
            mime: "audio/wav".into(),
            duration_secs: 2.0,
            raw_bytes: vec![0x52, 0x49, 0x46, 0x46, 1, 2, 3, 4],
            raw_format: "wav".into(),
            backend: "local".into(),
            device: "test".into(),
            health: None,
            gain_applied_db: 0.0,
            health_flags: vec!["OK".into()],
            ffmpeg_stderr: None,
            project: None,
            stream_id: None,
        };

        // OpenRouter rejects disabled reasoning on the default Gemini 3.8 Flash.
        let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
        let p1 = l1.local_addr().unwrap().port();
        let t1 = std::thread::spawn(move || {
            let (mut s, _) = l1.accept().unwrap();
            let req = read_full_http_request(&mut s);
            let body = r#"{"choices":[{"message":{"content":"fix the bug in voice.rs"}}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).unwrap();
            req
        });
        let out1 = transcribe_openrouter_endpoint(
            &format!("http://127.0.0.1:{p1}"),
            "sk-or-test",
            &VoiceConfig::default().effective_model(),
            "Transcribe",
            &audio,
        )
        .unwrap();
        let req1 = t1.join().unwrap();
        assert_eq!(out1, "fix the bug in voice.rs");
        let body: serde_json::Value =
            serde_json::from_str(req1.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["model"], "google/gemini-3.8-flash");
        assert_eq!(body["reasoning"]["effort"], "low");

        // 2) Direct Gemini response shape + thinkingBudget: 0
        let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let p2 = l2.local_addr().unwrap().port();
        let t2 = std::thread::spawn(move || {
            let (mut s, _) = l2.accept().unwrap();
            let req = read_full_http_request(&mut s);
            let body = r#"{"candidates":[{"content":{"parts":[{"text":"شغل التست على main"}]}}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).unwrap();
            req
        });
        let out2 = transcribe_gemini_endpoint(
            &format!("http://127.0.0.1:{p2}"),
            "AIza-test",
            "gemini-2.5-flash",
            "Transcribe",
            &audio,
        )
        .unwrap();
        let req2 = t2.join().unwrap();
        assert_eq!(out2, "شغل التست على main");
        assert!(
            req2.contains(r#""thinkingBudget":0"#),
            "Direct Gemini 2.5 Flash must set thinkingBudget: 0: {req2}"
        );

        // 3) Local OpenAI-compatible Whisper multipart endpoint (no API key required)
        let l3 = TcpListener::bind("127.0.0.1:0").unwrap();
        let p3 = l3.local_addr().unwrap().port();
        let t3 = std::thread::spawn(move || {
            let (mut s, _) = l3.accept().unwrap();
            let req = read_full_http_request(&mut s);
            let body = r#"{"text":"open settings and click save"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).unwrap();
            req
        });
        let out3 = transcribe_whisper_endpoint(
            &format!("http://127.0.0.1:{p3}/v1/audio/transcriptions"),
            None,
            "whisper-1",
            "en",
            "Desk, Tailscale",
            &audio,
        )
        .unwrap();
        let req3 = t3.join().unwrap();
        assert_eq!(out3, "open settings and click save");
        assert!(
            req3.contains("multipart/form-data; boundary="),
            "Whisper request must be multipart/form-data: {req3}"
        );
        assert!(
            req3.contains("name=\"file\"; filename=\"audio.wav\""),
            "Whisper request must include audio file field: {req3}"
        );
        assert!(
            req3.contains("name=\"prompt\"\r\n\r\nDesk, Tailscale"),
            "Whisper request must pass vocabulary hints as prompt: {req3}"
        );
        assert!(
            req3.contains("name=\"language\"\r\n\r\nen"),
            "Whisper request must pass ISO language when non-auto: {req3}"
        );

        // 4) End-to-end transcribe_audio_with_context with whisper-local requires no API key
        //    and falls back from null/empty `text` to `polished`.
        let l4 = TcpListener::bind("127.0.0.1:0").unwrap();
        let p4 = l4.local_addr().unwrap().port();
        let t4 = std::thread::spawn(move || {
            let (mut s, _) = l4.accept().unwrap();
            let req = read_full_http_request(&mut s);
            let body = r#"{"text":null,"polished":"click submit now"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).unwrap();
            req
        });
        let cfg_local = VoiceConfig {
            provider: Some("whisper-local".into()),
            whisper_url: Some(format!("http://127.0.0.1:{p4}/v1/audio/transcriptions")),
            ..Default::default()
        };
        assert_eq!(cfg_local.effective_provider(), "whisper-local");
        assert!(!cfg_local.requires_api_key());
        assert_eq!(cfg_local.effective_model(), "whisper-1");
        assert_eq!(cfg_local.resolved_api_key(), None);
        let outcome = transcribe_audio_with_context(&audio, &cfg_local).unwrap();
        let req4 = t4.join().unwrap();
        assert_eq!(outcome.text, "click submit now");
        assert!(!req4.contains("Authorization:"));

        // 5) Whisper ISO language normalization accepts valid ISO/BCP-47 tags (lowercased)
        //    and omits auto, comma-separated, freeform, or malformed hints.
        assert_eq!(normalize_whisper_language("en"), Some("en".into()));
        assert_eq!(normalize_whisper_language("EN-US"), Some("en".into()));
        assert_eq!(normalize_whisper_language("ar_EG"), Some("ar".into()));
        assert_eq!(normalize_whisper_language("auto"), None);
        assert_eq!(normalize_whisper_language("en,ar"), None);
        assert_eq!(normalize_whisper_language("en ar"), None);
        assert_eq!(normalize_whisper_language("Arabic + English"), None);
        assert_eq!(normalize_whisper_language("-en"), None);
    }
}
