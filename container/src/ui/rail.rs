use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::model::{
    AppState, ClickTarget, FocusTarget, HitRegion, RailRow, is_selectable_rail_row,
};
use crate::theme;

const HEADER_LABEL: Color = Color::Rgb(0x98, 0xA2, 0xB0);
const HEADER_COUNT: Color = Color::Rgb(0x54, 0x5D, 0x6B);
const ADD_PROJ_FG: Color = Color::Rgb(0x7D, 0x87, 0x96);
const NEEDS_HDR_FG: Color = Color::Rgb(0xE8, 0xAE, 0x42);
const NEEDS_COUNT_FG: Color = Color::Rgb(0x78, 0x60, 0x2C);
const ATT_NUM_FG: Color = Color::Rgb(0x82, 0x6C, 0x3D);
const PROJ_NAME_FG: Color = Color::Rgb(0xB4, 0xBD, 0xCB);
const PROJ_PLUS_FG: Color = Color::Rgb(0x48, 0x50, 0x5E);
const STREAM_ACTIVE_FG: Color = Color::Rgb(0xF2, 0xF4, 0xF8);
const STREAM_LIVE_FG: Color = Color::Rgb(0xE8, 0xED, 0xF4);
const STREAM_IDLE_FG: Color = Color::Rgb(0xB2, 0xBA, 0xC7);
const STREAM_PARKED_FG: Color = Color::Rgb(0x56, 0x5F, 0x6B);
const NUM_ACTIVE_FG: Color = Color::Rgb(0x6D, 0x79, 0x8C);
const TAG_ACTIVE_FG: Color = Color::Rgb(0x84, 0x8F, 0x9F);
const DOT_IDLE_FG: Color = Color::Rgb(0x4E, 0x56, 0x64);
const DOT_PARKED_FG: Color = Color::Rgb(0x3F, 0x47, 0x53);
const MOUNTED_PIP_FG: Color = Color::Rgb(0x4E, 0x6A, 0x99);
const WORKTREE_FG: Color = Color::Rgb(0x5E, 0xA8, 0x98);
const DRAFT_FG: Color = Color::Rgb(0xE5, 0xAA, 0x3E);

pub fn render(frame: &mut Frame, area: Rect, state: &mut AppState) {
    let focused = state.focus == FocusTarget::Rail;
    let divider_color = if focused {
        theme::AMBER
    } else {
        theme::RAIL_RULE
    };

    // Frameless dark sidebar separated from Stage by a single right hairline divider
    // (on full-width narrow/mobile screens, drop the right divider for edge-to-edge width).
    let full_width = area.width >= frame.area().width;
    let block = Block::default()
        .borders(if full_width {
            Borders::NONE
        } else {
            Borders::RIGHT
        })
        .border_style(Style::default().fg(divider_color))
        .style(Style::default().bg(theme::RAIL_BG));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 10 || inner.height < 3 {
        return;
    }

    let w = inner.width as usize;

    // Row 0: Quiet Linear header strip (`  FLEET · 18                  + proj `)
    let header_rect = Rect::new(inner.x, inner.y, inner.width, 1);
    let add_proj_label = "+ proj ";
    let add_proj_w = add_proj_label.chars().count();
    let show_add = w >= add_proj_w + 14;

    let (left_spans, left_len) = if state.filtering_rail || !state.rail_filter.is_empty() {
        let label = format!("  /{}", state.rail_filter);
        let len = label.chars().count();
        (
            vec![Span::styled(
                label,
                Style::default()
                    .fg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            )],
            len,
        )
    } else {
        let count_s = format!(" · {}", state.fleet.streams.len());
        let len = 7 + count_s.chars().count();
        let fleet_color = if focused { theme::AMBER } else { HEADER_LABEL };
        (
            vec![
                Span::styled(
                    "  FLEET",
                    Style::default()
                        .fg(fleet_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(count_s, Style::default().fg(HEADER_COUNT)),
            ],
            len,
        )
    };

    let mut hdr_spans = left_spans;
    let queued_count = state.fleet.queued_directives.len();
    let queue_label = if queued_count > 0 {
        format!("✉ {queued_count}  ")
    } else if w > left_len + 9 + add_proj_w {
        "✉ Queue  ".to_string()
    } else {
        "✉  ".to_string()
    };
    let queue_w = queue_label.chars().count();
    let show_queue = show_add && w > left_len + queue_w + add_proj_w;

    if show_add {
        let right_w = add_proj_w + if show_queue { queue_w } else { 0 };
        let pad = w.saturating_sub(left_len + right_w);
        hdr_spans.push(Span::raw(" ".repeat(pad)));
        if show_queue {
            let q_style = if queued_count > 0 {
                Style::default()
                    .fg(theme::BLUE)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(ADD_PROJ_FG)
            };
            hdr_spans.push(Span::styled(queue_label, q_style));
            let qx = inner
                .x
                .saturating_add(inner.width.saturating_sub(right_w as u16));
            state.hit_regions.push(HitRegion {
                rect: Rect::new(qx, inner.y, queue_w as u16, 1),
                target: ClickTarget::TopBarQueue,
            });
        }
        hdr_spans.push(Span::styled(
            add_proj_label,
            Style::default().fg(if focused { theme::MINT } else { ADD_PROJ_FG }),
        ));
        state.hit_regions.push(HitRegion {
            rect: Rect::new(
                inner.x + inner.width.saturating_sub(add_proj_w as u16),
                inner.y,
                add_proj_w as u16,
                1,
            ),
            target: ClickTarget::RailNewProject,
        });
    }
    frame.render_widget(
        Paragraph::new(Line::from(hdr_spans)).style(Style::default().bg(theme::RAIL_BG)),
        header_rect,
    );

    // Row 1: Recessed horizontal hairline below header.
    let rule_rect = Rect::new(inner.x, inner.y + 1, inner.width, 1);
    render_hairline(frame, rule_rect, w);

    let list_area = Rect::new(
        inner.x,
        inner.y + 2,
        inner.width,
        inner.height.saturating_sub(2),
    );
    if list_area.height == 0 {
        return;
    }

    let rows = state
        .fleet
        .rail_rows(&state.rail_filter, &state.collapsed_projects);
    if rows.is_empty() {
        let msg = if state.rail_filter.is_empty() {
            if state.fleet.projects.is_empty() {
                " Alt+n Add project"
            } else {
                " Alt+n New stream"
            }
        } else {
            "  No matches. Press Esc."
        };
        frame.render_widget(
            Paragraph::new(Span::styled(msg, Style::default().fg(theme::MUTED)))
                .style(Style::default().bg(theme::RAIL_BG)),
            list_area,
        );
        return;
    }

    if state.rail_cursor >= rows.len() {
        state.rail_cursor = rows.len() - 1;
    }

    let visible_h = list_area.height as usize;
    let max_scroll = rows.len().saturating_sub(visible_h);
    if state.rail_follow_cursor {
        if state.rail_cursor <= 1 {
            state.rail_scroll = 0;
        } else if state.rail_cursor < state.rail_scroll {
            // Keep the section header directly above the cursor visible when scrolling up.
            state.rail_scroll = if !is_selectable_rail_row(&rows[state.rail_cursor - 1]) {
                state.rail_cursor - 1
            } else {
                state.rail_cursor
            };
        } else if state.rail_cursor >= state.rail_scroll + visible_h {
            state.rail_scroll = state.rail_cursor + 1 - visible_h;
        }
    }
    state.rail_scroll = state.rail_scroll.min(max_scroll);

    let active_id = state.active_stream_id().map(str::to_string);
    let mounted_ids = state.slots.clone();

    for (vis_idx, row) in rows
        .iter()
        .enumerate()
        .skip(state.rail_scroll)
        .take(visible_h)
    {
        let y = list_area.y + (vis_idx - state.rail_scroll) as u16;
        let row_rect = Rect::new(list_area.x, y, list_area.width, 1);
        let is_cursor = focused && vis_idx == state.rail_cursor;

        match row {
            RailRow::AttentionHeader(n) => {
                let line = Line::from(vec![
                    Span::styled(
                        "  NEEDS YOU",
                        Style::default()
                            .fg(NEEDS_HDR_FG)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!(" · {n}"), Style::default().fg(NEEDS_COUNT_FG)),
                ]);
                frame.render_widget(
                    Paragraph::new(line).style(Style::default().bg(theme::RAIL_BG)),
                    row_rect,
                );
            }
            RailRow::AttentionStream(id) => {
                state.hit_regions.push(HitRegion {
                    rect: row_rect,
                    target: ClickTarget::RailStream(id.clone()),
                });
                if let Some(s) = state.fleet.streams.get(id) {
                    let bg = if is_cursor {
                        theme::RAIL_CURSOR_BG
                    } else {
                        theme::RAIL_ATT_BG
                    };
                    let has_shell_req = state.fleet.pending_shell_requests.contains_key(id);
                    let has_switch = state.fleet.switch_proposals.contains_key(id);
                    let lbl = s.normalized_label();
                    let fin_mins = s.finished_mins_ago();

                    let (dot, dot_style, pill_text, pill_style) = if lbl == "Needs you" {
                        (
                            "● ",
                            Style::default()
                                .fg(theme::AMBER)
                                .add_modifier(Modifier::BOLD),
                            " ask ".to_string(),
                            Style::default()
                                .fg(theme::AMBER)
                                .bg(theme::RAIL_ATT_PILL_BG)
                                .add_modifier(Modifier::BOLD),
                        )
                    } else if has_switch {
                        (
                            "⇄ ",
                            Style::default()
                                .fg(theme::AMBER)
                                .add_modifier(Modifier::BOLD),
                            " switch ".to_string(),
                            Style::default()
                                .fg(theme::AMBER)
                                .bg(theme::RAIL_ATT_PILL_BG)
                                .add_modifier(Modifier::BOLD),
                        )
                    } else if has_shell_req {
                        (
                            "⌘ ",
                            Style::default()
                                .fg(theme::AMBER)
                                .add_modifier(Modifier::BOLD),
                            " cmd ".to_string(),
                            Style::default()
                                .fg(theme::AMBER)
                                .bg(theme::RAIL_ATT_PILL_BG)
                                .add_modifier(Modifier::BOLD),
                        )
                    } else {
                        let age = fin_mins
                            .map(short_duration)
                            .unwrap_or_else(|| "done".into());
                        (
                            "✓ ",
                            Style::default()
                                .fg(theme::MINT)
                                .add_modifier(Modifier::BOLD),
                            format!(" {age} "),
                            Style::default()
                                .fg(theme::MINT)
                                .bg(theme::RAIL_DONE_PILL_BG)
                                .add_modifier(Modifier::BOLD),
                        )
                    };

                    let bar_color = if lbl == "Needs you" || has_shell_req || has_switch {
                        theme::AMBER
                    } else {
                        theme::MINT
                    };
                    let num = s
                        .number
                        .map(|n| format!("{n:>2} "))
                        .unwrap_or_else(|| " · ".into());
                    let pill_w = pill_text.chars().count();
                    let has_draft = s.is_open_live() && state.draft_streams.contains(id);
                    let draft_w = if has_draft { 2 } else { 0 };
                    // Guaranteed 1-space gap between truncated name and right pill.
                    let prefix_w = 1 + num.chars().count() + 2;
                    let right_w = draft_w + pill_w + 1;
                    let name_budget = w.saturating_sub(prefix_w + right_w + 1);
                    let full_label = format!("{}/{}", s.project, s.heading());
                    let truncated = truncate(&full_label, name_budget);
                    let pad = w.saturating_sub(prefix_w + truncated.chars().count() + right_w);

                    let mut spans = vec![
                        Span::styled(
                            "▎",
                            Style::default().fg(bar_color).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(num, Style::default().fg(ATT_NUM_FG)),
                        Span::styled(dot, dot_style),
                        Span::styled(
                            truncated,
                            Style::default()
                                .fg(STREAM_ACTIVE_FG)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(" ".repeat(pad)),
                    ];
                    if has_draft {
                        spans.push(Span::styled("✎ ", Style::default().fg(DRAFT_FG)));
                    }
                    spans.push(Span::styled(pill_text, pill_style));
                    spans.push(Span::raw(" "));
                    frame.render_widget(
                        Paragraph::new(Line::from(spans)).style(Style::default().bg(bg)),
                        row_rect,
                    );
                }
            }
            RailRow::Divider => {
                render_hairline(frame, row_rect, w);
            }
            RailRow::Spacer => {
                frame.render_widget(
                    Paragraph::new("").style(Style::default().bg(theme::RAIL_BG)),
                    row_rect,
                );
            }
            RailRow::ProjectHeader {
                name,
                count,
                collapsed,
            } => {
                let add_w = 2u16;
                let toggle_w = list_area.width.saturating_sub(add_w);
                state.hit_regions.push(HitRegion {
                    rect: Rect::new(list_area.x, y, toggle_w, 1),
                    target: ClickTarget::RailProjectToggle(name.clone()),
                });
                state.hit_regions.push(HitRegion {
                    rect: Rect::new(list_area.x + toggle_w, y, add_w, 1),
                    target: ClickTarget::RailProjectAdd(name.clone()),
                });

                let arrow = if *collapsed { "  ▸ " } else { "  ▾ " };
                let count_s = format!("  {count}");
                let left_w = 4 + name.chars().count() + count_s.chars().count();
                let pad = w.saturating_sub(left_w + 2);
                let bg = if is_cursor {
                    theme::RAIL_CURSOR_BG
                } else {
                    theme::RAIL_BG
                };
                let line = Line::from(vec![
                    Span::styled(arrow, Style::default().fg(theme::project_tint(name))),
                    Span::styled(
                        name.clone(),
                        Style::default()
                            .fg(PROJ_NAME_FG)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(count_s, Style::default().fg(theme::RAIL_DIM)),
                    Span::raw(" ".repeat(pad)),
                    Span::styled(
                        "+ ",
                        Style::default().fg(if is_cursor {
                            HEADER_LABEL
                        } else {
                            PROJ_PLUS_FG
                        }),
                    ),
                ]);
                frame.render_widget(
                    Paragraph::new(line).style(Style::default().bg(bg)),
                    row_rect,
                );
            }
            RailRow::Stream(id) | RailRow::OutsideTab(id) => {
                state.hit_regions.push(HitRegion {
                    rect: row_rect,
                    target: ClickTarget::RailStream(id.clone()),
                });
                if let Some(s) = state.fleet.streams.get(id) {
                    let is_active = active_id.as_deref() == Some(id.as_str());
                    let is_mounted = mounted_ids.iter().any(|m| m == id);
                    let lbl = s.normalized_label();
                    let fin_mins = s.finished_mins_ago();

                    let bg = if is_cursor {
                        theme::RAIL_CURSOR_BG
                    } else if is_active {
                        theme::RAIL_ACTIVE_BG
                    } else {
                        theme::RAIL_BG
                    };

                    // Left active/cursor/split indicator bar (1 col).
                    let bar = if is_cursor {
                        Span::styled(
                            "▎",
                            Style::default()
                                .fg(theme::AMBER)
                                .add_modifier(Modifier::BOLD),
                        )
                    } else if is_active {
                        Span::styled(
                            "▎",
                            Style::default()
                                .fg(theme::BLUE)
                                .add_modifier(Modifier::BOLD),
                        )
                    } else if is_mounted {
                        Span::styled("▪", Style::default().fg(MOUNTED_PIP_FG))
                    } else {
                        Span::raw(" ")
                    };

                    let num = s
                        .number
                        .map(|n| format!("{n:>2} "))
                        .unwrap_or_else(|| " · ".into());
                    let num_style = Style::default().fg(if is_active || is_cursor {
                        NUM_ACTIVE_FG
                    } else {
                        theme::RAIL_FAINT
                    });

                    let is_restoring = state.restoring_streams.contains(id);
                    // Left semantic status dot (2 cols: glyph + space).
                    let (dot_text, dot_style) = if is_restoring && !s.is_open_live() {
                        (
                            format!("{} ", theme::spinner(state.spinner_frame)),
                            Style::default()
                                .fg(theme::AMBER)
                                .add_modifier(Modifier::BOLD),
                        )
                    } else {
                        left_status_dot(lbl, fin_mins, state.spinner_frame)
                    };

                    // Quiet right metadata: high-signal cues + optional concise state word + aligned harness tag.
                    let mut right_spans: Vec<Span<'static>> = Vec::new();
                    let mut right_w = 0usize;

                    let is_interrupted =
                        state.fleet.interrupted_streams.contains_key(id) && lbl != "Working";
                    if is_interrupted {
                        right_spans.push(Span::styled(
                            "↺ ",
                            Style::default()
                                .fg(theme::AMBER)
                                .add_modifier(Modifier::BOLD),
                        ));
                        right_w += 2;
                    }
                    if state.fleet.switch_proposals.contains_key(id) {
                        right_spans.push(Span::styled(
                            "⇄ ",
                            Style::default()
                                .fg(theme::AMBER)
                                .add_modifier(Modifier::BOLD),
                        ));
                        right_w += 2;
                    }
                    if state.fleet.pending_shell_requests.contains_key(id) {
                        right_spans.push(Span::styled(
                            "⌘ ",
                            Style::default()
                                .fg(theme::AMBER)
                                .add_modifier(Modifier::BOLD),
                        ));
                        right_w += 2;
                    }
                    if state.fleet.has_queued_directive(id) {
                        right_spans.push(Span::styled(
                            "✉ ",
                            Style::default()
                                .fg(theme::BLUE)
                                .add_modifier(Modifier::BOLD),
                        ));
                        right_w += 2;
                    }
                    if s.is_open_live() && state.draft_streams.contains(id) {
                        right_spans.push(Span::styled("✎ ", Style::default().fg(DRAFT_FG)));
                        right_w += 2;
                    } else if s.worktree.is_some() {
                        right_spans.push(Span::styled("⎇ ", Style::default().fg(WORKTREE_FG)));
                        right_w += 2;
                    }

                    if is_restoring && !s.is_open_live() && w >= 26 {
                        right_spans.push(Span::styled(
                            "rest ",
                            Style::default()
                                .fg(theme::AMBER)
                                .add_modifier(Modifier::BOLD),
                        ));
                        right_w += 5;
                    } else if is_interrupted && w >= 26 {
                        right_spans.push(Span::styled(
                            "cont ",
                            Style::default()
                                .fg(theme::AMBER)
                                .add_modifier(Modifier::BOLD),
                        ));
                        right_w += 5;
                    } else if lbl == "Needs you" {
                        right_spans.push(Span::styled(
                            "ask ",
                            Style::default().fg(DRAFT_FG).add_modifier(Modifier::BOLD),
                        ));
                        right_w += 4;
                    } else if let Some(mins) = fin_mins {
                        let age = format!("{} ", short_duration(mins));
                        right_w += age.chars().count();
                        right_spans.push(Span::styled(age, Style::default().fg(theme::MINT)));
                    } else if lbl == "Parked" && w >= 26 {
                        right_spans.push(Span::styled("park ", Style::default().fg(PROJ_PLUS_FG)));
                        right_w += 5;
                    } else if lbl == "Stopped" && w >= 26 {
                        right_spans.push(Span::styled("stop ", Style::default().fg(theme::CORAL)));
                        right_w += 5;
                    }

                    let tag = theme::harness_tag(&s.agent);
                    right_w += unicode_width::UnicodeWidthStr::width(tag.as_str()) + 1;
                    right_spans.push(Span::styled(
                        tag,
                        Style::default().fg(if is_active || is_cursor {
                            TAG_ACTIVE_FG
                        } else {
                            theme::RAIL_DIM
                        }),
                    ));
                    right_spans.push(Span::raw(" "));

                    let prefix_w = 1 + num.chars().count() + 2;
                    let name_budget = w.saturating_sub(prefix_w + right_w + 1);
                    let title = truncate(s.heading(), name_budget);
                    let pad = w.saturating_sub(prefix_w + title.chars().count() + right_w);

                    let name_style = if !s.is_open_live() {
                        Style::default().fg(STREAM_PARKED_FG)
                    } else if is_active || is_cursor {
                        Style::default()
                            .fg(STREAM_ACTIVE_FG)
                            .add_modifier(Modifier::BOLD)
                    } else if matches!(lbl, "Needs you" | "Working") {
                        Style::default()
                            .fg(STREAM_LIVE_FG)
                            .add_modifier(Modifier::BOLD)
                    } else if fin_mins.is_some() {
                        Style::default().fg(STREAM_LIVE_FG)
                    } else {
                        Style::default().fg(STREAM_IDLE_FG)
                    };

                    let mut spans = vec![
                        bar,
                        Span::styled(num, num_style),
                        Span::styled(dot_text, dot_style),
                        Span::styled(title, name_style),
                        Span::raw(" ".repeat(pad)),
                    ];
                    spans.extend(right_spans);

                    frame.render_widget(
                        Paragraph::new(Line::from(spans)).style(Style::default().bg(bg)),
                        row_rect,
                    );
                }
            }
            RailRow::OutsideHeader(n) => {
                let line = Line::from(vec![
                    Span::styled(
                        "  OUTSIDE DESK",
                        Style::default()
                            .fg(Color::Rgb(0x75, 0x7F, 0x8E))
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!(" · {n}"), Style::default().fg(PROJ_PLUS_FG)),
                ]);
                frame.render_widget(
                    Paragraph::new(line).style(Style::default().bg(theme::RAIL_BG)),
                    row_rect,
                );
            }
        }
    }
}

fn render_hairline(frame: &mut Frame, rect: Rect, width: usize) {
    let line = if width > 4 {
        format!("  {}  ", "─".repeat(width - 4))
    } else {
        "─".repeat(width)
    };
    frame.render_widget(
        Paragraph::new(Span::styled(line, Style::default().fg(theme::RAIL_RULE)))
            .style(Style::default().bg(theme::RAIL_BG)),
        rect,
    );
}

fn left_status_dot(state_label: &str, finished_mins: Option<i64>, spin: usize) -> (String, Style) {
    if state_label == "Needs you" {
        return (
            "● ".to_string(),
            Style::default()
                .fg(theme::AMBER)
                .add_modifier(Modifier::BOLD),
        );
    }
    if state_label == "Working" {
        return (
            format!("{} ", theme::spinner(spin)),
            Style::default()
                .fg(theme::BLUE)
                .add_modifier(Modifier::BOLD),
        );
    }
    if finished_mins.is_some() {
        return (
            "✓ ".to_string(),
            Style::default()
                .fg(theme::MINT)
                .add_modifier(Modifier::BOLD),
        );
    }
    match state_label {
        "Parked" => ("◌ ".to_string(), Style::default().fg(DOT_PARKED_FG)),
        "Stopped" => (
            "✕ ".to_string(),
            Style::default()
                .fg(theme::CORAL)
                .add_modifier(Modifier::BOLD),
        ),
        _ => ("· ".to_string(), Style::default().fg(DOT_IDLE_FG)),
    }
}

fn short_duration(mins: i64) -> String {
    if mins < 60 {
        format!("{mins}m")
    } else if mins < 1440 {
        format!("{}h", mins / 60)
    } else {
        format!("{}d", mins / 1440)
    }
}

pub fn truncate(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}
