pub mod bottom_bar;
pub mod inspector;
pub mod modals;
pub mod rail;
pub mod stage;
pub mod top_bar;
pub mod wall;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::widgets::Block;

use crate::layout::{LayoutPrefs, ShellAreas, compute_shell};
use crate::links;
use crate::model::{AppState, ResizeDrag, TextSelection};
use crate::pty_pool::PtyPool;
use crate::theme;
use crate::wall_poller::WallPlan;

const SEL_BG: Color = Color::Rgb(0x2B, 0x4C, 0x7E);
const SEL_FG: Color = Color::Rgb(0xFF, 0xFF, 0xFF);

pub fn draw(
    frame: &mut Frame,
    state: &mut AppState,
    pty_pool: &mut PtyPool,
) -> (ShellAreas, WallPlan) {
    let area = frame.area();
    state.hit_regions.clear();
    state.link_hits.clear();

    frame.render_widget(
        Block::default().style(Style::default().bg(theme::GROUND)),
        area,
    );

    let compact_viewport = crate::layout::is_compact_viewport(area);
    // Hide the idle bottom shortcut-guide strip in Zen mode (`Alt+z`) at any size and on
    // compact/short viewports so maximum real estate goes to the live workspace. Keep Stage
    // height stable (no SIGWINCH resize jitter when toasts/leader/filter prompts appear);
    // transient bars render as a 1-row overlay at the bottom edge instead.
    let hide_bottom_bar = state.mode == crate::model::WorkspaceMode::Zen || compact_viewport;

    let areas = compute_shell(
        area,
        state.mode,
        state.focus,
        state.slots.len().max(1),
        state.show_rail,
        state.show_inspector,
        state.is_companion_shell_open(),
        LayoutPrefs {
            rail_width: state.rail_width,
            inspector_width: state.inspector_width,
            shell_height: state.shell_height,
            hide_bottom_bar,
        },
    );

    top_bar::render(frame, areas.top_bar, state);

    if let Some(rail_area) = areas.rail {
        rail::render(frame, rail_area, state);
    }

    let mut osc8_links = Vec::new();
    let mut link_panes: Vec<(Rect, Option<String>)> = Vec::new();
    let mut skip_bidi_rects: Vec<Rect> = Vec::new();

    // Skim preview activates ONLY when Rail and Stage are visible side-by-side (never on mobile/narrow).
    let skim_id = if areas.rail.is_some() && !areas.stage_slots.is_empty() {
        state.rail_preview_candidate()
    } else {
        None
    };

    let mut stage_out = if !areas.stage_slots.is_empty() {
        stage::render(
            frame,
            &areas.stage_slots,
            state,
            pty_pool,
            skim_id.as_deref(),
        )
    } else {
        stage::StageRenderOut::default()
    };
    osc8_links.extend(stage_out.osc8_links);
    link_panes.extend(stage_out.link_panes);
    skip_bidi_rects.extend(stage_out.skip_bidi_rects);
    let skim_rect = stage_out.skim_rect;
    let skim_poll_target = stage_out.skim_poll_target;

    if let Some(shell_area) = areas.companion_shell {
        osc8_links.extend(stage::render_companion_shell(
            frame, shell_area, state, pty_pool,
        ));
        let inner_rect = if compact_viewport && shell_area.height > 1 {
            Some(Rect::new(
                shell_area.x,
                shell_area.y + 1,
                shell_area.width,
                shell_area.height - 1,
            ))
        } else if shell_area.width > 2 && shell_area.height > 2 {
            Some(Rect::new(
                shell_area.x + 1,
                shell_area.y + 1,
                shell_area.width - 2,
                shell_area.height - 2,
            ))
        } else {
            None
        };
        if let Some(rect) = inner_rect {
            let shell_key = state.active_shell_key();
            let shell_dir = state
                .shell_cwd_overrides
                .get(&shell_key)
                .cloned()
                .or_else(|| state.active_stream().and_then(|s| s.dir.clone()));
            link_panes.push((rect, shell_dir));
        }
    }

    if let Some(insp_area) = areas.inspector {
        inspector::render(frame, insp_area, state);
        if insp_area.width > 2 && insp_area.height > 3 {
            let insp_dir = state.active_stream().and_then(|s| s.dir.clone());
            link_panes.push((
                Rect::new(
                    insp_area.x + 1,
                    insp_area.y + 2,
                    insp_area.width - 2,
                    insp_area.height - 3,
                ),
                insp_dir,
            ));
        }
    }

    let wall_plan = if let Some(wall_area) = areas.wall_area {
        wall::render(frame, wall_area, state, &mut skip_bidi_rects)
    } else if let Some(target) = skim_poll_target {
        WallPlan {
            active: true,
            targets: vec![target],
        }
    } else {
        WallPlan::default()
    };

    if areas.bottom_bar.height > 0 {
        bottom_bar::render(frame, areas.bottom_bar, state, skim_rect.is_some());
    } else if area.height >= 2
        && (state.toast.is_some()
            || state.leader_since.is_some()
            || state.leader_num_prefix.is_some()
            || state.resize_drag.is_some()
            || state.filtering_rail
            || state.wall_filtering)
    {
        let overlay = Rect::new(area.x, area.y + area.height - 1, area.width, 1);
        bottom_bar::render(frame, overlay, state, skim_rect.is_some());
        // In compact layouts the notification covers the last terminal row.
        // Neither a shortened URL in the message nor a hidden PTY link is clickable.
        for (rect, _) in link_panes.iter_mut().chain(&mut stage_out.codex_link_panes) {
            rect.height = rect.height.min(overlay.y.saturating_sub(rect.y));
        }
        for link in &mut osc8_links {
            link.spans.retain(|(row, _, _)| *row < overlay.y);
        }
    }

    // Apply translucent frosted grey veil over skimmed preview pane before modals so modals stay crisp.
    if let Some(rect) = skim_rect {
        apply_skim_overlay(frame.buffer_mut(), rect);
    }

    if state.modal.is_some() {
        state.hit_regions.clear();
    }
    modals::render(frame, state);

    // Snapshot pre-BiDi logical cells in-place (zero Vec reallocation on hot redraws) so
    // drag-to-copy extracts exact logical UTF-8 (including Arabic).
    let buf_ref = frame.buffer_mut();
    if let Some(prev) = &mut state.last_logical_buf {
        prev.clone_from(buf_ref);
    } else {
        state.last_logical_buf = Some(buf_ref.clone());
    }
    crate::bidi::reorder_buffer_except(frame.buffer_mut(), &skip_bidi_rects);

    // Auto-detect & underline clickable URLs and existing local file paths (relative/absolute/.md)
    // on the final visual buffer (only when no modal covers panes).
    if state.modal.is_none() {
        let pane_rects: Vec<Rect> = link_panes.iter().map(|(r, _)| *r).collect();
        let project_dirs: Vec<String> =
            state.fleet.projects.iter().map(|p| p.dir.clone()).collect();
        let mut hits = links::detect_and_style_links(frame.buffer_mut(), &pane_rects, osc8_links);
        let file_hits = links::detect_and_style_file_links(
            frame.buffer_mut(),
            &link_panes,
            &project_dirs,
            &hits,
        );
        hits.extend(file_hits);
        if !stage_out.codex_link_panes.is_empty() {
            let codex_hits = links::detect_and_style_codex_markdown_links(
                frame.buffer_mut(),
                &stage_out.codex_link_panes,
                &project_dirs,
                &hits,
            );
            hits.extend(codex_hits);
        }
        state.link_hits = hits;
    }
    if let Some(drag) = state.resize_drag {
        highlight_resize_border(frame.buffer_mut(), &areas, drag);
    }
    if let Some(sel) = &state.selection {
        apply_selection_highlight(frame.buffer_mut(), sel);
    }
    (areas, wall_plan)
}

fn highlight_resize_border(buf: &mut Buffer, areas: &ShellAreas, drag: ResizeDrag) {
    let area = buf.area;
    let x_end = area.x.saturating_add(area.width);
    let y_end = area.y.saturating_add(area.height);
    match drag {
        ResizeDrag::RailBorder => {
            if let Some(r) = areas.rail {
                let border_x = r.x.saturating_add(r.width).saturating_sub(1);
                if border_x < x_end {
                    for y in r.y..r.y.saturating_add(r.height).min(y_end) {
                        buf[(border_x, y)].set_fg(theme::AMBER);
                    }
                }
            }
        }
        ResizeDrag::InspectorBorder => {
            if let Some(insp) = areas.inspector
                && insp.x < x_end
            {
                for y in insp.y..insp.y.saturating_add(insp.height).min(y_end) {
                    buf[(insp.x, y)].set_fg(theme::AMBER);
                }
            }
        }
        ResizeDrag::ShellBorder => {
            if let Some(sh) = areas.companion_shell
                && sh.y < y_end
            {
                for x in sh.x..sh.x.saturating_add(sh.width).min(x_end) {
                    buf[(x, sh.y)].set_fg(theme::AMBER);
                }
            }
        }
    }
}

fn apply_selection_highlight(buf: &mut Buffer, sel: &TextSelection) {
    if !sel.active || sel.pane.width == 0 || sel.pane.height == 0 {
        return;
    }
    let area = buf.area;
    let x_end = area.x.saturating_add(area.width);
    let y_end = area.y.saturating_add(area.height);
    let pane_x_end = sel.pane.x.saturating_add(sel.pane.width).min(x_end);
    let pane_y_end = sel.pane.y.saturating_add(sel.pane.height).min(y_end);
    let (start, end) = sel.ordered();
    let row_start = start.1.max(sel.pane.y).min(pane_y_end);
    let row_end = end.1.saturating_add(1).min(pane_y_end);

    for y in row_start..row_end {
        for x in sel.pane.x.max(area.x)..pane_x_end {
            if sel.contains(x, y) {
                let cell = &mut buf[(x, y)];
                cell.set_bg(SEL_BG);
                cell.set_fg(SEL_FG);
            }
        }
    }
}

const SKIM_GROUND_BG: Color = Color::Rgb(0x1D, 0x20, 0x25);
const SKIM_DEFAULT_FG: Color = Color::Rgb(0xC4, 0xC9, 0xD2);

/// Apply a subtle frosted slate-grey wash over a skimmed (non-active) Stage preview so it is
/// unmistakably distinct from the active terminal while remaining crisp and legible.
/// Uses O(1) constant fast paths for blank/default-styled cells (~85% of terminal area).
fn apply_skim_overlay(buf: &mut Buffer, rect: Rect) {
    let area = buf.area;
    let x0 = rect.x.max(area.x);
    let y0 = rect.y.max(area.y);
    let x1 = rect
        .x
        .saturating_add(rect.width)
        .min(area.x.saturating_add(area.width));
    let y1 = rect
        .y
        .saturating_add(rect.height)
        .min(area.y.saturating_add(area.height));

    for y in y0..y1 {
        for x in x0..x1 {
            let cell = &mut buf[(x, y)];
            let is_default_bg = matches!(cell.bg, Color::Reset | theme::GROUND);
            if cell.symbol() == " " && is_default_bg {
                cell.set_bg(SKIM_GROUND_BG);
                continue;
            }
            if is_default_bg {
                cell.set_bg(SKIM_GROUND_BG);
            } else {
                let bg_rgb = color_to_rgb(cell.bg, (0x0F, 0x11, 0x13));
                cell.set_bg(veil_bg(bg_rgb));
            }
            if matches!(cell.fg, Color::Reset | theme::TEXT) {
                cell.set_fg(SKIM_DEFAULT_FG);
            } else {
                let fg_rgb = color_to_rgb(cell.fg, (0xED, 0xEF, 0xF2));
                cell.set_fg(veil_fg(fg_rgb));
            }
        }
    }
}

fn desaturate((r, g, b): (u8, u8, u8), amount_pct: u16) -> (u8, u8, u8) {
    let lum = (299u32 * r as u32 + 587u32 * g as u32 + 114u32 * b as u32) / 1000;
    let keep = 100 - amount_pct.min(100);
    let mix =
        |c: u8| -> u8 { ((c as u32 * keep as u32 + lum * amount_pct as u32) / 100).min(255) as u8 };
    (mix(r), mix(g), mix(b))
}

fn blend_rgb(a: (u8, u8, u8), b: (u8, u8, u8), b_pct: u16) -> Color {
    let a_pct = 100 - b_pct.min(100);
    let mix = |x: u8, y: u8| -> u8 {
        ((x as u32 * a_pct as u32 + y as u32 * b_pct as u32) / 100).min(255) as u8
    };
    Color::Rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

fn veil_fg(rgb: (u8, u8, u8)) -> Color {
    // Desaturate 65% and softly tint toward cool silver-grey (#8B94A3).
    let d = desaturate(rgb, 65);
    blend_rgb(d, (0x8B, 0x94, 0xA3), 42)
}

fn veil_bg(rgb: (u8, u8, u8)) -> Color {
    // Desaturate 55% and lift ground #0F1113 toward frosted slate grey (#2C313A -> ~#1D2128).
    let d = desaturate(rgb, 55);
    blend_rgb(d, (0x2C, 0x31, 0x3A), 48)
}

fn color_to_rgb(c: Color, default: (u8, u8, u8)) -> (u8, u8, u8) {
    match c {
        Color::Reset => default,
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Black => (0x0F, 0x11, 0x13),
        Color::Red => (0xE0, 0x6C, 0x75),
        Color::Green => (0x6F, 0xD6, 0xC0),
        Color::Yellow => (0xF4, 0xB7, 0x40),
        Color::Blue => (0x8A, 0xB4, 0xFF),
        Color::Magenta => (0xC6, 0x78, 0xDD),
        Color::Cyan => (0x56, 0xB6, 0xC2),
        Color::Gray => (0xA7, 0xAE, 0xB8),
        Color::DarkGray => (0x6E, 0x76, 0x81),
        Color::LightRed => (0xFF, 0x7A, 0x70),
        Color::LightGreen => (0x98, 0xE6, 0xD4),
        Color::LightYellow => (0xFA, 0xD2, 0x78),
        Color::LightBlue => (0xA8, 0xC7, 0xFF),
        Color::LightMagenta => (0xDF, 0x9F, 0xF0),
        Color::LightCyan => (0x7D, 0xD3, 0xDE),
        Color::White => (0xED, 0xEF, 0xF2),
        Color::Indexed(idx) => indexed_256_to_rgb(idx),
    }
}

fn indexed_256_to_rgb(idx: u8) -> (u8, u8, u8) {
    match idx {
        0 => (0x0F, 0x11, 0x13),
        1 => (0xE0, 0x6C, 0x75),
        2 => (0x6F, 0xD6, 0xC0),
        3 => (0xF4, 0xB7, 0x40),
        4 => (0x8A, 0xB4, 0xFF),
        5 => (0xC6, 0x78, 0xDD),
        6 => (0x56, 0xB6, 0xC2),
        7 => (0xA7, 0xAE, 0xB8),
        8 => (0x6E, 0x76, 0x81),
        9 => (0xFF, 0x7A, 0x70),
        10 => (0x98, 0xE6, 0xD4),
        11 => (0xFA, 0xD2, 0x78),
        12 => (0xA8, 0xC7, 0xFF),
        13 => (0xDF, 0x9F, 0xF0),
        14 => (0x7D, 0xD3, 0xDE),
        15 => (0xED, 0xEF, 0xF2),
        16..=231 => {
            let n = idx - 16;
            let r = n / 36;
            let g = (n / 6) % 6;
            let b = n % 6;
            let step = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            (step(r), step(g), step(b))
        }
        232..=255 => {
            let v = 8 + (idx - 232) * 10;
            (v, v, v)
        }
    }
}
