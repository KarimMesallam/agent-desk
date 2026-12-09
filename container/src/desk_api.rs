use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, SystemTime};

use crossbeam_channel::Sender;
use serde::Deserialize;

use crate::actions::desk_bin;
use crate::model::{
    AlarmState, CockpitSnapshot, HeldRequest, ProjectInfo, QueuedDirective, ShellRequest,
    StreamInfo, UsageState, derive_state_label,
};
use crate::tmux::{TmuxClient, TmuxSessionFact, tmux_name};

#[derive(Debug, Clone)]
pub enum SyncEvent {
    Snapshot(CockpitSnapshot),
    /// Fast local wake triggered by `desk-agy-hook` (`ui-wake-*.sock` byte `'2'`).
    /// Full snapshot in standalone mode; merges only `agy` waiting states when Phoenix is connected.
    LocalWake(CockpitSnapshot),
    ProjectsChanged(Vec<ProjectInfo>),
    ShellRequests(Vec<ShellRequest>),
    StreamChanged(StreamInfo),
    StreamGone(String),
    RequestChanged(HeldRequest),
    UsageChanged(UsageState),
    AlarmChanged(AlarmState),
    DirectivesChanged {
        open: usize,
        queued: Option<Vec<QueuedDirective>>,
    },
    TmuxSessions(HashMap<String, TmuxSessionFact>),
    DeskConnected(bool),
    UpdateAvailable(Option<String>),
}

pub fn explicit_desk_url() -> Option<String> {
    std::env::var("DESK_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn desk_url() -> String {
    explicit_desk_url().unwrap_or_else(|| "http://127.0.0.1:4475".to_string())
}

pub fn desk_home() -> PathBuf {
    if let Ok(h) = std::env::var("DESK_HOME")
        && !h.is_empty()
    {
        return PathBuf::from(h);
    }
    home_dir().join(".local").join("state").join("desk")
}

pub fn projects_file() -> PathBuf {
    if std::env::var("DESK_HOME").ok().is_some_and(|s| !s.is_empty()) {
        return desk_home().join("projects.json");
    }
    home_dir().join(".config").join("desk").join("projects.json")
}

pub fn shell_requests_dir() -> PathBuf {
    desk_home().join("shell-requests")
}

pub fn shell_request_path(stream_id: &str) -> PathBuf {
    shell_requests_dir().join(format!("{}.json", stream_id.replace('/', "%2F")))
}

pub fn wake_socket_path() -> PathBuf {
    desk_home().join(format!("ui-wake-{}.sock", std::process::id()))
}

pub fn read_local_projects() -> Vec<ProjectInfo> {
    let projects_map: HashMap<String, String> = std::fs::read_to_string(projects_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let mut projects: Vec<ProjectInfo> = projects_map
        .into_iter()
        .map(|(name, dir)| ProjectInfo { name, dir })
        .collect();
    projects.sort_by(|a, b| crate::config::compare_projects(&a.name, &b.name));
    projects
}

pub fn read_shell_requests() -> Vec<ShellRequest> {
    let dir = shell_requests_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(req) = serde_json::from_str::<ShellRequest>(&raw)
            && !req.stream.is_empty()
        {
            out.push(req);
        }
    }
    out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.stream.cmp(&b.stream)));
    out
}

pub fn remove_shell_request_file(stream_id: &str) {
    let _ = std::fs::remove_file(shell_request_path(stream_id));
}

pub fn read_local_usage(refresh: bool) -> Result<UsageState, String> {
    let bin = desk_bin();
    let mut cmd = Command::new(&bin);
    cmd.args(["usage", "--json"]);
    if refresh {
        cmd.arg("--refresh");
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run desk usage: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("desk usage exited {}", out.status)
        } else {
            err
        });
    }
    serde_json::from_slice::<UsageState>(&out.stdout)
        .map_err(|e| format!("invalid desk usage JSON: {e}"))
}

pub struct WakeSocketGuard(pub PathBuf);

impl Drop for WakeSocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp"))
}

#[derive(Deserialize)]
struct RegistrySegment {
    agent: String,
    #[serde(default)]
    conversation: Option<String>,
}

#[derive(Deserialize)]
struct AgyStatusFile {
    #[serde(default)]
    conversation_id: String,
    #[serde(default)]
    stream: String,
    #[serde(default)]
    pane: Option<String>,
    #[serde(default)]
    state: String,
}

fn read_agy_waiting_statuses() -> Vec<AgyStatusFile> {
    let dir = desk_home().join("agy-status");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(st) = serde_json::from_str::<AgyStatusFile>(&raw)
            && st.state.starts_with("needs you")
        {
            out.push(st);
        }
    }
    out
}

#[derive(Deserialize)]
struct RegistryEntry {
    id: String,
    project: String,
    stream: String,
    dir: String,
    #[serde(default)]
    history: Vec<RegistrySegment>,
    #[serde(default)]
    runner: Option<String>,
    #[serde(default)]
    created: i64,
    #[serde(default)]
    parked: bool,
    #[serde(default)]
    worktree: Option<String>,
    #[serde(default)]
    aoe: Option<String>,
}

/// Fast (< 8 ms) local snapshot straight from `streams.json`, `projects.json`, and `tmux list-panes`.
/// Used at frame 0 (instant startup) and on local wakes.
pub fn read_local_snapshot(tmux: &TmuxClient) -> (CockpitSnapshot, HashMap<String, TmuxSessionFact>) {
    read_local_snapshot_with_screens(tmux, false)
}

fn read_local_snapshot_with_screens(
    tmux: &TmuxClient,
    probe_screens: bool,
) -> (CockpitSnapshot, HashMap<String, TmuxSessionFact>) {
    let sessions = tmux.list_sessions();
    let projects = read_local_projects();
    let agy_waiting = read_agy_waiting_statuses();

    let reg_map: HashMap<String, RegistryEntry> =
        std::fs::read_to_string(desk_home().join("streams.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

    // In standalone fallback polling, batch-capture live `agy`, `codex`, and `claude_like` panes
    // that have no explicit `@desk` mark so their working spinner stays accurate without Phoenix.
    let screen_captures: HashMap<String, String> = if probe_screens {
        let targets: Vec<(String, String)> = reg_map
            .values()
            .filter_map(|entry| {
                let agent = entry
                    .history
                    .last()
                    .map(|h| h.agent.as_str())
                    .unwrap_or("claude");
                let is_claude_like = agent == "claude" || crate::config::harness_is_claude_like(agent);
                let is_opencode_like = crate::config::harness_is_opencode_like(agent);
                let is_gemini_like = crate::config::harness_is_gemini_like(agent);
                let is_pi_like = crate::config::harness_is_pi_like(agent);
                let has_custom_busy = crate::config::harness_busy_pattern(agent).is_some();
                if !matches!(agent, "agy" | "codex")
                    && !is_claude_like
                    && !is_opencode_like
                    && !is_gemini_like
                    && !is_pi_like
                    && !has_custom_busy
                {
                    return None;
                }
                let sess_name = resolve_session_name(entry, &sessions)?;
                let fact = sessions.get(&sess_name)?;
                if !fact.desk_mark.is_empty() {
                    return None;
                }
                Some((entry.id.clone(), fact.pane_id.clone()))
            })
            .collect();
        tmux.capture_panes_plain(&targets)
    } else {
        HashMap::new()
    };

    let mut ordered_keys: Vec<(&String, &RegistryEntry)> = reg_map.iter().collect();
    if !crate::config::project_order().is_empty() {
        ordered_keys.sort_by(|a, b| {
            crate::config::project_rank(&a.1.project)
                .cmp(&crate::config::project_rank(&b.1.project))
                .then_with(|| a.1.project.cmp(&b.1.project))
                .then_with(|| a.1.created.cmp(&b.1.created))
                .then_with(|| a.0.cmp(b.0))
        });
    } else {
        ordered_keys.sort_by(|a, b| a.1.created.cmp(&b.1.created).then(a.0.cmp(b.0)));
    }
    let numbers: HashMap<&str, usize> = ordered_keys
        .iter()
        .enumerate()
        .map(|(i, (k, _))| (k.as_str(), i + 1))
        .collect();

    let shell_name = std::env::var("SHELL")
        .ok()
        .and_then(|p| PathBuf::from(p).file_name().map(|s| s.to_string_lossy().to_string()))
        .unwrap_or_else(|| "sh".to_string());

    let mut streams = Vec::with_capacity(reg_map.len());
    for entry in reg_map.values() {
        let runner = entry.runner.as_deref().unwrap_or("tmux");
        let agent = entry
            .history
            .last()
            .map(|h| h.agent.clone())
            .unwrap_or_else(|| "claude".to_string());
        let conversation = entry
            .history
            .last()
            .and_then(|h| h.conversation.as_deref());
        let sess_name = resolve_session_name(entry, &sessions);
        let fact = sess_name.as_deref().and_then(|n| sessions.get(n));

        let (state, attached, touched_at, pane, finished_epoch) = match fact {
            None => (
                if entry.parked { "parked" } else { "down" }.to_string(),
                false,
                None,
                None,
                None,
            ),
            Some(f) => {
                let agy_wait = if agent == "agy" {
                    agy_waiting
                        .iter()
                        .find(|w| {
                            conversation.is_some_and(|c| !c.is_empty() && w.conversation_id == c)
                                || w.stream == entry.id
                                || w.pane.as_deref() == Some(f.pane_id.as_str())
                        })
                        .map(|w| w.state.clone())
                } else {
                    None
                };
                let st = if runner == "tmux" && f.command == shell_name {
                    "agent exited".to_string()
                } else if let Some(waiting) = agy_wait {
                    waiting
                } else if !f.desk_mark.is_empty() {
                    match f.desk_mark.as_str() {
                        "needs you" => "needs you".to_string(),
                        "working" => "busy".to_string(),
                        "finished" | "idle" => "idle".to_string(),
                        other => other.to_string(),
                    }
                } else if let Some(screen) = screen_captures.get(&entry.id)
                    && screen_looks_busy(&agent, screen)
                {
                    "busy".to_string()
                } else if let Some(screen) = screen_captures.get(&entry.id)
                    && let Some(waiting_prompt) = screen_needs_you(&agent, screen)
                {
                    waiting_prompt.to_string()
                } else {
                    "idle".to_string()
                };
                let fin_ep = if f.desk_mark == "finished" && st == "idle" {
                    let mins = parse_desk_note_mins(&f.desk_note).unwrap_or(0);
                    Some(crate::model::unix_now() - mins * 60)
                } else {
                    None
                };
                (st, f.attached, f.touched_at, Some(f.pane_id.clone()), fin_ep)
            }
        };

        let label = derive_state_label(&state).to_string();
        streams.push(StreamInfo {
            id: entry.id.clone(),
            project: entry.project.clone(),
            name: entry.stream.clone(),
            number: numbers.get(entry.id.as_str()).copied(),
            agent,
            state,
            state_label: label,
            in_desk: true,
            attached,
            touched_at,
            finished_at: None,
            dir: Some(entry.dir.clone()),
            title: None,
            doing: None,
            limit: None,
            runner: Some(runner.to_string()),
            pane,
            steerable: true,
            recent: Vec::new(),
            tmux_session: sess_name,
            worktree: entry.worktree.clone(),
            busy_since: None,
            finished_epoch,
            pane_in_mode: fact.is_some_and(|f| f.pane_in_mode),
        });
    }

    (
        CockpitSnapshot {
            streams,
            projects,
            ..Default::default()
        },
        sessions,
    )
}

fn claude_spinner_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if lower.contains("· done ") {
        return false;
    }
    let trimmed = line.trim_start();
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let is_spinner = matches!(first, '·' | '*' | '✢' | '✳' | '✶' | '✻' | '✽')
        || ('\u{2800}'..='\u{28FF}').contains(&first);
    if !is_spinner || chars.next() != Some(' ') {
        return false;
    }
    let rest = chars.as_str();
    let Some(verb_start) = rest.chars().next() else {
        return false;
    };
    if !verb_start.is_ascii_uppercase() {
        return false;
    }
    let Some(paren_idx) = rest.rfind(" (") else {
        return false;
    };
    let before_paren = &rest[..paren_idx];
    if !(before_paren.ends_with('…') || before_paren.ends_with("...")) {
        return false;
    }
    let inside = &rest[paren_idx + 2..];
    let inside_lower = inside.to_ascii_lowercase();
    let starts_with_elapsed = {
        let digits: usize = inside.bytes().take_while(|b| b.is_ascii_digit()).count();
        digits > 0
            && inside
                .as_bytes()
                .get(digits)
                .is_some_and(|b| matches!(b, b's' | b'm' | b'h'))
    };
    starts_with_elapsed
        || inside.contains("↓ ")
        || inside_lower.contains("tokens")
        || inside_lower.contains("thinking")
        || inside_lower.contains("esc to interrupt")
        || inside_lower.contains("ctrl+c to interrupt")
}

fn claude_interrupt_footer_line(line: &str) -> bool {
    let trimmed = line.trim().to_ascii_lowercase();
    let stripped = trimmed
        .strip_prefix("· ")
        .or_else(|| trimmed.strip_prefix('('))
        .unwrap_or(&trimmed)
        .trim_end_matches(')');
    stripped == "esc to interrupt"
        || stripped == "ctrl+c to interrupt"
        || stripped.starts_with("esc to interrupt ·")
        || stripped.starts_with("ctrl+c to interrupt ·")
}

fn is_opencode_spinner_char(ch: char) -> bool {
    matches!(ch, '⬝' | '▪' | '■' | '□' | '▫')
}

fn is_opencode_prompt_bottom(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.chars().filter(|&ch| ch == '▀').count() >= 8
        && (trimmed.starts_with('╹') || trimmed.starts_with('▀'))
}

fn is_ellipsized_esc_interrupt(token: &str) -> bool {
    const TARGET: &str = "esc interrupt";
    for sep in ["...", "…"] {
        if let Some((left, right)) = token.split_once(sep)
            && left.len() >= 2
            && right.len() >= 2
            && left.len() + right.len() < TARGET.len()
            && TARGET.starts_with(left)
            && TARGET.ends_with(right)
        {
            return true;
        }
    }
    false
}

fn opencode_screen_looks_busy(screen: &str) -> bool {
    let non_empty: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = &non_empty[non_empty.len().saturating_sub(4)..];
    let border_idx = tail.iter().rposition(|line| is_opencode_prompt_bottom(line));
    let below_border = border_idx.is_some();
    let status_lines = match border_idx {
        Some(idx) => &tail[idx + 1..],
        None => tail,
    };
    status_lines.iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        let stripped = lower.trim_start();
        let spinner_run = stripped
            .chars()
            .take_while(|&ch| is_opencode_spinner_char(ch))
            .count();
        let after_spinner = stripped
            .trim_start_matches(is_opencode_spinner_char)
            .trim_start();
        let has_any_spinner = spinner_run > 0
            || line
                .chars()
                .any(|ch| is_opencode_spinner_char(ch) || ('\u{2800}'..='\u{28FF}').contains(&ch));
        if lower.contains("esc interrupt")
            && (after_spinner.starts_with("esc interrupt")
                || lower.contains("ctrl+p commands")
                || lower.contains("tab agents")
                || has_any_spinner)
        {
            return true;
        }
        let mut words = after_spinner.split_whitespace();
        let first_tok = words.next().unwrap_or("");
        let two_toks = words
            .next()
            .map(|second| format!("{first_tok} {second}"))
            .unwrap_or_default();
        if (below_border || spinner_run >= 4)
            && (is_ellipsized_esc_interrupt(first_tok)
                || is_ellipsized_esc_interrupt(&two_toks))
        {
            return true;
        }
        below_border && spinner_run >= 4
    })
}

fn pi_screen_looks_busy(screen: &str) -> bool {
    let tail: Vec<&str> = screen
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(10)
        .collect();
    tail.into_iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        if (lower.contains("working... (") && lower.contains("to interrupt)"))
            || (lower.contains("running... (") && lower.contains("to cancel)"))
            || (lower.contains("retrying (") && lower.contains("to cancel)"))
            || lower.contains("compacting context...")
            || lower.contains("auto-compacting...")
            || lower.contains("summarizing branch...")
        {
            return true;
        }
        // Pi 1.8+ embeds the active spinner directly into the prompt's top rule:
        // `── ⠦ Working ──────────` (braille spinner U+2800..U+28FF + space + status word).
        if let Some(rest) = line.trim_start().strip_prefix("── ") {
            let mut chars = rest.chars();
            if let (Some(spinner), Some(' ')) = (chars.next(), chars.next())
                && ('\u{2800}'..='\u{28FF}').contains(&spinner)
            {
                return true;
            }
        }
        false
    })
}

fn pi_screen_needs_you(screen: &str) -> bool {
    let tail: Vec<&str> = screen
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(10)
        .collect();
    tail.into_iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        line.contains("↑↓")
            && lower.contains("navigate")
            && (lower.contains("enter")
                || lower.contains("confirm")
                || lower.contains("save")
                || lower.contains("select"))
    })
}

fn screen_needs_you(agent: &str, screen: &str) -> Option<&'static str> {
    if crate::config::harness_is_pi_like(agent) {
        return pi_screen_needs_you(screen).then_some("needs you: prompt");
    }
    let tail: Vec<&str> = screen
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(12)
        .collect();
    let lower_foot = tail.join("\n").to_ascii_lowercase();
    if crate::config::harness_is_gemini_like(agent) {
        if lower_foot.contains("allow once")
            && (lower_foot.contains("allow for this session")
                || lower_foot.contains("no, suggest changes")
                || lower_foot.contains("allow always")
                || lower_foot.contains("deny"))
        {
            return Some("needs you: approval");
        }
        return None;
    }
    if crate::config::harness_is_opencode_like(agent) {
        if lower_foot.contains("permission required")
            || (lower_foot.contains("allow once")
                && (lower_foot.contains("allow always") || lower_foot.contains("reject")))
        {
            return Some("needs you: approval");
        }
        return None;
    }
    if agent == "codex"
        && (lower_foot.contains("would you like to run")
            || (lower_foot.contains("yes, proceed")
                && (lower_foot.contains("no, and tell codex")
                    || lower_foot.contains("approve")
                    || lower_foot.contains("esc"))))
    {
        return Some("needs you: approval");
    }
    None
}

fn gemini_screen_looks_busy(screen: &str) -> bool {
    let tail: Vec<&str> = screen
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(12)
        .collect();
    tail.into_iter()
        .any(|line| line.to_ascii_lowercase().contains("(esc to cancel,"))
}

fn custom_pattern_looks_busy(pattern: &str, screen: &str) -> bool {
    let foot: String = screen
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    if foot.is_empty() {
        return false;
    }
    pattern
        .split('|')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .any(|p| foot.contains(&p.to_ascii_lowercase()))
}

fn screen_looks_busy(agent: &str, screen: &str) -> bool {
    if let Some(pat) = crate::config::harness_busy_pattern(agent) {
        return custom_pattern_looks_busy(&pat, screen);
    }
    match agent {
        "codex" => screen.contains("esc to interrupt"),
        a if crate::config::harness_is_pi_like(a) => pi_screen_looks_busy(screen),
        a if crate::config::harness_is_gemini_like(a) => gemini_screen_looks_busy(screen),
        a if crate::config::harness_is_opencode_like(a) => opencode_screen_looks_busy(screen),
        a if a == "claude" || crate::config::harness_is_claude_like(a) => {
            let tail: Vec<&str> = screen
                .lines()
                .filter(|l| !l.trim().is_empty())
                .rev()
                .take(20)
                .collect();
            tail.iter().copied().any(claude_spinner_line)
                || tail.iter().take(6).copied().any(claude_interrupt_footer_line)
        }
        "agy" => {
            if screen.contains("esc to cancel") {
                return true;
            }
            let tail: Vec<&str> = screen
                .lines()
                .filter(|l| !l.trim().is_empty())
                .rev()
                .take(12)
                .collect();
            tail.into_iter().any(|line| {
                if line.contains("Press up to edit queued messages")
                    || line.contains("(alt+m to send immediately)")
                {
                    return true;
                }
                let t = line.trim_start();
                if let Some(rest) = t.strip_prefix("● [") {
                    let b = rest.as_bytes();
                    if b.len() >= 9 && b[2] == b':' && b[5] == b':' && b[8] == b']' {
                        return true;
                    }
                }
                let mut chars = line.chars();
                if let Some(first) = chars.next()
                    && ('\u{2800}'..='\u{28FF}').contains(&first)
                    && chars.next().is_some_and(|c| c == ' ')
                {
                    return true;
                }
                false
            })
        }
        _ => false,
    }
}

fn parse_desk_note_mins(note: &str) -> Option<i64> {
    let first = note.split_whitespace().next()?;
    first.parse::<i64>().ok().filter(|&m| m >= 0)
}

fn resolve_session_name(
    entry: &RegistryEntry,
    sessions: &HashMap<String, TmuxSessionFact>,
) -> Option<String> {
    if entry.runner.as_deref() == Some("aoe") {
        let aoe_id = entry.aoe.as_deref()?;
        let tail = format!("_{}", &aoe_id[..aoe_id.len().min(8)]);
        return sessions
            .keys()
            .find(|n| n.starts_with("aoe_") && n.ends_with(&tail))
            .cloned();
    }
    Some(tmux_name(&entry.id))
}

/// Spawn the background Desk SSE + local tmux sync thread.
pub fn spawn_sync_thread(tmux: TmuxClient, tx: Sender<SyncEvent>) {
    // 1) Lightweight tmux metadata heartbeat (every 2 s) so session attachments, marks, and aoe
    // session names stay accurate even when running standalone.
    let tmux_poll = tmux.clone();
    let tx_tmux = tx.clone();
    let _ = thread::Builder::new()
        .name("tmux-meta".into())
        .spawn(move || loop {
            thread::sleep(Duration::from_secs(2));
            let sessions = tmux_poll.list_sessions();
            if tx_tmux.send(SyncEvent::TmuxSessions(sessions)).is_err() {
                break;
            }
        });

    // 1b) Instant wakeup socket + 1s fallback watcher for agent `desk shell` requests,
    // `desk-agy-hook` status wakes (byte '2'), and live `projects.json` edits.
    let tx_watch = tx.clone();
    let tmux_watch = tmux.clone();
    let _ = thread::Builder::new()
        .name("ui-watch".into())
        .spawn(move || {
            let sock_path = wake_socket_path();
            if let Some(parent) = sock_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::remove_file(&sock_path);
            let sock = UnixDatagram::bind(&sock_path).ok();
            if let Some(ref s) = sock {
                let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
            }

            let mut last_projects_mtime: Option<SystemTime> =
                std::fs::metadata(projects_file()).ok().and_then(|m| m.modified().ok());
            let mut last_reqs = read_shell_requests();
            if !last_reqs.is_empty() && tx_watch.send(SyncEvent::ShellRequests(last_reqs.clone())).is_err() {
                return;
            }

            let mut buf = [0u8; 64];
            loop {
                let woke_status = if let Some(ref s) = sock {
                    match s.recv(&mut buf) {
                        Ok(n) if n > 0 => buf[0] == b'2',
                        _ => false,
                    }
                } else {
                    thread::sleep(Duration::from_secs(1));
                    false
                };

                if woke_status {
                    let (snap, sessions) = read_local_snapshot(&tmux_watch);
                    if tx_watch.send(SyncEvent::TmuxSessions(sessions)).is_err()
                        || tx_watch.send(SyncEvent::LocalWake(snap)).is_err()
                    {
                        break;
                    }
                }

                let cur_reqs = read_shell_requests();
                if cur_reqs != last_reqs {
                    last_reqs = cur_reqs.clone();
                    if tx_watch.send(SyncEvent::ShellRequests(cur_reqs)).is_err() {
                        break;
                    }
                }

                let cur_mtime = std::fs::metadata(projects_file())
                    .ok()
                    .and_then(|m| m.modified().ok());
                if cur_mtime != last_projects_mtime {
                    last_projects_mtime = cur_mtime;
                    let projs = read_local_projects();
                    if tx_watch.send(SyncEvent::ProjectsChanged(projs)).is_err() {
                        break;
                    }
                }
            }
        });

    // 1c) Local per-harness consumption poller (immediate on startup, then every 30 s).
    // When Phoenix isn't serving usage (standalone mode), also live-probe Claude/Gemini every 2 min
    // (and once right away if cached plans are empty) so usage stays fresh without manual 'r'.
    let tx_usage = tx.clone();
    let _ = thread::Builder::new()
        .name("usage-poll".into())
        .spawn(move || {
            let mut ticks_since_live: u32 = 0;
            let mut bootstrapped = false;
            loop {
                let mut phoenix_served = false;
                let mut has_any_windows = false;
                if let Ok(usage) = read_local_usage(false) {
                    phoenix_served = usage.source.as_deref() == Some("phoenix");
                    has_any_windows = usage.plans.iter().any(|p| !p.windows.is_empty());
                    if tx_usage.send(SyncEvent::UsageChanged(usage)).is_err() {
                        break;
                    }
                }
                let should_live_probe =
                    !phoenix_served && ((!bootstrapped && !has_any_windows) || ticks_since_live >= 4);
                bootstrapped = true;
                if should_live_probe {
                    ticks_since_live = 0;
                    if let Ok(usage) = read_local_usage(true)
                        && tx_usage.send(SyncEvent::UsageChanged(usage)).is_err()
                    {
                        break;
                    }
                } else if phoenix_served {
                    ticks_since_live = 0;
                } else {
                    ticks_since_live = ticks_since_live.saturating_add(1);
                }
                thread::sleep(Duration::from_secs(30));
            }
        });

    // 2) Desk HTTP snapshot + real-time SSE subscriber (with automatic standalone fallback).
    let _ = thread::Builder::new()
        .name("desk-sse".into())
        .spawn(move || {
            let base = desk_url();
            let agent = ureq::Agent::new_with_config(
                ureq::config::Config::builder()
                    .timeout_connect(Some(Duration::from_secs(2)))
                    .build(),
            );
            let snap_agent = ureq::Agent::new_with_config(
                ureq::config::Config::builder()
                    .timeout_global(Some(Duration::from_secs(4)))
                    .build(),
            );

            let mut consecutive_http_fails = 0u32;
            loop {
                let try_http = consecutive_http_fails == 0 || consecutive_http_fails.is_multiple_of(5);
                let http_res = if try_http {
                    fetch_snapshot(&snap_agent, &base)
                } else {
                    Err("backoff".into())
                };
                match http_res {
                    Ok(mut snap) => {
                        consecutive_http_fails = 0;
                        enrich_tmux_names(&mut snap, &tmux);
                        let _ = tx.send(SyncEvent::DeskConnected(true));
                        if tx.send(SyncEvent::Snapshot(snap)).is_err() {
                            break;
                        }
                        // Block on SSE stream until disconnect or channel drop.
                        if !consume_sse(&agent, &base, &tx) {
                            break;
                        }
                        let _ = tx.send(SyncEvent::DeskConnected(false));
                    }
                    Err(_) => {
                        consecutive_http_fails = consecutive_http_fails.saturating_add(1);
                        let _ = tx.send(SyncEvent::DeskConnected(false));
                        let (snap, sessions) = read_local_snapshot_with_screens(&tmux, true);
                        if tx.send(SyncEvent::TmuxSessions(sessions)).is_err() {
                            break;
                        }
                        if tx.send(SyncEvent::Snapshot(snap)).is_err() {
                            break;
                        }
                        thread::sleep(Duration::from_secs(2));
                    }
                }
            }
        });
}

fn enrich_tmux_names(snap: &mut CockpitSnapshot, tmux: &TmuxClient) {
    let sessions = tmux.list_sessions();
    let reg_map: HashMap<String, RegistryEntry> =
        std::fs::read_to_string(desk_home().join("streams.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
    for s in &mut snap.streams {
        if let Some(e) = reg_map.get(&s.id) {
            s.worktree = e.worktree.clone();
            s.tmux_session = resolve_session_name(e, &sessions);
        } else if s.in_desk {
            s.tmux_session = Some(tmux_name(&s.id));
        }
        if let Some(ref sess) = s.tmux_session
            && let Some(fact) = sessions.get(sess)
        {
            s.pane_in_mode = fact.pane_in_mode;
            s.pane = Some(fact.pane_id.clone());
        }
    }
}

fn fetch_snapshot(agent: &ureq::Agent, base: &str) -> Result<CockpitSnapshot, String> {
    let url = format!("{base}/api/cockpit/snapshot");
    let mut resp = agent.get(&url).call().map_err(|e| e.to_string())?;
    let body = resp.body_mut().read_to_string().map_err(|e| e.to_string())?;
    serde_json::from_str(&body).map_err(|e| e.to_string())
}

/// Returns `true` to reconnect, `false` if receiver closed (shutting down).
fn consume_sse(agent: &ureq::Agent, base: &str, tx: &Sender<SyncEvent>) -> bool {
    let url = format!("{base}/api/cockpit/events");
    let Ok(resp) = agent.get(&url).call() else {
        thread::sleep(Duration::from_secs(2));
        return true;
    };
    let reader = BufReader::new(resp.into_body().into_reader());
    let mut event_name = String::new();
    let mut data_buf = String::new();

    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        if line.is_empty() {
            if !event_name.is_empty() && !data_buf.is_empty() {
                let keep_going = dispatch_sse(&event_name, &data_buf, tx);
                event_name.clear();
                data_buf.clear();
                if !keep_going {
                    return false;
                }
            }
            continue;
        }
        if line.starts_with(':') {
            continue; // keepalive comment
        }
        if let Some(ev) = line.strip_prefix("event:") {
            event_name = ev.trim().to_string();
        } else if let Some(d) = line.strip_prefix("data:") {
            if !data_buf.is_empty() {
                data_buf.push('\n');
            }
            data_buf.push_str(d.trim());
        }
    }
    thread::sleep(Duration::from_millis(750));
    true
}

fn dispatch_sse(event: &str, data: &str, tx: &Sender<SyncEvent>) -> bool {
    let ev = match event {
        "stream_changed" => serde_json::from_str::<StreamInfo>(data).ok().map(SyncEvent::StreamChanged),
        "stream_gone" => serde_json::from_str::<serde_json::Value>(data)
            .ok()
            .and_then(|v| v.get("id")?.as_str().map(str::to_string))
            .map(SyncEvent::StreamGone),
        "request_changed" => serde_json::from_str::<HeldRequest>(data)
            .ok()
            .map(SyncEvent::RequestChanged),
        "usage_changed" => serde_json::from_str::<UsageState>(data)
            .ok()
            .map(SyncEvent::UsageChanged),
        "alarm_changed" => serde_json::from_str::<AlarmState>(data)
            .ok()
            .map(SyncEvent::AlarmChanged),
        "directives_changed" => serde_json::from_str::<serde_json::Value>(data)
            .ok()
            .and_then(|v| {
                let open = v.get("open")?.as_u64()? as usize;
                let queued = v
                    .get("queued")
                    .and_then(|q| serde_json::from_value::<Vec<QueuedDirective>>(q.clone()).ok());
                Some(SyncEvent::DirectivesChanged { open, queued })
            }),
        _ => None,
    };
    if let Some(e) = ev {
        return tx.send(e).is_ok();
    }
    true
}

pub fn post_answer(req_id: &str, answers: &HashMap<String, String>) -> Result<(), String> {
    let url = format!("{}/api/cockpit/answer/{req_id}", desk_url());
    let payload = serde_json::json!({ "answers": answers });
    let agent = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .http_status_as_error(false)
            .build(),
    );
    let mut resp = agent
        .post(&url)
        .header("content-type", "application/json")
        .send(payload.to_string().as_bytes())
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    if status < 300 {
        Ok(())
    } else {
        let msg = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("error")?.as_str().map(str::to_string))
            .unwrap_or_else(|| format!("HTTP {status}"));
        Err(msg)
    }
}

pub fn post_cancel_directive(id: &str) -> Result<(), String> {
    post_cancel_directive_at(&desk_url(), id)
}

fn post_cancel_directive_at(base_url: &str, id: &str) -> Result<(), String> {
    let url = format!("{base_url}/api/cockpit/directives/{id}/cancel");
    let agent = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .http_status_as_error(false)
            .build(),
    );
    let mut resp = agent
        .post(&url)
        .header("content-type", "application/json")
        .send(b"{}")
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    if status < 300 {
        Ok(())
    } else {
        let msg = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("error")?.as_str().map(str::to_string))
            .unwrap_or_else(|| format!("HTTP {status}"));
        Err(msg)
    }
}

pub fn post_dismiss(req_id: &str) -> Result<(), String> {
    let url = format!("{}/api/cockpit/dismiss/{req_id}", desk_url());
    let agent = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .http_status_as_error(false)
            .build(),
    );
    let mut resp = agent
        .post(&url)
        .header("content-type", "application/json")
        .send(b"{}")
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    if status < 300 {
        Ok(())
    } else {
        let msg = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("error")?.as_str().map(str::to_string))
            .unwrap_or_else(|| format!("HTTP {status}"));
        Err(msg)
    }
}

pub fn post_directive(text: &str, streams: &[String], mode: &str, to: &str) -> Result<(), String> {
    let url = format!("{}/api/cockpit/directive", desk_url());
    let payload = serde_json::json!({
        "text": text,
        "streams": streams,
        "mode": mode,
        "to": to,
    });
    let agent = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .http_status_as_error(false)
            .build(),
    );
    let mut resp = agent
        .post(&url)
        .header("content-type", "application/json")
        .send(payload.to_string().as_bytes())
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    if status < 300 {
        Ok(())
    } else {
        let msg = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("error")?.as_str().map(str::to_string))
            .unwrap_or_else(|| format!("HTTP {status}"));
        Err(msg)
    }
}

/// One-shot background check via `desk update --check --cached --json` (24h cached, silent offline,
/// opt-out via `config.json` `"update_check": false` or `DESK_NO_UPDATE_CHECK=1`).
pub fn spawn_update_check_once(tx: Sender<SyncEvent>) {
    if !crate::config::update_check_enabled() {
        return;
    }
    thread::spawn(move || {
        let bin = desk_bin();
        let Ok(out) = Command::new(&bin)
            .args(["update", "--check", "--cached", "--json"])
            .output()
        else {
            return;
        };
        if !out.status.success() {
            return;
        }
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
            return;
        };
        if val.get("update_available").and_then(|v| v.as_bool()) == Some(true)
            && let Some(latest) = val.get("latest").and_then(|v| v.as_str())
            && !latest.trim().is_empty()
        {
            let _ = tx.try_send(SyncEvent::UpdateAvailable(Some(latest.trim().to_string())));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_looks_busy_detects_claude_and_custom_claude_like_interrupt_hint() {
        let busy_classic = "✽ Thinking… (4s · esc to interrupt)\n────────────────────\n❯ \n";
        let busy_footer_hint = "────────────────────\n❯ \n────────────────────\n  · esc to interrupt · ctrl+t to hide tasks\n";
        let busy_verb_with_parens =
            "✽ Updating tests (unit)… (12s · ↓ 1k tokens)\n────────────────────\n❯ \n";
        let busy_fullscreen_thinking =
            "* Ruminating… (3m 5s · ↓ 11.3k tokens · still thinking with xhigh effort)\n\
             ──────────────────────────────── acme/build ─\n\
             ❯ \n\
             ──────────────────────────────────────────────────\n\
             INSERT ◐ Opus 4.6 1M · xhigh · think\n";
        let busy_fullscreen_tool =
            "● Bash\n\n· Ruminating… (52s · ↓ 2.9k tokens)\n\
             ──────────────────────────────── acme/build ─\n\
             ❯ \n\
             ──────────────────────────────────────────────────\n";
        let busy_fullscreen_subagents =
            "✽ Orchestrating… (1m 29s · ↓ 6.2k tokens)\n\
             ──────────────────────────────── acme/check ─\n\
             ❯ \n\
             ──────────────────────────────────────────────\n\
             INSERT ◐ Sonnet 4.6\n\
             ██░░ 22%\n\
             7d ░░ 8%\n\
             bypass permissions\n\
             ● main\n\
             ◯ Explore Reading nginx  35s · ↓ 71.7k tokens\n";
        let idle_done =
            "✻ Baked for 5m 30s · done 3:57 PM\n\
             ──────────────────────────────── acme/build ─\n\
             ❯ \n\
             ──────────────────────────────────────────────────\n";
        let idle_bg_shell =
            "● Task still running in background\n────────────────────\n❯ \n  1 shell\n";
        let idle_markdown_bullet =
            "* Summary… (see appendix for notes)\n────────────────────\n❯ \n";
        let idle_quoting_interrupt =
            "● Updated matcher so \"esc to interrupt\" in a diff does not mark idle panes busy.\n\
             +    assert!(line.contains(\"ctrl+c to interrupt\"));\n\
             ──────────────────────────────── acme/build ─\n\
             ❯ \n\
             ──────────────────────────────────────────────────\n";

        assert!(screen_looks_busy("claude", busy_classic));
        assert!(screen_looks_busy("claude", busy_footer_hint));
        assert!(screen_looks_busy("claude", busy_verb_with_parens));
        assert!(screen_looks_busy("claude", busy_fullscreen_thinking));
        assert!(screen_looks_busy("claude", busy_fullscreen_tool));
        assert!(screen_looks_busy("claude", busy_fullscreen_subagents));
        assert!(!screen_looks_busy("claude", idle_done));
        assert!(!screen_looks_busy("claude", idle_bg_shell));
        assert!(!screen_looks_busy("claude", idle_markdown_bullet));
        assert!(!screen_looks_busy("claude", idle_quoting_interrupt));

        let mut cfg = crate::config::UserConfig::default();
        cfg.harnesses.insert(
            "local-gpu".into(),
            crate::config::HarnessConfig {
                claude_like: Some(true),
                ..Default::default()
            },
        );
        crate::config::apply_in_memory(cfg);
        assert!(screen_looks_busy("local-gpu", busy_fullscreen_thinking));
        assert!(!screen_looks_busy("local-gpu", idle_done));

        // OpenCode and custom `opencode_like` busy/idle status bar detection (including 62-col
        // narrow panes where `esc interrupt` middle-ellipsizes to `es...upt` / `esc...upt`).
        let oc_busy = "  ┃  Build · Local Model\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   ⬝⬝⬝⬝⬝⬝⬝⬝ esc interrupt    53.5K (20%)  ctrl+p commands\n";
        let oc_busy_no_spinner = "  ┃  Build · Local Model\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   esc interrupt    53.5K (20%)  ctrl+p commands\n";
        let oc_busy_borderless = "   ⬝⬝⬝⬝⬝⬝⬝⬝ esc interrupt\n";
        let oc_narrow_ellipsized = "  ┃  Build · Local Model · high\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   ⬝⬝⬝⬝■■es...upt  ↓ 1 shell · ◎ goal · 127.2K (49%) · $0.12\n";
        let oc_narrow_all_dots = "  ┃  Build · Local Model · high\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   ⬝⬝⬝⬝⬝⬝esc...upt  ↓ 1 shell · ◎ goal · 45.1K (17%) · $0.12\n";
        let oc_narrow_no_spinner = "  ┃  Build · Local Model · high\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   es...upt  ↓ 1 shell · ◎ goal · 45.1K (17%) · $0.12\n";
        let oc_narrow_space_ellipsis = "  ┃  Build · Local Model · high\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   esc i...upt 45.1K (17%)\n";
        let oc_narrow_space_ellipsis2 = "  ┃  Build · Local Model · high\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   esc ...upt ↓ 1 shell · 45.1K (17%)\n";
        let oc_narrow_unicode_ellipsis = "  ┃  Build · Local Model · high\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   esc…upt  45.1K (17%)\n";
        let oc_borderless_spinner_ellipsis = "   ⬝⬝⬝⬝■■es...upt  ↓ 1 shell\n";
        let oc_ultra_narrow_spinner = "  ┃  Build · Local Model\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   ⬝⬝⬝⬝■■  ↓ 1 shell · 45.1K (17%)\n";
        let oc_idle = "  ┃  Build · Local Model\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n                            53.5K (20%)  ctrl+p commands\n";
        let oc_narrow_idle = "  ┃  Build · Local Model · high\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n                         ◎ goal · 45.1K (17%) · $0.12\n";
        let oc_idle_short_ellipsis = "  ┃  Build · Local Model\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   es...t  ◎ goal · 45.1K (17%)\n";
        let oc_idle_short_ellipsis2 = "  ┃  Build · Local Model\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   e...pt  ◎ goal · 45.1K (17%)\n";
        let oc_borderless_prose = "  The status bar shows \"esc interrupt\" while working.\n  Done with task.\n";
        // Exact boundary: 4 non-empty lines below an earlier `╹▀▀▀▀` border must NOT use `below_border`.
        let oc_stale_border_scrollback = "  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n  line 1\n  ■■■■□□□□ 50%\n  quoting \"esc interrupt\" in scrollback\n  line 4\n";
        // Prose/draft inside the last 4 non-empty lines strictly above `╹▀▀▀▀` must stay idle.
        let oc_prose = "  ┃  Quoting \"esc interrupt\" and ⬝⬝⬝⬝■■es...upt in draft\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n                            53.5K (20%)  ctrl+p commands\n";
        assert!(screen_looks_busy("opencode", oc_busy));
        assert!(screen_looks_busy("opencode", oc_busy_no_spinner));
        assert!(screen_looks_busy("opencode", oc_busy_borderless));
        assert!(screen_looks_busy("opencode", oc_narrow_ellipsized));
        assert!(screen_looks_busy("opencode", oc_narrow_all_dots));
        assert!(screen_looks_busy("opencode", oc_narrow_no_spinner));
        assert!(screen_looks_busy("opencode", oc_narrow_space_ellipsis));
        assert!(screen_looks_busy("opencode", oc_narrow_space_ellipsis2));
        assert!(screen_looks_busy("opencode", oc_narrow_unicode_ellipsis));
        assert!(screen_looks_busy("opencode", oc_borderless_spinner_ellipsis));
        assert!(screen_looks_busy("opencode", oc_ultra_narrow_spinner));
        assert!(!screen_looks_busy("opencode", oc_idle));
        assert!(!screen_looks_busy("opencode", oc_narrow_idle));
        assert!(!screen_looks_busy("opencode", oc_idle_short_ellipsis));
        assert!(!screen_looks_busy("opencode", oc_idle_short_ellipsis2));
        assert!(!screen_looks_busy("opencode", oc_borderless_prose));
        assert!(!screen_looks_busy("opencode", oc_stale_border_scrollback));
        assert!(!screen_looks_busy("opencode", oc_prose));

        let mut oc_cfg = crate::config::UserConfig::default();
        oc_cfg.harnesses.insert(
            "local-oc".into(),
            crate::config::HarnessConfig {
                opencode_like: Some(true),
                ..Default::default()
            },
        );
        crate::config::apply_in_memory(oc_cfg);
        assert!(screen_looks_busy("local-oc", oc_busy));
        assert!(screen_looks_busy("local-oc", oc_narrow_ellipsized));
        assert!(!screen_looks_busy("local-oc", oc_idle));
        assert!(!screen_looks_busy("local-oc", oc_narrow_idle));

        // Gemini CLI, Pi, and declarative `busy_pattern` custom harness.
        assert!(screen_looks_busy("gemini", "⠋ Responding (esc to cancel, 14s)\n╭──────╮\n"));
        assert!(!screen_looks_busy("gemini", "╭──────╮\n│ >    │\n╰──────╯\n"));
        assert!(screen_looks_busy("pi", "⠋ Working... (esc to interrupt)\n────────\n"));
        assert!(screen_looks_busy("pi", "⠙ Running... (esc to cancel)\n────────\n"));
        assert!(screen_looks_busy(
            "pi",
            "── ⠦ Working ────────────────────────────────────\n\n─────────────────────────────────────────────────\n~\n39.6%/262k (auto)\n"
        ));
        assert!(screen_looks_busy("pi", "Retrying (1/3) in 4s... (escape to cancel)\n"));
        assert!(!screen_looks_busy(
            "pi",
            "─────────────────────────────────────────────────\n\n─────────────────────────────────────────────────\n~\n39.6%/262k (auto)\n"
        ));
        assert!(pi_screen_needs_you("Project trust\n  ↑↓ navigate  enter save  esc cancel\n"));
        assert!(!pi_screen_needs_you("39.6%/262k (auto)\n"));
        assert_eq!(
            screen_needs_you("gemini", "Run command?\n  Allow once\n  Allow for this session\n"),
            Some("needs you: approval")
        );
        assert_eq!(
            screen_needs_you("opencode", "Permission required\n  Allow once  Reject\n"),
            Some("needs you: approval")
        );
        assert_eq!(
            screen_needs_you("codex", "Would you like to run `npm test`?\n  Yes, proceed\n"),
            Some("needs you: approval")
        );
        assert_eq!(screen_needs_you("gemini", "Done.\n"), None);

        let mut custom_cfg = crate::config::UserConfig::default();
        custom_cfg.harnesses.insert(
            "my-agent".into(),
            crate::config::HarnessConfig {
                busy_pattern: Some("thinking...|esc to stop".into()),
                ..Default::default()
            },
        );
        crate::config::apply_in_memory(custom_cfg);
        assert!(screen_looks_busy("my-agent", "status: esc to stop\n"));
        assert!(!screen_looks_busy("my-agent", "idle prompt>\n"));
        crate::config::apply_in_memory(crate::config::UserConfig::default());
    }

    #[test]
    fn dispatch_sse_directives_changed_parses_queued_and_null_strings() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let data = r#"{
            "open": 1,
            "queued": [{
                "id": "del-42",
                "directive_id": null,
                "stream_id": "proj/beta",
                "from": "proj/alpha",
                "read_only": true,
                "hop": 1,
                "summary": null,
                "text": "Check schema"
            }]
        }"#;
        assert!(dispatch_sse("directives_changed", data, &tx));
        match rx.try_recv().expect("expected DirectivesChanged event") {
            SyncEvent::DirectivesChanged { open, queued } => {
                assert_eq!(open, 1);
                let items = queued.expect("queued list should deserialize");
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].id, "del-42");
                assert_eq!(items[0].directive_id, "");
                assert_eq!(items[0].stream_id, "proj/beta");
                assert_eq!(items[0].from.as_deref(), Some("proj/alpha"));
                assert!(items[0].read_only);
                assert_eq!(items[0].hop, Some(1));
                assert_eq!(items[0].summary, "");
                assert_eq!(items[0].text, "Check schema");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Legacy payload omitting `queued` still emits `queued: None`.
        assert!(dispatch_sse("directives_changed", r#"{"open": 0}"#, &tx));
        match rx.try_recv().expect("expected legacy DirectivesChanged event") {
            SyncEvent::DirectivesChanged { open, queued } => {
                assert_eq!(open, 0);
                assert!(queued.is_none());
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn post_cancel_directive_handles_ok_and_error_responses() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for i in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                if i == 0 {
                    assert!(req.starts_with("POST /api/cockpit/directives/del-7/cancel "));
                    let body = r#"{"ok":true}"#;
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .unwrap();
                } else {
                    assert!(req.starts_with("POST /api/cockpit/directives/del-missing/cancel "));
                    let body = r#"{"error":"already delivered"}"#;
                    write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .unwrap();
                }
            }
        });

        let base = format!("http://{addr}");
        assert_eq!(post_cancel_directive_at(&base, "del-7"), Ok(()));
        assert_eq!(
            post_cancel_directive_at(&base, "del-missing"),
            Err("already delivered".to_string())
        );
        handle.join().unwrap();
    }
}
