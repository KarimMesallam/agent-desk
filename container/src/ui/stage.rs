use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};

use crate::links::LinkHit;
use crate::model::{AppState, ClickTarget, FocusTarget, HitRegion};
use crate::pty_pool::PtyPool;
use crate::wall_poller::WallTarget;
use crate::{theme, vt_render};

#[derive(Default)]
pub struct StageRenderOut {
    pub osc8_links: Vec<LinkHit>,
    pub skip_bidi_rects: Vec<Rect>,
    pub link_panes: Vec<(Rect, Option<String>)>,
    /// Inner pane rect of a skimmed (non-active) Rail preview so `ui/mod.rs` paints the grey veil.
    pub skim_rect: Option<Rect>,
    /// Read-only live capture target when skimming a running stream that isn't already warm in `PtyPool`.
    pub skim_poll_target: Option<WallTarget>,
}

pub fn render(
    frame: &mut Frame,
    slot_areas: &[Rect],
    state: &mut AppState,
    pty_pool: &mut PtyPool,
    skim_stream_id: Option<&str>,
) -> StageRenderOut {
    let mut out = StageRenderOut::default();
    let pinned_sessions: Vec<String> = state
        .slots
        .iter()
        .filter_map(|id| state.fleet.streams.get(id)?.session_target())
        .collect();
    let collisions = state.fleet.checkout_collisions();
    let total_slots = slot_areas.len();
    let active_slot = state.active_slot.min(state.slots.len().saturating_sub(1));

    for (view_idx, &slot_area) in slot_areas.iter().enumerate() {
        // In single-pane modes (Focus / Zen), always render `state.active_slot` even if multiple
        // slots remain in `state.slots`, so Stage and right Inspector can never desync.
        let slot_idx = if total_slots == 1 { active_slot } else { view_idx };

        state.hit_regions.push(HitRegion {
            rect: slot_area,
            target: ClickTarget::StageSlot(slot_idx),
        });

        let is_skim_slot = skim_stream_id.is_some() && (total_slots == 1 || slot_idx == active_slot);
        let focused = !is_skim_slot && state.focus == FocusTarget::Stage(slot_idx);
        let stream_id = if is_skim_slot {
            skim_stream_id.map(str::to_string)
        } else {
            state.slots.get(slot_idx).cloned()
        };
        let stream = stream_id.as_deref().and_then(|id| state.fleet.streams.get(id));

        let Some(stream) = stream else {
            let block = Block::default()
                .title(Span::styled(" Desk Stage ", Style::default().fg(theme::QUIET)))
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(if focused { theme::AMBER } else { theme::LINE }))
                .style(Style::default().bg(theme::GROUND));
            let inner = block.inner(slot_area);
            frame.render_widget(block, slot_area);
            let hint = Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled(
                    "No stream selected",
                    Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    "Press Alt+n to start a stream, or click one in the Fleet Rail.",
                    Style::default().fg(theme::QUIET),
                )),
            ])
            .alignment(Alignment::Center);
            frame.render_widget(hint, inner);
            continue;
        };

        let label = stream.normalized_label();
        let fin_mins = stream.finished_mins_ago();
        let border_color = if is_skim_slot {
            Color::Rgb(0x63, 0x6C, 0x7A)
        } else {
            theme::state_border_color(label, fin_mins.is_some(), focused)
        };

        let mut title_spans = vec![Span::raw(" ")];
        if is_skim_slot {
            title_spans.push(Span::styled(
                " 👁 SKIM ",
                Style::default()
                    .fg(theme::GROUND)
                    .bg(Color::Rgb(0x8B, 0x94, 0xA3))
                    .add_modifier(Modifier::BOLD),
            ));
            title_spans.push(Span::raw(" "));
        }
        if let Some(num) = stream.number {
            title_spans.push(Span::styled(
                format!("#{num} "),
                Style::default().fg(theme::QUIET),
            ));
        }
        title_spans.push(Span::styled(
            stream.project.clone(),
            Style::default()
                .fg(if is_skim_slot {
                    theme::QUIET
                } else {
                    theme::project_color(&stream.project)
                })
                .add_modifier(Modifier::BOLD),
        ));
        title_spans.push(Span::styled("/", Style::default().fg(theme::MUTED)));
        title_spans.push(Span::styled(
            stream.heading().to_string(),
            Style::default()
                .fg(if is_skim_slot { theme::QUIET } else { theme::TEXT })
                .add_modifier(Modifier::BOLD),
        ));
        title_spans.push(Span::styled(
            format!(" [{}]", stream.agent),
            Style::default().fg(theme::MUTED),
        ));

        let (badge, badge_style) = theme::state_badge(label, fin_mins, state.spinner_frame);
        title_spans.push(Span::raw(" "));
        title_spans.push(Span::styled(badge, badge_style));

        if let Some(dur) = stream.busy_duration_label() {
            title_spans.push(Span::styled(format!(" {dur}"), Style::default().fg(theme::BLUE)));
        }
        if let Some(wt) = &stream.worktree {
            title_spans.push(Span::styled(format!(" ⎇ {wt}"), Style::default().fg(theme::MINT)));
        } else if stream.is_open_live()
            && stream
                .dir
                .as_deref()
                .is_some_and(|d| collisions.get(d).copied().unwrap_or(0) > 1)
        {
            title_spans.push(Span::styled(" ⚠ shared", Style::default().fg(theme::AMBER)));
        }
        if stream.limit.is_some() {
            title_spans.push(Span::styled(
                " LIMIT ",
                Style::default()
                    .fg(theme::GROUND)
                    .bg(theme::CORAL)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        title_spans.push(Span::raw(" "));

        // Right-aligned slot indicator / skim banner / scrollback badge
        let session_opt = stream.session_target();
        let scroll_offset = if is_skim_slot {
            0
        } else {
            session_opt
                .as_deref()
                .and_then(|s| pty_pool.get_existing(s))
                .map(|p| p.display_offset())
                .unwrap_or(0)
        };

        let mut right_spans: Vec<Span<'static>> = Vec::new();
        if is_skim_slot {
            right_spans.push(Span::styled(
                " Preview · Enter: open · Esc: back ",
                Style::default()
                    .fg(Color::Rgb(0xC4, 0xC9, 0xD2))
                    .bg(Color::Rgb(0x26, 0x2B, 0x33)),
            ));
        } else if stream.pane_in_mode {
            right_spans.push(Span::styled(
                " SCROLLING (copy-mode · type or q to return) ",
                Style::default()
                    .fg(theme::GROUND)
                    .bg(theme::CORAL)
                    .add_modifier(Modifier::BOLD),
            ));
        } else if scroll_offset > 0 {
            right_spans.push(Span::styled(
                format!(" SCROLLING +{scroll_offset} (Shift+PgDn/type to return) "),
                Style::default()
                    .fg(theme::AMBER_INK)
                    .bg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if total_slots > 1 {
            right_spans.push(Span::styled(
                format!(" [{}/{}] ", slot_idx + 1, total_slots),
                Style::default().fg(if focused { theme::AMBER } else { theme::MUTED }),
            ));
        }

        let compact_edge = total_slots == 1 && frame.area().width < 85;
        let mut block = Block::default()
            .title(Line::from(title_spans))
            .borders(if compact_edge { Borders::TOP } else { Borders::ALL })
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color))
            .style(Style::default().bg(theme::GROUND));
        if !right_spans.is_empty() {
            block = block.title_top(Line::from(right_spans).alignment(Alignment::Right));
        }

        let inner = block.inner(slot_area);
        frame.render_widget(block, slot_area);

        if inner.width == 0 || inner.height == 0 {
            continue;
        }

        if is_skim_slot {
            out.skim_rect = Some(inner);
        } else {
            out.link_panes.push((inner, stream.dir.clone()));
        }
        if stream.is_open_live() && crate::bidi::harness_handles_bidi_natively(&stream.agent) {
            out.skip_bidi_rects.push(inner);
        }

        if stream.is_open_live() && stream.steerable {
            if is_skim_slot {
                // Read-only skim preview: reuse warm PTY if already mounted, else live-poll via
                // tmux `capture-pane -p -e` so skimming NEVER attaches, resizes, or marks seen.
                if let Some(session_name) = session_opt.as_deref()
                    && let Some(live) = pty_pool.get_existing(session_name)
                {
                    if let Ok(term) = live.term.lock() {
                        vt_render::render_term(&*term, inner, frame.buffer_mut(), false);
                    }
                } else {
                    let pane_target = stream
                        .pane
                        .clone()
                        .or_else(|| session_opt.as_ref().map(|s| format!("={s}:")));
                    if let Some(pane) = pane_target {
                        out.skim_poll_target = Some(WallTarget {
                            stream_id: stream.id.clone(),
                            pane_target: pane,
                            fast: true,
                        });
                    }
                    if let Some(captured) = state.wall_tiles.get(&stream.id) {
                        render_skim_capture(frame, inner, captured);
                    } else {
                        render_status_card(
                            frame,
                            inner,
                            &format!("Skimming {}…", stream.id),
                            stream.doing.as_deref().unwrap_or("Capturing live terminal…"),
                            "Press Enter to open · Esc to return to active stream.",
                        );
                    }
                }
            } else if let Some(session_name) = session_opt {
                match pty_pool.get_or_attach(&session_name, inner.width, inner.height, &pinned_sessions) {
                    Ok(live) => {
                        if let Ok(term) = live.term.lock() {
                            out.osc8_links.extend(vt_render::render_term(
                                &*term,
                                inner,
                                frame.buffer_mut(),
                                focused,
                            ));
                        }
                    }
                    Err(err) => {
                        render_status_card(
                            frame,
                            inner,
                            &format!("Could not attach to {}", stream.id),
                            &err,
                            "Press Alt+Enter for raw tmux or F5 to reload.",
                        );
                    }
                }
            } else {
                render_status_card(
                    frame,
                    inner,
                    &format!("{} runs in a tmux pane outside Desk", stream.heading()),
                    "Move it into Desk to open a live interactive view here.",
                    "Press Alt+x → M (Move into Desk).",
                );
            }
        } else if state.restoring_streams.contains(&stream.id) {
            render_status_card(
                frame,
                inner,
                &format!("Restoring {}…", stream.id),
                "Reopening tmux session on its saved conversation.",
                "You can keep browsing other streams while this finishes.",
            );
        } else if label == "Parked" {
            let server_offline = state
                .fleet
                .usage
                .harnesses
                .iter()
                .find(|h| h.id == stream.agent)
                .is_some_and(|h| h.health.as_ref().is_some_and(|hh| !hh.online));
            let detail = if server_offline {
                format!(
                    "⚠ {} server offline — start the local server first, or press Alt+s to switch harness.",
                    stream.agent
                )
            } else {
                "Its conversation is saved on disk and ready to resume.".into()
            };
            let hint = if server_offline {
                "Press Alt+s to switch harness, r to retry restore, or Alt+x to remove."
            } else {
                "Press r to restore, or Alt+x to remove from Desk."
            };
            render_status_card(
                frame,
                inner,
                &format!("{} is parked", stream.id),
                &detail,
                hint,
            );
        } else if !stream.in_desk {
            render_status_card(
                frame,
                inner,
                &format!("{} runs in a bare terminal tab", stream.heading()),
                stream.doing.as_deref().unwrap_or("Outside tmux — watch only until moved into Desk."),
                "Press Alt+x → M to move into Desk, or e to end the tab.",
            );
        } else {
            let server_offline = state
                .fleet
                .usage
                .harnesses
                .iter()
                .find(|h| h.id == stream.agent)
                .is_some_and(|h| h.health.as_ref().is_some_and(|hh| !hh.online));
            let stopped_n = state.fleet.stopped_unparked_ids().len();
            let detail = if server_offline {
                format!(
                    "⚠ {} server offline — start the local model server, or switch harness (Alt+s).",
                    stream.agent
                )
            } else {
                stream.dir.as_deref().unwrap_or("").to_string()
            };
            let hint = if server_offline {
                "Press Alt+s to switch harness, r to retry restore, or Alt+x to remove.".into()
            } else if stopped_n > 1 {
                format!(
                    "Press r to restore, a to restore all {stopped_n} stopped streams, or Alt+x to remove."
                )
            } else {
                "Press r to restore on its saved conversation, or Alt+x to remove.".into()
            };
            render_status_card(
                frame,
                inner,
                &format!("{} is stopped ({})", stream.id, stream.state),
                &detail,
                &hint,
            );
        }
    }
    out
}

fn render_skim_capture(frame: &mut Frame, area: Rect, captured: &Text<'static>) {
    let mut end = captured.lines.len();
    while end > 0
        && captured.lines[end - 1]
            .spans
            .iter()
            .all(|s| s.content.trim().is_empty())
    {
        end -= 1;
    }
    let h = area.height as usize;
    let start = end.saturating_sub(h);
    let slice = Text::from(captured.lines[start..end].to_vec());
    frame.render_widget(Paragraph::new(slice), area);
}

pub fn render_companion_shell(
    frame: &mut Frame,
    area: Rect,
    state: &mut AppState,
    pty_pool: &mut PtyPool,
) -> Vec<LinkHit> {
    let focused = state.focus == FocusTarget::CompanionShell;
    let key = state
        .active_stream()
        .map(|s| s.id.clone())
        .unwrap_or_else(|| "_global".to_string());
    let cwd = state
        .shell_cwd_overrides
        .get(&key)
        .cloned()
        .or_else(|| state.active_stream().and_then(|s| s.dir.clone()))
        .unwrap_or_else(|| ".".to_string());
    let shell_kind = state.shell_kind_overrides.get(&key).cloned();
    let banner = state.active_shell_banners.get(&key).cloned();

    let shell_title = if shell_kind.as_deref() == Some("powershell") {
        " PowerShell (Windows) "
    } else {
        " Shell "
    };
    let mut title_spans = vec![
        Span::styled(
            shell_title,
            Style::default()
                .fg(if focused { theme::AMBER } else { theme::MINT })
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {cwd} "), Style::default().fg(theme::QUIET)),
    ];
    if banner.is_some() {
        title_spans.push(Span::styled(
            " ⌘ Agent requested ",
            Style::default()
                .fg(theme::AMBER_INK)
                .bg(theme::AMBER)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let block = Block::default()
        .title(Line::from(title_spans))
        .title_top(
            Line::from(Span::styled(
                if focused {
                    " Alt+l:agent · Alt+t:hide "
                } else {
                    " Alt+t to focus "
                },
                Style::default().fg(theme::MUTED),
            ))
            .alignment(Alignment::Right),
        )
        .borders(if frame.area().width < 85 { Borders::TOP } else { Borders::ALL })
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused {
            theme::AMBER
        } else if banner.is_some() {
            theme::MINT
        } else {
            theme::LINE
        }))
        .style(Style::default().bg(theme::GROUND));

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return Vec::new();
    }

    let pty_area = if let Some(req) = &banner
        && inner.height >= 3
    {
        let banner_rect = Rect::new(inner.x, inner.y, inner.width, 1);
        let term_rect = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1);

        let sanitized = req.sanitized_cmd();
        let has_cmd = !sanitized.is_empty();
        let paste_label = if has_cmd { " [Paste Alt+y] " } else { "" };
        let dismiss_label = " [×] ";
        let right_w = (paste_label.chars().count() + dismiss_label.chars().count()) as u16;

        let mut left_text = String::from(" ⌘ ");
        if !req.note.is_empty() {
            left_text.push_str(&req.note);
        } else {
            left_text.push_str("Agent requested terminal");
        }
        if has_cmd {
            left_text.push_str("  │  $ ");
            left_text.push_str(&sanitized);
        }
        let max_left = inner.width.saturating_sub(right_w + 1) as usize;
        let truncated_left: String = if left_text.chars().count() > max_left && max_left > 1 {
            let mut s: String = left_text.chars().take(max_left - 1).collect();
            s.push('…');
            s
        } else {
            left_text
        };
        let pad = (inner.width as usize)
            .saturating_sub(truncated_left.chars().count() + right_w as usize);

        let mut spans = vec![
            Span::styled(
                truncated_left,
                Style::default()
                    .fg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(pad)),
        ];
        if has_cmd {
            let paste_w = paste_label.chars().count() as u16;
            let paste_x = banner_rect.x + banner_rect.width.saturating_sub(right_w);
            state.hit_regions.push(HitRegion {
                rect: Rect::new(paste_x, banner_rect.y, paste_w, 1),
                target: ClickTarget::ShellPasteCmd,
            });
            spans.push(Span::styled(
                paste_label,
                Style::default()
                    .fg(theme::AMBER_INK)
                    .bg(theme::MINT)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        let dis_w = dismiss_label.chars().count() as u16;
        let dis_x = banner_rect.x + banner_rect.width.saturating_sub(dis_w);
        state.hit_regions.push(HitRegion {
            rect: Rect::new(dis_x, banner_rect.y, dis_w, 1),
            target: ClickTarget::ShellDismissBanner,
        });
        spans.push(Span::styled(
            dismiss_label,
            Style::default().fg(theme::QUIET).bg(theme::RAISED),
        ));

        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(theme::WARM_BG)),
            banner_rect,
        );
        term_rect
    } else {
        inner
    };

    match pty_pool.get_or_spawn_shell(
        &key,
        &cwd,
        shell_kind.as_deref(),
        pty_area.width,
        pty_area.height,
    ) {
        Ok(shell) => {
            if let Ok(term) = shell.term.lock() {
                return vt_render::render_term(&*term, pty_area, frame.buffer_mut(), focused);
            }
        }
        Err(err) => {
            render_status_card(frame, pty_area, "Shell error", &err, "Press Alt+t to close.");
        }
    }
    Vec::new()
}

fn render_status_card(frame: &mut Frame, area: Rect, title: &str, body: &str, hint: &str) {
    let pad_top = area.height.saturating_sub(5) / 2;
    let mut lines = vec![Line::from(""); pad_top as usize];
    lines.push(Line::from(Span::styled(
        title.to_string(),
        Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD),
    )));
    if !body.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(body.to_string(), Style::default().fg(theme::QUIET))));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(hint.to_string(), Style::default().fg(theme::AMBER))));

    frame.render_widget(
        Paragraph::new(lines)
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        area,
    );
}
