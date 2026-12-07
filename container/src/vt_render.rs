use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{RenderableContent, TermMode};
use alacritty_terminal::vte::ansi::{Color as VteColor, CursorShape, NamedColor};
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use unicode_width::UnicodeWidthChar;

use crate::links::LinkHit;

pub const DEFAULT_BG: Color = Color::Rgb(0x0F, 0x11, 0x13);
pub const DEFAULT_FG: Color = Color::Rgb(0xED, 0xEF, 0xF2);
pub const CURSOR_BG: Color = Color::Rgb(0xF4, 0xB7, 0x40);
pub const CURSOR_FG: Color = Color::Rgb(0x1A, 0x13, 0x00);

/// Paint an `alacritty_terminal::Term` viewport straight into a `ratatui::Buffer` rectangle.
/// Returns any explicit OSC 8 hyperlinks encountered so they become clickable alongside auto-detected URLs.
pub fn render_term<T: EventListener>(
    term: &Term<T>,
    area: Rect,
    buf: &mut Buffer,
    focused: bool,
) -> Vec<LinkHit> {
    let mut osc8_links: Vec<LinkHit> = Vec::new();
    if area.width == 0 || area.height == 0 {
        return osc8_links;
    }

    // Clear target region with Desk's ground color first so stale cells and skip flags never bleed through.
    let base_style = Style::default().fg(DEFAULT_FG).bg(DEFAULT_BG);
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            let cell = &mut buf[(x, y)];
            cell.set_char(' ');
            cell.set_style(base_style);
            cell.set_diff_option(CellDiffOption::default());
        }
    }

    let content: RenderableContent<'_> = term.renderable_content();
    let display_offset = content.display_offset;
    let screen_lines = term.screen_lines();
    let cols = term.columns();

    let rows_to_draw = (area.height as usize).min(screen_lines);
    let cols_to_draw = (area.width as usize).min(cols);

    for row in 0..rows_to_draw {
        let grid_line = Line(row as i32 - display_offset as i32);
        let grid_row = &term.grid()[grid_line];
        let buf_y = area.y + row as u16;

        for col in 0..cols_to_draw {
            let cell = &grid_row[Column(col)];
            let buf_x = area.x + col as u16;
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                // Mark the trailing half of a 2-column glyph as skipped so ratatui's Buffer::diff
                // does not reposition the cursor onto it and overwrite/desync the rest of the row.
                let dst = &mut buf[(buf_x, buf_y)];
                dst.set_char(' ');
                dst.set_style(base_style);
                dst.set_diff_option(CellDiffOption::Skip);
                continue;
            }
            if cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                let dst = &mut buf[(buf_x, buf_y)];
                dst.set_char(' ');
                dst.set_style(Style::default().fg(map_color(cell.fg)).bg(map_color(cell.bg)));
                dst.set_diff_option(CellDiffOption::default());
                continue;
            }

            let mut fg = map_color(cell.fg);
            let mut bg = map_color(cell.bg);
            let mut mods = Modifier::empty();

            if cell.flags.contains(Flags::BOLD) {
                mods |= Modifier::BOLD;
            }
            if cell.flags.contains(Flags::DIM) {
                mods |= Modifier::DIM;
            }
            if cell.flags.contains(Flags::ITALIC) {
                mods |= Modifier::ITALIC;
            }
            if cell.flags.intersects(Flags::ALL_UNDERLINES) {
                mods |= Modifier::UNDERLINED;
            }
            if cell.flags.contains(Flags::STRIKEOUT) {
                mods |= Modifier::CROSSED_OUT;
            }
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.flags.contains(Flags::HIDDEN) {
                fg = bg;
            }

            let style = Style::default().fg(fg).bg(bg).add_modifier(mods);

            if let Some(hl) = cell.hyperlink() {
                let uri = hl.uri();
                if uri.starts_with("http://") || uri.starts_with("https://") {
                    if let Some(last) = osc8_links.last_mut()
                        && last.url == uri
                        && let Some(span) = last.spans.last_mut()
                        && span.0 == buf_y
                        && span.2 == buf_x
                    {
                        span.2 = buf_x + 1;
                    } else {
                        osc8_links.push(LinkHit {
                            url: uri.to_string(),
                            spans: vec![(buf_y, buf_x, buf_x + 1)],
                        });
                    }
                }
            }

            // Sanitize control characters (notably literal `\t` stored by alacritty_terminal for
            // copy-paste preservation) to `' '` so raw tabs never jump outer-terminal tab stops
            // and leave ghost characters behind, and clamp 2-column glyphs at the right pane edge.
            let mut ch = if cell.c.is_control() { ' ' } else { cell.c };
            if col + 1 == cols_to_draw && ch.width().unwrap_or(0) > 1 {
                ch = ' ';
            }

            if let Some(extra) = cell.zerowidth()
                && !extra.is_empty()
            {
                let mut s = String::with_capacity(1 + extra.len());
                s.push(ch);
                for &zw in extra {
                    if !zw.is_control() {
                        s.push(zw);
                    }
                }
                let dst = &mut buf[(buf_x, buf_y)];
                dst.set_symbol(&s)
                    .set_style(style)
                    .set_diff_option(CellDiffOption::default());
            } else {
                let dst = &mut buf[(buf_x, buf_y)];
                dst.set_char(ch)
                    .set_style(style)
                    .set_diff_option(CellDiffOption::default());
            }
        }
    }

    // Highlight cursor cell cleanly when this pane is focused and at the live bottom.
    let cursor = content.cursor;
    if focused
        && display_offset == 0
        && content.mode.contains(TermMode::SHOW_CURSOR)
        && cursor.shape != CursorShape::Hidden
    {
        let cy = cursor.point.line.0;
        let cx = cursor.point.column.0;
        if cy >= 0 && (cy as usize) < rows_to_draw && cx < cols_to_draw {
            let cell = &mut buf[(area.x + cx as u16, area.y + cy as u16)];
            cell.set_style(Style::default().fg(CURSOR_FG).bg(CURSOR_BG));
        }
    }
    osc8_links
}

fn map_color(color: VteColor) -> Color {
    match color {
        VteColor::Spec(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
        VteColor::Indexed(idx) => Color::Indexed(idx),
        VteColor::Named(named) => match named {
            NamedColor::Black | NamedColor::DimBlack => Color::Indexed(0),
            NamedColor::Red | NamedColor::DimRed => Color::Indexed(1),
            NamedColor::Green | NamedColor::DimGreen => Color::Indexed(2),
            NamedColor::Yellow | NamedColor::DimYellow => Color::Indexed(3),
            NamedColor::Blue | NamedColor::DimBlue => Color::Indexed(4),
            NamedColor::Magenta | NamedColor::DimMagenta => Color::Indexed(5),
            NamedColor::Cyan | NamedColor::DimCyan => Color::Indexed(6),
            NamedColor::White | NamedColor::DimWhite => Color::Indexed(7),
            NamedColor::BrightBlack => Color::Indexed(8),
            NamedColor::BrightRed => Color::Indexed(9),
            NamedColor::BrightGreen => Color::Indexed(10),
            NamedColor::BrightYellow => Color::Indexed(11),
            NamedColor::BrightBlue => Color::Indexed(12),
            NamedColor::BrightMagenta => Color::Indexed(13),
            NamedColor::BrightCyan => Color::Indexed(14),
            NamedColor::BrightWhite => Color::Indexed(15),
            NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground => {
                DEFAULT_FG
            }
            NamedColor::Background => DEFAULT_BG,
            NamedColor::Cursor => CURSOR_BG,
        },
    }
}

/// Snapshot of a CLI harness's bottom prompt box inside `alacritty_terminal::Term`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptBoxState {
    pub has_draft: bool,
    /// Number of inner lines inside the prompt box (`bot - top - 1`).
    pub inner_lines: usize,
    /// 0-based line index of the terminal cursor inside the prompt box, when inside it.
    pub cursor_line_in_box: Option<usize>,
    /// Fast FNV-1a hash of visible non-placeholder characters inside the prompt box.
    pub content_hash: u64,
}

/// Inspect the live bottom prompt box of an embedded CLI harness (`claude`, `agy`, `codex`, etc.)
/// inside `alacritty_terminal::Term` to detect unsent user input without false positives from dim
/// placeholders or selection menus.
pub fn inspect_prompt_box<T: EventListener>(term: &Term<T>) -> Option<PromptBoxState> {
    let screen_lines = term.screen_lines();
    let cols = term.columns();
    if screen_lines < 4 || cols < 16 {
        return None;
    }

    let grid = term.grid();
    let is_rule_row = |row: usize| -> bool {
        let grid_row = &grid[Line(row as i32)];
        let mut rule_chars = 0usize;
        for c in 0..cols {
            if matches!(
                grid_row[Column(c)].c,
                '─' | '━' | '═' | '╭' | '╮' | '╰' | '╯' | '┌' | '┐' | '└' | '┘'
            ) {
                rule_chars += 1;
            }
        }
        rule_chars >= 16 && rule_chars * 2 >= cols.min(32)
    };

    // Scan bottom section of the viewport for the prompt box's horizontal rules (supports tall multiline drafts).
    let search_start = screen_lines.saturating_sub(36);
    let rule_rows: Vec<usize> = (search_start..screen_lines)
        .filter(|&r| is_rule_row(r))
        .collect();
    if rule_rows.len() < 2 {
        return inspect_opencode_prompt_box(grid, screen_lines, cols);
    }

    // Check pairs from the bottom up (prompt box sits near the bottom with 1..=28 inner rows).
    for pair in rule_rows.windows(2).rev() {
        let top = pair[0];
        let bot = pair[1];
        if bot <= top + 1 || bot - top > 29 || screen_lines - bot > 10 {
            continue;
        }
        let first_row = &grid[Line((top + 1) as i32)];
        // Prompt marker (`❯`, `>`, `›`) appears at the left edge (col 0..=6, allowing optional `│` border).
        let mut prompt_col = None;
        for c in 0..cols.min(7) {
            let ch = first_row[Column(c)].c;
            if matches!(ch, '❯' | '>' | '›') {
                prompt_col = Some(c);
                break;
            }
            if !ch.is_whitespace() && ch != '\u{a0}' && ch != '│' {
                break;
            }
        }
        let cursor_row = grid.cursor.point.line.0;
        let cursor_line_in_box = if cursor_row >= (top + 1) as i32 && cursor_row < bot as i32 {
            Some((cursor_row as usize) - (top + 1))
        } else {
            None
        };
        let has_pi_footer = ((bot + 1)..screen_lines.min(bot + 5)).any(|r_idx| {
            let row = &grid[Line(r_idx as i32)];
            let mut s = String::new();
            for c in 0..cols {
                let ch = row[Column(c)].c;
                if ch != '\0' {
                    s.push(ch);
                }
            }
            if let Some(pos) = s.find("%/") {
                let before = s[..pos].trim_end();
                let after = &s[pos + 2..];
                let has_digit_before = before
                    .chars()
                    .last()
                    .is_some_and(|ch| ch.is_ascii_digit());
                let after_tok = after.split_whitespace().next().unwrap_or("");
                let has_window_after = after_tok
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_digit())
                    && after_tok.ends_with(['k', 'K', 'm', 'M']);
                has_digit_before && has_window_after
            } else {
                false
            }
        });
        // Accept markerless ruled prompt boxes (Pi) only when the live cursor is inside the box
        // or Pi's `NN.N%/262k` status footer sits directly beneath it.
        let first_inner_start = match prompt_col {
            Some(pcol) => pcol + 1,
            None if cursor_line_in_box.is_some() || has_pi_footer => 0,
            None => continue,
        };

        // Guard against numbered choice menus (`❯ 1. Yes` / `  2. No`).
        if looks_like_numbered_choice(first_row, first_inner_start, cols)
            && top + 2 < bot
            && looks_like_numbered_choice(&grid[Line((top + 2) as i32)], 0, cols)
        {
            return None;
        }

        // Any non-whitespace, non-dim/non-placeholder cell inside the box is a real unsent draft.
        let mut has_draft = false;
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for row_idx in (top + 1)..bot {
            let r = &grid[Line(row_idx as i32)];
            let start_c = if row_idx == top + 1 {
                first_inner_start
            } else {
                0
            };
            for c in start_c..cols {
                let cell = &r[Column(c)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                    || cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let ch = cell.c;
                if ch == '\0' || ch == '\u{a0}' || ch == '│' || ch.is_whitespace() {
                    continue;
                }
                if !is_placeholder_cell(cell.flags, cell.fg) {
                    has_draft = true;
                    hash ^= (row_idx as u64).wrapping_mul(31) ^ (ch as u64);
                    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
                }
            }
        }
        return Some(PromptBoxState {
            has_draft,
            inner_lines: bot - top - 1,
            cursor_line_in_box,
            content_hash: hash,
        });
    }

    inspect_opencode_prompt_box(grid, screen_lines, cols)
}

/// Detect OpenCode v2's prompt box: contiguous `┃` left-bar rows sitting directly above a
/// `╹▀▀▀▀…` bottom border near the viewport bottom, with the bottom-most `┃` row carrying the
/// `Build · Model` byline and the rows above it holding the prompt input.
fn inspect_opencode_prompt_box(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    screen_lines: usize,
    cols: usize,
) -> Option<PromptBoxState> {
    let is_bottom_bar = |row: usize| -> bool {
        let r = &grid[Line(row as i32)];
        let mut bar_chars = 0usize;
        let mut saw_corner_or_bar = false;
        for c in 0..cols {
            let ch = r[Column(c)].c;
            if !saw_corner_or_bar {
                if ch == '\0' || ch.is_whitespace() {
                    continue;
                }
                if ch == '╹' || ch == '▀' {
                    saw_corner_or_bar = true;
                    if ch == '▀' {
                        bar_chars += 1;
                    }
                } else {
                    return false;
                }
            } else if ch == '▀' {
                bar_chars += 1;
            }
        }
        bar_chars >= 16
    };
    let bar_col_of = |row: usize| -> Option<usize> {
        let r = &grid[Line(row as i32)];
        for c in 0..cols.min(5) {
            let ch = r[Column(c)].c;
            if ch == '┃' {
                return Some(c);
            }
            if ch != '\0' && !ch.is_whitespace() {
                return None;
            }
        }
        None
    };

    let search_from = screen_lines.saturating_sub(6);
    let bot = (search_from..screen_lines).rev().find(|&r| is_bottom_bar(r))?;
    let mut top = bot;
    let mut left_col = None;
    while top > 0 && bot - (top - 1) <= 29 {
        if let Some(col) = bar_col_of(top - 1) {
            left_col = Some(col);
            top -= 1;
        } else {
            break;
        }
    }
    let bar_col = left_col?;
    // Need at least 1 input row + 1 byline row (`Build · ...`) above `╹▀▀▀`.
    if bot.saturating_sub(top) < 2 {
        return None;
    }
    let input_end = bot - 1;
    let mut has_draft = false;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for row_idx in top..input_end {
        let r = &grid[Line(row_idx as i32)];
        for c in (bar_col + 1)..cols {
            let cell = &r[Column(c)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                || cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let ch = cell.c;
            if ch == '\0' || ch == '\u{a0}' || ch.is_whitespace() {
                continue;
            }
            if !is_placeholder_cell(cell.flags, cell.fg) {
                has_draft = true;
                hash ^= (row_idx as u64).wrapping_mul(31) ^ (ch as u64);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
    let cursor_row = grid.cursor.point.line.0;
    let cursor_line_in_box = if cursor_row >= top as i32 && cursor_row < input_end as i32 {
        Some((cursor_row as usize) - top)
    } else {
        None
    };
    Some(PromptBoxState {
        has_draft,
        inner_lines: input_end - top,
        cursor_line_in_box,
        content_hash: hash,
    })
}

/// Returns:
/// - `Some(true)`  -> recognized prompt box contains non-placeholder typed text (unsent draft)
/// - `Some(false)` -> recognized prompt box is empty (or contains dim/gray placeholder text only)
/// - `None`        -> no recognizable prompt box is visible (fall back to keystroke tracker)
pub fn detect_prompt_draft<T: EventListener>(term: &Term<T>) -> Option<bool> {
    inspect_prompt_box(term).map(|p| p.has_draft)
}

fn looks_like_numbered_choice(
    row: &alacritty_terminal::grid::Row<alacritty_terminal::term::cell::Cell>,
    start_c: usize,
    cols: usize,
) -> bool {
    let mut s = String::new();
    for c in start_c..cols.min(start_c + 12) {
        let ch = row[Column(c)].c;
        if ch != '\0' {
            s.push(ch);
        }
    }
    let t = s.trim_start();
    let mut chars = t.chars();
    matches!(
        (chars.next(), chars.next(), chars.next()),
        (Some('1'..='9'), Some('.'), Some(' '))
    )
}

fn is_placeholder_cell(flags: Flags, fg: VteColor) -> bool {
    if flags.contains(Flags::DIM) {
        return true;
    }
    match fg {
        VteColor::Named(NamedColor::BrightBlack | NamedColor::DimForeground) => true,
        VteColor::Indexed(8 | 238..=248) => true,
        VteColor::Spec(rgb) => {
            rgb.r.abs_diff(rgb.g) <= 10 && rgb.g.abs_diff(rgb.b) <= 10 && rgb.r <= 145
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::Processor;

    struct SimpleDims(usize, usize);
    impl Dimensions for SimpleDims {
        fn total_lines(&self) -> usize {
            self.1
        }
        fn screen_lines(&self) -> usize {
            self.1
        }
        fn columns(&self) -> usize {
            self.0
        }
    }

    #[test]
    fn renders_truecolor_and_alt_screen_accurately() {
        let mut term = Term::new(Config::default(), &SimpleDims(20, 4), VoidListener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"\x1b[38;2;244;183;64mHello\x1b[0m");

        let area = Rect::new(0, 0, 20, 4);
        let mut buf = Buffer::empty(area);
        render_term(&term, area, &mut buf, true);

        assert_eq!(buf[(0, 0)].symbol(), "H");
        assert_eq!(buf[(0, 0)].fg, Color::Rgb(244, 183, 64));
        assert_eq!(buf[(4, 0)].symbol(), "o");
        // Cursor sits at column 5 when focused.
        assert_eq!(buf[(5, 0)].bg, CURSOR_BG);

        // Alternate screen switches cleanly (moving home) and restores main screen back.
        parser.advance(&mut term, b"\x1b[?1049h\x1b[HALT");
        render_term(&term, area, &mut buf, false);
        assert_eq!(buf[(0, 0)].symbol(), "A");
        assert_eq!(buf[(2, 0)].symbol(), "T");

        parser.advance(&mut term, b"\x1b[?1049l");
        render_term(&term, area, &mut buf, false);
        assert_eq!(buf[(0, 0)].symbol(), "H");
    }

    #[test]
    fn detects_unsent_drafts_in_claude_and_agy_prompts_without_placeholder_false_positives() {
        let rule = "─".repeat(50);

        // 1) Empty claude prompt with dim placeholder -> Some(false)
        let mut t1 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let mut p: Processor = Processor::new();
        let empty_claude = format!(
            "\x1b[6;1H{rule}\r\n❯\u{a0}\x1b[2mTry \"fix auth\"\x1b[0m\r\n{rule}\r\n  INSERT Opus"
        );
        p.advance(&mut t1, empty_claude.as_bytes());
        assert_eq!(detect_prompt_draft(&t1), Some(false));

        // 2) Typed claude draft -> Some(true)
        let mut t2 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let draft_claude = format!("\x1b[6;1H{rule}\r\n❯ fix the billing bug\r\n{rule}\r\n  INSERT");
        p.advance(&mut t2, draft_claude.as_bytes());
        assert_eq!(detect_prompt_draft(&t2), Some(true));

        // 3) Empty agy prompt -> Some(false)
        let mut t3 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let empty_agy = format!("\x1b[7;1H{rule}\r\n\x1b[94m>\x1b[39m \r\n{rule}\r\n? for shortcuts");
        p.advance(&mut t3, empty_agy.as_bytes());
        assert_eq!(detect_prompt_draft(&t3), Some(false));

        // 4) Non-empty agy prompt -> Some(true)
        let mut t4 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let draft_agy =
            format!("\x1b[7;1H{rule}\r\n\x1b[94m>\x1b[39m refactor the parser\r\n{rule}\r\n? for shortcuts");
        p.advance(&mut t4, draft_agy.as_bytes());
        assert_eq!(detect_prompt_draft(&t4), Some(true));

        // 5) Claude numbered permission menu -> None (NOT treated as a draft!)
        let mut t5 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let menu = format!("\x1b[5;1H{rule}\r\n❯ 1. Yes\r\n  2. No\r\n{rule}");
        p.advance(&mut t5, menu.as_bytes());
        assert_eq!(detect_prompt_draft(&t5), None);

        // 6) Multiline draft reports exact inner_lines and cursor_line_in_box
        let mut t6 = Term::new(Config::default(), &SimpleDims(60, 14), VoidListener);
        let multi = format!(
            "\x1b[4;1H{rule}\r\n❯ line one\r\n  line two\r\n  line three\r\n{rule}\x1b[6;6H"
        );
        p.advance(&mut t6, multi.as_bytes());
        let box_st = inspect_prompt_box(&t6).expect("multiline box detected");
        assert!(box_st.has_draft);
        assert_eq!(box_st.inner_lines, 3);
        assert_eq!(box_st.cursor_line_in_box, Some(1));

        // 7) OpenCode prompt box (`┃` left bar + `╹▀▀▀` bottom border): empty vs typed draft
        let oc_bar = format!("  ╹{}", "▀".repeat(40));
        let mut t7 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let empty_oc = format!(
            "\x1b[6;1H  ┃\r\n  ┃  Build · Local Model\r\n{oc_bar}\r\n   53.5K (20%)  ctrl+p commands"
        );
        p.advance(&mut t7, empty_oc.as_bytes());
        assert_eq!(detect_prompt_draft(&t7), Some(false));

        let mut t8 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let draft_oc = format!(
            "\x1b[5;1H  ┃  line one\r\n  ┃  line two\r\n  ┃  Build · Local Model\r\n{oc_bar}\x1b[6;10H"
        );
        p.advance(&mut t8, draft_oc.as_bytes());
        let oc_st = inspect_prompt_box(&t8).expect("opencode box detected");
        assert!(oc_st.has_draft);
        assert_eq!(oc_st.inner_lines, 2);
        assert_eq!(oc_st.cursor_line_in_box, Some(1));

        // 8) Rounded box (Gemini CLI / Qwen Code): empty vs typed draft
        let rtop = format!("╭{}╮", "─".repeat(40));
        let rbot = format!("╰{}╯", "─".repeat(40));
        let mut t9 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let empty_gem = format!("\x1b[6;1H{rtop}\r\n│ >                                      │\r\n{rbot}");
        p.advance(&mut t9, empty_gem.as_bytes());
        assert_eq!(detect_prompt_draft(&t9), Some(false));

        let mut t10 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let draft_gem = format!("\x1b[6;1H{rtop}\r\n│ > inspect the router                   │\r\n{rbot}");
        p.advance(&mut t10, draft_gem.as_bytes());
        assert_eq!(detect_prompt_draft(&t10), Some(true));

        // 9) Pi markerless ruled prompt box (no `❯`/`>` prefix, cursor inside or `NN.N%/262k` footer)
        let mut t11 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let empty_pi = format!("\x1b[6;1H{rule}\r\n\r\n{rule}\r\n~\r\n0.0%/262k (auto)\x1b[7;1H");
        p.advance(&mut t11, empty_pi.as_bytes());
        assert_eq!(detect_prompt_draft(&t11), Some(false));

        let mut t12 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let draft_pi = format!("\x1b[6;1H{rule}\r\nhello pi\r\n{rule}\r\n~\r\n0.0%/262k (auto)\x1b[7;9H");
        p.advance(&mut t12, draft_pi.as_bytes());
        let pi_st = inspect_prompt_box(&t12).expect("pi box detected");
        assert!(pi_st.has_draft);
        assert_eq!(pi_st.cursor_line_in_box, Some(0));
    }

    #[test]
    fn sanitizes_tabs_and_marks_wide_char_spacers_skipped_without_stale_cells() {
        let mut term = Term::new(Config::default(), &SimpleDims(24, 4), VoidListener);
        let mut p: Processor = Processor::new();
        // Write old dense text on row 0, then overwrite with a tab-indented line (as in
        // wrapped curl output) and a wide glyph on row 1 + a wide glyph at the right edge on row 2.
        p.advance(
            &mut term,
            b"y a r . d 9 s l n h o .\r\x1b[2K\tEffectComposer\r\n\xe2\x9a\xa1ok\r\n\x1b[3;24H\xe2\x9a\xa1",
        );

        let area = Rect::new(0, 0, 24, 4);
        let mut buf = Buffer::empty(area);
        render_term(&term, area, &mut buf, false);

        // No raw control chars (especially `\t`) may ever reach ratatui's Buffer.
        for x in 0..24 {
            let sym = buf[(x, 0)].symbol();
            assert!(
                !sym.chars().any(char::is_control),
                "raw control char leaked at col {x}: {sym:?}"
            );
        }
        // Tab expanded cleanly to col 8 (`EffectComposer`), leaving spaces in cols 0..8.
        let row0: String = (0..22).map(|x| buf[(x, 0)].symbol()).collect();
        assert_eq!(row0, "        EffectComposer");

        // Wide glyph at col 0 sets skip=true on its trailing spacer col 1 so Buffer::diff
        // never moves the cursor back and overwrites the right half of the glyph.
        assert_eq!(buf[(0, 1)].symbol(), "⚡");
        assert_eq!(buf[(0, 1)].diff_option, CellDiffOption::default());
        assert_eq!(buf[(1, 1)].diff_option, CellDiffOption::Skip);
        assert_eq!(buf[(2, 1)].symbol(), "o");
        assert_eq!(buf[(3, 1)].symbol(), "k");
        // Wide glyph at the very right edge (col 23) wraps to next line; col 23 stays a clean space.
        assert_eq!(buf[(23, 2)].symbol(), " ");
        assert_eq!(buf[(23, 2)].diff_option, CellDiffOption::default());
    }
}
