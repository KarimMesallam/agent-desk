use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, bounded};

const SAMPLE_RATE: u32 = 44_100;
const DEBOUNCE: Duration = Duration::from_millis(1500);
// On WSL, playback routes directly to native Windows `Media.SoundPlayer` (bypassing WSLg's
// choppy `module-rdp-sink` RDP audio bridge), so only a tiny 30ms lead-in/tail is needed.
// On native Linux PulseAudio/PipeWire, pad slightly more so waking sinks don't clip sample 1.
const WSL_LEAD_IN_SECS: f64 = 0.03;
const WSL_TAIL_SECS: f64 = 0.06;
const LINUX_LEAD_IN_SECS: f64 = 0.14;
const LINUX_TAIL_SECS: f64 = 0.20;

#[derive(Debug, Clone)]
struct PreparedWavs {
    done: PathBuf,
    wait: PathBuf,
    /// When running on WSL2 with Windows interop available, the matching native Windows
    /// (`C:\...\Temp\agent-desk-sonar-*.wav`) paths for glitch-free `Media.SoundPlayer` playback.
    win_paths: Option<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BellKind {
    /// Subtle rising two-note sonar glide (E5 -> B5): an agent finished its turn.
    Done,
    /// Soft double sonar blip (G5 · G5): an agent needs input, approval, or a shell command.
    Waiting,
}

impl BellKind {
    /// Higher-urgency bell wins when coalescing multiple events in one sync batch.
    pub fn merge(current: Option<Self>, next: Option<Self>) -> Option<Self> {
        match (current, next) {
            (Some(Self::Waiting), _) | (_, Some(Self::Waiting)) => Some(Self::Waiting),
            (Some(Self::Done), _) | (_, Some(Self::Done)) => Some(Self::Done),
            (None, None) => None,
        }
    }
}

enum SoundMsg {
    Play { kind: BellKind, force: bool },
    SetVolume(f32),
}

pub struct SoundPlayer {
    tx: Option<Sender<SoundMsg>>,
}

impl SoundPlayer {
    pub fn spawn(volume: f32) -> Self {
        let initial = volume.clamp(0.0, 2.0) as f64;
        let (tx, rx) = bounded::<SoundMsg>(8);
        let _ = thread::Builder::new()
            .name("desk-sound".into())
            .spawn(move || {
                let mut cur_vol = initial;
                let mut paths = if cur_vol > 0.0 {
                    prepare_wav_files(cur_vol)
                } else {
                    None
                };
                let mut last_done: Option<Instant> = None;
                let mut last_wait: Option<Instant> = None;
                while let Ok(msg) = rx.recv() {
                    match msg {
                        SoundMsg::SetVolume(v) => {
                            cur_vol = v.clamp(0.0, 2.0) as f64;
                            paths = if cur_vol > 0.0 {
                                prepare_wav_files(cur_vol)
                            } else {
                                None
                            };
                        }
                        SoundMsg::Play { kind, force } => {
                            let Some(ref prepared) = paths else {
                                continue;
                            };
                            let now = Instant::now();
                            let (path, win_path, last) = match kind {
                                BellKind::Done => (
                                    &prepared.done,
                                    prepared.win_paths.as_ref().map(|(d, _)| d.as_str()),
                                    &mut last_done,
                                ),
                                BellKind::Waiting => (
                                    &prepared.wait,
                                    prepared.win_paths.as_ref().map(|(_, w)| w.as_str()),
                                    &mut last_wait,
                                ),
                            };
                            if !force && last.is_some_and(|t| now.duration_since(t) < DEBOUNCE) {
                                continue;
                            }
                            *last = Some(now);
                            play_bell(kind, cur_vol, force, path, win_path);
                        }
                    }
                }
            });
        Self { tx: Some(tx) }
    }

    pub fn play(&self, kind: BellKind) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(SoundMsg::Play { kind, force: false });
        }
    }

    /// Immediate test playback from Settings (bypasses 1.5s debounce).
    pub fn play_test(&self, kind: BellKind) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(SoundMsg::Play { kind, force: true });
        }
    }

    /// Hot-update synthesized chime volume without restarting `desk-ui`.
    pub fn set_volume(&self, volume: f32) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(SoundMsg::SetVolume(volume));
        }
    }
}

fn write_wav_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

#[cfg(target_os = "linux")]
fn is_wsl() -> bool {
    if std::env::var_os("WSL_INTEROP").is_some() || std::env::var_os("WSL_DISTRO_NAME").is_some() {
        return true;
    }
    std::fs::read_to_string("/proc/version")
        .map(|s| s.to_ascii_lowercase().contains("microsoft"))
        .unwrap_or(false)
}

/// Resolve Windows `%TEMP%` once as `(linux_path, windows_path)` when running under WSL2 with interop.
#[cfg(target_os = "linux")]
fn resolve_wsl_windows_temp() -> Option<&'static (PathBuf, String)> {
    static CACHED: OnceLock<Option<(PathBuf, String)>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            if !is_wsl() {
                return None;
            }
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/C", "echo", "%TEMP%"])
                .stdin(Stdio::null())
                .stderr(Stdio::null());
            // Avoid cmd.exe UNC working-directory warnings when desk-ui starts in a Linux path.
            if Path::new("/mnt/c").is_dir() {
                cmd.current_dir("/mnt/c");
            }
            let out = cmd.output().ok()?;
            if !out.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let win_temp = stdout
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())?
                .to_string();
            if win_temp.contains("%TEMP%") {
                return None;
            }
            let lin = Command::new("wslpath")
                .args(["-u", &win_temp])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !lin.status.success() {
                return None;
            }
            let linux_dir = PathBuf::from(String::from_utf8_lossy(&lin.stdout).trim());
            if !linux_dir.is_dir() {
                return None;
            }
            Some((linux_dir, win_temp))
        })
        .as_ref()
}

#[cfg(not(target_os = "linux"))]
fn resolve_wsl_windows_temp() -> Option<&'static (PathBuf, String)> {
    None
}

fn ps_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn prepare_wav_files(volume: f64) -> Option<PreparedWavs> {
    let vol_tag = (volume * 100.0).round() as u32;
    let done_name = format!("agent-desk-sonar-done-v{vol_tag}.wav");
    let wait_name = format!("agent-desk-sonar-waiting-v{vol_tag}.wav");

    if let Some((win_linux_dir, win_temp)) = resolve_wsl_windows_temp() {
        let done = win_linux_dir.join(&done_name);
        let wait = win_linux_dir.join(&wait_name);
        let done_bytes =
            synthesize_wav_padded(BellKind::Done, volume, WSL_LEAD_IN_SECS, WSL_TAIL_SECS);
        let wait_bytes =
            synthesize_wav_padded(BellKind::Waiting, volume, WSL_LEAD_IN_SECS, WSL_TAIL_SECS);
        if write_wav_atomic(&done, &done_bytes).is_ok()
            && write_wav_atomic(&wait, &wait_bytes).is_ok()
        {
            let sep = if win_temp.ends_with('\\') { "" } else { "\\" };
            let win_done = format!("{win_temp}{sep}{done_name}");
            let win_wait = format!("{win_temp}{sep}{wait_name}");
            return Some(PreparedWavs {
                done,
                wait,
                win_paths: Some((win_done, win_wait)),
            });
        }
    }

    let dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let done = dir.join(&done_name);
    let wait = dir.join(&wait_name);
    write_wav_atomic(&done, &synthesize_wav(BellKind::Done, volume)).ok()?;
    write_wav_atomic(&wait, &synthesize_wav(BellKind::Waiting, volume)).ok()?;
    Some(PreparedWavs {
        done,
        wait,
        win_paths: None,
    })
}

#[cfg(not(test))]
fn try_play_via_mobile_bridge(kind: BellKind, volume: f64) -> bool {
    let bridge = crate::links::mobile_bridge_url();
    let endpoint = format!("{}/bell", bridge.trim_end_matches('/'));
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_millis(900)))
            .build(),
    );
    let kind_str = match kind {
        BellKind::Done => "done",
        BellKind::Waiting => "waiting",
    };
    let mut req = agent
        .post(&endpoint)
        .header("Content-Type", "application/json");
    if let Ok(tok) = crate::desk_api::bridge_token()
        && !tok.trim().is_empty()
    {
        req = req.header("X-Desk-Token", tok.trim());
    }
    let body = serde_json::json!({ "kind": kind_str, "volume": volume }).to_string();
    req.send(body.as_bytes()).is_ok()
}

/// Cross-instance local bell dedupe: atomically claim a 1.5s bell slot via a lockfile +
/// millisecond timestamp so multiple local `desk-ui` windows never double-ring the host speakers.
fn claim_local_bell_slot(dir: &Path, now_ms: u64, window_ms: u64) -> bool {
    let lock_path = dir.join("agent-desk-bell-local.lock");
    let stamp_path = dir.join("agent-desk-bell-local.stamp");

    // Acquire lockfile with stale-lock recovery (> 5s old).
    let mut locked = false;
    for attempt in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(_) => {
                locked = true;
                break;
            }
            Err(_) if attempt == 0 => {
                if let Ok(meta) = std::fs::metadata(&lock_path)
                    && let Ok(modified) = meta.modified()
                    && modified.elapsed().unwrap_or_default() > Duration::from_secs(5)
                {
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                // Another local instance is actively ringing right now -> dedupe!
                return false;
            }
            Err(_) => return false,
        }
    }
    if !locked {
        return false;
    }

    let prev_ms = std::fs::read_to_string(&stamp_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let allow = now_ms.saturating_sub(prev_ms) >= window_ms;
    if allow {
        let _ = std::fs::write(&stamp_path, format!("{now_ms}\n"));
    }
    let _ = std::fs::remove_file(&lock_path);
    allow
}

fn local_bell_state_dir() -> PathBuf {
    std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

fn play_bell(kind: BellKind, volume: f64, force: bool, path: &Path, win_path: Option<&str>) {
    #[cfg(not(test))]
    if crate::links::is_ssh_session() {
        if !try_play_via_mobile_bridge(kind, volume) {
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(b"\x07");
            let _ = out.flush();
        }
        return;
    }
    let _ = (kind, volume);
    if !force {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if !claim_local_bell_slot(&local_bell_state_dir(), now_ms, DEBOUNCE.as_millis() as u64) {
            return;
        }
    }
    play_wav(path, win_path);
}

fn play_wav(path: &Path, win_path: Option<&str>) {
    // On WSL2, play directly through Windows native `Media.SoundPlayer` (WASAPI/WinMM) so audio
    // completely bypasses WSLg's choppy `module-rdp-sink` RDP bridge.
    if let Some(wp) = win_path {
        let cmd = format!(
            "(New-Object Media.SoundPlayer {}).PlaySync()",
            ps_single_quote(wp)
        );
        let ok = Command::new(crate::pty_pool::LivePty::resolve_powershell_exe())
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &cmd,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return;
        }
    }

    #[cfg(target_os = "macos")]
    let candidates: &[(&str, &[&str])] = &[("afplay", &[])];
    #[cfg(not(target_os = "macos"))]
    let candidates: &[(&str, &[&str])] = &[
        ("paplay", &["--latency-msec=250"]),
        ("paplay", &[]),
        ("pw-play", &[]),
        ("aplay", &["-q"]),
    ];

    for (prog, args) in candidates {
        let ok = Command::new(prog)
            .args(*args)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return;
        }
    }
}

/// Synthesize a gentle, click-free 16-bit stereo 44.1 kHz WAV for the Cockpit Sonar cues.
pub fn synthesize_wav(kind: BellKind, volume: f64) -> Vec<u8> {
    synthesize_wav_padded(kind, volume, LINUX_LEAD_IN_SECS, LINUX_TAIL_SECS)
}

fn synthesize_wav_padded(kind: BellKind, volume: f64, lead_in: f64, tail: f64) -> Vec<u8> {
    let vol = volume.clamp(0.0, 2.0);
    let samples = match kind {
        BellKind::Done => {
            let total = lead_in + 0.34 + tail;
            let mut buf = vec![0.0f64; (total * SAMPLE_RATE as f64) as usize];
            add_sonar_note(&mut buf, lead_in + 0.00, 659.25, 0.14, 0.17 * vol, 14.0);
            add_sonar_note(&mut buf, lead_in + 0.08, 987.77, 0.22, 0.16 * vol, 11.0);
            buf
        }
        BellKind::Waiting => {
            let total = lead_in + 0.42 + tail;
            let mut buf = vec![0.0f64; (total * SAMPLE_RATE as f64) as usize];
            add_sonar_note(&mut buf, lead_in + 0.00, 783.99, 0.14, 0.17 * vol, 16.0);
            add_sonar_note(&mut buf, lead_in + 0.14, 783.99, 0.20, 0.18 * vol, 12.0);
            buf
        }
    };
    encode_stereo_wav(&samples)
}

fn add_sonar_note(buf: &mut [f64], start_s: f64, freq: f64, dur_s: f64, amp: f64, decay: f64) {
    let sr = SAMPLE_RATE as f64;
    let offset = (start_s * sr) as usize;
    let n = (dur_s * sr) as usize;
    let att_n = (0.012 * sr).max(1.0) as usize;
    let tail_n = (0.035 * sr).max(1.0) as usize;
    for i in 0..n {
        let idx = offset + i;
        if idx >= buf.len() {
            break;
        }
        let t = i as f64 / sr;
        // Smooth raised-cosine (Hann) attack and release envelopes prevent onset/offset clicks.
        let a_env = if i < att_n {
            0.5 * (1.0 - (PI * i as f64 / att_n as f64).cos())
        } else {
            1.0
        };
        let r_env = if i + tail_n < n {
            1.0
        } else {
            let pos = (i + tail_n - n) as f64 / tail_n as f64;
            0.5 * (1.0 + (PI * pos).cos())
        };
        let fundamental = (2.0 * PI * freq * t).sin() * (-decay * t).exp();
        let overtone = 0.08 * (2.0 * PI * (freq * 2.0) * t).sin() * (-decay * 2.0 * t).exp();
        buf[idx] += amp * a_env * r_env * (fundamental + overtone);
    }
}

fn encode_stereo_wav(samples: &[f64]) -> Vec<u8> {
    let peak = samples.iter().fold(0.0f64, |m, s| m.max(s.abs()));
    let scale = if peak > 0.85 { 0.85 / peak } else { 1.0 };
    let data_bytes = (samples.len() * 4) as u32;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&2u16.to_le_bytes()); // stereo
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(SAMPLE_RATE * 4).to_le_bytes()); // byte rate
    out.extend_from_slice(&4u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        let v = (s * scale * 32_767.0).round().clamp(-32_767.0, 32_767.0) as i16;
        let bytes = v.to_le_bytes();
        out.extend_from_slice(&bytes);
        out.extend_from_slice(&bytes);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesizes_valid_gentle_sonar_wavs() {
        for kind in [BellKind::Done, BellKind::Waiting] {
            let wav = synthesize_wav(kind, 1.0);
            assert!(wav.len() > 44);
            assert_eq!(&wav[0..4], b"RIFF");
            assert_eq!(&wav[8..12], b"WAVE");
            assert_eq!(&wav[36..40], b"data");
            let max_sample = wav[44..]
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
                .max()
                .unwrap_or(0);
            assert!(max_sample > 1000, "sonar wav should be audible");
            assert!(
                max_sample < 12_000,
                "sonar wav should stay gentle/minor at volume 1.0"
            );
            // Verify silent lead-in padding exists so waking sinks don't clip sample 1.
            let lead_in_bytes = ((LINUX_LEAD_IN_SECS * SAMPLE_RATE as f64) as usize) * 4;
            assert!(
                wav[44..44 + lead_in_bytes.saturating_sub(16)]
                    .iter()
                    .all(|&b| b == 0),
                "sonar wav should begin with digital silence lead-in"
            );
        }
        assert_eq!(
            ps_single_quote(r"C:\Users\O'Brien\Temp\bell.wav"),
            r"'C:\Users\O''Brien\Temp\bell.wav'"
        );
        assert_eq!(
            BellKind::merge(Some(BellKind::Done), Some(BellKind::Waiting)),
            Some(BellKind::Waiting)
        );
        assert_eq!(
            BellKind::merge(Some(BellKind::Waiting), Some(BellKind::Done)),
            Some(BellKind::Waiting)
        );
        assert_eq!(
            BellKind::merge(None, Some(BellKind::Done)),
            Some(BellKind::Done)
        );
    }

    #[test]
    fn local_bell_slot_dedupes_within_window_and_allows_after() {
        let dir = std::env::temp_dir().join(format!("desk-bell-dedupe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert!(claim_local_bell_slot(&dir, 10_000, 1500));
        assert!(!claim_local_bell_slot(&dir, 10_500, 1500));
        assert!(!claim_local_bell_slot(&dir, 11_499, 1500));
        assert!(claim_local_bell_slot(&dir, 11_500, 1500));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
