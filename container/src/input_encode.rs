use alacritty_terminal::term::TermMode;
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

/// Encode a crossterm key event into exact terminal bytes for an embedded harness PTY.
/// Preserves Shift+Enter, Ctrl+Enter, Shift+Tab, Alt+m (agy), Ctrl+*, arrows with modifiers,
/// and honors APP_CURSOR mode.
pub fn encode_key(event: KeyEvent, mode: TermMode) -> Option<Vec<u8>> {
    if event.kind == KeyEventKind::Release {
        return None;
    }

    let mods = event.modifiers;
    let shift = mods.contains(KeyModifiers::SHIFT);
    let alt = mods.contains(KeyModifiers::ALT);
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    let xterm_mod = 1 + (shift as u8) + (alt as u8 * 2) + (ctrl as u8 * 4);

    match event.code {
        KeyCode::Enter => {
            if xterm_mod > 1 {
                // CSI u encoding understood by tmux extended-keys, Claude Code, agy, Codex.
                Some(format!("\x1b[13;{xterm_mod}u").into_bytes())
            } else {
                Some(vec![b'\r'])
            }
        }
        KeyCode::Tab => {
            if shift && !ctrl && !alt {
                Some(b"\x1b[Z".to_vec())
            } else if xterm_mod > 1 {
                Some(format!("\x1b[9;{xterm_mod}u").into_bytes())
            } else {
                Some(vec![b'\t'])
            }
        }
        KeyCode::BackTab => Some(b"\x1b[Z".to_vec()),
        KeyCode::Backspace => {
            if ctrl && !alt {
                Some(vec![0x17]) // Ctrl+W / backward word kill or Ctrl+H? Standard terminal Ctrl+BS
            } else if alt {
                Some(vec![0x1b, 0x7f])
            } else {
                Some(vec![0x7f])
            }
        }
        KeyCode::Esc => Some(vec![0x1b]),
        KeyCode::Up => Some(encode_cursor('A', xterm_mod, mode)),
        KeyCode::Down => Some(encode_cursor('B', xterm_mod, mode)),
        KeyCode::Right => Some(encode_cursor('C', xterm_mod, mode)),
        KeyCode::Left => Some(encode_cursor('D', xterm_mod, mode)),
        KeyCode::Home => Some(encode_cursor('H', xterm_mod, mode)),
        KeyCode::End => Some(encode_cursor('F', xterm_mod, mode)),
        KeyCode::Insert => Some(encode_tilde(2, xterm_mod)),
        KeyCode::Delete => Some(encode_tilde(3, xterm_mod)),
        KeyCode::PageUp => Some(encode_tilde(5, xterm_mod)),
        KeyCode::PageDown => Some(encode_tilde(6, xterm_mod)),
        KeyCode::F(n) => Some(encode_fn(n, xterm_mod)),
        KeyCode::Char(c) => {
            if ctrl {
                let byte = ctrl_byte(c)?;
                if alt {
                    Some(vec![0x1b, byte])
                } else {
                    Some(vec![byte])
                }
            } else if alt {
                let mut out = Vec::with_capacity(5);
                out.push(0x1b);
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                Some(out)
            } else {
                let mut buf = [0u8; 4];
                Some(c.encode_utf8(&mut buf).as_bytes().to_vec())
            }
        }
        _ => None,
    }
}

fn encode_cursor(letter: char, xterm_mod: u8, mode: TermMode) -> Vec<u8> {
    if xterm_mod > 1 {
        format!("\x1b[1;{xterm_mod}{letter}").into_bytes()
    } else if mode.contains(TermMode::APP_CURSOR) {
        format!("\x1bO{letter}").into_bytes()
    } else {
        format!("\x1b[{letter}").into_bytes()
    }
}

fn encode_tilde(code: u8, xterm_mod: u8) -> Vec<u8> {
    if xterm_mod > 1 {
        format!("\x1b[{code};{xterm_mod}~").into_bytes()
    } else {
        format!("\x1b[{code}~").into_bytes()
    }
}

fn encode_fn(n: u8, xterm_mod: u8) -> Vec<u8> {
    match n {
        1..=4 => {
            let letter = match n {
                1 => 'P',
                2 => 'Q',
                3 => 'R',
                _ => 'S',
            };
            if xterm_mod > 1 {
                format!("\x1b[1;{xterm_mod}{letter}").into_bytes()
            } else {
                format!("\x1bO{letter}").into_bytes()
            }
        }
        5 => encode_tilde(15, xterm_mod),
        6 => encode_tilde(17, xterm_mod),
        7 => encode_tilde(18, xterm_mod),
        8 => encode_tilde(19, xterm_mod),
        9 => encode_tilde(20, xterm_mod),
        10 => encode_tilde(21, xterm_mod),
        11 => encode_tilde(23, xterm_mod),
        12 => encode_tilde(24, xterm_mod),
        _ => Vec::new(),
    }
}

fn ctrl_byte(c: char) -> Option<u8> {
    match c {
        ' ' | '@' | '2' => Some(0x00),
        'a'..='z' => Some((c as u8) - b'a' + 1),
        'A'..='Z' => Some((c as u8) - b'A' + 1),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '7' | '/' => Some(0x1f),
        '?' | '8' => Some(0x7f),
        _ => None,
    }
}

/// Encode pasted text, wrapping in bracketed paste markers when enabled by the inner terminal.
pub fn encode_paste(text: &str, mode: TermMode) -> Vec<u8> {
    // Strip embedded bracketed-paste end markers to avoid paste injection.
    let safe = text.replace("\x1b[201~", "");
    if mode.contains(TermMode::BRACKETED_PASTE) {
        let mut out = Vec::with_capacity(safe.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(safe.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        safe.into_bytes()
    }
}

/// Encode a pane-relative mouse event into SGR 1006 sequences when the inner app requested mouse tracking.
pub fn encode_mouse(
    event: MouseEvent,
    rel_col: u16,
    rel_row: u16,
    mode: TermMode,
) -> Option<Vec<u8>> {
    if !mode.intersects(TermMode::MOUSE_MODE) {
        return None;
    }

    let mods = event.modifiers;
    let mod_bits = (mods.contains(KeyModifiers::SHIFT) as u8 * 4)
        | (mods.contains(KeyModifiers::ALT) as u8 * 8)
        | (mods.contains(KeyModifiers::CONTROL) as u8 * 16);

    let (btn, suffix) = match event.kind {
        MouseEventKind::Down(MouseButton::Left) => (mod_bits, 'M'),
        MouseEventKind::Down(MouseButton::Middle) => (1 | mod_bits, 'M'),
        MouseEventKind::Down(MouseButton::Right) => (2 | mod_bits, 'M'),
        MouseEventKind::Up(MouseButton::Left) => (mod_bits, 'm'),
        MouseEventKind::Up(MouseButton::Middle) => (1 | mod_bits, 'm'),
        MouseEventKind::Up(MouseButton::Right) => (2 | mod_bits, 'm'),
        MouseEventKind::Drag(MouseButton::Left)
            if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) =>
        {
            (32 | mod_bits, 'M')
        }
        MouseEventKind::Drag(MouseButton::Right)
            if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) =>
        {
            (34 | mod_bits, 'M')
        }
        MouseEventKind::ScrollUp => (64 | mod_bits, 'M'),
        MouseEventKind::ScrollDown => (65 | mod_bits, 'M'),
        _ => return None,
    };

    let cx = rel_col + 1;
    let cy = rel_row + 1;
    Some(format!("\x1b[<{btn};{cx};{cy}{suffix}").into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_shift_enter_ctrl_keys_alt_m_and_arrows() {
        let normal = TermMode::default();
        let app = normal | TermMode::APP_CURSOR;

        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), normal),
            Some(b"\x1b[13;2u".to_vec())
        );
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), normal),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT), normal),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT), normal),
            Some(b"\x1bm".to_vec())
        );
        assert_eq!(
            encode_key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                normal
            ),
            Some(vec![0x03])
        );
        assert_eq!(
            encode_key(
                KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
                normal
            ),
            Some(vec![0x00])
        );
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), normal),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), app),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL), normal),
            Some(b"\x1b[1;5C".to_vec())
        );
    }

    #[test]
    fn encodes_bracketed_paste_and_strips_escape_breakout() {
        let bp = TermMode::BRACKETED_PASTE;
        assert_eq!(
            encode_paste("a\x1b[201~b", bp),
            b"\x1b[200~ab\x1b[201~".to_vec()
        );
        assert_eq!(encode_paste("plain", TermMode::NONE), b"plain".to_vec());
    }

    #[test]
    fn encodes_sgr_mouse_when_enabled() {
        let ev = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(encode_mouse(ev, 3, 2, TermMode::NONE), None);
        assert_eq!(
            encode_mouse(ev, 3, 2, TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE),
            Some(b"\x1b[<0;4;3M".to_vec())
        );
    }
}
