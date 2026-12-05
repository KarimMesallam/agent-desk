use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use crate::model::{AppState, ClickTarget, FocusTarget, HitRegion, RailRow};
use crate::theme;

pub fn render(frame: &mut Frame, area: Rect, state: &mut AppState) {
    let focused = state.focus == FocusTarget::Rail;
    let border_color = if focused { theme::AMBER } else { theme::LINE };

    let title = if state.filtering_rail || !state.rail_filter.is_empty() {
        format!(" /{} ", state.rail_filter)
    } else {
        format!(" Fleet ({}) ", state.fleet.streams.len())
    };

    let add_proj_label = " [+proj] ";
    let add_proj_w = add_proj_label.chars().count() as u16;
    let mut block = Block::default()
        .title(Span::styled(
            title,
            Style::default()
                .fg(if focused || state.filtering_rail {
                    theme::AMBER
                } else {
                    theme::QUIET
                })
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(theme::CARD));
    if area.width >= add_proj_w + 14 {
        block = block.title_top(
            Line::from(Span::styled(add_proj_label, Style::default().fg(theme::MINT)))
                .alignment(Alignment::Right),
        );
        state.hit_regions.push(HitRegion {
            rect: Rect::new(
                area.x + area.width.saturating_sub(add_proj_w + 1),
                area.y,
                add_proj_w,
                1,
            ),
            target: ClickTarget::RailNewProject,
        });
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 6 || inner.height == 0 {
        return;
    }

    let rows = state
        .fleet
        .rail_rows(&state.rail_filter, &state.collapsed_projects);
    if rows.is_empty() {
        let msg = if state.rail_filter.is_empty() {
            "No streams yet. Press Alt+n."
        } else {
            "No matches. Press Esc."
        };
        frame.render_widget(
            Paragraph::new(Span::styled(msg, Style::default().fg(theme::MUTED))),
            inner,
        );
        return;
    }

    if state.rail_cursor >= rows.len() {
        state.rail_cursor = rows.len() - 1;
    }

    let visible_h = inner.height as usize;
    if state.rail_cursor <= 1 {
        state.rail_scroll = 0;
    } else if state.rail_cursor < state.rail_scroll {
        state.rail_scroll = state.rail_cursor;
    } else if state.rail_cursor >= state.rail_scroll + visible_h {
        state.rail_scroll = state.rail_cursor + 1 - visible_h;
    }

    let collisions = state.fleet.checkout_collisions();
    let active_id = state.active_stream_id().map(str::to_string);
    let mounted_ids = state.slots.clone();
    let w = inner.width as usize;

    for (vis_idx, row) in rows
        .iter()
        .enumerate()
        .skip(state.rail_scroll)
        .take(visible_h)
    {
        let y = inner.y + (vis_idx - state.rail_scroll) as u16;
        let row_rect = Rect::new(inner.x, y, inner.width, 1);
        let is_cursor = focused && vis_idx == state.rail_cursor;

        match row {
            RailRow::AttentionHeader(n) => {
                let line = Line::from(vec![
                    Span::styled(
                        format!(" ⚡ ATTENTION ({n})"),
                        Style::default()
                            .fg(theme::AMBER)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]);
                frame.render_widget(
                    Paragraph::new(line).style(Style::default().bg(theme::WARM_BG)),
                    row_rect,
                );
            }
            RailRow::AttentionStream(id) => {
                state.hit_regions.push(HitRegion {
                    rect: row_rect,
                    target: ClickTarget::RailStream(id.clone()),
                });
                if let Some(s) = state.fleet.streams.get(id) {
                    let is_active = active_id.as_deref() == Some(id.as_str());
                    let bg = if is_cursor {
                        ratatui::style::Color::Rgb(0x2B, 0x32, 0x3D)
                    } else {
                        theme::WARM_BG
                    };
                    let (badge, badge_style) =
                        theme::state_badge(s.normalized_label(), s.finished_mins_ago(), state.spinner_frame);
                    let has_shell_req = state.fleet.pending_shell_requests.contains_key(id);
                    let has_draft = s.is_open_live() && state.draft_streams.contains(id);
                    let extra_w = (if has_shell_req { 2 } else { 0 }) + (if has_draft { 2 } else { 0 });
                    let num = s.number.map(|n| format!("{n:>2} ")).unwrap_or_else(|| " · ".into());
                    let label = format!("{}/{}", s.project, s.heading());
                    let max_name = w.saturating_sub(badge.chars().count() + num.len() + extra_w + 3);
                    let truncated = truncate(&label, max_name);
                    let pad = w.saturating_sub(
                        2 + num.len() + truncated.chars().count() + extra_w + badge.chars().count() + 1,
                    );
                    let marker = if is_cursor {
                        "▶"
                    } else if is_active {
                        "▸"
                    } else {
                        " "
                    };
                    let mut spans = vec![
                        Span::styled(
                            marker,
                            Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(num, Style::default().fg(theme::QUIET)),
                        Span::styled(
                            truncated,
                            Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(" ".repeat(pad)),
                    ];
                    if has_shell_req {
                        spans.push(Span::styled(
                            "⌘ ",
                            Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD),
                        ));
                    }
                    if has_draft {
                        spans.push(Span::styled(
                            "✎ ",
                            Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD),
                        ));
                    }
                    spans.push(Span::styled(badge, badge_style));
                    spans.push(Span::raw(" "));
                    let line = Line::from(spans);
                    frame.render_widget(Paragraph::new(line).style(Style::default().bg(bg)), row_rect);
                }
            }
            RailRow::ProjectHeader { name, count, collapsed } => {
                let add_w = 3u16;
                let toggle_w = inner.width.saturating_sub(add_w);
                state.hit_regions.push(HitRegion {
                    rect: Rect::new(inner.x, y, toggle_w, 1),
                    target: ClickTarget::RailProjectToggle(name.clone()),
                });
                state.hit_regions.push(HitRegion {
                    rect: Rect::new(inner.x + toggle_w, y, add_w, 1),
                    target: ClickTarget::RailProjectAdd(name.clone()),
                });

                let arrow = if *collapsed { "▸" } else { "▾" };
                let left = format!(" {arrow} {name} ({count})");
                let pad = w.saturating_sub(left.chars().count() + 3);
                let bg = if is_cursor { theme::RAISED } else { theme::CARD };
                let line = Line::from(vec![
                    Span::styled(
                        left,
                        Style::default()
                            .fg(theme::project_color(name))
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(" ".repeat(pad)),
                    Span::styled("[+]", Style::default().fg(theme::QUIET)),
                ]);
                frame.render_widget(Paragraph::new(line).style(Style::default().bg(bg)), row_rect);
            }
            RailRow::Stream(id) | RailRow::OutsideTab(id) => {
                state.hit_regions.push(HitRegion {
                    rect: row_rect,
                    target: ClickTarget::RailStream(id.clone()),
                });
                if let Some(s) = state.fleet.streams.get(id) {
                    let is_active = active_id.as_deref() == Some(id.as_str());
                    let is_mounted = mounted_ids.iter().any(|m| m == id);
                    let bg = if is_cursor {
                        ratatui::style::Color::Rgb(0x2B, 0x32, 0x3D)
                    } else if is_active {
                        theme::WARM_BG
                    } else {
                        theme::CARD
                    };

                    let marker = if is_cursor {
                        Span::styled("▶", Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD))
                    } else if is_active {
                        Span::styled("▸", Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD))
                    } else if is_mounted {
                        Span::styled("▪", Style::default().fg(theme::BLUE))
                    } else {
                        Span::raw(" ")
                    };

                    let num = s
                        .number
                        .map(|n| format!("{n:>2} "))
                        .unwrap_or_else(|| " · ".into());
                    let tag = theme::harness_tag(&s.agent);
                    let (badge, badge_style) =
                        theme::state_badge(s.normalized_label(), s.finished_mins_ago(), state.spinner_frame);

                    let mut flags = String::new();
                    if state.fleet.pending_shell_requests.contains_key(id) {
                        flags.push('⌘');
                    }
                    if s.is_open_live() && state.draft_streams.contains(id) {
                        flags.push('✎');
                    }
                    if s.worktree.is_some() {
                        flags.push('⎇');
                    } else if s.is_open_live()
                        && s.dir
                            .as_deref()
                            .is_some_and(|d| collisions.get(d).copied().unwrap_or(0) > 1)
                    {
                        flags.push('⚠');
                    }
                    if s.attached {
                        flags.push('◉');
                    }

                    let suffix_len =
                        1 + tag.len() + 1 + badge.chars().count() + if flags.is_empty() { 0 } else { 1 + flags.chars().count() };
                    let name_budget = w.saturating_sub(1 + num.len() + suffix_len + 1);
                    let title = truncate(s.heading(), name_budget);
                    let used = 1 + num.len() + title.chars().count() + suffix_len;
                    let pad = w.saturating_sub(used);

                    let name_style = if !s.is_open_live() {
                        Style::default().fg(theme::MUTED)
                    } else if is_active {
                        Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme::TEXT)
                    };

                    let mut spans = vec![
                        marker,
                        Span::styled(num, Style::default().fg(theme::MUTED)),
                        Span::styled(title, name_style),
                        Span::raw(" ".repeat(pad)),
                    ];
                    if !flags.is_empty() {
                        let flag_style = if flags.contains('⌘') || flags.contains('✎') {
                            Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD)
                        } else if flags.contains('⚠') {
                            Style::default().fg(theme::AMBER)
                        } else if flags.contains('⎇') {
                            Style::default().fg(theme::MINT)
                        } else {
                            Style::default().fg(theme::BLUE)
                        };
                        spans.push(Span::styled(flags, flag_style));
                        spans.push(Span::raw(" "));
                    }
                    spans.push(Span::styled(tag, Style::default().fg(theme::MUTED)));
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled(badge, badge_style));

                    frame.render_widget(Paragraph::new(Line::from(spans)).style(Style::default().bg(bg)), row_rect);
                }
            }
            RailRow::OutsideHeader(n) => {
                let line = Line::from(Span::styled(
                    format!(" ▾ outside desk ({n})"),
                    Style::default().fg(theme::QUIET).add_modifier(Modifier::BOLD),
                ));
                frame.render_widget(Paragraph::new(line).style(Style::default().bg(theme::CARD)), row_rect);
            }
        }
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
