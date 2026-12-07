use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, bounded};

const SAMPLE_RATE: u32 = 44_100;
const DEBOUNCE: Duration = Duration::from_millis(1500);
// Pad short chimes with silent lead-in and tail so suspended audio sinks (especially WSLg's
// `module-rdp-sink`, which wakes from SUSPENDED over RDP on first packet) stabilize their clock
// and buffer before sample 1 of the tone plays and drain cleanly without clipping the tail.
const LEAD_IN_SECS: f64 = 0.28;
const TAIL_SECS: f64 = 0.28;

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
        let _ = thread::Builder::new().name("desk-sound".into()).spawn(move || {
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
                        let Some((ref done_path, ref wait_path)) = paths else {
                            continue;
                        };
                        let now = Instant::now();
                        let (path, last) = match kind {
                            BellKind::Done => (done_path, &mut last_done),
                            BellKind::Waiting => (wait_path, &mut last_wait),
                        };
                        if !force && last.is_some_and(|t| now.duration_since(t) < DEBOUNCE) {
                            continue;
                        }
                        *last = Some(now);
                        play_wav(path);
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

fn prepare_wav_files(volume: f64) -> Option<(PathBuf, PathBuf)> {
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let vol_tag = (volume * 100.0).round() as u32;
    let done = dir.join(format!("agent-desk-sonar-done-v{vol_tag}.wav"));
    let wait = dir.join(format!("agent-desk-sonar-waiting-v{vol_tag}.wav"));
    write_wav_atomic(&done, &synthesize_wav(BellKind::Done, volume)).ok()?;
    write_wav_atomic(&wait, &synthesize_wav(BellKind::Waiting, volume)).ok()?;
    Some((done, wait))
}

fn play_wav(path: &Path) {
    #[cfg(target_os = "macos")]
    let candidates: &[(&str, &[&str])] = &[("afplay", &[])];
    #[cfg(not(target_os = "macos"))]
    let candidates: &[(&str, &[&str])] = &[
        // Use a generous buffer (250ms) so virtual/RDP sinks (WSLg `module-rdp-sink`) never
        // underrun or jitter mid-chime; fall back to default paplay/pw-play/aplay if unsupported.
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
    let vol = volume.clamp(0.0, 2.0);
    let samples = match kind {
        BellKind::Done => {
            let total = LEAD_IN_SECS + 0.34 + TAIL_SECS;
            let mut buf = vec![0.0f64; (total * SAMPLE_RATE as f64) as usize];
            add_sonar_note(&mut buf, LEAD_IN_SECS + 0.00, 659.25, 0.14, 0.17 * vol, 14.0);
            add_sonar_note(&mut buf, LEAD_IN_SECS + 0.08, 987.77, 0.22, 0.16 * vol, 11.0);
            buf
        }
        BellKind::Waiting => {
            let total = LEAD_IN_SECS + 0.42 + TAIL_SECS;
            let mut buf = vec![0.0f64; (total * SAMPLE_RATE as f64) as usize];
            add_sonar_note(&mut buf, LEAD_IN_SECS + 0.00, 783.99, 0.14, 0.17 * vol, 16.0);
            add_sonar_note(&mut buf, LEAD_IN_SECS + 0.14, 783.99, 0.20, 0.18 * vol, 12.0);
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
            assert!(max_sample < 12_000, "sonar wav should stay gentle/minor at volume 1.0");
            // Verify silent lead-in padding exists so waking sinks don't clip sample 1.
            let lead_in_bytes = ((LEAD_IN_SECS * SAMPLE_RATE as f64) as usize) * 4;
            assert!(
                wav[44..44 + lead_in_bytes.saturating_sub(16)]
                    .iter()
                    .all(|&b| b == 0),
                "sonar wav should begin with digital silence lead-in"
            );
        }
        assert_eq!(BellKind::merge(Some(BellKind::Done), Some(BellKind::Waiting)), Some(BellKind::Waiting));
        assert_eq!(BellKind::merge(Some(BellKind::Waiting), Some(BellKind::Done)), Some(BellKind::Waiting));
        assert_eq!(BellKind::merge(None, Some(BellKind::Done)), Some(BellKind::Done));
    }
}
