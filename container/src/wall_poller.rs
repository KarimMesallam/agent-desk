use std::collections::HashMap;
use std::thread;
use std::time::{Duration, Instant};

use ansi_to_tui::IntoText as _;
use crossbeam_channel::{Receiver, Sender};
use ratatui::text::Text;

use crate::tmux::TmuxClient;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WallTarget {
    pub stream_id: String,
    pub pane_target: String,
    pub fast: bool,
}

#[derive(Debug, Clone, Default)]
pub struct WallPlan {
    pub active: bool,
    pub targets: Vec<WallTarget>,
}

#[derive(Debug, Clone)]
pub struct WallUpdate {
    pub stream_id: String,
    pub text: Text<'static>,
}

/// Adaptive batched Wall poller:
/// - 0% CPU when Wall is inactive.
/// - Captures ONLY visible tiles in ONE single tmux invocation (~5.7 ms for 9 panes).
/// - Working/Needs-You tiles poll at 250 ms; Idle tiles poll at 1500 ms.
/// - FNV-1a byte-hash diffing skips ANSI parsing & UI redraws when pane content is unchanged.
pub fn spawn_wall_poller(
    tmux: TmuxClient,
    plan_rx: Receiver<WallPlan>,
    update_tx: Sender<Vec<WallUpdate>>,
) {
    let _ = thread::Builder::new()
        .name("wall-poller".into())
        .spawn(move || {
            let mut plan = WallPlan::default();
            let mut hashes: HashMap<String, u64> = HashMap::new();
            let mut last_polled: HashMap<String, Instant> = HashMap::new();

            let apply_plan =
                |cur: &mut WallPlan, next: WallPlan, polled: &mut HashMap<String, Instant>| {
                    let prev_ids: Vec<String> =
                        cur.targets.iter().map(|t| t.stream_id.clone()).collect();
                    *cur = next;
                    // Retain poll timestamps only for targets that remained continuously visible,
                    // so newly hovered skim previews or newly paged Wall tiles capture immediately.
                    polled.retain(|k, _| {
                        prev_ids.iter().any(|p| p == k)
                            && cur.targets.iter().any(|t| &t.stream_id == k)
                    });
                };

            loop {
                if !plan.active || plan.targets.is_empty() {
                    match plan_rx.recv() {
                        Ok(next) => {
                            apply_plan(&mut plan, next, &mut last_polled);
                        }
                        Err(_) => break,
                    }
                    continue;
                }

                // Drain any newer plan updates without blocking.
                while let Ok(next) = plan_rx.try_recv() {
                    apply_plan(&mut plan, next, &mut last_polled);
                }
                if !plan.active || plan.targets.is_empty() {
                    continue;
                }

                let now = Instant::now();
                let mut due: Vec<(String, String)> = Vec::new();
                for t in &plan.targets {
                    let interval = if t.fast {
                        Duration::from_millis(250)
                    } else {
                        Duration::from_millis(1500)
                    };
                    let stale = last_polled
                        .get(&t.stream_id)
                        .is_none_or(|prev| now.duration_since(*prev) >= interval);
                    if stale {
                        due.push((t.stream_id.clone(), t.pane_target.clone()));
                    }
                }

                if !due.is_empty() {
                    let captured = tmux.capture_panes_ansi(&due);
                    let mut updates = Vec::new();
                    for (stream_id, raw) in captured {
                        last_polled.insert(stream_id.clone(), now);
                        let h = fnv1a_64(raw.as_bytes());
                        if hashes.get(&stream_id).copied() == Some(h) {
                            continue;
                        }
                        hashes.insert(stream_id.clone(), h);
                        let parsed = parse_ansi_safe(&raw);
                        updates.push(WallUpdate {
                            stream_id,
                            text: parsed,
                        });
                    }
                    if !updates.is_empty() && update_tx.send(updates).is_err() {
                        break;
                    }
                }

                // Wait up to 250 ms or wake immediately if the visible plan changes.
                match plan_rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(next) => {
                        apply_plan(&mut plan, next, &mut last_polled);
                        // Brief 45 ms coalesce debounce so holding ↓ across 10+ streams in Rail
                        // skips intermediate tmux capture-pane spawns and captures only where you pause.
                        while let Ok(newer) = plan_rx.recv_timeout(Duration::from_millis(45)) {
                            apply_plan(&mut plan, newer, &mut last_polled);
                        }
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
}

pub fn parse_ansi_safe(raw: &str) -> Text<'static> {
    raw.as_bytes()
        .into_text()
        .unwrap_or_else(|_| Text::raw(raw.to_string()))
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a_detects_single_byte_changes() {
        assert_ne!(fnv1a_64(b"hello"), fnv1a_64(b"hellp"));
        assert_eq!(fnv1a_64(b"same"), fnv1a_64(b"same"));
    }

    #[test]
    fn parses_real_ansi_colors_into_ratatui_text() {
        let text = parse_ansi_safe("\x1b[38;2;244;183;64mAmber\x1b[0m\nPlain");
        assert_eq!(text.lines.len(), 2);
    }
}
