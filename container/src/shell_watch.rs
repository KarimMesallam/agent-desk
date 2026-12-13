//! Event-driven companion shell output watcher, OSC 133 shell integration, and secret redactor.
//!
//! Lets agents stage a command via `desk shell --cmd "..." --expect "..." [--on-done]` and end
//! their turn immediately. The watcher sits passively at 0 CPU inside `desk-ui`'s companion PTY
//! (even if the user leaves the tab open for hours before pressing Enter), ignores prompt and
//! staged-command echo until real execution starts (`OSC 133;C` or Enter), captures sanitized
//! output, redacts obvious secret tokens, and produces a one-shot delivery back to the stream.

use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Short grace period after an `--expect` match while a command is still running so trailing
/// summary lines printed right after the match line are included.
pub const MATCH_SETTLE_DURATION: Duration = Duration::from_millis(350);
/// Cap in-memory capture per command so noisy builds never bloat RAM.
const MAX_CAPTURE_BYTES: usize = 32 * 1024;
/// Cap delivered message body sent back to the agent harness.
const MAX_DELIVERY_CHARS: usize = 3000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellWatchSpec {
    pub request_id: String,
    pub stream_id: String,
    pub expect: Option<String>,
    pub on_done: bool,
    pub staged: bool,
}

impl ShellWatchSpec {
    pub fn is_active(&self) -> bool {
        self.on_done || self.expect.as_deref().is_some_and(|s| !s.trim().is_empty())
    }

    pub fn badge_label(&self, capturing: bool) -> String {
        let prefix = if capturing {
            "◉ sharing output"
        } else if self.staged {
            "◉ watch"
        } else {
            "◉ shares next output"
        };
        if let Some(pat) = self
            .expect
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let short: String = if pat.chars().count() > 26 {
                let mut s: String = pat.chars().take(25).collect();
                s.push('…');
                s
            } else {
                pat.to_string()
            };
            if self.on_done {
                format!("{prefix}: \"{short}\" | done")
            } else {
                format!("{prefix}: \"{short}\"")
            }
        } else {
            format!("{prefix}: on done")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellWatchDelivery {
    pub request_id: String,
    pub stream_id: String,
    pub matched_pattern: Option<String>,
    pub exit_code: Option<i32>,
    pub output: String,
}

impl ShellWatchDelivery {
    pub fn format_agent_message(&self) -> String {
        let header = match (&self.matched_pattern, self.exit_code) {
            (Some(pat), Some(code)) => {
                format!("(Companion shell matched `{pat}`, exit {code}:)")
            }
            (Some(pat), None) => format!("(Companion shell matched `{pat}`:)"),
            (None, Some(code)) => format!("(Companion shell finished, exit {code}:)"),
            (None, None) => "(Companion shell output:)".to_string(),
        };
        let cleaned = sanitize_and_cap_output(&self.output, MAX_DELIVERY_CHARS);
        if cleaned.is_empty() {
            format!("{header}\n(no output)")
        } else {
            format!("{header}\n{cleaned}")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WatchPhase {
    /// Armed and waiting for the user to run a command; ignores prompt and staged command echo.
    WaitingForExec,
    /// Actively capturing command output after `OSC 133;C` (or Enter fallback).
    Capturing { via_enter: bool },
    /// `--expect` matched while command is still running; waiting briefly for trailing lines or exit.
    Settling {
        matched_pattern: String,
        deadline: Instant,
    },
}

#[derive(Debug, Clone)]
struct ActiveWatch {
    spec: ShellWatchSpec,
    phase: WatchPhase,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AnsiParseState {
    Normal,
    Esc,
    Csi,
    Osc(Vec<u8>),
    OscEsc(Vec<u8>),
    /// Ignore single intermediate byte after ESC (e.g. `ESC ( B`).
    EscCharset,
}

#[derive(Debug, Clone)]
pub struct ShellWatchStatus {
    pub label: String,
    pub capturing: bool,
}

/// Incremental PTY byte scanner for a single companion shell.
#[derive(Debug)]
pub struct ShellStreamTracker {
    parse: AnsiParseState,
    /// Rolling plain-text capture of the currently running command.
    cmd_buf: String,
    /// Last completed command's output (for manual `[Send Alt+e]` push).
    last_completed_output: String,
    last_exit_code: Option<i32>,
    /// True while between `133;C` (or Enter) and `133;D`.
    in_command: bool,
    watch: Option<ActiveWatch>,
    ready_delivery: Option<ShellWatchDelivery>,
}

impl Default for ShellStreamTracker {
    fn default() -> Self {
        Self {
            parse: AnsiParseState::Normal,
            cmd_buf: String::new(),
            last_completed_output: String::new(),
            last_exit_code: None,
            in_command: false,
            watch: None,
            ready_delivery: None,
        }
    }
}

impl ShellStreamTracker {
    pub fn arm_watch(&mut self, spec: ShellWatchSpec) {
        if !spec.is_active() {
            self.watch = None;
            return;
        }
        self.ready_delivery = None;
        self.watch = Some(ActiveWatch {
            spec,
            phase: WatchPhase::WaitingForExec,
        });
    }

    pub fn disarm_watch(&mut self) {
        self.watch = None;
        self.ready_delivery = None;
    }

    // The only input accepted between a staged paste and execution is the
    // Enter key, handled by notify_enter before it is written to the PTY.
    pub fn before_input(&mut self) {
        if self
            .watch
            .as_ref()
            .is_some_and(|w| w.spec.staged && matches!(w.phase, WatchPhase::WaitingForExec))
        {
            self.disarm_watch();
        }
    }

    pub fn watch_status(&self) -> Option<ShellWatchStatus> {
        let w = self.watch.as_ref()?;
        let capturing = !matches!(w.phase, WatchPhase::WaitingForExec);
        Some(ShellWatchStatus {
            label: w.spec.badge_label(capturing),
            capturing,
        })
    }

    /// Fallback trigger when the user presses Enter in a shell without `OSC 133;C` preexec
    /// (e.g. PowerShell or `/bin/sh`). Ignored if `OSC 133;C` already started capture.
    pub fn notify_enter(&mut self) {
        if !self.in_command {
            self.cmd_buf.clear();
            self.in_command = true;
        }
        if let Some(w) = self.watch.as_mut()
            && matches!(w.phase, WatchPhase::WaitingForExec)
        {
            w.phase = WatchPhase::Capturing { via_enter: true };
        }
    }

    /// Snapshot output suitable for manual push (`Alt+e` / `[Send]`): active command output if
    /// non-empty, else the last completed command's output + exit code.
    pub fn manual_snapshot(&self) -> Option<(String, Option<i32>)> {
        let cur = sanitize_and_cap_output(&self.cmd_buf, MAX_DELIVERY_CHARS);
        if self.in_command && !cur.is_empty() {
            return Some((cur, None));
        }
        let prev = sanitize_and_cap_output(&self.last_completed_output, MAX_DELIVERY_CHARS);
        if !prev.is_empty() {
            return Some((prev, self.last_exit_code));
        }
        if !cur.is_empty() {
            return Some((cur, self.last_exit_code));
        }
        None
    }

    /// Feed raw PTY output bytes from the companion shell reader thread.
    /// Returns `true` if a delivery became immediately ready for pickup.
    pub fn feed(&mut self, bytes: &[u8], now: Instant) -> bool {
        let mut produced_ready = false;
        let mut pending_text = Vec::new();

        for &b in bytes {
            let state = std::mem::replace(&mut self.parse, AnsiParseState::Normal);
            match state {
                AnsiParseState::Normal => match b {
                    0x1b => {
                        if !pending_text.is_empty() {
                            self.append_plain(&pending_text, now);
                            pending_text.clear();
                        }
                        self.parse = AnsiParseState::Esc;
                    }
                    b'\n' | b'\r' | b'\t' | 0x20..=0x7e | 0x80..=0xff => {
                        pending_text.push(b);
                    }
                    0x08 => {
                        // Backspace: flush pending and pop last char from current line if safe.
                        if !pending_text.is_empty() {
                            self.append_plain(&pending_text, now);
                            pending_text.clear();
                        }
                        if self.in_command
                            && !self.cmd_buf.ends_with('\n')
                            && !self.cmd_buf.ends_with('\r')
                        {
                            self.cmd_buf.pop();
                        }
                    }
                    _ => {} // Ignore other C0 controls (BEL, NUL, etc.)
                },
                AnsiParseState::Esc => match b {
                    b'[' => self.parse = AnsiParseState::Csi,
                    b']' => self.parse = AnsiParseState::Osc(Vec::with_capacity(32)),
                    b'(' | b')' | b'*' | b'+' => self.parse = AnsiParseState::EscCharset,
                    _ => self.parse = AnsiParseState::Normal,
                },
                AnsiParseState::EscCharset => {
                    self.parse = AnsiParseState::Normal;
                }
                AnsiParseState::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        self.parse = AnsiParseState::Normal;
                    } else {
                        self.parse = AnsiParseState::Csi;
                    }
                }
                AnsiParseState::Osc(mut buf) => match b {
                    0x07 => {
                        if self.handle_osc(&buf) {
                            produced_ready = true;
                        }
                        self.parse = AnsiParseState::Normal;
                    }
                    0x1b => {
                        self.parse = AnsiParseState::OscEsc(buf);
                    }
                    _ => {
                        if buf.len() < 256 {
                            buf.push(b);
                        }
                        self.parse = AnsiParseState::Osc(buf);
                    }
                },
                AnsiParseState::OscEsc(buf) => {
                    if b == b'\\' {
                        if self.handle_osc(&buf) {
                            produced_ready = true;
                        }
                        self.parse = AnsiParseState::Normal;
                    } else {
                        // Malformed/unterminated OSC followed by another ESC.
                        self.parse = match b {
                            b'[' => AnsiParseState::Csi,
                            b']' => AnsiParseState::Osc(Vec::with_capacity(32)),
                            _ => AnsiParseState::Normal,
                        };
                    }
                }
            }
        }

        if !pending_text.is_empty() {
            self.append_plain(&pending_text, now);
        }

        produced_ready || self.ready_delivery.is_some()
    }

    /// Pop a ready delivery (either completed via `133;D` or whose settle deadline elapsed).
    pub fn take_ready_delivery(&mut self, now: Instant) -> Option<ShellWatchDelivery> {
        if let Some(delivery) = self.ready_delivery.take() {
            return Some(delivery);
        }
        let settled = matches!(
            self.watch.as_ref().map(|w| &w.phase),
            Some(WatchPhase::Settling { deadline, .. }) if now >= *deadline
        );
        if settled && let Some(w) = self.watch.take() {
            let matched = match w.phase {
                WatchPhase::Settling {
                    matched_pattern, ..
                } => Some(matched_pattern),
                _ => None,
            };
            return Some(ShellWatchDelivery {
                request_id: w.spec.request_id,
                stream_id: w.spec.stream_id,
                matched_pattern: matched,
                exit_code: None,
                output: self.cmd_buf.clone(),
            });
        }
        None
    }

    fn append_plain(&mut self, bytes: &[u8], now: Instant) {
        if !self.in_command {
            return;
        }
        let text = String::from_utf8_lossy(bytes);
        self.cmd_buf.push_str(&text);
        if self.cmd_buf.len() > MAX_CAPTURE_BYTES {
            let mut cut = self.cmd_buf.len() - MAX_CAPTURE_BYTES;
            while cut < self.cmd_buf.len() && !self.cmd_buf.is_char_boundary(cut) {
                cut += 1;
            }
            self.cmd_buf.drain(..cut);
        }
        self.check_expect_match(now);
    }

    fn check_expect_match(&mut self, now: Instant) {
        let Some(w) = self.watch.as_mut() else {
            return;
        };
        if !matches!(w.phase, WatchPhase::Capturing { .. }) {
            return;
        }
        let Some(pat) = w.spec.expect.as_deref() else {
            return;
        };
        if let Some(matched) = find_matching_expect_alternative(pat, &self.cmd_buf) {
            w.phase = WatchPhase::Settling {
                matched_pattern: matched,
                deadline: now + MATCH_SETTLE_DURATION,
            };
        }
    }

    fn handle_osc(&mut self, payload: &[u8]) -> bool {
        let Ok(s) = std::str::from_utf8(payload) else {
            return false;
        };
        let Some(rest) = s.strip_prefix("133;") else {
            return false;
        };
        let mut parts = rest.split(';');
        let kind = parts.next().unwrap_or("");
        match kind {
            "C" => {
                // Command execution started: discard any prompt/staged echo and begin capturing.
                self.cmd_buf.clear();
                self.in_command = true;
                if let Some(w) = self.watch.as_mut() {
                    if w.spec.staged
                        && !matches!(w.phase, WatchPhase::Capturing { via_enter: true })
                    {
                        self.disarm_watch();
                    } else {
                        w.phase = WatchPhase::Capturing { via_enter: false };
                    }
                }
                false
            }
            "D" => {
                let exit_code = parts.next().and_then(|c| c.trim().parse::<i32>().ok());
                let was_running = self.in_command;
                self.in_command = false;
                if was_running {
                    self.last_completed_output = self.cmd_buf.clone();
                    self.last_exit_code = exit_code;
                }
                let Some(w) = self.watch.as_ref() else {
                    return false;
                };
                match &w.phase {
                    WatchPhase::WaitingForExec => false,
                    // Some prompt hooks send a finish marker even on an empty line.
                    WatchPhase::Capturing { via_enter: true }
                        if !w.spec.staged
                            && self.cmd_buf.trim().is_empty()
                            && exit_code == Some(0) =>
                    {
                        self.watch.as_mut().unwrap().phase = WatchPhase::WaitingForExec;
                        false
                    }
                    WatchPhase::Settling {
                        matched_pattern, ..
                    } => {
                        let matched = matched_pattern.clone();
                        let spec = self.watch.take().unwrap().spec;
                        self.ready_delivery = Some(ShellWatchDelivery {
                            request_id: spec.request_id,
                            stream_id: spec.stream_id,
                            matched_pattern: Some(matched),
                            exit_code,
                            output: self.cmd_buf.clone(),
                        });
                        true
                    }
                    WatchPhase::Capturing { .. } => {
                        if w.spec.on_done {
                            let spec = self.watch.take().unwrap().spec;
                            self.ready_delivery = Some(ShellWatchDelivery {
                                request_id: spec.request_id,
                                stream_id: spec.stream_id,
                                matched_pattern: None,
                                exit_code,
                                output: self.cmd_buf.clone(),
                            });
                            true
                        } else {
                            if w.spec.staged {
                                self.disarm_watch();
                                return false;
                            }
                            // Pure `--expect` did not match this command: stay patiently armed
                            // for the next command the user runs.
                            if let Some(w_mut) = self.watch.as_mut() {
                                w_mut.phase = WatchPhase::WaitingForExec;
                            }
                            false
                        }
                    }
                }
            }
            "A" => {
                // New prompt drawn. If the user hit Enter on an empty line (no 133;C and no
                // non-whitespace output), step back to WaitingForExec so idle prompts stay ignored.
                if let Some(w) = self.watch.as_mut()
                    && matches!(w.phase, WatchPhase::Capturing { via_enter: true })
                    && self.cmd_buf.trim().is_empty()
                {
                    self.in_command = false;
                    if w.spec.staged {
                        self.disarm_watch();
                    } else {
                        w.phase = WatchPhase::WaitingForExec;
                    }
                }
                false
            }
            _ => false,
        }
    }
}

/// Case-insensitive `|`-separated pattern matcher with optional `*` wildcards (zero-or-more chars).
/// Returns the first matching alternative (trimmed) so the delivery header can name what matched.
pub fn find_matching_expect_alternative(pattern: &str, text: &str) -> Option<String> {
    let alts: Vec<&str> = pattern
        .split('|')
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .collect();
    if alts.is_empty() {
        return None;
    }
    let normalized = collapse_carriage_returns(text);
    for line in normalized.lines() {
        let lower_line = line.to_ascii_lowercase();
        for alt in &alts {
            let lower_alt = alt.to_ascii_lowercase();
            if glob_contains(&lower_line, &lower_alt) {
                return Some((*alt).to_string());
            }
        }
    }
    None
}

fn glob_contains(haystack: &str, pattern: &str) -> bool {
    if !pattern.contains('*') {
        return haystack.contains(pattern);
    }
    let parts: Vec<&str> = pattern.split('*').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return !haystack.is_empty();
    }
    let mut pos = 0usize;
    for part in parts {
        let Some(found) = haystack[pos..].find(part) else {
            return false;
        };
        pos += found + part.len();
    }
    true
}

/// Collapse `\r` progress overwrites while preserving `\r\n` line breaks.
pub fn collapse_carriage_returns(raw: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                    lines.push(std::mem::take(&mut cur));
                } else {
                    // Progress bar / spinner overwrite on the same line.
                    cur.clear();
                }
            }
            '\n' => {
                lines.push(std::mem::take(&mut cur));
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines.join("\n")
}

/// Defense-in-depth redaction of common API/auth tokens before handing companion output to an agent.
pub fn redact_secrets(text: &str) -> String {
    const PREFIXES: &[&str] = &[
        "github_pat_",
        "sk-ant-",
        "sk-proj-",
        "sk-or-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxr-",
        "xoxs-",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "AIza",
        "AKIA",
        "sk-",
    ];

    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let prev_is_ident = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if !prev_is_ident {
            // `Bearer <token>` (case-insensitive, byte-slice safe for multi-byte UTF-8)
            if bytes[i..].len() > 7 && bytes[i..i + 7].eq_ignore_ascii_case(b"bearer ") {
                let tok_start = i + 7;
                let tok_len = bytes[tok_start..]
                    .iter()
                    .take_while(|&&b| is_token_byte(b))
                    .count();
                if tok_len >= 16 {
                    out.push_str(&text[i..tok_start]);
                    out.push_str("[REDACTED]");
                    i = tok_start + tok_len;
                    continue;
                }
            }

            let mut matched_prefix = false;
            for &pfx in PREFIXES {
                if text[i..].starts_with(pfx) {
                    let rest_start = i + pfx.len();
                    let rest_len = bytes[rest_start..]
                        .iter()
                        .take_while(|&&b| is_token_byte(b))
                        .count();
                    let min_rest = if pfx == "sk-" { 20 } else { 12 };
                    if rest_len >= min_rest {
                        out.push_str("[REDACTED]");
                        i = rest_start + rest_len;
                        matched_prefix = true;
                        break;
                    }
                }
            }
            if matched_prefix {
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=' | b'~')
}

pub fn sanitize_and_cap_output(raw: &str, max_chars: usize) -> String {
    let collapsed = collapse_carriage_returns(raw);
    let redacted = redact_secrets(&collapsed);
    let lines: Vec<&str> = redacted.lines().map(str::trim_end).collect();
    let start = lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(start, |idx| idx + 1);
    let trimmed = lines[start..end].join("\n");
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed;
    }
    let skip = count.saturating_sub(max_chars);
    let tail: String = trimmed.chars().skip(skip).collect();
    format!("… (earlier output omitted)\n{tail}")
}

/// Write a tiny OSC 133 wrapper rcfile for Bash so companion shells report exact command start
/// (`133;C`) and finish + exit code (`133;D;<code>`) without touching the user's `~/.bashrc`.
pub fn ensure_bash_init_file() -> Option<PathBuf> {
    let dir = crate::desk_api::desk_home().join("shell-init");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("init.bash");
    const SCRIPT: &str = r#"# Desk companion shell OSC 133 integration (auto-generated; preserves user bashrc).
[ -f /etc/bash.bashrc ] && . /etc/bash.bashrc
[ -f "$HOME/.bashrc" ] && . "$HOME/.bashrc"
__desk_in_cmd=0
__desk_ready=0
__desk_done() {
  local ec=$?
  if [ "$__desk_in_cmd" = 1 ] || [ "$__desk_ready" = 1 ]; then
    printf '\033]133;D;%d\007' "$ec"
    __desk_in_cmd=0
  fi
  __desk_ready=0
  return "$ec"
}
__desk_mark_ready() {
  __desk_ready=1
  printf '\033]133;A\007'
}
__desk_preexec() {
  [ "$__desk_ready" = 1 ] || return
  case "$BASH_COMMAND" in
    __desk_done*|__desk_mark_ready*) return ;;
  esac
  __desk_ready=0
  __desk_in_cmd=1
  printf '\033]133;C\007'
}
# Keep a user's DEBUG integration. Enter and PROMPT_COMMAND still bracket the command.
if [[ -z "$(trap -p DEBUG)" ]]; then
  trap '__desk_preexec' DEBUG
fi
if declare -p PROMPT_COMMAND 2>/dev/null | grep -q 'declare -a'; then
  PROMPT_COMMAND=(__desk_done "${PROMPT_COMMAND[@]}" __desk_mark_ready)
else
  __desk_pc="${PROMPT_COMMAND#;}"
  __desk_pc="${__desk_pc%;}"
  PROMPT_COMMAND="__desk_done${__desk_pc:+;${__desk_pc}};__desk_mark_ready"
fi
"#;
    if std::fs::read_to_string(&path).ok().as_deref() != Some(SCRIPT) {
        let tmp = dir.join(format!(".init.bash.tmp.{}", std::process::id()));
        std::fs::write(&tmp, SCRIPT).ok()?;
        std::fs::rename(&tmp, &path).ok()?;
    }
    Some(path)
}

/// Write a tiny ZDOTDIR wrapper for Zsh so companion shells emit OSC 133 via native `preexec`/`precmd`
/// while preserving the user's real `$ZDOTDIR` / `~/.zshrc`.
pub fn ensure_zsh_init_dir() -> Option<PathBuf> {
    let dir = crate::desk_api::desk_home().join("shell-init-zsh");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(".zshrc");
    const SCRIPT: &str = r#"# Desk companion shell OSC 133 integration for zsh (auto-generated).
if [ -n "${DESK_ORIG_ZDOTDIR:-}" ]; then
  ZDOTDIR="$DESK_ORIG_ZDOTDIR"
else
  unset ZDOTDIR
fi
unset DESK_ORIG_ZDOTDIR
[ -f "${ZDOTDIR:-$HOME}/.zshenv" ] && . "${ZDOTDIR:-$HOME}/.zshenv"
[ -f "${ZDOTDIR:-$HOME}/.zshrc" ] && . "${ZDOTDIR:-$HOME}/.zshrc"
__desk_in_cmd=0
__desk_preexec() {
  __desk_in_cmd=1
  printf '\033]133;C\007'
}
__desk_precmd() {
  local ec=$?
  if [ "$__desk_in_cmd" = 1 ]; then
    printf '\033]133;D;%d\007' "$ec"
    __desk_in_cmd=0
  fi
  printf '\033]133;A\007'
}
autoload -Uz add-zsh-hook
add-zsh-hook preexec __desk_preexec
add-zsh-hook precmd __desk_precmd
"#;
    if std::fs::read_to_string(&path).ok().as_deref() != Some(SCRIPT) {
        let tmp = dir.join(format!("..zshrc.tmp.{}", std::process::id()));
        std::fs::write(&tmp, SCRIPT).ok()?;
        std::fs::rename(&tmp, &path).ok()?;
    }
    Some(dir)
}

/// PowerShell prompt snippet emitting OSC 133;D;<exit> and OSC 133;A on each command completion.
pub const POWERSHELL_OSC133_INIT: &str = "function prompt { $ec = if ($?) { 0 } else { if ($LASTEXITCODE) { $LASTEXITCODE } else { 1 } }; [Console]::Write(\"$([char]27)]133;D;$ec`a$([char]27)]133;A`a\"); \"PS $($executionContext.SessionState.Path.CurrentLocation)> \" }";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_watch_does_not_capture_a_replacement_or_subsequent_command() {
        let spec = ShellWatchSpec {
            request_id: "staged".into(),
            stream_id: "app/one".into(),
            expect: Some("READY".into()),
            staged: true,
            on_done: false,
        };
        let mut tracker = ShellStreamTracker::default();
        let now = Instant::now();
        tracker.arm_watch(spec.clone());
        tracker.before_input();
        assert!(tracker.watch_status().is_none());
        tracker.notify_enter();
        assert!(!tracker.feed(b"\x1b]133;C\x07READY\x1b]133;D;0\x07", now));
        assert!(tracker.take_ready_delivery(now).is_none());

        tracker.arm_watch(spec);
        tracker.notify_enter();
        tracker.before_input();
        assert!(tracker.watch_status().is_some());
        assert!(!tracker.feed(b"\x1b]133;C\x07other\x1b]133;D;0\x07", now));
        assert!(tracker.watch_status().is_none());
    }

    #[test]
    fn ignores_staged_command_echo_and_idle_wait_until_exec_then_matches_expect() {
        let mut tracker = ShellStreamTracker::default();
        let t0 = Instant::now();
        tracker.arm_watch(ShellWatchSpec {
            request_id: "r1".into(),
            stream_id: "proj/auth".into(),
            expect: Some("Slack accepted|AUTH_OK".into()),
            staged: false,
            on_done: false,
        });

        // Shell startup prompt + staging the command containing the exact expect text must NOT trigger!
        assert!(!tracker.feed(b"\x1b]133;A\x07user@host:~$ echo \"Slack accepted\"", t0));
        assert!(
            tracker
                .take_ready_delivery(t0 + Duration::from_secs(600))
                .is_none()
        );

        // User keeps tab open for hours, then runs an unrelated command (`ls`) -> no match, stays armed.
        assert!(!tracker.feed(
            b"\r\n\x1b]133;C\x07README.md\r\nCargo.toml\r\n\x1b]133;D;0\x07\x1b]133;A\x07",
            t0 + Duration::from_secs(601)
        ));
        assert!(tracker.watch_status().is_some());
        assert!(
            tracker
                .take_ready_delivery(t0 + Duration::from_secs(602))
                .is_none()
        );

        // User finally runs the target command; ANSI-colored match + immediate exit delivers with exit 0.
        let t1 = t0 + Duration::from_secs(610);
        let ready = tracker.feed(
            b"\x1b]133;C\x07Validating token...\r\n\x1b[32mSlack accepted\x1b[0m workspace=demo\r\n\x1b]133;D;0\x07",
            t1,
        );
        assert!(ready);
        let d = tracker.take_ready_delivery(t1).expect("expected delivery");
        assert_eq!(d.stream_id, "proj/auth");
        assert_eq!(d.matched_pattern.as_deref(), Some("Slack accepted"));
        assert_eq!(d.exit_code, Some(0));
        let msg = d.format_agent_message();
        assert!(msg.contains("Companion shell matched `Slack accepted`, exit 0:"));
        assert!(msg.contains("Validating token..."));
        assert!(msg.contains("Slack accepted workspace=demo"));
        // Watch disarmed after one-shot delivery.
        assert!(tracker.watch_status().is_none());
    }

    #[test]
    fn expect_on_long_running_command_settles_and_delivers_trailing_lines() {
        let mut tracker = ShellStreamTracker::default();
        let t0 = Instant::now();
        tracker.arm_watch(ShellWatchSpec {
            request_id: "r2".into(),
            stream_id: "proj/dev".into(),
            expect: Some("listening on *".into()),
            staged: false,
            on_done: false,
        });

        tracker.feed(
            b"\x1b]133;C\x07Starting server...\r\nListening on :4321\r\n",
            t0,
        );
        // Not ready before settle deadline; trailing line printed 100ms later is captured too.
        assert!(
            tracker
                .take_ready_delivery(t0 + Duration::from_millis(100))
                .is_none()
        );
        tracker.feed(b"Ready in 210ms\r\n", t0 + Duration::from_millis(120));
        let d = tracker
            .take_ready_delivery(t0 + MATCH_SETTLE_DURATION)
            .expect("settled delivery");
        assert_eq!(d.matched_pattern.as_deref(), Some("listening on *"));
        assert_eq!(d.exit_code, None);
        assert!(d.format_agent_message().contains("Ready in 210ms"));
    }

    #[test]
    fn on_done_ignores_startup_and_empty_enter_then_reports_exit_code() {
        let mut tracker = ShellStreamTracker::default();
        let t0 = Instant::now();
        tracker.arm_watch(ShellWatchSpec {
            request_id: "r3".into(),
            stream_id: "proj/ops".into(),
            expect: None,
            staged: false,
            on_done: true,
        });

        // Startup 133;D/A before any command never triggers.
        assert!(!tracker.feed(b"\x1b]133;D;0\x07\x1b]133;A\x07$ ", t0));
        assert!(tracker.take_ready_delivery(t0).is_none());

        // Blank Enter resets cleanly back to WaitingForExec on next prompt.
        tracker.notify_enter();
        assert!(!tracker.feed(b"\r\n\x1b]133;A\x07$ ", t0));
        assert!(!tracker.watch_status().unwrap().capturing);

        tracker.notify_enter();
        assert!(!tracker.feed(b"\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ ", t0));
        assert!(!tracker.watch_status().unwrap().capturing);
        assert!(tracker.take_ready_delivery(t0).is_none());

        // Actual command runs and fails with exit 1 -> delivered immediately with exit 1.
        assert!(tracker.feed(
            b"\x1b]133;C\x07Job failed: permission denied\r\n\x1b]133;D;1\x07",
            t0
        ));
        let d = tracker.take_ready_delivery(t0).expect("on_done delivery");
        assert_eq!(d.exit_code, Some(1));
        assert!(d.format_agent_message().contains("exit 1:"));
        assert!(d.format_agent_message().contains("permission denied"));
    }

    #[test]
    fn split_osc_chunks_and_secret_redaction_and_carriage_returns_work() {
        let mut tracker = ShellStreamTracker::default();
        let t0 = Instant::now();
        tracker.arm_watch(ShellWatchSpec {
            request_id: "r4".into(),
            stream_id: "proj/sec".into(),
            expect: None,
            staged: false,
            on_done: true,
        });

        // Split OSC 133;C and OSC 133;D;0 across arbitrary chunk boundaries, plus ST terminator.
        tracker.feed(b"\x1b]13", t0);
        tracker.feed(b"3;C\x1b\\", t0);
        tracker.feed(
            b"progress 10%\rprogress 100%\r\nSaved xoxp-1234567890-abcdef123456 and Bearer eyJhbGciOiJIUzI1NiJ9.abcdef\r\n",
            t0,
        );
        tracker.feed(b"\x1b]133;D;", t0);
        assert!(tracker.feed(b"0\x07", t0));

        let d = tracker.take_ready_delivery(t0).expect("delivery");
        let msg = d.format_agent_message();
        assert!(!msg.contains("progress 10%"));
        assert!(msg.contains("progress 100%"));
        assert!(!msg.contains("xoxp-1234567890"));
        assert!(!msg.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(msg.contains("[REDACTED]"));
        assert!(msg.contains("Bearer [REDACTED]"));
    }

    #[test]
    fn powershell_enter_fallback_triggers_expect_and_on_done_without_133c() {
        let mut tracker = ShellStreamTracker::default();
        let t0 = Instant::now();
        tracker.arm_watch(ShellWatchSpec {
            request_id: "r5".into(),
            stream_id: "proj/win".into(),
            expect: Some("Successfully installed".into()),
            staged: false,
            on_done: true,
        });

        assert_eq!(
            POWERSHELL_OSC133_INIT.matches("$([char]27)]133;").count(),
            2
        );
        // Staged command echoed before Enter -> ignored.
        tracker.feed(
            b"PS C:\\> winget install --id Foo # Successfully installed",
            t0,
        );
        assert!(
            tracker
                .take_ready_delivery(t0 + Duration::from_secs(5))
                .is_none()
        );

        // User presses Enter -> PowerShell runs and emits 133;D;0 at next prompt.
        tracker.notify_enter();
        assert!(tracker.feed(
            b"\r\nDownloading...\r\nSuccessfully installed\r\n\x1b]133;D;0\x07\x1b]133;A\x07PS C:\\> ",
            t0 + Duration::from_secs(6)
        ));
        let d = tracker
            .take_ready_delivery(t0 + Duration::from_secs(6))
            .expect("win delivery");
        assert_eq!(d.matched_pattern.as_deref(), Some("Successfully installed"));
        assert_eq!(d.exit_code, Some(0));
    }

    #[test]
    fn redaction_leaves_normal_words_untouched() {
        let s = "skip-tests ok task-12345678901234567890 bearer short";
        assert_eq!(redact_secrets(s), s);
    }

    #[test]
    fn redact_and_cap_handle_multibyte_utf8_across_every_slice_boundary() {
        // Reproduces exact panic: '✓' (3 bytes U+2713) at bytes 139..142 so `i + 7 == 141`
        // landed inside the UTF-8 char when checking for `bearer ` at `i == 134`.
        let prefix = " ".repeat(139);
        let gh_output = format!(
            "{prefix}✓ Squashed and merged pull request #42 (feat: wave 1)\n✓ Deleted branch wave1\nBearer eyJhbGciOiJIUzI1NiJ9.abcdef0123456789\n✓ مراجعة مكتملة 🚀"
        );
        let redacted = redact_secrets(&gh_output);
        assert!(redacted.contains("✓ Squashed and merged pull request #42"));
        assert!(redacted.contains("Bearer [REDACTED]"));
        assert!(redacted.contains("✓ مراجعة مكتملة 🚀"));
        assert!(!redacted.contains("eyJhbGciOiJIUzI1NiJ9"));

        // Sweep every alignment 0..=8 before a 3-byte '✓' and 4-byte '🚀' to guarantee
        // `i + 7` can never panic regardless of byte offset.
        for pad in 0..=8 {
            let s = format!("{}a ✓ b 🚀 c", "x".repeat(pad));
            assert_eq!(redact_secrets(&s), s);
        }

        // Verify `sanitize_and_cap_output` truncates cleanly across multi-byte UTF-8 boundaries.
        let capped = sanitize_and_cap_output(&gh_output, 32);
        assert!(capped.starts_with("… (earlier output omitted)\n"));
        assert!(capped.contains("✓ مراجعة مكتملة 🚀"));
    }
}
