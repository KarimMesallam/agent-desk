use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};

use crate::config;
use crate::modals::{
    ClosePrompt, DirectiveForm, DirectiveQueueState, ModalState, MoveTabForm, NewProjectForm,
    NewStreamForm, PaletteState, RemoveProjectForm, RenameForm, ResumeChatForm, SettingsForm,
    SettingsTab, SwitchChoice, SwitchForm, SwitchProposalForm,
};
use crate::model::{
    AppState, ClickTarget, HitRegion, QueuedDirective, format_context_len, format_elapsed_short,
    format_reset_countdown, short_model_name,
};
use crate::theme;

pub fn render(frame: &mut Frame, state: &mut AppState) {
    let area = frame.area();
    let mut modal_hits = Vec::new();
    if let Some(modal) = &state.modal {
        match modal {
            ModalState::NewStream(f) => render_new_stream(frame, area, state, f),
            ModalState::NewProject(f) => render_new_project(frame, area, state, f),
            ModalState::RemoveProject(f) => render_remove_project(frame, area, state, f),
            ModalState::ResumeChat(f) => render_resume_chat(frame, area, state, f),
            ModalState::Rename(f) => render_rename(frame, area, f),
            ModalState::Close(c) => render_close(frame, area, c),
            ModalState::ConfirmReload { stream_id, agent } => {
                render_confirm_reload(frame, area, stream_id, agent)
            }
            ModalState::MoveTab(f) => render_move_tab(frame, area, f),
            ModalState::SwitchHarness(f) => render_switch(frame, area, state, f),
            ModalState::SwitchProposal(f) => {
                render_switch_proposal(frame, area, f, &mut modal_hits)
            }
            ModalState::Directive(f) => render_directive(frame, area, state, f),
            ModalState::DirectiveQueue(f) => {
                render_directive_queue(frame, area, state, f, &mut modal_hits)
            }
            ModalState::Usage => render_usage(frame, area, state),
            ModalState::Settings(f) => render_settings(frame, area, state, f, &mut modal_hits),
            ModalState::Palette(p) => render_palette(frame, area, state, p),
            ModalState::Help => render_help(frame, area),
        }
    }
    state.hit_regions.extend(modal_hits);
}

fn centered(area: Rect, max_w: u16, max_h: u16) -> Rect {
    let w = max_w.min(area.width.saturating_sub(4)).max(24);
    let h = max_h.min(area.height.saturating_sub(2)).max(8);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

fn modal_block(title: &str) -> Block<'_> {
    Block::default()
        .title(Span::styled(
            format!(" {title} "),
            Style::default()
                .fg(theme::AMBER)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::AMBER))
        .style(Style::default().bg(theme::CARD))
}

fn field_line(label: &str, value: String, focused: bool, hint: &str) -> Line<'static> {
    let label_style = if focused {
        Style::default()
            .fg(theme::AMBER)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme::QUIET)
    };
    let val_style = if focused {
        Style::default()
            .fg(theme::TEXT)
            .bg(theme::RAISED)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme::TEXT)
    };
    let cursor = if focused { "█" } else { "" };
    let mut spans = vec![
        Span::styled(format!(" {:<11} ", label), label_style),
        Span::styled(format!(" {value}{cursor} "), val_style),
    ];
    if !hint.is_empty() {
        spans.push(Span::styled(
            format!("  {hint}"),
            Style::default().fg(theme::MUTED),
        ));
    }
    Line::from(spans)
}

fn agent_status_hint(state: &AppState, agent: &str, self_stream: Option<&str>) -> String {
    let is_gpu = state.fleet.harness_is_gpu_slot(agent);
    let holder = state
        .fleet
        .gpu_holder()
        .or(state.fleet.usage.gpu_holder.as_deref())
        .filter(|h| self_stream != Some(*h));
    let health = state.fleet.harness_health(agent);

    if is_gpu && let Some(h) = holder {
        return format!("⚠ GPU busy: {h}");
    }
    if let Some(hl) = health {
        if !hl.online {
            return "⚠ server offline".into();
        }
        if hl.loaded == Some(false) {
            return "standby (no model loaded)".into();
        }
        if let Some(model) = hl.model.as_deref() {
            let prefix = if is_gpu { "GPU free" } else { "online" };
            return format!("{prefix} · {}", short_model_name(model));
        }
        return if is_gpu {
            "GPU free".into()
        } else {
            "online".into()
        };
    }
    if is_gpu {
        return "GPU free".into();
    }
    "←/→ cycle".into()
}

fn park_confirm_line(state: &AppState, holder: &str, verb: &str) -> Line<'static> {
    let busy_tag = state
        .fleet
        .streams
        .get(holder)
        .map(crate::model::StreamInfo::normalized_label)
        .filter(|lbl| matches!(*lbl, "Working" | "Needs you"))
        .map(|lbl| format!(" ({lbl}!)"))
        .unwrap_or_default();
    let style = if busy_tag.is_empty() {
        Style::default()
            .fg(theme::AMBER)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(theme::GROUND)
            .bg(theme::AMBER)
            .add_modifier(Modifier::BOLD)
    };
    Line::from(Span::styled(
        format!(" ⚠ GPU busy: {holder}{busy_tag} — press [Enter] to park & {verb}"),
        style,
    ))
}

fn render_new_stream(frame: &mut Frame, area: Rect, state: &AppState, f: &NewStreamForm) {
    let rect = centered(area, 80, 17);
    frame.render_widget(Clear, rect);
    let block =
        modal_block("New Stream (Tab/↑↓: field · ←→/Space: pick · Enter: start · Esc: cancel)");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let proj = f.selected_project();
    let proj_dir = state
        .fleet
        .projects
        .iter()
        .find(|p| p.name == proj)
        .map(|p| p.dir.as_str())
        .unwrap_or("");
    let sharing = if proj_dir.is_empty() {
        0
    } else {
        state
            .fleet
            .checkout_collisions()
            .get(proj_dir)
            .copied()
            .unwrap_or(0)
    };

    let open_label = match f.open_idx % 3 {
        1 => "Side-by-side Split",
        2 => "Background",
        _ => "Focus Cockpit",
    };

    let selected_agent = f.selected_agent();
    let is_default_agent = selected_agent == config::default_agent();
    let agent_label = if is_default_agent {
        format!(
            "{}  ★ default",
            config::harness_display_label(selected_agent)
        )
    } else {
        config::harness_display_label(selected_agent)
    };
    let status_hint = agent_status_hint(state, selected_agent, None);
    let agent_hint = if f.field == 2 {
        if status_hint.is_empty() {
            "←/→ pick · d default · </> order".to_string()
        } else {
            format!("{status_hint} · d default · </> order")
        }
    } else {
        status_hint
    };

    let mut lines = vec![
        Line::from(""),
        field_line(
            "Project",
            proj.to_string(),
            f.field == 0,
            "←/→ cycle · Alt+N new project",
        ),
        field_line(
            "Name",
            f.name.clone(),
            f.field == 1,
            "lowercase, digits, .- _",
        ),
        field_line("Agent", agent_label, f.field == 2, agent_hint.as_str()),
        field_line(
            "Worktree",
            if f.worktree && !config::harness_supports_worktree(selected_agent) {
                "[x] unsupported · Space to disable".to_string()
            } else if !config::harness_supports_worktree(selected_agent) {
                "[ ] project folder (worktree: claude/gemini harnesses only)".to_string()
            } else if f.worktree {
                "[x] isolated git worktree".to_string()
            } else {
                "[ ] project folder".to_string()
            },
            f.field == 3,
            if config::harness_supports_worktree(selected_agent) {
                "Space toggle"
            } else {
                ""
            },
        ),
        field_line(
            "Brief",
            f.prompt.clone(),
            f.field == 4,
            "(optional first prompt)",
        ),
        field_line("Open in", open_label.to_string(), f.field == 5, "←/→ cycle"),
    ];

    if sharing > 0 && !f.worktree {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" ⚠ {sharing} live stream(s) already work in {proj_dir} — consider Worktree!"),
            Style::default().fg(theme::AMBER),
        )));
    }
    if let Some(holder) = &f.park_holder_confirm {
        lines.push(Line::from(""));
        lines.push(park_confirm_line(state, holder, "start"));
    } else if let Some(err) = &f.error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" ✕ {err}"),
            Style::default()
                .fg(theme::CORAL)
                .add_modifier(Modifier::BOLD),
        )));
    }

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_remove_project(frame: &mut Frame, area: Rect, state: &AppState, f: &RemoveProjectForm) {
    let blocking = f.blocking_streams(state);
    let rect = centered(area, 74, if blocking.is_empty() { 12 } else { 14 });
    frame.render_widget(Clear, rect);
    let block = modal_block("Remove Project from Desk");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let (name, dir) = f.selected().unwrap_or(("", ""));
    let cycle_hint = if f.projects.len() > 1 {
        "←/→ switch project"
    } else {
        ""
    };
    let mut lines = vec![
        Line::from(""),
        field_line("Project", name.to_string(), true, cycle_hint),
        Line::from(vec![
            Span::styled(" Folder:  ", Style::default().fg(theme::MUTED)),
            Span::styled(dir.to_string(), Style::default().fg(theme::QUIET)),
        ]),
        Line::from(Span::styled(
            " Only unregisters from Desk — files on disk are never deleted.",
            Style::default().fg(theme::MUTED),
        )),
        Line::from(""),
    ];

    if !blocking.is_empty() {
        let preview = if blocking.len() <= 4 {
            blocking.join(", ")
        } else {
            format!("{}, +{} more", blocking[..4].join(", "), blocking.len() - 4)
        };
        lines.push(Line::from(Span::styled(
            format!(
                " ✕ Cannot remove '{name}' while it has {} stream(s): {preview}",
                blocking.len()
            ),
            Style::default()
                .fg(theme::CORAL)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            " Remove its streams first (x → d), then remove the project.  [Esc] Close",
            Style::default().fg(theme::MUTED),
        )));
    } else {
        lines.push(Line::from(vec![
            Span::styled(
                "  [Enter / d] ",
                Style::default()
                    .fg(theme::CORAL)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("Unregister '{name}' from Desk"),
                Style::default().fg(theme::TEXT),
            ),
            Span::styled("   [Esc] Cancel", Style::default().fg(theme::MUTED)),
        ]));
    }

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_new_project(frame: &mut Frame, area: Rect, state: &AppState, f: &NewProjectForm) {
    let rect = centered(area, 78, 15);
    frame.render_widget(Clear, rect);
    let block = if rect.width < 75 {
        modal_block("New Project · Enter save · Esc back")
    } else {
        modal_block("New Project (Tab/↑↓: field · Alt+m: mkdir · Enter: register · Esc: cancel)")
    };
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let existing = state.fleet.projects.iter().find(|p| p.name == f.name);
    let expanded = f.expanded_dir();
    let dir_hint = if expanded.is_empty() {
        "e.g. ~/my-project (supports ~)"
    } else if f.dir_exists() {
        "✓ folder exists"
    } else if f.create_dir {
        "+ will create folder (mkdir -p)"
    } else {
        "⚠ missing — Enter twice or Alt+m to create"
    };

    let mut lines = vec![
        Line::from(""),
        field_line(
            "Name",
            f.name.clone(),
            f.field == 0,
            "lowercase, digits, .- _",
        ),
        field_line("Folder", f.dir.clone(), f.field == 1, dir_hint),
        field_line(
            "Create dir",
            if f.create_dir {
                "[x] create folder if missing (mkdir -p)".to_string()
            } else {
                "[ ] use existing folder".to_string()
            },
            f.field == 2,
            "Space / ←→ / Alt+m",
        ),
        field_line(
            "Runner",
            f.selected_runner().to_string(),
            f.field == 3,
            "←/→ cycle (tmux or aoe)",
        ),
    ];

    if let Some(proj) = existing {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                " ℹ Project '{}' already points to {} — Enter updates its folder.",
                proj.name, proj.dir
            ),
            Style::default().fg(theme::AMBER),
        )));
    }
    if let Some(err) = &f.error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" ✕ {err}"),
            Style::default()
                .fg(theme::CORAL)
                .add_modifier(Modifier::BOLD),
        )));
    } else if f.confirm_create_dir && !f.dir_exists() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                " ℹ {} does not exist — press Enter again to create it (mkdir -p), or edit Folder.",
                expanded
            ),
            Style::default()
                .fg(theme::AMBER)
                .add_modifier(Modifier::BOLD),
        )));
    } else {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            " Saves to ~/.config/desk/projects.json and appears immediately in Rail & Alt+n.",
            Style::default().fg(theme::MUTED),
        )));
    }

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn usage_bar(pct: Option<i64>, width: usize) -> String {
    let Some(p) = pct else {
        return "─".repeat(width);
    };
    let clamped = p.clamp(0, 100) as usize;
    let filled = (clamped * width + 50) / 100;
    format!(
        "{}{}",
        "█".repeat(filled),
        "░".repeat(width.saturating_sub(filled))
    )
}

fn pct_color(pct: Option<i64>, pace_word: Option<&str>) -> ratatui::style::Color {
    if matches!(pace_word, Some("Runs out early" | "Limit reached")) {
        return theme::CORAL;
    }
    match pct {
        Some(p) if p >= 90 => theme::CORAL,
        Some(p) if p >= 75 => theme::AMBER,
        Some(_) => theme::MINT,
        None => theme::MUTED,
    }
}

/// Cuts a status to `width` columns at a " · " break when one fits, so it never stops mid-word.
fn fit_status(text: &str, width: usize) -> String {
    let mut cut = text;
    while cut.chars().count() > width {
        match cut.rsplit_once(" · ") {
            Some((head, _)) => cut = head,
            None => return cut.chars().take(width).collect(),
        }
    }
    cut.to_string()
}

fn render_usage(frame: &mut Frame, area: Rect, state: &AppState) {
    let rect = centered(area, 106, 26);
    frame.render_widget(Clear, rect);
    let src_tag = state
        .fleet
        .usage
        .source
        .as_deref()
        .map(|s| format!(" [{s}]"))
        .unwrap_or_else(|| {
            if state.fleet.desk_connected {
                " [live]".into()
            } else {
                String::new()
            }
        });
    let title = format!(
        "Harness Consumption & Limits{src_tag}  (r: live refresh · s: switch · Esc: close)"
    );
    let block = modal_block(&title);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!(" {:<17}", "HARNESS"),
            Style::default()
                .fg(theme::QUIET)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {:<11}", "WINDOW"),
            Style::default()
                .fg(theme::QUIET)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {:>5}", "USED"),
            Style::default()
                .fg(theme::QUIET)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  {:<12}", "METER"),
            Style::default()
                .fg(theme::QUIET)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {:<12}", "RESETS"),
            Style::default()
                .fg(theme::QUIET)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {:<24}", "PACE / STATUS"),
            Style::default()
                .fg(theme::QUIET)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            " STREAMS",
            Style::default()
                .fg(theme::QUIET)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(Span::styled(
        " ".to_string() + &"─".repeat(inner.width.saturating_sub(2) as usize),
        Style::default().fg(theme::LINE),
    )));

    // Compute live stream counts per agent directly from fleet state (always fresh!).
    let stream_summary = |agent: &str| -> String {
        let mut live = 0usize;
        let mut working = 0usize;
        let mut parked = 0usize;
        for s in state.fleet.streams.values() {
            if s.agent != agent {
                continue;
            }
            if s.is_open_live() {
                live += 1;
                if s.normalized_label() == "Working" {
                    working += 1;
                }
            } else if s.normalized_label() == "Parked" {
                parked += 1;
            }
        }
        let mut s = if working > 0 {
            format!("{live} live ({working} run)")
        } else {
            format!("{live} live")
        };
        if parked > 0 {
            s.push_str(&format!(", {parked} parked"));
        }
        s
    };

    if state.fleet.usage.plans.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            " Loading harness consumption… press r to force a live probe (`desk usage --refresh`).",
            Style::default().fg(theme::QUIET),
        )));
    } else {
        for plan in &state.fleet.usage.plans {
            let streams_col = match plan.id.as_str() {
                "claude" => stream_summary("claude"),
                "gemini" => stream_summary("agy"),
                "codex" => stream_summary("codex"),
                "openrouter" => "(Desk key)".to_string(),
                _ => "—".to_string(),
            };
            // Desk's own name for its OpenRouter key is too wide for this column; STREAMS says "(Desk key)".
            let plan_name: String = if plan.id == "openrouter" {
                "OpenRouter".into()
            } else {
                plan.name.chars().take(17).collect()
            };
            if plan.windows.is_empty() {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!(" {:<17}", plan_name),
                        Style::default()
                            .fg(theme::TEXT)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!(" {:<11}", "—"), Style::default().fg(theme::MUTED)),
                    Span::styled(format!(" {:>5}", "—"), Style::default().fg(theme::MUTED)),
                    Span::styled(
                        format!("  {:<12}", usage_bar(None, 10)),
                        Style::default().fg(theme::MUTED),
                    ),
                    Span::styled(
                        format!(" {:<12}", "no reading"),
                        Style::default().fg(theme::MUTED),
                    ),
                    Span::styled(format!(" {:<24}", "—"), Style::default().fg(theme::MUTED)),
                    Span::styled(format!(" {streams_col}"), Style::default().fg(theme::QUIET)),
                ]));
                continue;
            }
            for (idx, w) in plan.windows.iter().enumerate() {
                let effective_used = if w.reset { Some(0) } else { w.used };
                let pace_word = w
                    .pace
                    .as_ref()
                    .and_then(|p| p.word.as_deref())
                    .or(if w.reset { Some("Ready") } else { None });
                let color = pct_color(effective_used, pace_word);
                let pct_txt = effective_used
                    .map(|u| format!("{u:>4}%"))
                    .unwrap_or_else(|| "    —".into());
                let resets_txt = format_reset_countdown(w.resets_at.as_deref(), w.reset);
                let status_txt = w.detail.as_deref().or(pace_word).unwrap_or("—");
                let status_short = fit_status(status_txt, 24);
                let name_col = if idx == 0 {
                    plan_name.clone()
                } else {
                    String::new()
                };
                let sc_col = if idx == 0 {
                    streams_col.clone()
                } else {
                    String::new()
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        format!(" {:<17}", name_col),
                        Style::default()
                            .fg(theme::TEXT)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" {:<11}", w.name),
                        Style::default().fg(theme::QUIET),
                    ),
                    Span::styled(
                        format!(" {pct_txt}"),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("  {:<12}", usage_bar(effective_used, 10)),
                        Style::default().fg(color),
                    ),
                    Span::styled(
                        format!(" {:<12}", resets_txt),
                        Style::default().fg(theme::TEXT),
                    ),
                    Span::styled(format!(" {:<24}", status_short), Style::default().fg(color)),
                    Span::styled(format!(" {sc_col}"), Style::default().fg(theme::QUIET)),
                ]));
            }
        }
    }

    // Optional exclusive local-GPU harness rows (shown only when configured or active).
    let gpu_holder = state
        .fleet
        .gpu_holder()
        .or(state.fleet.usage.gpu_holder.as_deref());
    let mut gpu_rows = config::gpu_harnesses();
    for h in &state.fleet.usage.harnesses {
        if h.exclusive_slot.as_deref() == Some("gpu") && !gpu_rows.iter().any(|(id, _)| id == &h.id)
        {
            gpu_rows.push((h.id.clone(), h.name.clone()));
        }
    }
    if gpu_rows.is_empty() && gpu_holder.is_some() {
        gpu_rows.push(("gpu".to_string(), "Local GPU".to_string()));
    }
    for (agent_id, label) in &gpu_rows {
        let health = state.fleet.harness_health(agent_id);
        let (gpu_bar, gpu_color, gpu_resets, gpu_status) = if health.is_some_and(|h| !h.online) {
            (
                gpu_holder
                    .map(|h| format!("busy: {h}"))
                    .unwrap_or_else(|| "offline".into()),
                theme::CORAL,
                "—".to_string(),
                "server offline".to_string(),
            )
        } else if health.is_some_and(|h| h.loaded == Some(false)) {
            (
                gpu_holder
                    .map(|h| format!("busy: {h}"))
                    .unwrap_or_else(|| "standby".into()),
                if gpu_holder.is_some() {
                    theme::AMBER
                } else {
                    theme::MUTED
                },
                format_context_len(health.and_then(|h| h.max_context))
                    .unwrap_or_else(|| "—".into()),
                "no model loaded".to_string(),
            )
        } else {
            let bar = gpu_holder
                .map(|h| format!("busy: {h}"))
                .unwrap_or_else(|| "free".into());
            let color = if gpu_holder.is_some() {
                theme::AMBER
            } else {
                theme::MINT
            };
            let ctx = format_context_len(health.and_then(|h| h.max_context))
                .unwrap_or_else(|| "—".into());
            let status = health.and_then(|h| h.model.clone()).unwrap_or_else(|| {
                if health.is_some() {
                    "online".into()
                } else if gpu_holder.is_some() {
                    "1-slot lock".into()
                } else {
                    "Slot available".into()
                }
            });
            (bar, color, ctx, status)
        };
        let gpu_bar_short: String = gpu_bar.chars().take(12).collect();
        let label_short: String = label.chars().take(17).collect();
        let status_short: String = gpu_status.chars().take(24).collect();
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {:<17}", label_short),
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {:<11}", "local GPU"),
                Style::default().fg(theme::QUIET),
            ),
            Span::styled(format!(" {:>5}", "—"), Style::default().fg(theme::MUTED)),
            Span::styled(
                format!("  {:<12}", gpu_bar_short),
                Style::default().fg(gpu_color),
            ),
            Span::styled(
                format!(" {:<12}", gpu_resets),
                Style::default().fg(if gpu_resets == "—" {
                    theme::MUTED
                } else {
                    theme::TEXT
                }),
            ),
            Span::styled(
                format!(" {:<24}", status_short),
                Style::default().fg(gpu_color),
            ),
            Span::styled(
                format!(" {}", stream_summary(agent_id)),
                Style::default().fg(theme::QUIET),
            ),
        ]));
    }
    for h in &state.fleet.usage.harnesses {
        if matches!(h.id.as_str(), "claude" | "codex" | "agy")
            || h.exclusive_slot.as_deref() == Some("gpu")
            || h.id == "opencode"
            || gpu_rows.iter().any(|(id, _)| id == &h.id)
        {
            continue;
        }
        let (window, pct_txt, pct_style, meter, color, resets, status) =
            if let Some(pid) = h.plan_id.as_deref() {
                let matched_plan = state.fleet.usage.plans.iter().find(|p| p.id == pid);
                let plan_name = matched_plan.map(|p| p.name.as_str()).unwrap_or(pid);
                let live_peak = matched_plan
                    .and_then(|p| {
                        let active = p
                            .windows
                            .iter()
                            .filter(|w| !w.reset)
                            .filter_map(|w| w.used)
                            .max();
                        if active.is_some() {
                            active
                        } else if !p.windows.is_empty() {
                            Some(0)
                        } else {
                            None
                        }
                    })
                    .or(h.peak_used);
                let col = pct_color(live_peak, None);
                let pct = live_peak
                    .map(|u| format!("{u:>4}%"))
                    .unwrap_or_else(|| "    —".into());
                (
                    "shares plan",
                    pct,
                    Style::default().fg(col).add_modifier(Modifier::BOLD),
                    usage_bar(live_peak, 10),
                    col,
                    "—".to_string(),
                    format!("uses {plan_name} quota"),
                )
            } else {
                let (w, m, c, r, s) = match &h.health {
                    Some(hl) if !hl.online => (
                        "endpoint",
                        "offline".to_string(),
                        theme::CORAL,
                        "—".to_string(),
                        "server offline".to_string(),
                    ),
                    Some(hl) if hl.loaded == Some(false) => (
                        "endpoint",
                        "standby".to_string(),
                        theme::MUTED,
                        format_context_len(hl.max_context).unwrap_or_else(|| "—".into()),
                        "no model loaded".to_string(),
                    ),
                    Some(hl) => (
                        "endpoint",
                        "online".to_string(),
                        theme::MINT,
                        format_context_len(hl.max_context).unwrap_or_else(|| "—".into()),
                        hl.model.clone().unwrap_or_else(|| "online".into()),
                    ),
                    None => (
                        "—",
                        usage_bar(None, 10),
                        theme::MUTED,
                        "—".to_string(),
                        "no plan meter".to_string(),
                    ),
                };
                (
                    w,
                    "    —".to_string(),
                    Style::default().fg(theme::MUTED),
                    m,
                    c,
                    r,
                    s,
                )
            };
        let label_short: String = h.name.chars().take(17).collect();
        let status_short: String = status.chars().take(24).collect();
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {:<17}", label_short),
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {:<11}", window),
                Style::default().fg(theme::QUIET),
            ),
            Span::styled(format!(" {pct_txt}"), pct_style),
            Span::styled(format!("  {:<12}", meter), Style::default().fg(color)),
            Span::styled(
                format!(" {:<12}", resets),
                Style::default().fg(if resets == "—" {
                    theme::MUTED
                } else {
                    theme::TEXT
                }),
            ),
            Span::styled(format!(" {:<24}", status_short), Style::default().fg(color)),
            Span::styled(
                format!(" {}", stream_summary(&h.id)),
                Style::default().fg(theme::QUIET),
            ),
        ]));
    }
    lines.push(Line::from(vec![
        Span::styled(
            format!(" {:<17}", "OpenCode"),
            Style::default()
                .fg(theme::TEXT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {:<11}", "—"), Style::default().fg(theme::MUTED)),
        Span::styled(format!(" {:>5}", "—"), Style::default().fg(theme::MUTED)),
        Span::styled(
            format!("  {:<12}", usage_bar(None, 10)),
            Style::default().fg(theme::MUTED),
        ),
        Span::styled(format!(" {:<12}", "—"), Style::default().fg(theme::MUTED)),
        Span::styled(
            format!(" {:<24}", "no plan meter"),
            Style::default().fg(theme::MUTED),
        ),
        Span::styled(
            format!(" {}", stream_summary("opencode")),
            Style::default().fg(theme::QUIET),
        ),
    ]));

    if !state.fleet.usage.alerts.is_empty() {
        lines.push(Line::from(""));
        for alert in &state.fleet.usage.alerts {
            lines.push(Line::from(Span::styled(
                format!(" ⚠ {}", alert.text),
                Style::default()
                    .fg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            )));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " Tip: press [r] to live-probe agy/Claude/Codex · [s] to switch active stream's harness · CLI: `desk usage`",
        Style::default().fg(theme::MUTED),
    )));

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_rename(frame: &mut Frame, area: Rect, f: &RenameForm) {
    let rect = centered(area, 64, 10);
    frame.render_widget(Clear, rect);
    let block = modal_block("Rename Stream (live — agent keeps running)");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let mut lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled(" Current:  ", Style::default().fg(theme::QUIET)),
            Span::styled(f.old_id.clone(), Style::default().fg(theme::TEXT)),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                " New name: ",
                Style::default()
                    .fg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{}/", f.project),
                Style::default().fg(theme::project_color(&f.project)),
            ),
            Span::styled(
                format!("{}█", f.new_name),
                Style::default()
                    .fg(theme::TEXT)
                    .bg(theme::RAISED)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
    ];
    if let Some(err) = &f.error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" ✕ {err}"),
            Style::default().fg(theme::CORAL),
        )));
    } else {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            " Enter: rename live · Esc: cancel",
            Style::default().fg(theme::MUTED),
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

/// Greedy word wrap by character count; a word longer than `width` gets a line of its own.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

fn switch_choice_label(f: &SwitchProposalForm, idx: usize, choice: &SwitchChoice) -> String {
    let p = &f.proposal;
    let to = config::harness_display_label(&p.to);
    match choice {
        SwitchChoice::Approve(Some(model)) => {
            let verb = if p.from == p.to {
                "Reload on"
            } else {
                "Switch to"
            };
            let mut name = model.clone();
            if let Some(first) = name.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            let hint = if idx == 0 { "  (recommended)" } else { "" };
            format!("{verb} {to} · {name}{hint}")
        }
        SwitchChoice::Approve(None) => format!("Switch to {to}"),
        SwitchChoice::Dismiss => format!(
            "Stay on {} (don't ask for 6 hours)",
            config::harness_display_label(&p.from)
        ),
    }
}

fn render_switch_proposal(
    frame: &mut Frame,
    area: Rect,
    f: &SwitchProposalForm,
    hits: &mut Vec<HitRegion>,
) {
    let p = &f.proposal;
    let choices = f.choices();
    let max_w: u16 = 70;
    let text_w = usize::from(max_w.min(area.width.saturating_sub(4)).saturating_sub(6)).max(16);
    let amber = Style::default()
        .fg(theme::AMBER)
        .add_modifier(Modifier::BOLD);

    let mut lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  ⚠ ", amber),
            Span::styled(
                format!("{} ran out.", config::harness_display_label(&p.from)),
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
    ];
    for row in wrap_words(&p.why, text_w).into_iter().take(4) {
        lines.push(Line::from(Span::styled(
            format!("    {row}"),
            Style::default().fg(theme::QUIET),
        )));
    }
    if p.fable_exhausted {
        lines.push(Line::from(Span::styled(
            "    Fable is used up too, so pick a Claude model.",
            Style::default().fg(theme::AMBER),
        )));
    }
    lines.push(Line::from(""));
    let first_choice = lines.len();
    for (idx, choice) in choices.iter().enumerate() {
        let selected = idx == f.selected;
        let (marker, label_style) = if selected {
            (
                "›",
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (" ", Style::default().fg(theme::QUIET))
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {marker} {} ", idx + 1),
                if selected {
                    amber
                } else {
                    Style::default().fg(theme::MUTED)
                },
            ),
            Span::styled(switch_choice_label(f, idx, choice), label_style),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  Enter choose · ↑↓ move · d stay · Esc later",
        Style::default().fg(theme::MUTED),
    )));

    let rect = centered(area, max_w, lines.len() as u16 + 2);
    frame.render_widget(Clear, rect);
    let title = format!("Plan limit — {}", p.stream_id);
    let block = modal_block(&title);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    hits.push(HitRegion {
        rect,
        target: ClickTarget::SwitchModal,
    });
    for idx in 0..choices.len() {
        let y = inner.y + (first_choice + idx) as u16;
        if y < inner.y + inner.height {
            hits.push(HitRegion {
                rect: Rect::new(inner.x, y, inner.width, 1),
                target: ClickTarget::SwitchChoice(idx),
            });
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_confirm_reload(frame: &mut Frame, area: Rect, stream_id: &str, agent: &str) {
    let rect = centered(area, 62, 10);
    frame.render_widget(Clear, rect);
    let title = format!("Reload Harness — {stream_id}");
    let block = modal_block(&title);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let label = crate::config::harness_display_label(agent);
    let lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled(
                "  ⚠ ",
                Style::default()
                    .fg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{label} is currently working in {stream_id}."),
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(Span::styled(
            "  Reloading now will interrupt the current turn and restart on the saved conversation.",
            Style::default().fg(theme::QUIET),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                "  Enter / y ",
                Style::default()
                    .fg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("Force reload    ", Style::default().fg(theme::TEXT)),
            Span::styled(
                "Esc / n ",
                Style::default()
                    .fg(theme::MUTED)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("Cancel", Style::default().fg(theme::QUIET)),
        ]),
    ];
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_close(frame: &mut Frame, area: Rect, c: &ClosePrompt) {
    let rect = centered(area, 68, 13);
    frame.render_widget(Clear, rect);
    let block = modal_block("Close Stream");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let mut lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled(" Target: ", Style::default().fg(theme::QUIET)),
            Span::styled(
                c.stream_id.clone(),
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  [{}]", c.state_label),
                Style::default().fg(theme::QUIET),
            ),
        ]),
    ];

    if c.is_busy {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                " ⚠ Agent is currently {}! Closing stops its active turn.",
                c.state_label
            ),
            Style::default()
                .fg(theme::GROUND)
                .bg(theme::CORAL)
                .add_modifier(Modifier::BOLD),
        )));
    }

    lines.push(Line::from(""));
    if c.in_desk {
        if c.is_live {
            lines.push(Line::from(vec![
                Span::styled(
                    "  [p] ",
                    Style::default()
                        .fg(theme::AMBER)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "Park — stop agent, keep in Desk to restore later",
                    Style::default().fg(theme::TEXT),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled(
                    "  [d] ",
                    Style::default()
                        .fg(theme::CORAL)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "Remove from Desk — stop & forget (conversation + files stay)",
                    Style::default().fg(theme::TEXT),
                ),
            ]));
        } else {
            let restore_desc = match &c.gpu_conflict {
                Some(holder) => format!("Park {holder} & restore — free local GPU and resume"),
                None => "Restore — reopen on saved conversation".to_string(),
            };
            lines.push(Line::from(vec![
                Span::styled(
                    "  [r] ",
                    Style::default()
                        .fg(if c.gpu_conflict.is_some() {
                            theme::AMBER
                        } else {
                            theme::MINT
                        })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(restore_desc, Style::default().fg(theme::TEXT)),
            ]));
            lines.push(Line::from(vec![
                Span::styled(
                    "  [d] ",
                    Style::default()
                        .fg(theme::CORAL)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "Remove from Desk — forget parked stream (files stay)",
                    Style::default().fg(theme::TEXT),
                ),
            ]));
        }
    } else {
        lines.push(Line::from(vec![
            Span::styled(
                "  [m] ",
                Style::default()
                    .fg(theme::MINT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "Move into Desk — adopt into a managed Desk stream",
                Style::default().fg(theme::TEXT),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::styled(
                "  [e] ",
                Style::default()
                    .fg(theme::CORAL)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "End outside session ({}) — conversation stays on disk",
                    c.heading
                ),
                Style::default().fg(theme::TEXT),
            ),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  [Esc] Cancel",
        Style::default().fg(theme::MUTED),
    )));

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_move_tab(frame: &mut Frame, area: Rect, f: &MoveTabForm) {
    let has_warn = f.confirm_force || f.park_holder_confirm.is_some();
    let rect = centered(area, 74, if has_warn { 14 } else { 11 });
    frame.render_widget(Clear, rect);
    let block = modal_block("Move Outside Tab into Desk");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let mut lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!(" Session: {} [{}]", f.heading, f.agent),
            Style::default().fg(theme::QUIET),
        )),
        Line::from(""),
        field_line(
            "Project",
            f.selected_project().to_string(),
            f.field == 0,
            "←/→ cycle",
        ),
        field_line(
            "Name",
            f.name.clone(),
            f.field == 1,
            "(blank: derive from title)",
        ),
    ];
    if let Some(holder) = &f.park_holder_confirm {
        let extra = if f.is_busy {
            " & force move (--now)"
        } else {
            " & move"
        };
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" ⚠ Local GPU held by {holder}. Press Enter again to park {holder}{extra}."),
            Style::default()
                .fg(theme::AMBER)
                .add_modifier(Modifier::BOLD),
        )));
    } else if f.confirm_force {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            " ⚠ Tab reports busy (may have a background command). Press Enter again to force move (--now).",
            Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " Enter: move · Esc: cancel",
        Style::default().fg(theme::MUTED),
    )));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_switch(frame: &mut Frame, area: Rect, state: &AppState, f: &SwitchForm) {
    let rect = centered(area, 82, if f.fork { 16 } else { 15 });
    frame.render_widget(Clear, rect);
    let title = if f.fork {
        "Fork Stream (keeps original running, copies full context)"
    } else {
        "Switch Harness (direct if empty, else writes handoff)"
    };
    let block = modal_block(title);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let target_hint = agent_status_hint(
        state,
        f.selected_target(),
        if f.fork { None } else { Some(&f.stream_id) },
    );
    let mut lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!(
                " Stream: {}  (currently {})",
                f.stream_id,
                config::harness_display_label(&f.from_agent)
            ),
            Style::default()
                .fg(theme::TEXT)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    if f.fork {
        lines.extend([
            field_line(
                "Target",
                config::harness_display_label(f.selected_target()),
                f.field == 0,
                &target_hint,
            ),
            field_line(
                "Name",
                f.fork_name.clone(),
                f.field == 1,
                &format!("→ {}/{}", f.project, f.fork_name.trim()),
            ),
            field_line(
                "Note",
                f.note.clone(),
                f.field == 2,
                "(optional task; switches to carry on)",
            ),
            field_line(
                "Worktree",
                if f.fork_worktree {
                    "[x] new git worktree (--worktree)"
                } else {
                    "[ ] shared folder (sees uncommitted edits)"
                }
                .into(),
                f.field == 3,
                "Space",
            ),
            field_line(
                "After fork",
                if f.wait_only {
                    "[x] read handoff & pause for instructions (--wait)"
                } else {
                    "[ ] carry on immediately (--carry-on)"
                }
                .into(),
                f.field == 4,
                "Space",
            ),
        ]);
    } else {
        lines.extend([
            field_line(
                "Target",
                config::harness_display_label(f.selected_target()),
                f.field == 0,
                &target_hint,
            ),
            field_line(
                "Note",
                f.note.clone(),
                f.field == 1,
                "(optional note in handoff)",
            ),
            field_line(
                "Interrupt",
                if f.now {
                    "[x] interrupt if mid-turn (--now)"
                } else {
                    "[ ] wait for idle"
                }
                .into(),
                f.field == 2,
                "Space",
            ),
            field_line(
                "Mode",
                if f.wait_only {
                    "[x] read handoff only then park (--wait)"
                } else {
                    "[ ] carry on with work (--carry-on)"
                }
                .into(),
                f.field == 3,
                "Space",
            ),
        ]);
    }
    if let Some(holder) = &f.park_holder_confirm {
        lines.push(Line::from(""));
        lines.push(park_confirm_line(
            state,
            holder,
            if f.fork { "fork" } else { "switch" },
        ));
    } else if let Some(err) = &f.error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" ✕ {err}"),
            Style::default()
                .fg(theme::CORAL)
                .add_modifier(Modifier::BOLD),
        )));
    } else {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            if f.fork {
                " Enter: fork stream · Ctrl+f: switch instead · Esc: cancel"
            } else {
                " Enter: switch harness · Ctrl+f: fork instead · Esc: cancel"
            },
            Style::default().fg(theme::MUTED),
        )));
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_directive(frame: &mut Frame, area: Rect, state: &AppState, f: &DirectiveForm) {
    let rect = centered(area, 82, 14);
    frame.render_widget(Clear, rect);
    let block = modal_block("Broadcast Directive");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let targets = f.target_streams(state);
    let count = targets.len();
    let hint = format!("←/→ ({}/{})", f.scope_idx + 1, f.scopes.len().max(1));
    let preview = if targets.is_empty() {
        "  (no live streams in this target)".to_string()
    } else {
        let joined = targets.join(", ");
        let max_len = inner.width.saturating_sub(12) as usize;
        if joined.chars().count() > max_len && max_len > 1 {
            let cut: String = joined.chars().take(max_len - 1).collect();
            format!("  → {cut}…")
        } else {
            format!("  → {joined}")
        }
    };

    let lines = vec![
        Line::from(""),
        field_line(
            "Target",
            format!("{} ({count} live)", f.scope_label()),
            f.field == 0,
            &hint,
        ),
        Line::from(Span::styled(preview, Style::default().fg(theme::QUIET))),
        Line::from(""),
        field_line(
            "Delivery",
            if f.immediate {
                "Interrupt now"
            } else {
                "At next pause (Stop hook)"
            }
            .into(),
            f.field == 1,
            "Space toggle",
        ),
        field_line("Message", f.text.clone(), f.field == 2, ""),
        Line::from(""),
        Line::from(Span::styled(
            " Enter: send · Tab/↑↓: field · ←/→ on Target: all projects/scopes · Esc: cancel",
            Style::default().fg(theme::MUTED),
        )),
    ];
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn clean_directive_body(q: &QueuedDirective) -> String {
    let mut lines = q.text.lines().peekable();
    while let Some(line) = lines.peek() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("(From ") || t.starts_with("(Reply from ") {
            lines.next();
        } else {
            break;
        }
    }
    let body: Vec<&str> = lines.collect();
    if body.is_empty() {
        q.summary.trim().to_string()
    } else {
        body.join("\n").trim().to_string()
    }
}

fn render_directive_queue(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    f: &DirectiveQueueState,
    hits: &mut Vec<HitRegion>,
) {
    let queued = &state.fleet.queued_directives;
    let is_narrow = area.width < 64;
    let rect = if is_narrow {
        let w = area.width.saturating_sub(2).max(28).min(area.width);
        let h = area.height.saturating_sub(2).clamp(10, 24).min(area.height);
        let x = area.x + area.width.saturating_sub(w) / 2;
        let y = area.y + area.height.saturating_sub(h) / 2;
        Rect::new(x, y, w, h)
    } else {
        centered(area, 78, 24)
    };

    frame.render_widget(Clear, rect);
    hits.push(HitRegion {
        rect,
        target: ClickTarget::QueueModal,
    });

    let title = if queued.is_empty() {
        " Directives Queue ".to_string()
    } else {
        format!(" Directives Queue · {} pending ", queued.len())
    };
    let close_lbl = " [×] ";
    let close_w = close_lbl.chars().count() as u16;
    let block = Block::default()
        .title(Span::styled(
            title,
            Style::default()
                .fg(theme::AMBER)
                .add_modifier(Modifier::BOLD),
        ))
        .title_top(
            Line::from(Span::styled(
                close_lbl,
                Style::default()
                    .fg(theme::QUIET)
                    .add_modifier(Modifier::BOLD),
            ))
            .alignment(Alignment::Right),
        )
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::BLUE))
        .style(Style::default().bg(theme::CARD));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    if rect.width >= close_w + 2 {
        hits.push(HitRegion {
            rect: Rect::new(
                rect.x
                    .saturating_add(rect.width)
                    .saturating_sub(close_w + 1),
                rect.y,
                close_w,
                1,
            ),
            target: ClickTarget::QueueClose,
        });
    }

    if inner.width < 12 || inner.height < 4 {
        return;
    }

    let w = inner.width as usize;
    let bar_y = inner.y.saturating_add(inner.height.saturating_sub(1));

    if queued.is_empty() {
        let mut lines = vec![
            Line::from(""),
            Line::from(Span::styled(
                " No directives queued.",
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(
                " Pending directives wait here until their target stream pauses, then deliver in order.",
                Style::default().fg(theme::QUIET),
            )),
        ];
        if state.fleet.directives_open > 0 {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!(
                    " ({} already-delivered directive{} open in Desk history)",
                    state.fleet.directives_open,
                    if state.fleet.directives_open == 1 {
                        ""
                    } else {
                        "s"
                    }
                ),
                Style::default().fg(theme::MUTED),
            )));
        }
        let body_area = Rect::new(
            inner.x,
            inner.y,
            inner.width,
            inner.height.saturating_sub(1),
        );
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body_area);

        let new_btn = " + Send directive ";
        let close_btn = " Close ";
        let new_w = new_btn.chars().count() as u16;
        let close_btn_w = close_btn.chars().count() as u16;
        let pad = inner.width.saturating_sub(2 + new_w + close_btn_w);
        let bar_line = Line::from(vec![
            Span::raw(" "),
            Span::styled(
                new_btn,
                Style::default()
                    .fg(theme::GROUND)
                    .bg(theme::BLUE)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(pad as usize)),
            Span::styled(
                close_btn,
                Style::default().fg(theme::TEXT).bg(theme::RAISED),
            ),
            Span::raw(" "),
        ]);
        frame.render_widget(
            Paragraph::new(bar_line),
            Rect::new(inner.x, bar_y, inner.width, 1),
        );
        hits.push(HitRegion {
            rect: Rect::new(inner.x + 1, bar_y, new_w, 1),
            target: ClickTarget::QueueNew,
        });
        hits.push(HitRegion {
            rect: Rect::new(inner.x + 1 + new_w + pad, bar_y, close_btn_w, 1),
            target: ClickTarget::QueueClose,
        });
        return;
    }

    let selected = f.clamped_selected(queued.len());
    let max_list_rows = ((inner.height.saturating_sub(4)) / 2).clamp(1, 6) as usize;
    let list_rows = queued.len().min(max_list_rows);
    let list_scroll = if selected >= list_rows {
        selected + 1 - list_rows
    } else {
        0
    };

    // 1) Scrollable FIFO queue rows
    for (row_offset, (idx, q)) in queued
        .iter()
        .enumerate()
        .skip(list_scroll)
        .take(list_rows)
        .enumerate()
    {
        let is_sel = idx == selected;
        let row_y = inner.y.saturating_add(row_offset as u16);
        let bg = if is_sel { theme::WARM_BG } else { theme::CARD };
        let marker = if is_sel { "▸ " } else { "  " };
        let pos = format!("#{} ", idx + 1);
        let age = format_elapsed_short(q.inserted_at.as_deref());
        let mut right_meta = String::new();
        if q.read_only {
            right_meta.push_str("ask ");
        }
        if let Some(hop) = q.hop {
            right_meta.push_str(&format!("h{hop} "));
        }
        if !age.is_empty() {
            right_meta.push_str(&age);
            right_meta.push(' ');
        }
        let right_w = right_meta.chars().count();

        let from_suffix = if w >= 54 {
            q.from
                .as_deref()
                .map(|src| format!(" ← {src}"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let prefix_w = marker.chars().count() + pos.chars().count();
        let avail_mid = w.saturating_sub(prefix_w + right_w + 1);
        let target_and_from = fit_head(&format!("{}{}", q.stream_id, from_suffix), avail_mid);
        let mid_w = target_and_from.chars().count();
        let pad = w.saturating_sub(prefix_w + mid_w + right_w);

        let row_line = Line::from(vec![
            Span::styled(
                marker,
                Style::default()
                    .fg(if is_sel { theme::AMBER } else { theme::MUTED })
                    .bg(bg)
                    .add_modifier(if is_sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(pos, Style::default().fg(theme::MUTED).bg(bg)),
            Span::styled(
                target_and_from,
                Style::default()
                    .fg(if is_sel { theme::TEXT } else { theme::QUIET })
                    .bg(bg)
                    .add_modifier(if is_sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(" ".repeat(pad), Style::default().bg(bg)),
            Span::styled(
                right_meta,
                Style::default()
                    .fg(if q.read_only {
                        theme::MINT
                    } else {
                        theme::MUTED
                    })
                    .bg(bg),
            ),
        ]);
        let row_rect = Rect::new(inner.x, row_y, inner.width, 1);
        frame.render_widget(Paragraph::new(row_line), row_rect);
        hits.push(HitRegion {
            rect: row_rect,
            target: ClickTarget::QueueRow(idx),
        });
    }

    // 2) Divider rule between queue list and detail preview
    let div_y = inner.y.saturating_add(list_rows as u16);
    if div_y < bar_y {
        let div_label = if queued.len() > 1 {
            format!(" {}/{} · ↑↓ select ", selected + 1, queued.len())
        } else {
            " preview ".to_string()
        };
        let dl_w = div_label.chars().count();
        let left_rule = "─".repeat(w.saturating_sub(dl_w + 2).max(2));
        let div_line = Line::from(vec![
            Span::styled(left_rule, Style::default().fg(theme::LINE)),
            Span::styled(div_label, Style::default().fg(theme::MUTED)),
            Span::styled("──", Style::default().fg(theme::LINE)),
        ]);
        frame.render_widget(
            Paragraph::new(div_line),
            Rect::new(inner.x, div_y, inner.width, 1),
        );
    }

    // 3) Selected directive preview (scrollable)
    let sel_q = &queued[selected];
    let preview_y = div_y.saturating_add(1);
    let preview_h = bar_y.saturating_sub(preview_y);
    if preview_h > 0 {
        let preview_area = Rect::new(inner.x, preview_y, inner.width, preview_h);
        hits.push(HitRegion {
            rect: preview_area,
            target: ClickTarget::QueuePreview,
        });

        let proj = sel_q
            .stream_id
            .split('/')
            .next()
            .unwrap_or(&sel_q.stream_id);
        let mut meta_spans = vec![
            Span::styled(" To ", Style::default().fg(theme::MUTED)),
            Span::styled(
                sel_q.stream_id.clone(),
                Style::default()
                    .fg(theme::project_color(proj))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · From ", Style::default().fg(theme::MUTED)),
            Span::styled(
                sel_q.from.clone().unwrap_or_else(|| "You".to_string()),
                Style::default().fg(theme::AMBER),
            ),
        ];
        if sel_q.read_only {
            meta_spans.push(Span::styled(" · ask", Style::default().fg(theme::MINT)));
        }
        if let Some(hop) = sel_q.hop {
            meta_spans.push(Span::styled(
                format!(" · hop {hop}/2"),
                Style::default().fg(theme::MUTED),
            ));
        }
        let age = format_elapsed_short(sel_q.inserted_at.as_deref());
        if !age.is_empty() {
            meta_spans.push(Span::styled(
                format!(" · {age}"),
                Style::default().fg(theme::MUTED),
            ));
        }

        let body = clean_directive_body(sel_q);
        let summary = sel_q.summary.trim();
        let mut detail_lines: Vec<Line<'static>> = vec![Line::from(meta_spans)];
        if !summary.is_empty() && !body.starts_with(summary) {
            detail_lines.push(Line::from(Span::styled(
                format!(" {summary}"),
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            )));
        }
        for bl in body.lines() {
            detail_lines.push(Line::from(Span::styled(
                format!(" {bl}"),
                Style::default().fg(theme::QUIET),
            )));
        }
        frame.render_widget(
            Paragraph::new(detail_lines)
                .wrap(Wrap { trim: false })
                .scroll((f.detail_scroll, 0)),
            preview_area,
        );
    }

    // 4) Bottom touch-friendly action bar: [Open stream]  [Cancel]         [+ New]
    let open_lbl = if w >= 42 { " Open stream " } else { " Open " };
    let cancelling = f.cancelling_id.as_deref() == Some(sel_q.id.as_str());
    let cancel_lbl = if cancelling {
        " Cancelling… "
    } else {
        " Cancel "
    };
    let new_lbl = " + New ";

    let open_w = open_lbl.chars().count() as u16;
    let cancel_w = cancel_lbl.chars().count() as u16;
    let new_w = new_lbl.chars().count() as u16;
    let used = 1 + open_w + 2 + cancel_w + new_w + 1;
    let pad = inner.width.saturating_sub(used);

    let bar_line = Line::from(vec![
        Span::raw(" "),
        Span::styled(
            open_lbl,
            Style::default()
                .fg(theme::AMBER_INK)
                .bg(theme::AMBER)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            cancel_lbl,
            Style::default()
                .fg(theme::GROUND)
                .bg(if cancelling {
                    theme::MUTED
                } else {
                    theme::CORAL
                })
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" ".repeat(pad as usize)),
        Span::styled(new_lbl, Style::default().fg(theme::TEXT).bg(theme::RAISED)),
        Span::raw(" "),
    ]);
    frame.render_widget(
        Paragraph::new(bar_line),
        Rect::new(inner.x, bar_y, inner.width, 1),
    );

    let open_x = inner.x + 1;
    let cancel_x = open_x + open_w + 2;
    let new_x = cancel_x + cancel_w + pad;
    hits.push(HitRegion {
        rect: Rect::new(open_x, bar_y, open_w, 1),
        target: ClickTarget::QueueOpen,
    });
    hits.push(HitRegion {
        rect: Rect::new(cancel_x, bar_y, cancel_w, 1),
        target: ClickTarget::QueueCancel,
    });
    hits.push(HitRegion {
        rect: Rect::new(new_x, bar_y, new_w, 1),
        target: ClickTarget::QueueNew,
    });
}

fn render_palette(frame: &mut Frame, area: Rect, state: &AppState, p: &PaletteState) {
    let rect = centered(area, 76, 22);
    frame.render_widget(Clear, rect);
    let block = modal_block("Command Palette (type to filter · Enter: run · Esc: close)");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let items = p.filtered_items(state);
    let max_list = inner.height.saturating_sub(3) as usize;
    let cursor = p.cursor.min(items.len().saturating_sub(1));
    let scroll = if cursor >= max_list && max_list > 0 {
        cursor + 1 - max_list
    } else {
        0
    };

    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                " > ",
                Style::default()
                    .fg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(p.query.clone(), Style::default().fg(theme::TEXT)),
            Span::styled("█", Style::default().fg(theme::AMBER)),
        ]),
        Line::from(Span::styled(
            "─".repeat(inner.width as usize),
            Style::default().fg(theme::LINE),
        )),
    ];

    let w = inner.width as usize;
    for (idx, it) in items.iter().enumerate().skip(scroll).take(max_list) {
        let sel = idx == cursor;
        let bg = if sel { theme::WARM_BG } else { theme::CARD };
        let fg = if sel { theme::AMBER } else { theme::TEXT };
        let left = format!(" {} {}", if sel { "▸" } else { " " }, it.label);
        let right = format!("{} ", it.detail);
        let pad = w.saturating_sub(left.chars().count() + right.chars().count());
        lines.push(
            Line::from(vec![
                Span::styled(
                    left,
                    Style::default().fg(fg).add_modifier(if sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
                ),
                Span::raw(" ".repeat(pad)),
                Span::styled(right, Style::default().fg(theme::QUIET)),
            ])
            .style(Style::default().bg(bg)),
        );
    }
    if items.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No matching streams or commands.",
            Style::default().fg(theme::MUTED),
        )));
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn format_rel_age(ts: i64) -> String {
    if ts <= 0 {
        return "—".into();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(ts);
    let secs = (now - ts).max(0);
    if secs < 60 {
        "now".into()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else if secs < 86_400 * 14 {
        format!("{}d", secs / 86_400)
    } else {
        format!("{}w", secs / (86_400 * 7))
    }
}

fn render_resume_chat(frame: &mut Frame, area: Rect, state: &AppState, f: &ResumeChatForm) {
    let rect = centered(area, 94, 28);
    frame.render_widget(Clear, rect);
    let block = modal_block("Resume Past Chat into Desk");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let proj_filter = f.selected_project_filter();
    let proj_color = if proj_filter == "all" {
        theme::AMBER
    } else {
        theme::project_color(proj_filter)
    };
    let proj_hint = format!("←/→ ({}/{})", f.project_idx + 1, f.projects.len().max(1));

    let items = f.filtered_chats();
    let total_all = f.chats.len();
    let list_budget = inner.height.saturating_sub(11).max(3) as usize;
    let cursor = f.cursor.min(items.len().saturating_sub(1));
    let scroll = if cursor >= f.scroll + list_budget {
        cursor + 1 - list_budget
    } else if cursor < f.scroll {
        cursor
    } else {
        f.scroll
    };

    let mut lines: Vec<Line<'static>> = Vec::new();
    let cursor_q = if f.field == 0 { "█" } else { "" };
    lines.push(Line::from(vec![
        Span::styled(
            " Project: ",
            Style::default()
                .fg(if f.field == 0 {
                    theme::AMBER
                } else {
                    theme::QUIET
                })
                .add_modifier(if f.field == 0 {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
        Span::styled(
            format!(" {proj_filter} "),
            Style::default()
                .fg(proj_color)
                .bg(theme::RAISED)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {proj_hint}   "),
            Style::default().fg(theme::MUTED),
        ),
        Span::styled("Filter: ", Style::default().fg(theme::QUIET)),
        Span::styled(
            format!("{}{cursor_q}", f.query),
            Style::default()
                .fg(theme::TEXT)
                .add_modifier(if f.field == 0 {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
        Span::styled(
            format!("  ({}/{total_all})", items.len()),
            Style::default().fg(theme::MUTED),
        ),
    ]));
    lines.push(Line::from(Span::styled(
        "─".repeat(inner.width as usize),
        Style::default().fg(theme::LINE),
    )));

    let w = inner.width as usize;
    if f.loading {
        lines.push(Line::from(Span::styled(
            "  Loading saved Claude, agy, and Codex chats…",
            Style::default().fg(theme::QUIET),
        )));
    } else if items.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No matching past chats. Press ←/→ to switch project filter or clear query.",
            Style::default().fg(theme::MUTED),
        )));
    } else {
        for (idx, chat) in items.iter().enumerate().skip(scroll).take(list_budget) {
            let sel = idx == cursor;
            let bg = if sel { theme::WARM_BG } else { theme::CARD };
            let agent_short = config::harness_tag(&chat.agent);
            let badge_txt = format!("[{:<2}] ", agent_short);
            let badge_w = unicode_width::UnicodeWidthStr::width(badge_txt.as_str());
            let proj_w = 14usize;
            let age_str = format_rel_age(chat.updated_at);
            let live_tag = if chat.live { " ●live" } else { "" };
            let right = format!("{live_tag} {:>4} ", age_str);
            let prefix_w = 3 + badge_w + proj_w + 1;
            let title_w = w
                .saturating_sub(prefix_w + right.chars().count() + 1)
                .max(12);
            let title_trim: String = if chat.title.chars().count() > title_w {
                format!(
                    "{}…",
                    chat.title
                        .chars()
                        .take(title_w.saturating_sub(1))
                        .collect::<String>()
                )
            } else {
                chat.title.clone()
            };
            let proj_trim: String = if chat.project.chars().count() > proj_w {
                format!(
                    "{}…",
                    chat.project
                        .chars()
                        .take(proj_w.saturating_sub(1))
                        .collect::<String>()
                )
            } else {
                chat.project.clone()
            };
            let agent_col = match chat.agent.as_str() {
                "agy" => theme::BLUE,
                "codex" => theme::MINT,
                _ => theme::AMBER,
            };
            let pcol = if chat.project == "other" {
                theme::MUTED
            } else {
                theme::project_color(&chat.project)
            };
            let used = prefix_w + title_trim.chars().count() + right.chars().count();
            let pad = w.saturating_sub(used);
            lines.push(
                Line::from(vec![
                    Span::styled(
                        if sel { " ▸ " } else { "   " },
                        Style::default().fg(if sel { theme::AMBER } else { theme::MUTED }),
                    ),
                    Span::styled(badge_txt, Style::default().fg(agent_col)),
                    Span::styled(
                        format!("{:<width$} ", proj_trim, width = proj_w),
                        Style::default().fg(pcol),
                    ),
                    Span::styled(
                        title_trim,
                        Style::default()
                            .fg(if sel { theme::TEXT } else { theme::QUIET })
                            .add_modifier(if sel {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                    ),
                    Span::raw(" ".repeat(pad)),
                    Span::styled(live_tag.to_string(), Style::default().fg(theme::MINT)),
                    Span::styled(
                        format!(" {:>4} ", age_str),
                        Style::default().fg(theme::MUTED),
                    ),
                ])
                .style(Style::default().bg(bg)),
            );
        }
    }

    // Pad list area so the footer fields stay pinned at the bottom of the modal.
    let target_list_lines = 2 + list_budget;
    while lines.len() < target_list_lines {
        lines.push(Line::from(""));
    }

    lines.push(Line::from(Span::styled(
        "─".repeat(inner.width as usize),
        Style::default().fg(theme::LINE),
    )));

    // Selected chat details preview
    if let Some(chat) = f.selected_chat() {
        let short_id: String = chat.id.chars().take(12).collect();
        let target_proj = f
            .target_project_for_selected()
            .unwrap_or_else(|| "—".into());
        let dir_short = if chat.dir.is_empty() {
            String::new()
        } else {
            format!(" · {}", chat.dir)
        };
        let meta = format!(" {short_id} → {target_proj}/{}{dir_short}", f.stream_name);
        let meta_trim: String = meta.chars().take(w.saturating_sub(1)).collect();
        lines.push(Line::from(Span::styled(
            meta_trim,
            Style::default().fg(theme::QUIET),
        )));
    } else {
        lines.push(Line::from(""));
    }

    lines.push(field_line(
        "Stream",
        f.stream_name.clone(),
        f.field == 1,
        "Tab to edit name",
    ));
    let agent = f.selected_agent();
    let agent_hint = if f.agent_choices.len() > 1 {
        let base = format!("←/→ ({}/{})", f.agent_idx + 1, f.agent_choices.len());
        let status = agent_status_hint(state, agent, None);
        if status.is_empty() {
            base
        } else {
            format!("{base} · {status}")
        }
    } else {
        let status = agent_status_hint(state, agent, None);
        if status.is_empty() {
            "native harness".into()
        } else {
            status
        }
    };
    lines.push(field_line(
        "Harness",
        agent.into(),
        f.field == 2,
        &agent_hint,
    ));

    if let Some(err) = &f.error {
        lines.push(Line::from(Span::styled(
            format!(" ✕ {err}"),
            Style::default().fg(theme::CORAL),
        )));
    } else if let Some(holder) = &f.park_holder_confirm {
        lines.push(Line::from(Span::styled(
            format!(
                " ⚠ Local GPU held by {holder}. Press Enter again to park it & resume, or Esc."
            ),
            Style::default()
                .fg(theme::AMBER)
                .add_modifier(Modifier::BOLD),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            " ↑↓ pick · ←/→ project/harness · Tab field · Enter resume into Desk · Esc cancel",
            Style::default().fg(theme::MUTED),
        )));
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn fit_tail(s: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_w {
        return s.to_string();
    }
    if max_w == 1 {
        return "…".into();
    }
    let tail: String = s.chars().skip(count - (max_w - 1)).collect();
    format!("…{tail}")
}

fn fit_head(s: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_w {
        return s.to_string();
    }
    if max_w == 1 {
        return "…".into();
    }
    let head: String = s.chars().take(max_w - 1).collect();
    format!("{head}…")
}

struct SettingRow {
    label: String,
    value: String,
    value_color: ratatui::style::Color,
    hint: String,
    swatch: Option<ratatui::style::Color>,
}

fn render_settings(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    f: &SettingsForm,
    hits: &mut Vec<HitRegion>,
) {
    // Responsive 4-tier modal bounds:
    // - Ultra-tiny (< 36 cols or < 14 rows): full-bleed
    // - Narrow / mobile (< 68 cols): full-bleed minus 1-cell margin
    // - Compact (68..103 cols): near-full width, centered
    // - Wide desktop (>= 104 cols): sleek 96×22 centered dialog (tall enough for all tabs, minimal dead space)
    let rect = if area.width < 36 || area.height < 14 {
        area
    } else if area.width < 68 {
        let w = area.width.saturating_sub(2).max(24).min(area.width);
        let h = area.height.saturating_sub(2).max(10).min(area.height);
        let x = area.x + area.width.saturating_sub(w) / 2;
        let y = area.y + area.height.saturating_sub(h) / 2;
        Rect::new(x, y, w, h)
    } else if area.width < 104 {
        let w = area.width.saturating_sub(4).clamp(24, 96).min(area.width);
        let h = 21u16
            .min(area.height.saturating_sub(2))
            .max(10)
            .min(area.height);
        let x = area.x + area.width.saturating_sub(w) / 2;
        let y = area.y + area.height.saturating_sub(h) / 2;
        Rect::new(x, y, w, h)
    } else {
        let w = 96u16
            .min(area.width.saturating_sub(4))
            .max(24)
            .min(area.width);
        let h = 21u16
            .min(area.height.saturating_sub(2))
            .max(10)
            .min(area.height);
        let x = area.x + area.width.saturating_sub(w) / 2;
        let y = area.y + area.height.saturating_sub(h) / 2;
        Rect::new(x, y, w, h)
    };
    hits.push(HitRegion {
        rect,
        target: ClickTarget::SettingsModal,
    });
    frame.render_widget(Clear, rect);
    let block = modal_block(if rect.width < 52 {
        "Settings (Esc)"
    } else {
        "Desk Settings (auto-saves · Esc close)"
    });
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.width < 20 || inner.height < 6 {
        return;
    }

    let w = inner.width as usize;
    let is_narrow = w < 54;
    let is_wide = w >= 84;

    // 1) Responsive Tab Strip (exact character widths so tabs NEVER clip at any width!)
    // - Tier 1 (81 chars with 2-space sep): fits when w >= 82
    // - Tier 2 (52 chars with 1-space sep, 55 with 2-space): fits when w >= 54
    // - Tier 3 (23 chars with 1-space sep): fits down to w = 24
    let tab_labels: [(&str, SettingsTab); 5] = if w >= 94 {
        [
            (" [1] General ", SettingsTab::General),
            (" [2] Interface & Files ", SettingsTab::Interface),
            (" [3] Harnesses ", SettingsTab::Harnesses),
            (" [4] Projects & Status ", SettingsTab::Projects),
            (" [5] Voice ", SettingsTab::Voice),
        ]
    } else if w >= 62 {
        [
            (" 1:General ", SettingsTab::General),
            (" 2:UI/Files ", SettingsTab::Interface),
            (" 3:Harnesses ", SettingsTab::Harnesses),
            (" 4:Projects ", SettingsTab::Projects),
            (" 5:Voice ", SettingsTab::Voice),
        ]
    } else {
        [
            ("1:Gen", SettingsTab::General),
            ("2:UI", SettingsTab::Interface),
            ("3:Hrn", SettingsTab::Harnesses),
            ("4:Prj", SettingsTab::Projects),
            ("5:Mic", SettingsTab::Voice),
        ]
    };

    let tab_sep = if w >= 58 { "  " } else { " " };
    let mut tab_spans: Vec<Span<'static>> = vec![Span::raw(" ")];
    let mut tab_x = inner.x.saturating_add(1);
    for (i, (lbl, tab)) in tab_labels.iter().enumerate() {
        if i > 0 {
            tab_spans.push(Span::raw(tab_sep));
            tab_x = tab_x.saturating_add(tab_sep.len() as u16);
        }
        let pill_w = lbl.chars().count() as u16;
        if tab_x < inner.x.saturating_add(inner.width) {
            let avail_w = inner.x.saturating_add(inner.width).saturating_sub(tab_x);
            hits.push(HitRegion {
                rect: Rect::new(tab_x, inner.y, pill_w.min(avail_w), 1),
                target: ClickTarget::SettingsTab(*tab),
            });
        }
        tab_x = tab_x.saturating_add(pill_w);
        let active = f.tab == *tab;
        let style = if active {
            Style::default()
                .fg(theme::AMBER_INK)
                .bg(theme::AMBER)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme::QUIET).bg(theme::RAISED)
        };
        tab_spans.push(Span::styled((*lbl).to_string(), style));
    }

    // 2) Build rows for the active tab (with responsive compact values on narrow screens)
    let rows: Vec<SettingRow> = match f.tab {
        SettingsTab::General => {
            let owner = f
                .cfg
                .owner
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("(default: User)");
            let def_agent = f.cfg.effective_default_agent();
            let vol_pct = ((f.cfg.sound.volume.clamp(0.0, 1.0)) * 100.0).round() as usize;
            let bar_w = if is_narrow { 6 } else { 10 };
            let filled = (vol_pct * bar_w + 50) / 100;
            let vol_bar = format!(
                "{}{} {:>3}%",
                "█".repeat(filled),
                "░".repeat(bar_w.saturating_sub(filled)),
                vol_pct
            );
            vec![
                SettingRow {
                    label: "Owner name".into(),
                    value: owner.into(),
                    value_color: if f.cfg.owner.is_some() {
                        theme::TEXT
                    } else {
                        theme::MUTED
                    },
                    hint: "Enter to edit · used in handoff notes".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Default harness".into(),
                    value: def_agent,
                    value_color: theme::MINT,
                    hint: format!(
                        "←/→ ({} available) · Alt+n & `desk new`",
                        f.harness_names.len()
                    ),
                    swatch: None,
                },
                SettingRow {
                    label: "Default worktree".into(),
                    value: if f.cfg.default_worktree {
                        "On".into()
                    } else {
                        "Off".into()
                    },
                    value_color: if f.cfg.default_worktree {
                        theme::MINT
                    } else {
                        theme::QUIET
                    },
                    hint: "Space/←→ · Claude-like streams in Alt+n".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Notification chime".into(),
                    value: if f.cfg.sound.enabled {
                        "On".into()
                    } else {
                        "Muted".into()
                    },
                    value_color: if f.cfg.sound.enabled {
                        theme::MINT
                    } else {
                        theme::CORAL
                    },
                    hint: "Space/←→ · sonar chime on done/waiting".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Chime volume".into(),
                    value: vol_bar,
                    value_color: if f.cfg.sound.enabled {
                        theme::AMBER
                    } else {
                        theme::MUTED
                    },
                    hint: "←/→ 10% · [t] test Done · [T] test Wait".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Background only".into(),
                    value: if f.cfg.sound.background_only {
                        "On".into()
                    } else {
                        "Off".into()
                    },
                    value_color: if f.cfg.sound.background_only {
                        theme::MINT
                    } else {
                        theme::QUIET
                    },
                    hint: "Space/←→ · silence active stream chime".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Update check".into(),
                    value: if config::UserConfig::update_check_env_disabled() {
                        "Off (env)".into()
                    } else if f.cfg.update_check_pref() {
                        "On".into()
                    } else {
                        "Off".into()
                    },
                    value_color: if f.cfg.effective_update_check() {
                        theme::MINT
                    } else {
                        theme::QUIET
                    },
                    hint: if config::UserConfig::update_check_env_disabled() {
                        "Disabled by DESK_NO_UPDATE_CHECK env var".into()
                    } else {
                        match state.fleet.update_available.as_deref() {
                            Some(v) => format!("↑ v{v} available — run `desk update`"),
                            None => "Space/←→ · cached 24h check (never auto-installs)".into(),
                        }
                    },
                    swatch: None,
                },
            ]
        }
        SettingsTab::Interface => {
            let wall_val = match f.wall_cols {
                None => "Auto".into(),
                Some(n) => format!("{n} cols"),
            };
            let bidi_val = match (f.cfg.effective_bidi_mode(), is_narrow) {
                ("on", true) => "On",
                ("on", false) => "Force On",
                ("off", _) => "Off",
                (_, true) => "Auto",
                (_, false) => "Auto (terminal)",
            };
            let opener_val = match (f.cfg.effective_code_opener(), is_narrow) {
                ("editor", true) => "Editor",
                ("editor", false) => "External editor",
                (_, true) => "Browser",
                (_, false) => "Desk browser viewer",
            };
            let ed_val = f
                .cfg
                .files
                .editor_cmd
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("code -g {path}:{line}");
            let br_val = f
                .cfg
                .files
                .browser
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(if is_narrow { "(auto)" } else { "(auto-detect)" });
            vec![
                SettingRow {
                    label: "Show left rail".into(),
                    value: if f.show_rail {
                        "Shown".into()
                    } else {
                        "Hidden".into()
                    },
                    value_color: if f.show_rail {
                        theme::MINT
                    } else {
                        theme::QUIET
                    },
                    hint: "Space/←→ · fleet sidebar".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Show inspector".into(),
                    value: if f.show_inspector {
                        "Shown".into()
                    } else {
                        "Hidden".into()
                    },
                    value_color: if f.show_inspector {
                        theme::MINT
                    } else {
                        theme::QUIET
                    },
                    hint: "Space/←→ · right Overview & Git Diff".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Wall grid columns".into(),
                    value: wall_val,
                    value_color: theme::BLUE,
                    hint: "←/→ · Auto / 2 / 3 / 4 tiles".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Arabic / RTL BiDi".into(),
                    value: bidi_val.into(),
                    value_color: theme::TEXT,
                    hint: "←/→ · Auto / Force On / Off".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Code file clicks".into(),
                    value: opener_val.into(),
                    value_color: theme::MINT,
                    hint: "←/→ · .md always opens in viewer".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Editor command".into(),
                    value: ed_val.into(),
                    value_color: if f.cfg.files.editor_cmd.is_some() {
                        theme::TEXT
                    } else {
                        theme::MUTED
                    },
                    hint: "Enter edit · {path} & {line}".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Browser override".into(),
                    value: br_val.into(),
                    value_color: if f.cfg.files.browser.is_some() {
                        theme::TEXT
                    } else {
                        theme::MUTED
                    },
                    hint: "Enter edit · blank = auto".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Reset pane sizes".into(),
                    value: if is_narrow {
                        "[Enter]".into()
                    } else {
                        "[Enter to reset]".into()
                    },
                    value_color: theme::AMBER,
                    hint: "Restores default rail/inspector/shell sizes".into(),
                    swatch: None,
                },
            ]
        }
        SettingsTab::Harnesses => {
            let name = f.selected_harness_name().to_string();
            let h = f.selected_harness_cfg();
            let is_custom = f.is_selected_harness_custom();
            let kind_tag = if is_custom { "custom" } else { "built-in" };
            let live_health = state
                .fleet
                .usage
                .harnesses
                .iter()
                .find(|r| r.id == name)
                .and_then(|r| r.health.as_ref());
            let health_hint = match live_health {
                Some(hl) if hl.online => format!(
                    "● online{}",
                    hl.model
                        .as_deref()
                        .map(|m| format!(" ({m})"))
                        .unwrap_or_default()
                ),
                Some(_) => "○ offline".into(),
                None => "Enter edit · optional HTTP /health probe".into(),
            };
            let wt_eff = f.cfg.harness_supports_worktree(&name);
            let bidi_eff = f.cfg.harness_native_bidi(&name);
            let claude_eff = h.claude_like.unwrap_or(name == "claude");
            let slot_val = h.exclusive_slot.as_deref().unwrap_or("none");
            let tag_val = f.cfg.harness_tag(&name);
            vec![
                SettingRow {
                    label: "Harness".into(),
                    value: if is_narrow {
                        name.clone()
                    } else {
                        format!("{name} ({kind_tag})")
                    },
                    value_color: theme::AMBER,
                    hint: format!(
                        "←/→ ({}/{}) · [a] add{}",
                        f.harness_idx + 1,
                        f.harness_names.len().max(1),
                        if is_custom { " · [d] remove" } else { "" }
                    ),
                    swatch: None,
                },
                SettingRow {
                    label: "Binary".into(),
                    value: h
                        .binary
                        .clone()
                        .unwrap_or_else(|| format!("(default: {name})")),
                    value_color: if h.binary.is_some() {
                        theme::TEXT
                    } else {
                        theme::MUTED
                    },
                    hint: "Enter edit · executable on PATH".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Rail tag".into(),
                    value: tag_val,
                    value_color: theme::BLUE,
                    hint: "Enter edit · 2-char badge in sidebar".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Display label".into(),
                    value: h.label.clone().unwrap_or_else(|| "(auto)".into()),
                    value_color: if h.label.is_some() {
                        theme::TEXT
                    } else {
                        theme::MUTED
                    },
                    hint: "Enter edit · shown in Alt+u Usage".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Extra args".into(),
                    value: if h.extra_args.is_empty() {
                        "(none)".into()
                    } else {
                        config::join_shell_words(&h.extra_args)
                    },
                    value_color: if h.extra_args.is_empty() {
                        theme::MUTED
                    } else {
                        theme::TEXT
                    },
                    hint: "Enter edit · shell-quoted CLI flags".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Claude-like".into(),
                    value: if claude_eff {
                        "Yes".into()
                    } else {
                        "No".into()
                    },
                    value_color: if claude_eff {
                        theme::MINT
                    } else {
                        theme::QUIET
                    },
                    hint: "Space/←→ · shares Claude resume/handoff".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Worktree support".into(),
                    value: if wt_eff { "Yes".into() } else { "No".into() },
                    value_color: if wt_eff { theme::MINT } else { theme::QUIET },
                    hint: "Space/←→ · allows --worktree in Alt+n".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Native BiDi".into(),
                    value: if bidi_eff { "Yes".into() } else { "No".into() },
                    value_color: if bidi_eff { theme::MINT } else { theme::QUIET },
                    hint: "Space/←→ · skip container RTL reorder".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Exclusive slot".into(),
                    value: slot_val.into(),
                    value_color: if slot_val == "gpu" {
                        theme::AMBER
                    } else {
                        theme::QUIET
                    },
                    hint: "←/→ · none / gpu (1 live stream lock)".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Health URL".into(),
                    value: h.health_url.clone().unwrap_or_else(|| "(none)".into()),
                    value_color: if h.health_url.is_some() {
                        theme::BLUE
                    } else {
                        theme::MUTED
                    },
                    hint: health_hint,
                    swatch: None,
                },
            ]
        }
        SettingsTab::Projects => f
            .projects
            .iter()
            .map(|(name, dir)| {
                let color_name = f
                    .cfg
                    .project_colors
                    .get(name)
                    .map(String::as_str)
                    .unwrap_or("auto");
                let swatch = theme::project_color(name);
                SettingRow {
                    label: name.clone(),
                    value: color_name.into(),
                    value_color: swatch,
                    hint: dir.clone(),
                    swatch: Some(swatch),
                }
            })
            .collect(),
        SettingsTab::Voice => {
            let v = &f.cfg.voice;
            let prov = v.effective_provider();
            let prov_label = match prov {
                "gemini" => "Gemini API (direct)",
                "whisper-local" => "Local Whisper (OpenAI API)",
                _ => "OpenRouter",
            };
            let (cred_label, cred_value, cred_color, cred_hint) = if prov == "whisper-local" {
                (
                    "Endpoint URL",
                    v.effective_whisper_url(),
                    theme::MINT,
                    "Enter to customize URL (blank = $WHISPER_URL or 127.0.0.1:2023)",
                )
            } else {
                let key_display = match v.resolved_api_key() {
                    Some((k, "config")) => {
                        let prefix: String = k.chars().take(6).collect();
                        format!("{prefix}••• (config)")
                    }
                    Some((_, src)) => format!("active ({src})"),
                    None => "not set".to_string(),
                };
                let key_color = if v.resolved_api_key().is_some() {
                    theme::MINT
                } else {
                    theme::CORAL
                };
                (
                    "API key",
                    key_display,
                    key_color,
                    "Enter to store in config.json (leave blank to use env var)",
                )
            };
            let lang = v.effective_language();
            let lang_label = match lang.as_str() {
                "auto" => "auto (Arabic + English)".to_string(),
                other => other.to_string(),
            };
            let vocab = v
                .vocabulary
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("(none)");
            vec![
                SettingRow {
                    label: "Voice notes".into(),
                    value: if v.enabled { "On" } else { "Off" }.into(),
                    value_color: if v.enabled { theme::MINT } else { theme::MUTED },
                    hint: format!(
                        "F6 records · save samples: {} · auto vocabulary: {}",
                        v.enabled_option("save_samples"),
                        v.enabled_option("auto_vocab")
                    ),
                    swatch: None,
                },
                SettingRow {
                    label: "Provider".into(),
                    value: prov_label.into(),
                    value_color: theme::BLUE,
                    hint: "←→ cycle OpenRouter / Gemini / Local Whisper (clears saved API key)"
                        .into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Model".into(),
                    value: v.effective_model(),
                    value_color: theme::AMBER,
                    hint: "←→ cycle presets · Enter custom model".into(),
                    swatch: None,
                },
                SettingRow {
                    label: cred_label.into(),
                    value: cred_value,
                    value_color: cred_color,
                    hint: cred_hint.into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Language hint".into(),
                    value: lang_label,
                    value_color: theme::TEXT,
                    hint: "←→ cycle auto / en / ar-EG · Enter custom".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Vocabulary hints".into(),
                    value: vocab.to_string(),
                    value_color: theme::TEXT,
                    hint: "Comma-separated spelling hints (project/tool names)".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Input device".into(),
                    value: v
                        .input_device
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("auto")
                        .to_string(),
                    value_color: theme::BLUE,
                    hint: if f.voice_devices.is_empty() {
                        "Enter device name (or auto)".into()
                    } else {
                        format!(
                            "←→ cycle {} detected mics · Enter custom",
                            f.voice_devices.len()
                        )
                    },
                    swatch: None,
                },
                SettingRow {
                    label: "Auto-send".into(),
                    value: if v.auto_send { "On" } else { "Off" }.into(),
                    value_color: if v.auto_send {
                        theme::AMBER
                    } else {
                        theme::QUIET
                    },
                    hint: "Off = paste into prompt for review (recommended)".into(),
                    swatch: None,
                },
                SettingRow {
                    label: "Max duration".into(),
                    value: format!("{}s", v.effective_max_seconds()),
                    value_color: theme::TEXT,
                    hint: "Auto-stop safety cap (60s / 120s / 180s / 300s)".into(),
                    swatch: None,
                },
            ]
        }
    };

    // Reserve footer lines responsively:
    // - Compact/narrow screens (!is_wide) show a dedicated 1-line selected-row detail strip
    //   so project paths, live health status, and hints remain readable without 3-column cramming.
    // - Tab 4 Projects collapses its 3-line status block to 2 lines on very short heights.
    let show_detail_strip = !is_wide && inner.height >= 10 && !rows.is_empty();
    let compact_projects_status = inner.height < 14;
    let extra_footer = if f.tab == SettingsTab::Projects {
        if compact_projects_status { 2 } else { 3 }
    } else {
        0
    };
    let footer_h = 2 + usize::from(show_detail_strip) + extra_footer;
    let body_budget = (inner.height as usize).saturating_sub(2 + footer_h).max(2);

    // Compute visible scroll window around `f.row` and persist scroll smoothly via Cell.
    let total_rows = rows.len();
    let cur_row = f.row.min(total_rows.saturating_sub(1));
    let take_n = body_budget
        .saturating_sub(usize::from(f.adding_harness.is_some()))
        .max(1);
    let prev_scroll = f.scroll.get();
    let scroll = if total_rows <= take_n {
        0
    } else if cur_row >= prev_scroll + take_n {
        cur_row + 1 - take_n
    } else if cur_row < prev_scroll {
        cur_row
    } else {
        prev_scroll.min(total_rows.saturating_sub(take_n))
    };
    f.scroll.set(scroll);

    // Top divider with subtle scroll indicator when rows overflow vertically
    let top_divider = if total_rows > take_n {
        let up = if scroll > 0 { "▲" } else { "─" };
        let dn = if scroll + take_n < total_rows {
            "▼"
        } else {
            "─"
        };
        let badge = format!(
            " {}/{}{} ",
            cur_row + 1,
            total_rows,
            if up == "▲" || dn == "▼" {
                format!(" {up}{dn}")
            } else {
                String::new()
            }
        );
        let badge_w = badge.chars().count();
        let dash_w = w.saturating_sub(badge_w);
        Line::from(vec![
            Span::styled("─".repeat(dash_w), Style::default().fg(theme::LINE)),
            Span::styled(badge, Style::default().fg(theme::MUTED)),
        ])
    } else {
        Line::from(Span::styled(
            "─".repeat(w),
            Style::default().fg(theme::LINE),
        ))
    };

    let mut lines: Vec<Line<'static>> = vec![Line::from(tab_spans), top_divider];

    // Inline "Add custom harness" prompt banner if active on Tab 3
    if let Some(ref draft) = f.adding_harness {
        lines.push(Line::from(vec![
            Span::styled(
                if is_narrow {
                    " + Harness: "
                } else {
                    " + New harness name: "
                },
                Style::default()
                    .fg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {draft}█ "),
                Style::default()
                    .fg(theme::TEXT)
                    .bg(theme::RAISED)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    }

    if rows.is_empty() && f.tab == SettingsTab::Projects {
        lines.push(Line::from(Span::styled(
            "  No projects registered yet — press [a] to add one.",
            Style::default().fg(theme::MUTED),
        )));
    } else {
        let label_w = if is_narrow {
            (w * 2 / 5).clamp(11, 15)
        } else if is_wide {
            19usize
        } else {
            17usize
        };
        let row_base_y = inner
            .y
            .saturating_add(2)
            .saturating_add(u16::from(f.adding_harness.is_some()));
        for (vis_idx, (idx, r)) in rows
            .iter()
            .enumerate()
            .skip(scroll)
            .take(take_n)
            .enumerate()
        {
            let row_y = row_base_y.saturating_add(vis_idx as u16);
            if row_y < inner.y.saturating_add(inner.height) {
                hits.push(HitRegion {
                    rect: Rect::new(inner.x, row_y, inner.width, 1),
                    target: ClickTarget::SettingsRow(idx),
                });
            }
            let sel = idx == cur_row && f.adding_harness.is_none();
            let bg = if sel { theme::WARM_BG } else { theme::CARD };
            let prefix = if sel { " ▸ " } else { "   " };
            let prefix_style = Style::default().fg(if sel { theme::AMBER } else { theme::MUTED });
            let lbl_text = fit_head(&r.label, label_w);
            let lbl_style = if sel {
                Style::default()
                    .fg(theme::AMBER)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::QUIET)
            };

            let is_editing_row = sel && f.editing.is_some();
            let val_budget = if is_editing_row {
                w.saturating_sub(3 + label_w + 3).max(8)
            } else if is_wide {
                if f.tab == SettingsTab::Projects {
                    12
                } else {
                    34
                }
            } else {
                w.saturating_sub(3 + label_w + 3 + usize::from(r.swatch.is_some()) * 2)
                    .max(8)
            };

            let mut spans: Vec<Span<'static>> = vec![
                Span::styled(prefix, prefix_style),
                Span::styled(format!("{:<width$} ", lbl_text, width = label_w), lbl_style),
            ];

            if let Some(sw) = r.swatch {
                spans.push(Span::styled("● ", Style::default().fg(sw)));
            }

            if let Some(ref edit_buf) = f.editing
                && sel
            {
                let shown = fit_tail(edit_buf, val_budget.saturating_sub(2));
                spans.push(Span::styled(
                    format!(" {shown}█ "),
                    Style::default()
                        .fg(theme::TEXT)
                        .bg(theme::RAISED)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                let shown_val = fit_head(&r.value, val_budget);
                let val_style = if sel {
                    Style::default()
                        .fg(r.value_color)
                        .bg(theme::RAISED)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(r.value_color)
                };
                spans.push(Span::styled(format!(" {shown_val} "), val_style));

                if is_wide && !r.hint.is_empty() {
                    let used = 3
                        + label_w
                        + 1
                        + usize::from(r.swatch.is_some()) * 2
                        + shown_val.chars().count()
                        + 2;
                    let avail = w.saturating_sub(used + 2);
                    if avail >= 8 {
                        let hint_txt = if f.tab == SettingsTab::Projects {
                            fit_tail(&r.hint, avail)
                        } else {
                            fit_head(&r.hint, avail)
                        };
                        let hint_color = if r.hint.starts_with("● online") {
                            theme::MINT
                        } else if r.hint.starts_with("○ offline") {
                            theme::CORAL
                        } else {
                            theme::MUTED
                        };
                        spans.push(Span::styled(
                            format!("  {hint_txt}"),
                            Style::default().fg(hint_color),
                        ));
                    }
                }
            }

            lines.push(Line::from(spans).style(Style::default().bg(bg)));
        }
    }

    // Pad body so footer stays cleanly anchored at bottom.
    let target_body_end = 2 + body_budget;
    while lines.len() < target_body_end {
        lines.push(Line::from(""));
    }

    // Dedicated selected-row detail strip on compact & narrow terminals so hints/paths/health stay readable.
    if show_detail_strip {
        if let Some(cur) = rows.get(cur_row)
            && !cur.hint.is_empty()
        {
            let avail = w.saturating_sub(4).max(8);
            let txt = if f.tab == SettingsTab::Projects {
                fit_tail(&cur.hint, avail)
            } else {
                fit_head(&cur.hint, avail)
            };
            let color = if cur.hint.starts_with("● online") {
                theme::MINT
            } else if cur.hint.starts_with("○ offline") {
                theme::CORAL
            } else {
                theme::QUIET
            };
            lines.push(Line::from(vec![
                Span::styled(" ↳ ", Style::default().fg(theme::AMBER)),
                Span::styled(txt, Style::default().fg(color)),
            ]));
        } else {
            lines.push(Line::from(""));
        }
    }

    // Optional Connection & Config Status section on Tab 4 (Projects & Status)
    if f.tab == SettingsTab::Projects {
        lines.push(Line::from(Span::styled(
            "─".repeat(w),
            Style::default().fg(theme::LINE),
        )));
        let conn_lbl = if state.fleet.desk_connected {
            ("● Phoenix SSE", theme::MINT)
        } else {
            ("○ Standalone", theme::QUIET)
        };
        if compact_projects_status {
            lines.push(Line::from(vec![
                Span::styled(
                    format!(
                        " {}",
                        if state.fleet.desk_connected {
                            "● SSE"
                        } else {
                            "○ local"
                        }
                    ),
                    Style::default().fg(conn_lbl.1).add_modifier(Modifier::BOLD),
                ),
                Span::styled(" · ", Style::default().fg(theme::MUTED)),
                Span::styled("[o] config.json", Style::default().fg(theme::AMBER)),
            ]));
        } else {
            let cfg_path = config::config_file()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "~/.config/desk/config.json".into());
            let path_budget = w.saturating_sub(24).max(12);
            let explicit_url = crate::desk_api::explicit_desk_url();
            let mut sync_spans = vec![
                Span::styled(" Mode: ", Style::default().fg(theme::MUTED)),
                Span::styled(
                    conn_lbl.0,
                    Style::default().fg(conn_lbl.1).add_modifier(Modifier::BOLD),
                ),
            ];
            if state.fleet.desk_connected || explicit_url.is_some() {
                sync_spans.push(Span::styled(
                    format!("  {}", fit_tail(&crate::desk_api::desk_url(), path_budget)),
                    Style::default().fg(theme::QUIET),
                ));
            } else {
                sync_spans.push(Span::styled(
                    "  (local tmux)",
                    Style::default().fg(theme::MUTED),
                ));
            }
            lines.push(Line::from(sync_spans));
            lines.push(Line::from(vec![
                Span::styled(" Config: ", Style::default().fg(theme::MUTED)),
                Span::styled(
                    fit_tail(&cfg_path, w.saturating_sub(22).max(12)),
                    Style::default().fg(theme::BLUE),
                ),
                Span::styled(
                    if is_narrow { " [o]" } else { "  [o] open" },
                    Style::default().fg(theme::AMBER),
                ),
            ]));
        }
    }

    // Bottom divider + status / key hint line
    lines.push(Line::from(Span::styled(
        "─".repeat(w),
        Style::default().fg(theme::LINE),
    )));

    let footer_line = if f.editing.is_some() || f.adding_harness.is_some() {
        Line::from(Span::styled(
            " Enter: save · Esc: cancel edit",
            Style::default().fg(theme::AMBER),
        ))
    } else if let Some(ref h) = f.confirm_delete_harness {
        Line::from(Span::styled(
            fit_head(
                &format!(" ⚠ Press [d] again to remove harness '{h}', or any other key."),
                w,
            ),
            Style::default()
                .fg(theme::CORAL)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some(ref p) = f.confirm_delete_project {
        Line::from(Span::styled(
            fit_head(
                &format!(" ⚠ Press [d] again to unregister '{p}' (files untouched)."),
                w,
            ),
            Style::default()
                .fg(theme::CORAL)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some((ref msg, is_err)) = f.status_msg {
        Line::from(Span::styled(
            format!(" {}", fit_head(msg, w.saturating_sub(2))),
            Style::default().fg(if is_err { theme::CORAL } else { theme::MINT }),
        ))
    } else {
        let scroll_hint = if total_rows > body_budget {
            " · scroll ↑↓"
        } else {
            ""
        };
        let hint = match f.tab {
            SettingsTab::General if is_narrow => "1-4 tab · ↑↓ · ←→ · Enter edit · t test",
            SettingsTab::General => {
                "1-4/Tab: section · ↑↓ move · ←→/Space change · Enter edit · t/T test chime"
            }
            SettingsTab::Interface if is_narrow => "1-4 tab · ↑↓ · ←→ · Enter edit",
            SettingsTab::Interface => {
                "1-4/Tab: section · ↑↓ move · ←→/Space change · Enter edit · Esc close"
            }
            SettingsTab::Harnesses if is_narrow => "1-4 tab · ↑↓ · ←→ · a add · d del",
            SettingsTab::Harnesses => {
                "1-4/Tab: section · ↑↓ move · ←→/Space change · Enter edit · a add · d del"
            }
            SettingsTab::Projects if is_narrow => "←→ color · J/K order · Enter dir · d del",
            SettingsTab::Projects => {
                "←→ color · J/K or Shift+↑↓ reorder · Enter dir · a add · d remove · o cfg"
            }
            SettingsTab::Voice if is_narrow => "1-5 tab · ↑↓ · ←→ · Enter edit",
            SettingsTab::Voice => {
                "1-5/Tab: section · ↑↓ move · ←→/Space change · Enter edit · F6 record"
            }
        };
        Line::from(Span::styled(
            format!(
                " {}",
                fit_head(&format!("{hint}{scroll_hint}"), w.saturating_sub(2))
            ),
            Style::default().fg(theme::MUTED),
        ))
    };
    lines.push(footer_line);

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_help(frame: &mut Frame, area: Rect) {
    let rect = centered(area, 92, 35);
    frame.render_widget(Clear, rect);
    let block = modal_block("Desk Shortcuts (Leader: Ctrl+Space / Alt+Space · Esc or ? to close)");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let rows = [
        ("Navigation & Views", ""),
        ("Alt+p", "Command Palette (fuzzy streams + all actions)"),
        (
            "Alt+w / Ctrl+Space w",
            "Mission Control Wall (simultaneous live terminal grid)",
        ),
        ("Alt+j / Alt+k", "Next / previous stream"),
        (
            "Alt+1..99 / Ctrl+Space 1..99",
            "Jump to stream #1..#99 (hold Alt & tap two digits, or Ctrl+Space + digits)",
        ),
        (
            "r / A (in Rail/Wall)",
            "Restore stopped stream in background / Restore all stopped streams",
        ),
        (
            "Alt+a / Ctrl+Space a",
            "Next stream needing you (shell request → question → finished)",
        ),
        (
            "Alt+b / Ctrl+Space s",
            "Focus Fleet Rail (↑↓ skim, J/K or Shift+↑↓ reorder project, x remove)",
        ),
        (
            "Alt+\\ / Alt+-",
            "Split 2–3 live harnesses side-by-side / top-bottom",
        ),
        (
            "Alt+h / Alt+l / Alt+q",
            "Move focus between splits / close active split slot",
        ),
        (
            "Alt+z / Ctrl+Space z",
            "Zen Zoom full-screen on active harness",
        ),
        ("Mouse, Links & Layout", ""),
        (
            "Click / Ctrl+Click",
            "Open any URL or file path (relative/abs/.md) in your browser",
        ),
        (
            "Drag borders / Alt+[ ] ( ) { }",
            "Resize Left/Right sidebars (or ← → / , . in sidebar; Alt+0 reset)",
        ),
        (
            "Drag / 2x / 3x click",
            "Select & auto-copy text inside any pane (logical UTF-8)",
        ),
        ("Drawers & Fleet Ops", ""),
        (
            "Alt+i / Alt+d",
            "Toggle Right Inspector / Live Git Status & Unified Diff",
        ),
        (
            "Alt+u / Ctrl+Space u",
            "Harness Consumption & Limits (Claude, Gemini, Codex, local)",
        ),
        (
            "Alt+, / Ctrl+Space ,",
            "Settings (default harness, sound, BiDi, file opener, colors)",
        ),
        (
            "Alt+t / Ctrl+Space t",
            "Toggle per-stream Companion Shell (Alt+y paste, Alt+e send output)",
        ),
        (
            "Alt+c / Ctrl+Space c",
            "Clear prompt safely (multiline-aware; never exits empty agent)",
        ),
        (
            "Alt+n / Alt+N",
            "New stream (d: default, </> reorder agents) / New project (Ctrl+Space P)",
        ),
        (
            "Alt+o / Ctrl+Space o",
            "Resume past chat (Claude, agy, Codex, Gemini, Pi) into a Desk stream",
        ),
        (
            "Alt+r / F2 / Ctrl+Space $",
            "Rename current stream live (zero agent restart)",
        ),
        (
            "F5 / Ctrl+Space r",
            "Reload current harness in-place on saved conversation",
        ),
        (
            "Alt+x / Ctrl+Space X",
            "Close modal (Park / Remove / End / Move)",
        ),
        (
            "Alt+s",
            "Switch harness (claude ↔ codex ↔ agy ↔ opencode ↔ gemini ↔ pi ↔ local)",
        ),
        (
            "Alt+f",
            "Fork stream into a new sibling stream (same or another harness)",
        ),
        (
            "Alt+g / Ctrl+Space b",
            "Broadcast directive (stream, project, or all)",
        ),
        (
            "Alt+G / Ctrl+Space q",
            "Directives queue (inspect, open stream, or cancel pending)",
        ),
        (
            "Alt+Enter / Alt+Shift+Q",
            "Raw tmux escape hatch / Quit container (streams stay alive)",
        ),
        (
            "Reserved for agents",
            "Alt+m (agy), Ctrl+C/D/B/R/O, Shift+Enter, Shift+Tab, Esc",
        ),
    ];

    let lines: Vec<Line<'static>> = rows
        .iter()
        .map(|(k, v)| {
            if v.is_empty() {
                Line::from(Span::styled(
                    format!(" {k}"),
                    Style::default()
                        .fg(theme::AMBER)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(vec![
                    Span::styled(format!(" {:<26}", k), Style::default().fg(theme::MINT)),
                    Span::styled((*v).to_string(), Style::default().fg(theme::TEXT)),
                ])
            }
        })
        .collect();

    frame.render_widget(Paragraph::new(lines).alignment(Alignment::Left), inner);
}
