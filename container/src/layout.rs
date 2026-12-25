use ratatui::layout::{Constraint, Direction, Layout, Rect};

use crate::model::{FocusTarget, WorkspaceMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Breakpoint {
    Xl, // >= 200 cols (ultrawide 283x55)
    L,  // 130..199 cols (desktop)
    M,  // 85..129 cols (laptop / half-screen)
    S,  // 40..84 cols (narrow split)
    Xs, // < 40 cols (tiny)
}

impl Breakpoint {
    pub fn from_width(w: u16) -> Self {
        match w {
            200.. => Self::Xl,
            130..=199 => Self::L,
            85..=129 => Self::M,
            40..=84 => Self::S,
            _ => Self::Xs,
        }
    }
}

/// True when the viewport is narrow (`< 85` cols) or vertically short (`<= 28` rows),
/// such as phones and pocket handheld terminals where idle chrome steals scarce real estate.
pub fn is_compact_viewport(area: Rect) -> bool {
    matches!(
        Breakpoint::from_width(area.width),
        Breakpoint::S | Breakpoint::Xs
    ) || area.height <= 28
}

#[derive(Debug, Clone)]
pub struct ShellAreas {
    #[allow(dead_code)]
    pub breakpoint: Breakpoint,
    pub top_bar: Rect,
    pub rail: Option<Rect>,
    pub stage_slots: Vec<Rect>,
    pub wall_area: Option<Rect>,
    pub companion_shell: Option<Rect>,
    pub inspector: Option<Rect>,
    pub bottom_bar: Rect,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LayoutPrefs {
    pub rail_width: Option<u16>,
    pub inspector_width: Option<u16>,
    pub shell_height: Option<u16>,
    /// Collapse the bottom shortcut strip on narrow/mobile screens when idle (no toast/leader).
    pub hide_bottom_bar: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn compute_shell(
    area: Rect,
    mode: WorkspaceMode,
    focus: FocusTarget,
    slot_count: usize,
    show_rail: bool,
    show_inspector: bool,
    show_shell: bool,
    prefs: LayoutPrefs,
) -> ShellAreas {
    let bp = Breakpoint::from_width(area.width);

    let bottom_h = if prefs.hide_bottom_bar { 0 } else { 1 };
    let [top_bar, body, bottom_bar] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(bottom_h),
        ])
        .areas(area);

    if mode == WorkspaceMode::Zen {
        return ShellAreas {
            breakpoint: bp,
            top_bar,
            rail: None,
            stage_slots: vec![body],
            wall_area: None,
            companion_shell: None,
            inspector: None,
            bottom_bar,
        };
    }

    if mode == WorkspaceMode::Wall {
        return ShellAreas {
            breakpoint: bp,
            top_bar,
            rail: None,
            stage_slots: vec![],
            wall_area: Some(body),
            companion_shell: None,
            inspector: None,
            bottom_bar,
        };
    }

    // Small screens: either show the Rail full-width when Rail is focused, or the active Stage full-width.
    if matches!(bp, Breakpoint::S | Breakpoint::Xs) {
        if focus == FocusTarget::Rail && show_rail {
            return ShellAreas {
                breakpoint: bp,
                top_bar,
                rail: Some(body),
                stage_slots: vec![],
                wall_area: None,
                companion_shell: None,
                inspector: None,
                bottom_bar,
            };
        }
        let (stage_rect, shell_rect) = split_companion_shell(body, show_shell, prefs.shell_height);
        return ShellAreas {
            breakpoint: bp,
            top_bar,
            rail: None,
            stage_slots: vec![stage_rect],
            wall_area: None,
            companion_shell: shell_rect,
            inspector: None,
            bottom_bar,
        };
    }

    // M / L / XL horizontal columns: [Rail?] [Main Stage + Shell?] [Inspector?]
    let default_rail = match bp {
        Breakpoint::Xl => 38,
        Breakpoint::L => 34,
        Breakpoint::M => 28,
        _ => 0,
    };
    let default_inspector = match (bp, mode) {
        (Breakpoint::Xl, WorkspaceMode::Focus) => 60,
        (Breakpoint::Xl, WorkspaceMode::SplitHorizontal) => 56,
        (Breakpoint::Xl, WorkspaceMode::SplitVertical) if slot_count <= 2 => 50,
        (Breakpoint::L, WorkspaceMode::Focus) if focus == FocusTarget::Inspector => 52,
        _ => 0,
    };

    let want_rail = show_rail && default_rail > 0;
    let want_inspector = show_inspector
        && (default_inspector > 0
            || (bp == Breakpoint::L
                && mode == WorkspaceMode::Focus
                && prefs.inspector_width.is_some()));

    let min_stage = 30u16;
    let mut rail_width = if want_rail {
        let max_rail = area
            .width
            .saturating_sub(min_stage)
            .min(area.width / 2)
            .max(18);
        prefs.rail_width.unwrap_or(default_rail).clamp(18, max_rail)
    } else {
        0
    };
    let mut inspector_width = if want_inspector {
        let base = if default_inspector > 0 {
            default_inspector
        } else {
            48
        };
        let max_insp = area
            .width
            .saturating_sub(rail_width)
            .saturating_sub(min_stage)
            .min((area.width * 2) / 3);
        if max_insp >= 24 {
            prefs.inspector_width.unwrap_or(base).clamp(24, max_insp)
        } else {
            0
        }
    } else {
        0
    };
    // Final safety guarantee: Stage always retains at least `min_stage` columns.
    let overflow = rail_width
        .saturating_add(inspector_width)
        .saturating_add(min_stage)
        .saturating_sub(area.width);
    if overflow > 0 {
        let take_insp = overflow.min(inspector_width.saturating_sub(24));
        inspector_width -= take_insp;
        let rem = overflow - take_insp;
        rail_width = rail_width
            .saturating_sub(rem)
            .max(if want_rail { 18 } else { 0 });
    }

    let mut constraints = Vec::new();
    if rail_width > 0 {
        constraints.push(Constraint::Length(rail_width));
    }
    constraints.push(Constraint::Min(30));
    if inspector_width > 0 {
        constraints.push(Constraint::Length(inspector_width));
    }

    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(body);

    let mut idx = 0;
    let rail = if rail_width > 0 {
        let r = chunks[idx];
        idx += 1;
        Some(r)
    } else {
        None
    };
    let main_area = chunks[idx];
    idx += 1;
    let inspector = if inspector_width > 0 {
        Some(chunks[idx])
    } else {
        None
    };

    let (stage_area, companion_shell) =
        split_companion_shell(main_area, show_shell, prefs.shell_height);

    let effective_slots = match mode {
        WorkspaceMode::Focus => 1,
        WorkspaceMode::SplitVertical => {
            let max_by_width = match bp {
                Breakpoint::Xl => 3,
                Breakpoint::L | Breakpoint::M => 2,
                _ => 1,
            };
            slot_count.clamp(1, max_by_width)
        }
        WorkspaceMode::SplitHorizontal => slot_count.clamp(1, 2),
        _ => 1,
    };

    let split_dir = if mode == WorkspaceMode::SplitHorizontal {
        Direction::Vertical
    } else {
        Direction::Horizontal
    };
    let slot_constraints = vec![Constraint::Ratio(1, effective_slots as u32); effective_slots];
    let stage_slots = Layout::default()
        .direction(split_dir)
        .constraints(slot_constraints)
        .split(stage_area)
        .to_vec();

    ShellAreas {
        breakpoint: bp,
        top_bar,
        rail,
        stage_slots,
        wall_area: None,
        companion_shell,
        inspector,
        bottom_bar,
    }
}

fn split_companion_shell(
    area: Rect,
    show_shell: bool,
    custom_height: Option<u16>,
) -> (Rect, Option<Rect>) {
    if !show_shell || area.height < 14 {
        return (area, None);
    }
    let default_h = (area.height / 3).clamp(8, 16);
    let max_h = area.height.saturating_sub(6).max(5);
    let shell_h = custom_height.unwrap_or(default_h).clamp(5, max_h);
    let [top, bottom] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(6), Constraint::Length(shell_h)])
        .areas(area);
    (top, Some(bottom))
}

/// Compute responsive Wall grid `(cols, rows, tile_rects)`.
pub fn wall_grid(area: Rect, desired_cols: Option<usize>) -> (usize, usize, Vec<Rect>) {
    let bp = Breakpoint::from_width(area.width);
    let max_cols = match bp {
        Breakpoint::Xl => 4,
        Breakpoint::L => 3,
        Breakpoint::M => 2,
        _ => 1,
    };
    let default_cols = match bp {
        Breakpoint::Xl => 3,
        Breakpoint::L => 2,
        Breakpoint::M => 2,
        _ => 1,
    };
    let cols = desired_cols.unwrap_or(default_cols).clamp(1, max_cols);
    let rows = match area.height {
        48.. => {
            if cols >= 4 {
                3
            } else {
                2
            }
        }
        26..=47 => 2,
        _ => 1,
    };

    let row_rects = Layout::default()
        .direction(Direction::Vertical)
        .constraints(vec![Constraint::Ratio(1, rows as u32); rows])
        .split(area);

    let mut tiles = Vec::with_capacity(cols * rows);
    for r in row_rects.iter() {
        let col_rects = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(vec![Constraint::Ratio(1, cols as u32); cols])
            .split(*r);
        tiles.extend_from_slice(&col_rects);
    }
    (cols, rows, tiles)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responsive_breakpoints_adapt_from_ultrawide_to_narrow() {
        // Ultrawide 283x55: 3-column Focus (Rail + Stage + Inspector)
        let xl = compute_shell(
            Rect::new(0, 0, 283, 55),
            WorkspaceMode::Focus,
            FocusTarget::Stage(0),
            1,
            true,
            true,
            false,
            LayoutPrefs::default(),
        );
        assert_eq!(xl.breakpoint, Breakpoint::Xl);
        assert_eq!(xl.rail.unwrap().width, 38);
        assert_eq!(xl.inspector.unwrap().width, 60);
        assert_eq!(xl.stage_slots.len(), 1);
        assert_eq!(xl.stage_slots[0].width, 283 - 38 - 60);

        // Custom sidebar widths respected and clamped safely.
        let custom = compute_shell(
            Rect::new(0, 0, 283, 55),
            WorkspaceMode::Focus,
            FocusTarget::Stage(0),
            1,
            true,
            true,
            false,
            LayoutPrefs {
                rail_width: Some(52),
                inspector_width: Some(90),
                shell_height: None,
                hide_bottom_bar: false,
            },
        );
        assert_eq!(custom.rail.unwrap().width, 52);
        assert_eq!(custom.inspector.unwrap().width, 90);
        assert_eq!(custom.stage_slots[0].width, 283 - 52 - 90);

        // Ultrawide 3-way split hides inspector to maximize 3 live harnesses side-by-side.
        let xl3 = compute_shell(
            Rect::new(0, 0, 283, 55),
            WorkspaceMode::SplitVertical,
            FocusTarget::Stage(0),
            3,
            true,
            true,
            false,
            LayoutPrefs::default(),
        );
        assert_eq!(xl3.stage_slots.len(), 3);
        assert!(xl3.inspector.is_none());

        // Desktop 160x45: 2-column (Rail + Stage)
        let l = compute_shell(
            Rect::new(0, 0, 160, 45),
            WorkspaceMode::Focus,
            FocusTarget::Stage(0),
            1,
            true,
            true,
            false,
            LayoutPrefs::default(),
        );
        assert_eq!(l.breakpoint, Breakpoint::L);
        assert_eq!(l.rail.unwrap().width, 34);
        assert!(l.inspector.is_none());

        // Narrow 55x30: single-pane Stage (Rail appears full-width when focused)
        let s = compute_shell(
            Rect::new(0, 0, 55, 30),
            WorkspaceMode::Focus,
            FocusTarget::Stage(0),
            1,
            true,
            true,
            false,
            LayoutPrefs::default(),
        );
        assert_eq!(s.breakpoint, Breakpoint::S);
        assert!(s.rail.is_none());
        assert_eq!(s.stage_slots[0].width, 55);

        // Mobile compact mode collapses idle bottom bar to reclaim a full row for Stage.
        let mobile = compute_shell(
            Rect::new(0, 0, 48, 24),
            WorkspaceMode::Focus,
            FocusTarget::Stage(0),
            1,
            true,
            true,
            false,
            LayoutPrefs {
                hide_bottom_bar: true,
                ..LayoutPrefs::default()
            },
        );
        assert_eq!(mobile.bottom_bar.height, 0);
        assert_eq!(mobile.stage_slots[0].height, 23);
        assert_eq!(mobile.stage_slots[0].width, 48);
    }

    #[test]
    fn wall_grid_scales_cleanly() {
        let (c, r, rects) = wall_grid(Rect::new(0, 0, 283, 53), None);
        assert_eq!((c, r, rects.len()), (3, 2, 6));

        let (c4, r4, rects4) = wall_grid(Rect::new(0, 0, 283, 53), Some(4));
        assert_eq!((c4, r4, rects4.len()), (4, 3, 12));

        let (cn, rn, _) = wall_grid(Rect::new(0, 0, 60, 24), Some(4));
        assert_eq!((cn, rn), (1, 1));
    }
}
