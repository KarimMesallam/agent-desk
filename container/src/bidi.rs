use std::sync::OnceLock;

use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::Rect;
use unicode_bidi::{BidiInfo, Level};
use unicode_width::UnicodeWidthStr;

static BIDI_ENABLED: OnceLock<bool> = OnceLock::new();

/// Harnesses that already run UAX #9 BiDi visual reordering internally before writing to their PTY
/// (Claude Code and any claude-like / `native_bidi: true` harness configured in `config.json`).
/// Skipping container BiDi inside their pane avoids double-reversing.
#[inline]
pub fn harness_handles_bidi_natively(agent: &str) -> bool {
    crate::config::harness_native_bidi(agent)
}

/// Whether visual UAX #9 BiDi reordering should run on the rendered buffer.
///
/// Windows Terminal (`WT_SESSION`), xterm, tmux, Alacritty, and Kitty do NOT run UAX #9 BiDi
/// reordering on cell grids, while Windows Terminal's DirectWrite renderer shapes contiguous
/// Arabic runs right-to-left. Placing RTL runs into visual left-to-right cell order lets
/// DirectWrite join every Arabic word natively while keeping numbers, Latin code, and borders
/// in exact alignment.
///
/// Terminals that already implement native BiDi reordering (VTE/GNOME Terminal, iTerm2,
/// Apple Terminal, WezTerm, Konsole, mlterm, mintty) are skipped unless `DESK_BIDI=1`.
pub fn is_enabled() -> bool {
    *BIDI_ENABLED.get_or_init(|| {
        if let Ok(val) = std::env::var("DESK_BIDI") {
            let v = val.trim().to_ascii_lowercase();
            if matches!(v.as_str(), "0" | "false" | "off" | "no") {
                return false;
            }
            if matches!(v.as_str(), "1" | "true" | "on" | "yes") {
                return true;
            }
        }
        // Windows Terminal explicitly lacks BiDi reordering (microsoft/terminal#538).
        if std::env::var_os("WT_SESSION").is_some() {
            return true;
        }
        // Skip terminals that already implement UAX #9 BiDi natively to avoid double-reversing.
        if std::env::var_os("VTE_VERSION").is_some() {
            return false;
        }
        if let Ok(prog) = std::env::var("TERM_PROGRAM") {
            let p = prog.to_ascii_lowercase();
            if matches!(
                p.as_str(),
                "apple_terminal" | "iterm.app" | "wezterm" | "mintty" | "mlterm" | "konsole"
            ) {
                return false;
            }
        }
        true
    })
}

/// Apply visual UAX #9 BiDi reordering to every buffer row containing RTL script characters
/// (when enabled for the current terminal), skipping any rectangles owned by native-BiDi harnesses
/// (such as Claude Code).
pub fn reorder_buffer_except(buf: &mut Buffer, skip_rects: &[Rect]) {
    if !is_enabled() {
        return;
    }
    reorder_buffer_always_except(buf, skip_rects);
}

#[cfg(test)]
pub fn reorder_buffer_always(buf: &mut Buffer) {
    reorder_buffer_always_except(buf, &[]);
}

/// Unconditional UAX #9 visual reordering across every border-isolated horizontal segment
/// of `buf` outside `skip_rects` that contains raw RTL script characters. Fast-paths ASCII rows.
pub fn reorder_buffer_always_except(buf: &mut Buffer, skip_rects: &[Rect]) {
    let area = buf.area;
    if area.width < 2 || area.height == 0 {
        return;
    }

    let x_start = area.x;
    let x_end = area.x + area.width;

    for y in area.y..area.y + area.height {
        // Ultra-fast scan: skip the entire row if it has zero RTL characters.
        let mut row_has_rtl = false;
        for x in x_start..x_end {
            if let Some(c) = buf[(x, y)].symbol().chars().next()
                && is_rtl_script(c)
            {
                row_has_rtl = true;
                break;
            }
        }
        if !row_has_rtl {
            continue;
        }

        // Split row at box-drawing / block border characters AND skip rects so panels, modals,
        // native-BiDi harnesses (Claude Code), and inner tables stay 100% isolated & column-locked.
        let mut seg_start = x_start;
        while seg_start < x_end {
            while seg_start < x_end
                && (is_border_cell(&buf[(seg_start, y)]) || in_any_rect(skip_rects, seg_start, y))
            {
                seg_start += 1;
            }
            let mut seg_end = seg_start;
            let mut seg_has_rtl = false;
            while seg_end < x_end
                && !is_border_cell(&buf[(seg_end, y)])
                && !in_any_rect(skip_rects, seg_end, y)
            {
                if !seg_has_rtl
                    && let Some(c) = buf[(seg_end, y)].symbol().chars().next()
                    && is_rtl_script(c)
                {
                    seg_has_rtl = true;
                }
                seg_end += 1;
            }
            if seg_has_rtl && seg_end > seg_start + 1 {
                reorder_segment(buf, y, seg_start, seg_end);
            }
            seg_start = seg_end;
        }
    }
}

#[inline]
fn in_any_rect(rects: &[Rect], x: u16, y: u16) -> bool {
    rects.iter().any(|r| {
        x >= r.x
            && x < r.x.saturating_add(r.width)
            && y >= r.y
            && y < r.y.saturating_add(r.height)
    })
}

struct DisplayUnit {
    lead: Cell,
    trail: Option<Cell>,
    rep: char,
}

fn reorder_segment(buf: &mut Buffer, y: u16, seg_start: u16, seg_end: u16) {
    // Group cells into atomic display units so 2-column wide glyphs stay paired with their
    // trailing continuation cell.
    let mut units: Vec<DisplayUnit> = Vec::with_capacity((seg_end - seg_start) as usize);
    let mut x = seg_start;
    while x < seg_end {
        let lead = buf[(x, y)].clone();
        let rep = lead.symbol().chars().next().unwrap_or(' ');
        let w = UnicodeWidthStr::width(lead.symbol());
        let trail = if w >= 2 && x + 1 < seg_end {
            x += 1;
            Some(buf[(x, y)].clone())
        } else {
            None
        };
        units.push(DisplayUnit { lead, trail, rep });
        x += 1;
    }

    // Preserve leading indentation and trailing padding so text never teleports to the far
    // right edge of wide panes.
    let content_start = units
        .iter()
        .position(|u| !is_blank_unit(u))
        .unwrap_or(units.len());
    let content_end = units
        .iter()
        .rposition(|u| !is_blank_unit(u))
        .map(|i| i + 1)
        .unwrap_or(content_start);
    if content_end <= content_start + 1 {
        return;
    }

    let content = &units[content_start..content_end];

    // Build UTF-8 string of representative chars + byte->unit lookup table.
    let mut text = String::with_capacity(content.len() * 2);
    let mut byte_to_unit: Vec<usize> = Vec::with_capacity(content.len() * 2);
    for (idx, u) in content.iter().enumerate() {
        let before = text.len();
        text.push(u.rep);
        for _ in before..text.len() {
            byte_to_unit.push(idx);
        }
    }

    // Use auto-RTL base direction ONLY for prose lines starting directly with an RTL letter
    // and not ending with code punctuation; code/diff/JSON lines use LTR base so syntax
    // punctuation (+, -, //, quotes, trailing commas) stays anchored in code order.
    let default_level = if is_rtl_prose(content) {
        None
    } else {
        Some(Level::ltr())
    };

    let bidi = BidiInfo::new(&text, default_level);
    let Some(para) = bidi.paragraphs.first() else {
        return;
    };
    let (levels, runs) = bidi.visual_runs(para, 0..text.len());

    let mut reordered: Vec<DisplayUnit> = Vec::with_capacity(content.len());
    for run in runs {
        if run.is_empty() {
            continue;
        }
        let u_start = byte_to_unit[run.start];
        let u_end = if run.end >= text.len() {
            content.len()
        } else {
            byte_to_unit[run.end]
        };
        let is_rtl = levels[run.start].is_rtl();
        if is_rtl {
            for idx in (u_start..u_end).rev() {
                let mut u = DisplayUnit {
                    lead: content[idx].lead.clone(),
                    trail: content[idx].trail.clone(),
                    rep: content[idx].rep,
                };
                if u.trail.is_none()
                    && let Some(mirrored) = mirror_bracket(u.lead.symbol())
                {
                    u.lead.set_char(mirrored);
                    u.rep = mirrored;
                }
                reordered.push(u);
            }
        } else {
            for idx in u_start..u_end {
                reordered.push(DisplayUnit {
                    lead: content[idx].lead.clone(),
                    trail: content[idx].trail.clone(),
                    rep: content[idx].rep,
                });
            }
        }
    }

    // Write reordered units back into the exact content column span.
    let mut write_x = seg_start;
    for u in &units[..content_start] {
        write_x += if u.trail.is_some() { 2 } else { 1 };
    }
    for u in reordered {
        if write_x < seg_end {
            buf[(write_x, y)] = u.lead;
            write_x += 1;
        }
        if let Some(t) = u.trail
            && write_x < seg_end
        {
            buf[(write_x, y)] = t;
            write_x += 1;
        }
    }
}

#[inline]
fn is_rtl_script(c: char) -> bool {
    c >= '\u{0590}'
        && matches!(
            c,
            '\u{0590}'..='\u{05FF}'
                | '\u{0600}'..='\u{06FF}'
                | '\u{0750}'..='\u{077F}'
                | '\u{08A0}'..='\u{08FF}'
        )
}

#[inline]
fn is_border_cell(cell: &Cell) -> bool {
    cell.symbol()
        .chars()
        .next()
        .is_some_and(|c| matches!(c, '\u{2500}'..='\u{259F}'))
}

#[inline]
fn is_blank_unit(u: &DisplayUnit) -> bool {
    u.trail.is_none() && (u.rep == ' ' || u.rep == '\t' || u.rep == '\0')
}

fn is_rtl_prose(content: &[DisplayUnit]) -> bool {
    let first_is_rtl = content.first().is_some_and(|u| is_rtl_script(u.rep));
    if !first_is_rtl {
        return false;
    }
    let last_is_code = content
        .last()
        .is_some_and(|u| matches!(u.rep, ',' | ';' | '{' | '}' | '[' | ']' | '"' | '\''));
    !last_is_code
}

/// UAX #9 Rule L4 bracket mirroring for characters rendered inside odd (RTL) runs.
#[inline]
fn mirror_bracket(sym: &str) -> Option<char> {
    match sym {
        "(" => Some(')'),
        ")" => Some('('),
        "[" => Some(']'),
        "]" => Some('['),
        "{" => Some('}'),
        "}" => Some('{'),
        "<" => Some('>'),
        ">" => Some('<'),
        "«" => Some('»'),
        "»" => Some('«'),
        "‹" => Some('›'),
        "›" => Some('‹'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Style};

    fn buf_row(s: &str) -> Buffer {
        let w = UnicodeWidthStr::width(s).max(1) as u16;
        let mut buf = Buffer::empty(Rect::new(0, 0, w, 1));
        buf.set_string(0, 0, s, Style::default());
        buf
    }

    fn read_row(buf: &Buffer) -> String {
        let mut out = String::new();
        let mut x = 0u16;
        while x < buf.area.width {
            let sym = buf[(x, 0)].symbol();
            out.push_str(sym);
            let w = UnicodeWidthStr::width(sym).max(1) as u16;
            x += w;
        }
        out
    }

    #[test]
    fn reorders_arabic_diff_strings_with_numbers_accurately() {
        let line1 = r#"  { id: "s-dip", name: "دبلومة التسويق 3 في 1", price"#;
        let mut b1 = buf_row(line1);
        reorder_buffer_always(&mut b1);
        assert_eq!(
            read_row(&b1),
            r#"  { id: "s-dip", name: "1 يف 3 قيوستلا ةمولبد", price"#
        );

        let line2 = r#"  { id: "s-other", name: "كورس تاني", price: 1000, cu"#;
        let mut b2 = buf_row(line2);
        reorder_buffer_always(&mut b2);
        assert_eq!(
            read_row(&b2),
            r#"  { id: "s-other", name: "ينات سروك", price: 1000, cu"#
        );
    }

    #[test]
    fn keeps_diff_markers_code_syntax_and_panel_borders_locked() {
        let row = r#"│+  "كورس تاني",    │  مرحبا بكم في React   │"#;
        let mut b = buf_row(row);
        reorder_buffer_always(&mut b);
        let got = read_row(&b);
        assert_eq!(
            got,
            r#"│+  "ينات سروك",    │  React يف مكب ابحرم   │"#
        );
        // Verify panel borders stayed at exact original column indices.
        assert_eq!(b[(0, 0)].symbol(), "│");
        assert_eq!(b[(20, 0)].symbol(), "│");
        assert_eq!(b[(44, 0)].symbol(), "│");
    }

    #[test]
    fn mirrors_parentheses_inside_rtl_runs_and_preserves_numbers() {
        let line = "  مرحبا (اختبار 2026)   ";
        let mut b = buf_row(line);
        reorder_buffer_always(&mut b);
        assert_eq!(read_row(&b), "  (2026 رابتخا) ابحرم   ");
    }

    #[test]
    fn preserves_cell_styles_wide_emojis_and_combining_marks() {
        // Style attached to 'ك' must travel with 'ك' to its visual column.
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 1));
        buf.set_string(0, 0, "🚀 كورس     ", Style::default());
        buf[(3, 0)].set_style(Style::default().fg(Color::Yellow)); // 'ك'
        reorder_buffer_always(&mut buf);

        assert_eq!(buf[(0, 0)].symbol(), "🚀");
        assert_eq!(read_row(&buf), "🚀 سروك     ");
        // 'ك' moved from logical col 3 to visual col 6, carrying its Yellow fg!
        assert_eq!(buf[(6, 0)].symbol(), "ك");
        assert_eq!(buf[(6, 0)].fg, Color::Yellow);

        // Combining haraka stays attached to its base letter.
        let mut hbuf = Buffer::empty(Rect::new(0, 0, 6, 1));
        hbuf.set_string(0, 0, "مَرْحَ", Style::default());
        reorder_buffer_always(&mut hbuf);
        assert_eq!(hbuf[(0, 0)].symbol(), "حَ");
        assert_eq!(hbuf[(1, 0)].symbol(), "رْ");
        assert_eq!(hbuf[(2, 0)].symbol(), "مَ");
    }

    #[test]
    fn leaves_ascii_and_pre_shaped_presentation_forms_untouched() {
        let ascii = "const x = 42; // hello world";
        let mut b = buf_row(ascii);
        reorder_buffer_always(&mut b);
        assert_eq!(read_row(&b), ascii);

        // Pre-shaped Presentation Forms-B should never be double-reversed.
        let shaped = "ﺲﺭﻮﻛ";
        let mut sb = buf_row(shaped);
        reorder_buffer_always(&mut sb);
        assert_eq!(read_row(&sb), shaped);
    }

    #[test]
    fn skips_claude_code_pane_while_reordering_adjacent_agy_and_inspector_panes() {
        // Left pane (cols 1..25): Claude Code already emitted visual-order Arabic (`ينات سروك`).
        // Right pane (cols 27..45): agy/Diff emitted logical Arabic (`كورس تاني`).
        let row = "│   ينات سروك           │  كورس تاني      │";
        let mut b = buf_row(row);
        let claude_inner = Rect::new(1, 0, 23, 1);
        reorder_buffer_always_except(&mut b, &[claude_inner]);
        let got = read_row(&b);
        // Claude pane MUST stay `ينات سروك` (NOT double-reversed!), while right pane becomes `ينات سروك`!
        assert_eq!(got, "│   ينات سروك           │  ينات سروك      │");
    }
}
