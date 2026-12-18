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

/// Suppress ANSI italic (`\x1b[3m`) on SSH/mobile terminals (notably Android Termux), where a
/// single-weight `font.ttf` synthesizes or falls back to a wider italic face that drifts long
/// italic runs past the right Stage border and clips trailing words. Override with `DESK_ITALIC=1`
/// or `DESK_NO_ITALIC=1`.
fn suppress_italic_for_terminal() -> bool {
    #[cfg(test)]
    {
        false
    }
    #[cfg(not(test))]
    {
        static SUPPRESS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *SUPPRESS.get_or_init(|| {
            if std::env::var("DESK_NO_ITALIC").ok().is_some_and(|v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            }) {
                return true;
            }
            if std::env::var("DESK_ITALIC").ok().is_some_and(|v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            }) {
                return false;
            }
            crate::links::is_ssh_session()
        })
    }
}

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
                dst.set_style(
                    Style::default()
                        .fg(map_color(cell.fg))
                        .bg(map_color(cell.bg)),
                );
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
            if cell.flags.contains(Flags::ITALIC) && !suppress_italic_for_terminal() {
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
                if uri.starts_with("http://")
                    || uri.starts_with("https://")
                    || uri.starts_with("file://")
                {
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PromptBoxState {
    pub has_draft: bool,
    /// Number of inner lines inside the prompt box (`input_bot - input_top`).
    pub inner_lines: usize,
    /// 0-based line index of the terminal cursor inside the prompt box, when inside it.
    pub cursor_line_in_box: Option<usize>,
    /// Fast FNV-1a hash of visible non-placeholder characters inside the prompt box.
    pub content_hash: u64,
    /// Inclusive 0-based viewport row where prompt input lines start.
    pub input_top: usize,
    /// Exclusive 0-based viewport row where prompt input lines end.
    pub input_bot: usize,
    /// First editable column on the first prompt row (after `> ` / `❯ ` / `› ` / `┃ `).
    pub first_content_col: usize,
    /// Left gutter column on continuation rows when leading spaces align with `first_content_col`.
    pub cont_gutter_col: usize,
}

/// Cursor movement needed to jump to a tapped cell inside a harness prompt box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptCursorMove {
    /// Move horizontally on the current row (`< 0` = Left, `> 0` = Right).
    Horizontal(i32),
    /// Move vertically (`< 0` = Up, `> 0` = Down) first, then settle horizontally once the
    /// harness redraws the cursor on `target_box_line` (0-based line inside the prompt box,
    /// so toast banners or streaming output shifting the box vertically cannot miss settle).
    VerticalThenHorizontal {
        row_delta: i32,
        target_col: usize,
        target_box_line: usize,
    },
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
                let has_digit_before = before.chars().last().is_some_and(|ch| ch.is_ascii_digit());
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
        let first_content_col = match prompt_col {
            Some(pcol) => {
                let after = pcol + 1;
                if after < cols && matches!(first_row[Column(after)].c, ' ' | '\u{a0}' | '\0') {
                    (after + 1).min(cols.saturating_sub(1))
                } else {
                    after.min(cols.saturating_sub(1))
                }
            }
            None => 0,
        };
        return Some(PromptBoxState {
            has_draft,
            inner_lines: bot - top - 1,
            cursor_line_in_box,
            content_hash: hash,
            input_top: top + 1,
            input_bot: bot,
            first_content_col,
            cont_gutter_col: first_content_col,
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
    let bot = (search_from..screen_lines)
        .rev()
        .find(|&r| is_bottom_bar(r))?;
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
    let first_content_col = (bar_col + 2).min(cols.saturating_sub(1));
    Some(PromptBoxState {
        has_draft,
        inner_lines: input_end - top,
        cursor_line_in_box,
        content_hash: hash,
        input_top: top,
        input_bot: input_end,
        first_content_col,
        cont_gutter_col: first_content_col,
    })
}

fn prompt_row_min_col(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    cols: usize,
    pbox: PromptBoxState,
    row_idx: usize,
    cur_col: usize,
) -> usize {
    if row_idx == pbox.input_top {
        return pbox.first_content_col.min(cols.saturating_sub(1));
    }
    let gutter = pbox.cont_gutter_col.min(cols.saturating_sub(1));
    if gutter == 0 || cur_col < gutter {
        return 0;
    }
    let r = &grid[Line(row_idx as i32)];
    let all_gutter =
        (0..gutter).all(|c| matches!(r[Column(c)].c, ' ' | '\u{a0}' | '\0' | '│' | '┃'));
    if all_gutter { gutter } else { 0 }
}

/// Column directly after the rightmost non-blank character on `row_idx`, clamped to `[min_col, cols - 1]`.
fn row_text_end_col(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    cols: usize,
    row_idx: usize,
    min_col: usize,
) -> usize {
    if cols == 0 {
        return 0;
    }
    let r = &grid[Line(row_idx as i32)];
    let mut last_non_blank: Option<usize> = None;
    for c in (min_col..cols).rev() {
        let cell = &r[Column(c)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
            || cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let ch = cell.c;
        if ch != '\0' && ch != ' ' && ch != '\u{a0}' && ch != '│' && ch != '┃' {
            let w = ch.width().unwrap_or(1).max(1);
            last_non_blank = Some((c + w).min(cols - 1));
            break;
        }
    }
    last_non_blank.unwrap_or(min_col).max(min_col)
}

/// Count exact Left (`< 0`) / Right (`> 0`) keystrokes from `cur_col` to `target_col` on `row_idx`,
/// skipping `WIDE_CHAR_SPACER` cells and clamping `target_col` within `[min_col, max_col]`.
fn horizontal_steps_on_row(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    cols: usize,
    row_idx: usize,
    cur_col: usize,
    raw_tap_col: usize,
    min_col: usize,
) -> Option<i32> {
    if cols == 0 {
        return None;
    }
    let r = &grid[Line(row_idx as i32)];
    let max_col = row_text_end_col(grid, cols, row_idx, min_col).max(cur_col.min(cols - 1));
    let mut target = raw_tap_col.clamp(min_col, max_col);
    // If the user tapped the trailing half of a 2-column glyph, snap onto its leading cell.
    if target > min_col && r[Column(target)].flags.contains(Flags::WIDE_CHAR_SPACER) {
        target -= 1;
    }
    let cur = cur_col.min(cols - 1);
    if target == cur {
        return None;
    }
    let (lo, hi, sign) = if target < cur {
        (target, cur, -1i32)
    } else {
        (cur, target, 1i32)
    };
    let mut steps = 0i32;
    for c in lo..hi {
        let cell = &r[Column(c)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
            || cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        steps += 1;
    }
    if steps == 0 { None } else { Some(steps * sign) }
}

/// Plan cursor arrow moves to jump to `(tap_col, tap_row)` inside a harness prompt box (`agy`,
/// `codex`, `pi`, etc.). Returns `None` if scrolled back, cursor hidden, prompt empty, or tap
/// lands outside the active prompt input rows.
pub fn plan_prompt_tap<T: EventListener>(
    term: &Term<T>,
    tap_col: u16,
    tap_row: u16,
) -> Option<PromptCursorMove> {
    let content = term.renderable_content();
    if content.display_offset != 0
        || !content.mode.contains(TermMode::SHOW_CURSOR)
        || content.cursor.shape == CursorShape::Hidden
    {
        return None;
    }
    let pbox = inspect_prompt_box(term)?;
    if !pbox.has_draft {
        return None;
    }
    let cur_row = usize::try_from(content.cursor.point.line.0).ok()?;
    let cur_col = content.cursor.point.column.0;
    let t_row = tap_row as usize;
    let t_col = tap_col as usize;
    if cur_row < pbox.input_top
        || cur_row >= pbox.input_bot
        || t_row < pbox.input_top
        || t_row >= pbox.input_bot
    {
        return None;
    }
    let cols = term.columns();
    if t_row == cur_row {
        let min_col = prompt_row_min_col(term.grid(), cols, pbox, cur_row, cur_col);
        let delta = horizontal_steps_on_row(term.grid(), cols, cur_row, cur_col, t_col, min_col)?;
        Some(PromptCursorMove::Horizontal(delta))
    } else {
        Some(PromptCursorMove::VerticalThenHorizontal {
            row_delta: t_row as i32 - cur_row as i32,
            target_col: t_col,
            target_box_line: t_row - pbox.input_top,
        })
    }
}

/// Phase-2 horizontal settle after a vertical `Up`/`Down` move inside a prompt box.
/// Matches by `target_box_line` (0-based line index inside the prompt box) so toast banners
/// or streaming output shifting the prompt box vertically never miss the settle.
/// Returns `Some(delta)` once the live cursor has landed on `target_box_line` (`Some(0)` means
/// already at the tapped column and ready to disarm; `None` means still waiting for redraw).
pub fn plan_prompt_horizontal_settle<T: EventListener>(
    term: &Term<T>,
    target_col: usize,
    target_box_line: usize,
) -> Option<i32> {
    let content = term.renderable_content();
    if content.display_offset != 0
        || !content.mode.contains(TermMode::SHOW_CURSOR)
        || content.cursor.shape == CursorShape::Hidden
    {
        return None;
    }
    let pbox = inspect_prompt_box(term)?;
    if pbox.cursor_line_in_box != Some(target_box_line) {
        return None;
    }
    let cur_row = pbox.input_top + target_box_line;
    let cols = term.columns();
    let cur_col = content.cursor.point.column.0;
    let min_col = prompt_row_min_col(term.grid(), cols, pbox, cur_row, cur_col);
    Some(
        horizontal_steps_on_row(term.grid(), cols, cur_row, cur_col, target_col, min_col)
            .unwrap_or(0),
    )
}

/// Plan horizontal cursor move on the active command row of a plain interactive shell (`zsh`,
/// `bash`, PowerShell) when NOT in alt-screen or mouse-reporting mode (`vim`, `htop`, `less`).
/// Only moves on `tap_row == cur_row` so `Up`/`Down` can never accidentally recall shell history.
pub fn plan_shell_tap<T: EventListener>(term: &Term<T>, tap_col: u16, tap_row: u16) -> Option<i32> {
    let content = term.renderable_content();
    if content.display_offset != 0
        || !content.mode.contains(TermMode::SHOW_CURSOR)
        || content.cursor.shape == CursorShape::Hidden
        || content
            .mode
            .intersects(TermMode::ALT_SCREEN | TermMode::MOUSE_MODE)
    {
        return None;
    }
    let cur_row = usize::try_from(content.cursor.point.line.0).ok()?;
    if tap_row as usize != cur_row {
        return None;
    }
    let cols = term.columns();
    let cur_col = content.cursor.point.column.0.min(cols.saturating_sub(1));
    let grid = term.grid();
    let r = &grid[Line(cur_row as i32)];

    // Detect the leftmost prompt delimiter (`❯ `, `$ `, `% `, `# `, `> `) strictly left of the cursor.
    // Scanning left-to-right ensures shell redirections like `echo foo > bar` don't shadow `❯ `,
    // and requiring a delimiter avoids sending stray arrows into `sudo` password / `[y/N]` prompts.
    let mut min_col: Option<usize> = None;
    for c in 0..cur_col.min(cols.saturating_sub(1)) {
        let ch = r[Column(c)].c;
        if matches!(ch, '❯' | '$' | '%' | '#' | '>') && matches!(r[Column(c + 1)].c, ' ' | '\u{a0}')
        {
            min_col = Some((c + 2).min(cols.saturating_sub(1)));
            break;
        }
    }
    let min_col = min_col?;
    // Only move if there is actual typed command text after the prompt delimiter.
    let end_col = row_text_end_col(grid, cols, cur_row, min_col);
    if end_col <= min_col && cur_col <= min_col {
        return None;
    }
    horizontal_steps_on_row(grid, cols, cur_row, cur_col, tap_col as usize, min_col)
}

/// Returns:
/// - `Some(true)`  -> recognized prompt box contains non-placeholder typed text (unsent draft)
/// - `Some(false)` -> recognized prompt box is empty (or contains dim/gray placeholder text only)
/// - `None`        -> no recognizable prompt box is visible (fall back to keystroke tracker)
pub fn detect_prompt_draft<T: EventListener>(term: &Term<T>) -> Option<bool> {
    inspect_prompt_box(term).map(|p| p.has_draft)
}

/// Extract plain visible text rows from `term` (skipping wide-char spacer cells).
pub fn extract_visible_plain_text<T: EventListener>(term: &Term<T>) -> String {
    let grid = term.grid();
    let rows = grid.screen_lines();
    let cols = grid.columns();
    let mut out = Vec::with_capacity(rows);
    for r in 0..rows {
        let row = &grid[Line(r as i32)];
        let mut line = String::with_capacity(cols);
        for c in 0..cols {
            let cell = &row[Column(c)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            if cell.c != '\0' {
                line.push(cell.c);
            }
        }
        out.push(line.trim_end().to_string());
    }
    out.join("\n")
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
        let draft_claude =
            format!("\x1b[6;1H{rule}\r\n❯ fix the billing bug\r\n{rule}\r\n  INSERT");
        p.advance(&mut t2, draft_claude.as_bytes());
        assert_eq!(detect_prompt_draft(&t2), Some(true));

        // 3) Empty agy prompt -> Some(false)
        let mut t3 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let empty_agy =
            format!("\x1b[7;1H{rule}\r\n\x1b[94m>\x1b[39m \r\n{rule}\r\n? for shortcuts");
        p.advance(&mut t3, empty_agy.as_bytes());
        assert_eq!(detect_prompt_draft(&t3), Some(false));

        // 4) Non-empty agy prompt -> Some(true)
        let mut t4 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let draft_agy = format!(
            "\x1b[7;1H{rule}\r\n\x1b[94m>\x1b[39m refactor the parser\r\n{rule}\r\n? for shortcuts"
        );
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
        let empty_gem =
            format!("\x1b[6;1H{rtop}\r\n│ >                                      │\r\n{rbot}");
        p.advance(&mut t9, empty_gem.as_bytes());
        assert_eq!(detect_prompt_draft(&t9), Some(false));

        let mut t10 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let draft_gem =
            format!("\x1b[6;1H{rtop}\r\n│ > inspect the router                   │\r\n{rbot}");
        p.advance(&mut t10, draft_gem.as_bytes());
        assert_eq!(detect_prompt_draft(&t10), Some(true));

        // 9) Pi markerless ruled prompt box (no `❯`/`>` prefix, cursor inside or `NN.N%/262k` footer)
        let mut t11 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let empty_pi = format!("\x1b[6;1H{rule}\r\n\r\n{rule}\r\n~\r\n0.0%/262k (auto)\x1b[7;1H");
        p.advance(&mut t11, empty_pi.as_bytes());
        assert_eq!(detect_prompt_draft(&t11), Some(false));

        let mut t12 = Term::new(Config::default(), &SimpleDims(60, 10), VoidListener);
        let draft_pi =
            format!("\x1b[6;1H{rule}\r\nhello pi\r\n{rule}\r\n~\r\n0.0%/262k (auto)\x1b[7;9H");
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

    #[test]
    fn plans_prompt_tap_single_row_clamping_wide_chars_and_multiline_settle() {
        let mut p: Processor = Processor::new();
        let rule = "─".repeat(52);

        // 1) Single-row agy prompt: "> tap mod prompt" with cursor at end (col 16, row 6).
        let mut t1 = Term::new(Config::default(), &SimpleDims(52, 10), VoidListener);
        let single = format!("\x1b[6;1H{rule}\r\n> tap mod prompt\r\n{rule}\x1b[7;17H");
        p.advance(&mut t1, single.as_bytes());
        // Tap 'o' of "mod" at col 7 -> move Left 9 (16 -> 7).
        assert_eq!(
            plan_prompt_tap(&t1, 7, 6),
            Some(PromptCursorMove::Horizontal(-9))
        );
        // Tap prompt marker '>' at col 0 -> clamps to col 2 (start of text), Left 14.
        assert_eq!(
            plan_prompt_tap(&t1, 0, 6),
            Some(PromptCursorMove::Horizontal(-14))
        );
        // Tap past end of line (col 40) when cursor is at col 7 -> clamp to end (col 16), Right 9.
        p.advance(&mut t1, b"\x1b[7;8H"); // cursor at col 7
        assert_eq!(
            plan_prompt_tap(&t1, 40, 6),
            Some(PromptCursorMove::Horizontal(9))
        );
        // Tap outside prompt box (row 2) -> None.
        assert_eq!(plan_prompt_tap(&t1, 7, 2), None);

        // 2) Placeholder-only prompt -> None (never send arrows into empty prompt).
        let mut t2 = Term::new(Config::default(), &SimpleDims(52, 10), VoidListener);
        let placeholder =
            format!("\x1b[6;1H{rule}\r\n> \x1b[2mAuto mode\x1b[0m\r\n{rule}\x1b[7;3H");
        p.advance(&mut t2, placeholder.as_bytes());
        assert_eq!(plan_prompt_tap(&t2, 6, 6), None);

        // 3) Wrapped / multiline agy prompt: short first row + long second row, cursor on row 7 col 30.
        let mut t3 = Term::new(Config::default(), &SimpleDims(52, 12), VoidListener);
        let multi = format!(
            "\x1b[6;1H{rule}\r\n> short\r\n  much longer second line here\r\n{rule}\x1b[8;31H"
        );
        p.advance(&mut t3, multi.as_bytes());
        // Phase 1: tapping 'o' of "short" (col 4, row 6 -> box line 0) requests 1x Up + settle.
        assert_eq!(
            plan_prompt_tap(&t3, 4, 6),
            Some(PromptCursorMove::VerticalThenHorizontal {
                row_delta: -1,
                target_col: 4,
                target_box_line: 0,
            })
        );
        // Before redraw lands on box line 0, settle waits (returns None).
        assert_eq!(plan_prompt_horizontal_settle(&t3, 4, 0), None);
        // Simulate agy moving cursor up onto shorter row 6 -> clamps at col 7 (`> short|`).
        p.advance(&mut t3, b"\x1b[7;8H");
        assert_eq!(plan_prompt_horizontal_settle(&t3, 4, 0), Some(-3));
        // Even if a live toast shifts the entire prompt box down 2 rows (input_top 6 -> 8),
        // box-relative `target_box_line == 0` still settles accurately!
        let shifted = format!(
            "\x1b[2J\x1b[8;1H{rule}\r\n> short\r\n  much longer second line here\r\n{rule}\x1b[9;8H"
        );
        p.advance(&mut t3, shifted.as_bytes());
        assert_eq!(plan_prompt_horizontal_settle(&t3, 4, 0), Some(-3));

        // 4) Wide emoji glyph (2 cols, 1 logical keystroke): "> a ⚡b" (a=2, sp=3, ⚡=4..5, b=6, cur=7).
        let mut t4 = Term::new(Config::default(), &SimpleDims(52, 10), VoidListener);
        let wide = format!("\x1b[6;1H{rule}\r\n> a \u{26a1}b\r\n{rule}\x1b[7;8H");
        p.advance(&mut t4, wide.as_bytes());
        // From col 7 to col 2 ('a'): cells 2,3,4,6 (skipping spacer at col 5) = 4 Left steps!
        assert_eq!(
            plan_prompt_tap(&t4, 2, 6),
            Some(PromptCursorMove::Horizontal(-4))
        );
        // Tapping spacer col 5 snaps to col 4 ('⚡'): cells 4,6 = 2 Left steps!
        assert_eq!(
            plan_prompt_tap(&t4, 5, 6),
            Some(PromptCursorMove::Horizontal(-2))
        );

        // 5) Companion shell tap: moves horizontally on cursor row, clamps to `$ `, ignores alt-screen.
        let mut t5 = Term::new(Config::default(), &SimpleDims(52, 6), VoidListener);
        p.advance(&mut t5, b"~/desk $ git commit -m mod");
        // Cursor is at col 26, row 0; tap 'o' of "mod" at col 24 -> Left 2.
        assert_eq!(plan_shell_tap(&t5, 24, 0), Some(-2));
        // Tap on prompt prefix `~/desk` (col 3) -> clamps after `$ ` (col 9), Left 17.
        assert_eq!(plan_shell_tap(&t5, 3, 0), Some(-17));
        // Tap on another row -> None (never trigger shell Up/Down history).
        assert_eq!(plan_shell_tap(&t5, 10, 1), None);
        // Redirection `> ` inside command doesn't shadow the leading `❯ ` delimiter.
        let mut t6 = Term::new(Config::default(), &SimpleDims(52, 6), VoidListener);
        p.advance(&mut t6, "\u{276f} echo mod > out.txt".as_bytes());
        // `❯`(0) ` `(1) `e`(2) `c`(3) `h`(4) `o`(5) ` `(6) `m`(7) `o`(8) ... end=20; tap 'o' at col 8 -> Left 12.
        assert_eq!(plan_shell_tap(&t6, 8, 0), Some(-12));
        // Non-shell interactive prompt (`Password: `) has no delimiter -> None.
        let mut t7 = Term::new(Config::default(), &SimpleDims(52, 6), VoidListener);
        p.advance(&mut t7, b"Password: secret");
        assert_eq!(plan_shell_tap(&t7, 11, 0), None);
        // Inside alt-screen (e.g. vim) -> None.
        p.advance(&mut t5, b"\x1b[?1049hhello");
        assert_eq!(plan_shell_tap(&t5, 1, 0), None);
    }

    #[test]
    fn collects_file_osc8_hyperlinks() {
        let mut t = Term::new(Config::default(), &SimpleDims(60, 4), VoidListener);
        let mut p: alacritty_terminal::vte::ansi::Processor =
            alacritty_terminal::vte::ansi::Processor::new();
        p.advance(
            &mut t,
            b"\x1b]8;;file:///tmp/review.pdf\x07Read report\x1b]8;;\x07  \x1b]8;;https://example.com\x07Web\x1b]8;;\x07",
        );
        let area = Rect::new(0, 0, 60, 4);
        let mut buf = Buffer::empty(area);
        let links = render_term(&t, area, &mut buf, true);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].url, "file:///tmp/review.pdf");
        assert_eq!(links[0].spans, vec![(0, 0, 11)]);
        assert_eq!(links[1].url, "https://example.com");
        assert_eq!(links[1].spans, vec![(0, 13, 16)]);
    }

    #[test]
    fn explicit_terminal_link_keeps_its_target_across_wrapped_rows() {
        let mut term = Term::new(Config::default(), &SimpleDims(14, 4), VoidListener);
        let mut parser: Processor = Processor::new();
        parser.advance(
            &mut term,
            b"\x1b]8;;https://example.org/play\x07Watch animation on mobile\x1b]8;;\x07",
        );
        let pane = Rect::new(3, 1, 14, 4);
        let mut buf = Buffer::empty(Rect::new(0, 0, 24, 6));
        let explicit = render_term(&term, pane, &mut buf, true);
        let hits = crate::links::detect_and_style_links(&mut buf, &[pane], explicit);
        for (x, y) in [(3, 1), (16, 1), (3, 2), (13, 2)] {
            assert!(
                hits.iter()
                    .any(|h| h.contains(x, y) && h.url == "https://example.org/play")
            );
        }
        assert!(!hits.iter().any(|h| h.contains(14, 2)));
    }
}
