use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::config;
use crate::model::{AppState, ClickTarget, HitRegion, WorkspaceMode, short_model_name};
use crate::theme;

pub fn render(frame: &mut Frame, area: Rect, state: &mut AppState) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let counts = state.fleet.counts();
    let mut left: Vec<Span<'static>> = Vec::new();
    let mut cur_x = area.x;

    // Brand badge
    let brand = " DESK ";
    left.push(Span::styled(
        brand,
        Style::default()
            .fg(theme::AMBER_INK)
            .bg(theme::AMBER)
            .add_modifier(Modifier::BOLD),
    ));
    cur_x = cur_x.saturating_add(brand.len() as u16);

    // Live Voice Recording / Transcribing pill (always visible, even on narrow mobile screens!)
    if let Some((started_at, _max_secs)) = state.voice_recording_since {
        let secs = started_at.elapsed().as_secs();
        let dot = if (state.spinner_frame / 3).is_multiple_of(2) {
            "●"
        } else {
            "○"
        };
        let pill = format!(" {dot} REC {:02}:{:02} ", secs / 60, secs % 60);
        let pw = pill.chars().count() as u16;
        left.push(Span::raw(" "));
        left.push(Span::styled(
            pill,
            Style::default()
                .fg(theme::GROUND)
                .bg(theme::CORAL)
                .add_modifier(Modifier::BOLD),
        ));
        cur_x = cur_x.saturating_add(1 + pw);
    } else if state.voice_transcribing {
        let pill = format!(" {} Transcribing ", theme::spinner(state.spinner_frame));
        let pw = pill.chars().count() as u16;
        left.push(Span::raw(" "));
        left.push(Span::styled(
            pill,
            Style::default()
                .fg(theme::GROUND)
                .bg(theme::BLUE)
                .add_modifier(Modifier::BOLD),
        ));
        cur_x = cur_x.saturating_add(1 + pw);
    }

    // Mode pill (clickable to toggle Wall)
    let mode_text = match state.mode {
        WorkspaceMode::Focus => " Focus ",
        WorkspaceMode::SplitVertical => " Split ◫ ",
        WorkspaceMode::SplitHorizontal => " Split ⬓ ",
        WorkspaceMode::Wall => " Wall ⊞ ",
        WorkspaceMode::Zen => " Zen ",
    };
    let mode_w = mode_text.chars().count() as u16;
    state.hit_regions.push(HitRegion {
        rect: Rect::new(cur_x + 1, area.y, mode_w, 1),
        target: ClickTarget::TopBarWallToggle,
    });
    left.push(Span::raw(" "));
    left.push(Span::styled(
        mode_text,
        Style::default()
            .fg(if state.mode == WorkspaceMode::Wall {
                theme::AMBER
            } else {
                theme::TEXT
            })
            .bg(theme::RAISED),
    ));
    cur_x = cur_x.saturating_add(1 + mode_w);

    // Fleet counts
    if counts.needs_you > 0 {
        let chip = format!(" ● {} ask ", counts.needs_you);
        let w = chip.chars().count() as u16;
        state.hit_regions.push(HitRegion {
            rect: Rect::new(cur_x + 1, area.y, w, 1),
            target: ClickTarget::TopBarNextUrgent,
        });
        left.push(Span::raw(" "));
        left.push(Span::styled(
            chip,
            Style::default()
                .fg(theme::AMBER_INK)
                .bg(theme::AMBER)
                .add_modifier(Modifier::BOLD),
        ));
        cur_x = cur_x.saturating_add(1 + w);
    }

    if counts.working > 0 {
        let txt = format!(
            " {} {} run",
            theme::spinner(state.spinner_frame),
            counts.working
        );
        left.push(Span::styled(
            txt,
            Style::default()
                .fg(theme::BLUE)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if counts.finished > 0 {
        let txt = format!("  ✓ {} done", counts.finished);
        let w = txt.chars().count() as u16;
        if counts.needs_you == 0 {
            state.hit_regions.push(HitRegion {
                rect: Rect::new(cur_x, area.y, w, 1),
                target: ClickTarget::TopBarNextUrgent,
            });
        }
        left.push(Span::styled(txt, Style::default().fg(theme::MINT)));
    }
    if area.width >= 75 {
        left.push(Span::styled(
            format!("  ○ {} idle", counts.idle),
            Style::default().fg(theme::QUIET),
        ));
    }
    if counts.parked > 0 && area.width >= 95 {
        left.push(Span::styled(
            format!("  ◌ {}", counts.parked),
            Style::default().fg(theme::MUTED),
        ));
    }
    if counts.stopped > 0 && area.width >= 95 {
        left.push(Span::styled(
            format!("  ✕ {}", counts.stopped),
            Style::default().fg(theme::CORAL),
        ));
    }

    // Right side telemetry: alarm, GPU slot, usage meters, directives, live badge
    let mut right: Vec<Span<'static>> = Vec::new();
    if !state.fleet.alarm.findings.is_empty() && state.fleet.alarm.silenced_until.is_none() {
        right.push(Span::styled(
            format!(" ⚠ {} ALARM ", state.fleet.alarm.findings.len()),
            Style::default()
                .fg(theme::GROUND)
                .bg(theme::CORAL)
                .add_modifier(Modifier::BOLD),
        ));
        right.push(Span::raw(" "));
    }

    let show_gpu = config::has_gpu_harness()
        || state.fleet.has_usage_gpu_harness()
        || state.fleet.gpu_holder().is_some()
        || state.fleet.usage.gpu_holder.is_some();
    if area.width >= 130 && show_gpu {
        let holder = state
            .fleet
            .gpu_holder()
            .or(state.fleet.usage.gpu_holder.as_deref());
        let health = state.fleet.gpu_health();
        if health.is_some_and(|h| !h.online) {
            let label = match holder {
                Some(h) => format!("GPU:{h}(off) "),
                None => "GPU:off ".to_string(),
            };
            right.push(Span::styled(label, Style::default().fg(theme::CORAL)));
        } else if let Some(h) = holder {
            right.push(Span::styled(
                format!("GPU:{h} "),
                Style::default().fg(theme::AMBER),
            ));
        } else if health.is_some_and(|h| h.loaded == Some(false)) {
            right.push(Span::styled("GPU:idle ", Style::default().fg(theme::MUTED)));
        } else if let Some(model) = health.and_then(|h| h.model.as_deref())
            && area.width >= 155
        {
            right.push(Span::styled(
                format!("GPU:{} ", short_model_name(model)),
                Style::default().fg(theme::MINT),
            ));
        } else {
            right.push(Span::styled("GPU:free ", Style::default().fg(theme::MINT)));
        }
    }

    let mut usage_spans: Vec<Span<'static>> = Vec::new();
    if area.width >= 118 && !state.fleet.usage.plans.is_empty() {
        for plan in &state.fleet.usage.plans {
            if plan.id == "openrouter" {
                continue;
            }
            let is_primary = matches!(plan.id.as_str(), "claude" | "codex" | "gemini");
            let peak = plan
                .windows
                .iter()
                .filter(|w| !w.reset)
                .filter_map(|w| w.used)
                .max()
                .or_else(|| (!plan.windows.is_empty()).then_some(0));
            if let Some(pct) = peak {
                if !is_primary && pct < 90 {
                    continue;
                }
                let short: String = match plan.id.as_str() {
                    "claude" => "Cl".to_string(),
                    "codex" => "Cx".to_string(),
                    "gemini" => "Gm".to_string(),
                    other => {
                        let mut chars = other.chars();
                        match chars.next() {
                            Some(first) => {
                                let second =
                                    chars.next().map(|c| c.to_string()).unwrap_or_default();
                                format!("{}{}", first.to_uppercase(), second)
                            }
                            None => plan.name.chars().take(2).collect(),
                        }
                    }
                };
                let color = if pct >= 90 {
                    theme::CORAL
                } else if pct >= 75 {
                    theme::AMBER
                } else {
                    theme::QUIET
                };
                usage_spans.push(Span::styled(
                    format!("│ {short}:{pct}% "),
                    Style::default().fg(color),
                ));
            }
        }
    }
    let usage_w: u16 = usage_spans
        .iter()
        .map(|s| s.content.chars().count() as u16)
        .sum();
    let usage_offset_in_right: u16 = right.iter().map(|s| s.content.chars().count() as u16).sum();
    right.extend(usage_spans);

    let queued_count = state.fleet.queued_directives.len();
    let is_compact = area.width < 85;
    let mut queue_offset_in_right: u16 = 0;
    let mut queue_w: u16 = 0;

    if !is_compact {
        if queued_count > 0 {
            let lbl = if area.width >= 110 {
                format!(" ✉ {queued_count} queued ")
            } else {
                format!(" ✉ {queued_count} ")
            };
            queue_offset_in_right = right.iter().map(|s| s.content.chars().count() as u16).sum();
            queue_w = lbl.chars().count() as u16;
            right.push(Span::styled(
                lbl,
                Style::default()
                    .fg(theme::GROUND)
                    .bg(theme::BLUE)
                    .add_modifier(Modifier::BOLD),
            ));
            right.push(Span::raw(" "));
        } else if state.fleet.directives_open > 0 && area.width >= 110 {
            let lbl = format!("│ ✉ {} ", state.fleet.directives_open);
            queue_offset_in_right = right.iter().map(|s| s.content.chars().count() as u16).sum();
            queue_w = lbl.chars().count() as u16;
            right.push(Span::styled(lbl, Style::default().fg(theme::AMBER)));
        }
    }

    if !state.fleet.usage.alerts.is_empty() && area.width >= 110 {
        right.push(Span::styled(
            format!("│ ⚠ {} limit ", state.fleet.usage.alerts.len()),
            Style::default().fg(theme::AMBER),
        ));
    }

    if let Some(ver) = state.fleet.update_available.as_deref()
        && area.width >= 100
    {
        right.push(Span::styled(
            format!("│ ↑ v{ver} "),
            Style::default().fg(theme::AMBER),
        ));
    }

    let left_len: usize = left.iter().map(|s| s.content.chars().count()).sum();
    let show_settings_btn = area.width >= 64;
    let settings_btn_w: usize = if show_settings_btn { 4 } else { 0 };
    let mut mobile_rail_offset: u16 = 0;
    let mut mobile_rail_w: u16 = 0;
    let mut zen_btn_offset: u16 = 0;
    let mut zen_btn_w: u16 = 0;
    let mut mobile_next_offset: u16 = 0;
    let mut mobile_next_w: u16 = 0;

    if is_compact {
        // On narrow/mobile viewports (< 85 cols), show tappable Queue (`✉ N` when pending),
        // Streams (`≡ Streams` / `≡`), and Next Urgent (`● N` / `● Next`) pills in the top bar.
        if queued_count > 0 {
            let lbl = format!(" ✉ {queued_count} ");
            queue_offset_in_right = right.iter().map(|s| s.content.chars().count() as u16).sum();
            queue_w = lbl.chars().count() as u16;
            right.push(Span::styled(
                lbl,
                Style::default()
                    .fg(theme::GROUND)
                    .bg(theme::BLUE)
                    .add_modifier(Modifier::BOLD),
            ));
            right.push(Span::raw(" "));
        }

        let right_so_far: usize = right.iter().map(|s| s.content.chars().count()).sum();
        let urgent_count = counts.needs_you + counts.finished;
        let mut rail_lbl = if area.width >= 54 {
            " ≡ Streams "
        } else {
            " ≡ "
        };
        let mut next_lbl = if urgent_count > 0 {
            format!(" ● {urgent_count} ")
        } else if area.width >= 54 {
            " ● Next ".to_string()
        } else {
            " ● ".to_string()
        };
        // Dynamically condense `≡ Streams` -> `≡` (and `● Next` -> `●`) when counts + queue pill
        // would otherwise overflow a narrow phone width.
        let projected = |r: &str, n: &str| {
            left_len + right_so_far + r.chars().count() + 1 + n.chars().count() + settings_btn_w
        };
        if projected(rail_lbl, &next_lbl) > area.width as usize {
            rail_lbl = " ≡ ";
        }
        if urgent_count == 0 && projected(rail_lbl, &next_lbl) > area.width as usize {
            next_lbl = " ● ".to_string();
        }

        let rail_active = state.focus == crate::model::FocusTarget::Rail;
        mobile_rail_offset = right.iter().map(|s| s.content.chars().count() as u16).sum();
        mobile_rail_w = rail_lbl.chars().count() as u16;
        right.push(Span::styled(
            rail_lbl,
            Style::default()
                .fg(if rail_active {
                    theme::AMBER_INK
                } else {
                    theme::TEXT
                })
                .bg(if rail_active {
                    theme::AMBER
                } else {
                    theme::RAISED
                })
                .add_modifier(if rail_active {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ));

        right.push(Span::raw(" "));
        mobile_next_offset = right.iter().map(|s| s.content.chars().count() as u16).sum();
        mobile_next_w = next_lbl.chars().count() as u16;
        right.push(Span::styled(
            next_lbl,
            Style::default()
                .fg(if urgent_count > 0 {
                    theme::AMBER_INK
                } else {
                    theme::QUIET
                })
                .bg(if urgent_count > 0 {
                    theme::AMBER
                } else {
                    theme::RAISED
                })
                .add_modifier(if urgent_count > 0 {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ));
    } else {
        if state.mode == WorkspaceMode::Zen {
            let rail_lbl = " ≡ Streams ";
            mobile_rail_offset = right.iter().map(|s| s.content.chars().count() as u16).sum();
            mobile_rail_w = rail_lbl.chars().count() as u16;
            right.push(Span::styled(
                rail_lbl,
                Style::default().fg(theme::TEXT).bg(theme::RAISED),
            ));
            right.push(Span::raw(" "));
        } else if state.mode != WorkspaceMode::Wall {
            let zen_lbl = " ↗ Zen ";
            zen_btn_offset = right.iter().map(|s| s.content.chars().count() as u16).sum();
            zen_btn_w = zen_lbl.chars().count() as u16;
            right.push(Span::styled(
                zen_lbl,
                Style::default().fg(theme::TEXT).bg(theme::RAISED),
            ));
            right.push(Span::raw(" "));
        }
        let live_span = if state.fleet.desk_connected {
            Span::styled("│ ● live ", Style::default().fg(theme::MINT))
        } else {
            Span::styled("│ ○ local ", Style::default().fg(theme::MUTED))
        };
        right.push(live_span);
    }

    let settings_offset_in_right: u16 =
        right.iter().map(|s| s.content.chars().count() as u16).sum();
    let settings_w: u16 = if show_settings_btn {
        let btn = "│ ⚙ ";
        right.push(Span::styled(btn, Style::default().fg(theme::QUIET)));
        btn.chars().count() as u16
    } else {
        0
    };

    let right_len: usize = right.iter().map(|s| s.content.chars().count()).sum();
    let pad = (area.width as usize).saturating_sub(left_len + right_len);

    if usage_w > 0 {
        let usage_x = area
            .x
            .saturating_add((left_len + pad) as u16)
            .saturating_add(usage_offset_in_right);
        state.hit_regions.push(HitRegion {
            rect: Rect::new(usage_x, area.y, usage_w, 1),
            target: ClickTarget::TopBarUsage,
        });
    }
    if queue_w > 0 {
        let queue_x = area
            .x
            .saturating_add((left_len + pad) as u16)
            .saturating_add(queue_offset_in_right);
        state.hit_regions.push(HitRegion {
            rect: Rect::new(queue_x, area.y, queue_w, 1),
            target: ClickTarget::TopBarQueue,
        });
    }
    if mobile_rail_w > 0 {
        let rx = area
            .x
            .saturating_add((left_len + pad) as u16)
            .saturating_add(mobile_rail_offset);
        state.hit_regions.push(HitRegion {
            rect: Rect::new(rx, area.y, mobile_rail_w, 1),
            target: ClickTarget::TopBarToggleRail,
        });
    }
    if zen_btn_w > 0 {
        let zx = area
            .x
            .saturating_add((left_len + pad) as u16)
            .saturating_add(zen_btn_offset);
        state.hit_regions.push(HitRegion {
            rect: Rect::new(zx, area.y, zen_btn_w, 1),
            target: ClickTarget::TopBarToggleZen,
        });
    }
    if mobile_next_w > 0 {
        let nx = area
            .x
            .saturating_add((left_len + pad) as u16)
            .saturating_add(mobile_next_offset);
        state.hit_regions.push(HitRegion {
            rect: Rect::new(nx, area.y, mobile_next_w, 1),
            target: ClickTarget::TopBarNextUrgent,
        });
    }
    if settings_w > 0 {
        let settings_x = area
            .x
            .saturating_add((left_len + pad) as u16)
            .saturating_add(settings_offset_in_right);
        state.hit_regions.push(HitRegion {
            rect: Rect::new(settings_x, area.y, settings_w, 1),
            target: ClickTarget::TopBarSettings,
        });
    }

    let mut spans = left;
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    spans.extend(right);

    let bar =
        Paragraph::new(Line::from(spans)).style(Style::default().bg(theme::BAR).fg(theme::TEXT));
    frame.render_widget(bar, area);
}
