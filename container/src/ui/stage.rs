use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::links::LinkHit;
use crate::model::{AppState, ClickTarget, FocusTarget, HitRegion, WorkspaceMode};
use crate::pty_pool::PtyPool;
use crate::wall_poller::WallTarget;
use crate::{theme, vt_render};

#[derive(Default)]
pub struct StageRenderOut {
    pub osc8_links: Vec<LinkHit>,
    pub skip_bidi_rects: Vec<Rect>,
    pub link_panes: Vec<(Rect, Option<String>)>,
    /// Live Codex panes whose underlined label-only markdown links resolve via rollout transcripts.
    pub codex_link_panes: Vec<(Rect, Option<String>)>,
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
        let slot_idx = if total_slots == 1 {
            active_slot
        } else {
            view_idx
        };

        let is_skim_slot =
            skim_stream_id.is_some() && (total_slots == 1 || slot_idx == active_slot);
        let focused = !is_skim_slot && state.focus == FocusTarget::Stage(slot_idx);
        let stream_id = if is_skim_slot {
            skim_stream_id.map(str::to_string)
        } else {
            state.slots.get(slot_idx).cloned()
        };
        let stream = stream_id
            .as_deref()
            .and_then(|id| state.fleet.streams.get(id));

        let Some(stream) = stream else {
            let block = Block::default()
                .title(Span::styled(
                    " Desk Stage ",
                    Style::default().fg(theme::QUIET),
                ))
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(if focused { theme::AMBER } else { theme::LINE }))
                .style(Style::default().bg(theme::GROUND));
            let inner = block.inner(slot_area);
            state.hit_regions.push(HitRegion {
                rect: slot_area,
                target: ClickTarget::StageSlot(slot_idx, inner),
            });
            frame.render_widget(block, slot_area);
            let action = if state.fleet.projects.is_empty() {
                "Alt+n Add project"
            } else {
                "Alt+n New stream"
            };
            let mut lines = Vec::new();
            if inner.height > 2 {
                lines.push(Line::from(""));
            }
            if inner.height > 1 {
                lines.push(Line::from(Span::styled(
                    "No stream selected",
                    Style::default()
                        .fg(theme::TEXT)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            lines.push(Line::from(Span::styled(
                action,
                Style::default().fg(theme::AMBER),
            )));
            let hint = Paragraph::new(lines).alignment(Alignment::Center);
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
                .fg(if is_skim_slot {
                    theme::QUIET
                } else {
                    theme::TEXT
                })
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
            title_spans.push(Span::styled(
                format!(" {dur}"),
                Style::default().fg(theme::BLUE),
            ));
        }
        if let Some(wt) = &stream.worktree {
            title_spans.push(Span::styled(
                format!(" ⎇ {wt}"),
                Style::default().fg(theme::MINT),
            ));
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
        let mut stage_queue_span: Option<(u16, u16)> = None;
        let queued_for_stream = if is_skim_slot {
            0
        } else {
            state.fleet.queued_count_for_stream(&stream.id)
        };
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
        if queued_for_stream > 0 {
            if !right_spans.is_empty() {
                right_spans.push(Span::raw(" "));
            }
            let offset: u16 = right_spans
                .iter()
                .map(|s| s.content.chars().count() as u16)
                .sum();
            let pill = format!(" ✉ {queued_for_stream} ");
            let pill_w = pill.chars().count() as u16;
            right_spans.push(Span::styled(
                pill,
                Style::default()
                    .fg(theme::GROUND)
                    .bg(theme::BLUE)
                    .add_modifier(Modifier::BOLD),
            ));
            stage_queue_span = Some((offset, pill_w));
        }
        if total_slots > 1 {
            right_spans.push(Span::styled(
                format!(" [{}/{}] ", slot_idx + 1, total_slots),
                Style::default().fg(if focused { theme::AMBER } else { theme::MUTED }),
            ));
        }

        let right_total_w: u16 = right_spans
            .iter()
            .map(|s| s.content.chars().count() as u16)
            .sum();

        let compact_edge = total_slots == 1
            && (crate::layout::is_compact_viewport(frame.area())
                || state.mode == WorkspaceMode::Zen);
        let mut block = Block::default()
            .title(Line::from(title_spans))
            .borders(if compact_edge {
                Borders::TOP
            } else {
                Borders::ALL
            })
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color))
            .style(Style::default().bg(theme::GROUND));
        if !right_spans.is_empty() {
            block = block.title_top(Line::from(right_spans).alignment(Alignment::Right));
        }

        let inner = block.inner(slot_area);
        state.hit_regions.push(HitRegion {
            rect: slot_area,
            target: ClickTarget::StageSlot(slot_idx, inner),
        });
        if let Some((q_off, q_w)) = stage_queue_span
            && slot_area.height > 0
            && right_total_w > 0
        {
            let right_edge = slot_area
                .x
                .saturating_add(slot_area.width)
                .saturating_sub(if compact_edge { 0 } else { 1 });
            let pill_x = right_edge
                .saturating_sub(right_total_w)
                .saturating_add(q_off);
            state.hit_regions.push(HitRegion {
                rect: Rect::new(pill_x, slot_area.y, q_w, 1),
                target: ClickTarget::StageQueue(stream.id.clone()),
            });
        }
        frame.render_widget(block, slot_area);

        if inner.width == 0 || inner.height == 0 {
            continue;
        }

        if is_skim_slot {
            out.skim_rect = Some(inner);
        } else {
            out.link_panes.push((inner, stream.dir.clone()));
            if stream.is_open_live() && stream.agent == "codex" {
                out.codex_link_panes.push((inner, stream.dir.clone()));
            }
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
                            stream
                                .doing
                                .as_deref()
                                .unwrap_or("Capturing live terminal…"),
                            "Press Enter to open · Esc to return to active stream.",
                        );
                    }
                }
            } else if let Some(session_name) = session_opt {
                match pty_pool.get_or_attach(
                    &session_name,
                    inner.width,
                    inner.height,
                    &pinned_sessions,
                ) {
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
                stream
                    .doing
                    .as_deref()
                    .unwrap_or("Outside tmux — watch only until moved into Desk."),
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

fn compact_shell_cwd(cwd: &str) -> String {
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        let home_trim = home.trim_end_matches('/');
        if cwd == home_trim {
            return "~".to_string();
        }
        if let Some(rest) = cwd.strip_prefix(home_trim)
            && rest.starts_with('/')
        {
            return format!("~{rest}");
        }
    }
    cwd.to_string()
}

fn truncate_cols(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let limit = max_cols - 1;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > limit {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out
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

    let watch_status = pty_pool
        .get_existing_shell(&key)
        .and_then(|s| s.watch_status())
        .or_else(|| {
            state
                .pending_shell_watch
                .get(&key)
                .and_then(|opt| opt.as_ref())
                .map(|spec| crate::shell_watch::ShellWatchStatus {
                    label: spec.badge_label(false),
                    capturing: false,
                })
        });

    let compact = crate::layout::is_compact_viewport(frame.area());
    let border_w = if compact {
        area.width as usize
    } else {
        area.width.saturating_sub(2) as usize
    };
    let right_hint = if focused {
        if border_w >= 110 {
            " Alt+e:send · Alt+l:agent · Alt+t:hide "
        } else if border_w >= 80 {
            " Alt+e:send · Alt+t:hide "
        } else if border_w >= 46 {
            " Alt+t:hide "
        } else {
            ""
        }
    } else if border_w >= 80 {
        " Alt+t to focus "
    } else if border_w >= 40 {
        " Alt+t "
    } else {
        ""
    };
    let right_w = UnicodeWidthStr::width(right_hint);
    let mut left_budget = border_w.saturating_sub(right_w + usize::from(right_w > 0));

    let shell_title_raw = if shell_kind.as_deref() == Some("powershell") {
        if compact {
            " PowerShell "
        } else {
            " PowerShell (Windows) "
        }
    } else {
        " Shell "
    };
    let shell_title = truncate_cols(shell_title_raw, left_budget);
    left_budget = left_budget.saturating_sub(UnicodeWidthStr::width(shell_title.as_str()));

    let mut title_spans = vec![Span::styled(
        shell_title,
        Style::default()
            .fg(if focused { theme::AMBER } else { theme::MINT })
            .add_modifier(Modifier::BOLD),
    )];

    // Prepare optional status pill (watch status or agent-requested badge) and reserve its width
    // so `cwd` + badge NEVER collide with the right-aligned shortcut hint.
    let badge_spec: Option<(String, ratatui::style::Color)> = if let Some(ws) = &watch_status {
        Some((
            format!(" {} ", ws.label),
            if ws.capturing {
                theme::MINT
            } else {
                theme::AMBER
            },
        ))
    } else if banner.is_some() {
        Some((
            if compact {
                " ⌘ Agent ".to_string()
            } else {
                " ⌘ Agent requested ".to_string()
            },
            theme::AMBER,
        ))
    } else {
        None
    };

    let display_cwd = compact_shell_cwd(&cwd);
    let badge_w_planned = badge_spec
        .as_ref()
        .map(|(txt, _)| UnicodeWidthStr::width(txt.as_str()).min(left_budget))
        .unwrap_or(0);
    let cwd_budget = left_budget.saturating_sub(badge_w_planned);
    if cwd_budget >= 4 {
        let cwd_text = format!(
            " {} ",
            truncate_cols(&display_cwd, cwd_budget.saturating_sub(2))
        );
        left_budget = left_budget.saturating_sub(UnicodeWidthStr::width(cwd_text.as_str()));
        title_spans.push(Span::styled(cwd_text, Style::default().fg(theme::QUIET)));
    }
    if let Some((badge_raw, bg)) = badge_spec
        && left_budget >= 4
    {
        let inner_badge = truncate_cols(badge_raw.trim(), left_budget.saturating_sub(2));
        let badge_text = format!(" {inner_badge} ");
        title_spans.push(Span::styled(
            badge_text,
            Style::default()
                .fg(theme::AMBER_INK)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let mut block = Block::default()
        .title(Line::from(title_spans))
        .borders(if compact { Borders::TOP } else { Borders::ALL })
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused {
            theme::AMBER
        } else if banner.is_some() {
            theme::MINT
        } else {
            theme::LINE
        }))
        .style(Style::default().bg(theme::GROUND));
    if !right_hint.is_empty() {
        block = block.title_top(
            Line::from(Span::styled(
                right_hint,
                Style::default().fg(theme::MUTED).bg(theme::GROUND),
            ))
            .alignment(Alignment::Right),
        );
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        state.hit_regions.push(HitRegion {
            rect: area,
            target: ClickTarget::CompanionShell(inner),
        });
        return Vec::new();
    }

    let has_banner_row = banner.is_some() && inner.height >= 3;
    let pty_area_pre = if has_banner_row {
        Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1)
    } else {
        inner
    };
    state.hit_regions.push(HitRegion {
        rect: area,
        target: ClickTarget::CompanionShell(pty_area_pre),
    });

    let pty_area = if let Some(req) = &banner
        && inner.height >= 3
    {
        let banner_rect = Rect::new(inner.x, inner.y, inner.width, 1);
        let term_rect = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1);

        let sanitized = req.sanitized_cmd();
        let has_cmd = !sanitized.is_empty();
        let can_paste = has_cmd && state.pending_shell_stage.contains_key(&key);
        let banner_compact = inner.width < 85;
        let paste_label = if !can_paste {
            ""
        } else if banner_compact {
            " [Paste] "
        } else {
            " [Paste Alt+y] "
        };
        let send_label = if inner.width < 46 {
            ""
        } else if banner_compact {
            " [Send] "
        } else {
            " [Send Alt+e] "
        };
        let dismiss_label = " [×] ";
        let paste_w = UnicodeWidthStr::width(paste_label) as u16;
        let send_w = UnicodeWidthStr::width(send_label) as u16;
        let dis_w = UnicodeWidthStr::width(dismiss_label) as u16;
        let right_w = paste_w + send_w + dis_w;

        let mut left_text = String::from(" ⌘ ");
        if req.watch_spec().is_some() {
            left_text.push_str("Shares output · ");
        }
        if has_cmd {
            left_text.push_str("$ ");
            left_text.push_str(&sanitized);
            left_text.push_str("  │  ");
        }
        if !req.note.is_empty() {
            left_text.push_str(&req.note);
        } else {
            left_text.push_str("Agent requested terminal");
        }
        let max_left = inner.width.saturating_sub(right_w + 1) as usize;
        let truncated_left = truncate_cols(&left_text, max_left);
        let left_w = UnicodeWidthStr::width(truncated_left.as_str());
        let pad = (inner.width as usize).saturating_sub(left_w + right_w as usize);

        let mut spans = vec![
            Span::styled(
                truncated_left,
                Style::default()
                    .fg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(pad)),
        ];
        let mut btn_x = banner_rect.x + banner_rect.width.saturating_sub(right_w);
        if can_paste {
            state.hit_regions.push(HitRegion {
                rect: Rect::new(btn_x, banner_rect.y, paste_w, 1),
                target: ClickTarget::ShellPasteCmd,
            });
            btn_x = btn_x.saturating_add(paste_w);
            spans.push(Span::styled(
                paste_label,
                Style::default()
                    .fg(theme::AMBER_INK)
                    .bg(theme::MINT)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if !send_label.is_empty() {
            state.hit_regions.push(HitRegion {
                rect: Rect::new(btn_x, banner_rect.y, send_w, 1),
                target: ClickTarget::ShellSendOutput,
            });
            spans.push(Span::styled(
                send_label,
                Style::default()
                    .fg(theme::TEXT)
                    .bg(theme::RAISED)
                    .add_modifier(Modifier::BOLD),
            ));
        }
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
            if let Some(opt_spec) = state.pending_shell_watch.remove(&key) {
                match opt_spec {
                    Some(spec) => shell.arm_watch(spec),
                    None => shell.disarm_watch(),
                }
            }
            if let Ok(term) = shell.term.lock() {
                return vt_render::render_term(&*term, pty_area, frame.buffer_mut(), focused);
            }
        }
        Err(err) => {
            render_status_card(
                frame,
                pty_area,
                "Shell error",
                &err,
                "Press Alt+t to close.",
            );
        }
    }
    Vec::new()
}

fn render_status_card(frame: &mut Frame, area: Rect, title: &str, body: &str, hint: &str) {
    let pad_top = area.height.saturating_sub(5) / 2;
    let mut lines = vec![Line::from(""); pad_top as usize];
    lines.push(Line::from(Span::styled(
        title.to_string(),
        Style::default()
            .fg(theme::TEXT)
            .add_modifier(Modifier::BOLD),
    )));
    if !body.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            body.to_string(),
            Style::default().fg(theme::QUIET),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        hint.to_string(),
        Style::default().fg(theme::AMBER),
    )));

    frame.render_widget(
        Paragraph::new(lines)
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        area,
    );
}
