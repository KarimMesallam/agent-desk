use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

static KBD_ENHANCED: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// RAII terminal mode guard: always restores cooked mode, alt screen, mouse, paste, and keyboard
/// enhancement flags on normal drop OR panic so the outer terminal is never wedged.
pub struct TerminalGuard {
    pub terminal: Terminal<CrosstermBackend<io::Stdout>>,
}

impl TerminalGuard {
    pub fn enter() -> io::Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        ACTIVE.store(true, Ordering::SeqCst);

        let mut stdout = io::stdout();
        execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange,
        )?;

        // Negotiate Kitty keyboard protocol (CSI u) where supported (Windows Terminal v1.22+,
        // WezTerm, Kitty, Ghostty). Safe no-op if unsupported.
        let kbd_ok = execute!(
            stdout,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
            )
        )
        .is_ok();
        KBD_ENHANCED.store(kbd_ok, Ordering::SeqCst);

        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;
        terminal.clear()?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

pub fn restore_terminal() {
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut stdout = io::stdout();
    if KBD_ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = execute!(stdout, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        stdout,
        DisableFocusChange,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        crossterm::cursor::Show,
    );
    let _ = disable_raw_mode();
    let _ = stdout.flush();
}

/// Append a timestamped panic / fatal I/O diagnostic line to `<desk_home>/ui-crash.log`
/// (best-effort; never panics or blocks teardown).
pub fn log_crash(kind: &str, detail: &str) {
    #[cfg(not(test))]
    {
        use std::fs::OpenOptions;
        use std::time::{SystemTime, UNIX_EPOCH};
        let path = crate::desk_api::desk_home().join("ui-crash.log");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
            let clean = detail.replace('\n', " | ");
            let _ = writeln!(f, "[ts={ts}] pid={} {kind}: {clean}", std::process::id());
        }
    }
    #[cfg(test)]
    {
        let _ = (kind, detail);
    }
}

fn install_panic_hook() {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        log_crash("panic", &format!("{info}"));
        prev(info);
    }));
}

/// Forward an OSC 52 clipboard write straight to the outer terminal (Windows Terminal -> Windows clipboard).
pub fn emit_osc52(text: &str) {
    let encoded = base64_encode(text.as_bytes());
    let mut stdout = io::stdout();
    let _ = write!(stdout, "\x1b]52;c;{encoded}\x07");
    let _ = stdout.flush();
}

/// Copy `text` to the host clipboard via OSC 52 (UTF-8 safe in Windows Terminal, iTerm2, WezTerm,
/// Kitty, SSH), mirroring into `pbcopy` on macOS and `tmux load-buffer -w` when nested inside tmux.
pub fn copy_to_clipboard(text: &str) {
    #[cfg(test)]
    {
        let _ = text;
    }
    #[cfg(not(test))]
    {
        emit_osc52(text);
        #[cfg(target_os = "macos")]
        {
            let owned = text.to_string();
            let _ = std::thread::Builder::new()
                .name("clip-pbcopy".into())
                .spawn(move || {
                    if let Ok(mut child) = std::process::Command::new("pbcopy")
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                    {
                        if let Some(mut stdin) = child.stdin.take() {
                            let _ = stdin.write_all(owned.as_bytes());
                        }
                        let _ = child.wait();
                    }
                });
        }
        if std::env::var_os("TMUX").is_some() {
            let owned = text.to_string();
            let _ = std::thread::Builder::new()
                .name("clip-tmux".into())
                .spawn(move || {
                    if let Ok(mut child) = std::process::Command::new("tmux")
                        .args(["load-buffer", "-w", "-"])
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                    {
                        if let Some(mut stdin) = child.stdin.take() {
                            let _ = stdin.write_all(owned.as_bytes());
                        }
                        let _ = child.wait();
                    }
                });
        }
    }
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::base64_encode;

    #[test]
    fn base64_matches_rfc4648() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"desk container"), "ZGVzayBjb250YWluZXI=");
    }
}
