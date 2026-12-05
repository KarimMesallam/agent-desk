use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};

use crate::config;
use crate::modals::{
    ClosePrompt, DirectiveForm, ModalState, MoveTabForm, NewProjectForm, NewStreamForm,
    PaletteState, RenameForm, ResumeChatForm, SwitchForm,
};
use crate::model::{
    AppState, format_context_len, format_reset_countdown, short_model_name,
};
use crate::theme;

pub fn render(frame: &mut Frame, state: &AppState) {
    let Some(modal) = &state.modal else {
        return;
    };
    let area = frame.area();
    match modal {
        ModalState::NewStream(f) => render_new_stream(frame, area, state, f),
        ModalState::NewProject(f) => render_new_project(frame, area, state, f),
        ModalState::ResumeChat(f) => render_resume_chat(frame, area, state, f),
        ModalState::Rename(f) => render_rename(frame, area, f),
        ModalState::Close(c) => render_close(frame, area, c),
        ModalState::MoveTab(f) => render_move_tab(frame, area, f),
        ModalState::SwitchHarness(f) => render_switch(frame, area, state, f),
        ModalState::Directive(f) => render_directive(frame, area, state, f),
        ModalState::Usage => render_usage(frame, area, state),
        ModalState::Palette(p) => render_palette(frame, area, state, p),
        ModalState::Help => render_help(frame, area),
    }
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
        spans.push(Span::styled(format!("  {hint}"), Style::default().fg(theme::MUTED)));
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
        return if is_gpu { "GPU free".into() } else { "online".into() };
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
    let block = modal_block("New Stream (Tab/↑↓: field · ←→/Space: pick · Enter: start · Esc: cancel)");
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

    let mut lines = vec![
        Line::from(""),
        field_line("Project", proj.to_string(), f.field == 0, "←/→ cycle · Alt+N new project"),
        field_line("Name", f.name.clone(), f.field == 1, "lowercase, digits, .- _"),
        field_line(
            "Agent",
            f.selected_agent().to_string(),
            f.field == 2,
            agent_status_hint(state, f.selected_agent(), None).as_str(),
        ),
        field_line(
            "Worktree",
            if !config::harness_supports_worktree(f.selected_agent()) {
                "[ ] project folder (worktree: claude-like harnesses only)".to_string()
            } else if f.worktree {
                "[x] isolated git worktree".to_string()
            } else {
                "[ ] project folder".to_string()
            },
            f.field == 3,
            if config::harness_supports_worktree(f.selected_agent()) {
                "Space toggle"
            } else {
                ""
            },
        ),
        field_line("Brief", f.prompt.clone(), f.field == 4, "(optional first prompt)"),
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
            Style::default().fg(theme::CORAL).add_modifier(Modifier::BOLD),
        )));
    }

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_new_project(frame: &mut Frame, area: Rect, state: &AppState, f: &NewProjectForm) {
    let rect = centered(area, 78, 15);
    frame.render_widget(Clear, rect);
    let block = modal_block("New Project (Tab/↑↓: field · Space: toggle · Enter: register · Esc: cancel)");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let existing = state
        .fleet
        .projects
        .iter()
        .find(|p| p.name == f.name);
    let expanded = f.expanded_dir();
    let dir_hint = if expanded.is_empty() {
        "e.g. ~/my-project (supports ~)"
    } else if f.dir_exists() {
        "✓ folder exists"
    } else if f.create_dir {
        "+ will create folder (mkdir -p)"
    } else {
        "⚠ missing — Space on Create dir"
    };

    let mut lines = vec![
        Line::from(""),
        field_line("Name", f.name.clone(), f.field == 0, "lowercase, digits, .- _"),
        field_line("Folder", f.dir.clone(), f.field == 1, dir_hint),
        field_line(
            "Create dir",
            if f.create_dir {
                "[x] create folder if missing (mkdir -p)".to_string()
            } else {
                "[ ] use existing folder".to_string()
            },
            f.field == 2,
            "Space toggle",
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
            format!(" ℹ Project '{}' already points to {} — Enter updates its folder.", proj.name, proj.dir),
            Style::default().fg(theme::AMBER),
        )));
    }
    if let Some(err) = &f.error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" ✕ {err}"),
            Style::default().fg(theme::CORAL).add_modifier(Modifier::BOLD),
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
    format!("{}{}", "█".repeat(filled), "░".repeat(width.saturating_sub(filled)))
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

fn render_usage(frame: &mut Frame, area: Rect, state: &AppState) {
    let rect = centered(area, 106, 26);
    frame.render_widget(Clear, rect);
    let src_tag = state
        .fleet
        .usage
        .source
        .as_deref()
        .map(|s| format!(" [{s}]"))
        .unwrap_or_else(|| if state.fleet.desk_connected { " [live]".into() } else { String::new() });
    let title = format!("Harness Consumption & Limits{src_tag}  (r: live refresh · s: switch · Esc: close)");
    let block = modal_block(&title);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(format!(" {:<16}", "HARNESS"), Style::default().fg(theme::QUIET).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" {:<11}", "WINDOW"), Style::default().fg(theme::QUIET).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" {:>5}", "USED"), Style::default().fg(theme::QUIET).add_modifier(Modifier::BOLD)),
        Span::styled(format!("  {:<12}", "METER"), Style::default().fg(theme::QUIET).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" {:<12}", "RESETS"), Style::default().fg(theme::QUIET).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" {:<24}", "PACE / STATUS"), Style::default().fg(theme::QUIET).add_modifier(Modifier::BOLD)),
        Span::styled(" STREAMS", Style::default().fg(theme::QUIET).add_modifier(Modifier::BOLD)),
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
            if plan.windows.is_empty() {
                lines.push(Line::from(vec![
                    Span::styled(format!(" {:<16}", plan.name), Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)),
                    Span::styled(format!(" {:<11}", "—"), Style::default().fg(theme::MUTED)),
                    Span::styled(format!(" {:>5}", "—"), Style::default().fg(theme::MUTED)),
                    Span::styled(format!("  {:<12}", usage_bar(None, 10)), Style::default().fg(theme::MUTED)),
                    Span::styled(format!(" {:<12}", "no reading"), Style::default().fg(theme::MUTED)),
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
                let status_txt = w
                    .detail
                    .as_deref()
                    .or(pace_word)
                    .unwrap_or("—");
                let status_short: String = status_txt.chars().take(24).collect();
                let name_col = if idx == 0 {
                    plan.name.clone()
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
                        format!(" {:<16}", name_col),
                        Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!(" {:<11}", w.name), Style::default().fg(theme::QUIET)),
                    Span::styled(
                        format!(" {pct_txt}"),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("  {:<12}", usage_bar(effective_used, 10)), Style::default().fg(color)),
                    Span::styled(format!(" {:<12}", resets_txt), Style::default().fg(theme::TEXT)),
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
        if h.exclusive_slot.as_deref() == Some("gpu")
            && !gpu_rows.iter().any(|(id, _)| id == &h.id)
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
            let status = health
                .and_then(|h| h.model.clone())
                .unwrap_or_else(|| {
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
        let label_short: String = label.chars().take(16).collect();
        let status_short: String = gpu_status.chars().take(24).collect();
        lines.push(Line::from(vec![
            Span::styled(format!(" {:<16}", label_short), Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)),
            Span::styled(format!(" {:<11}", "local GPU"), Style::default().fg(theme::QUIET)),
            Span::styled(format!(" {:>5}", "—"), Style::default().fg(theme::MUTED)),
            Span::styled(format!("  {:<12}", gpu_bar_short), Style::default().fg(gpu_color)),
            Span::styled(
                format!(" {:<12}", gpu_resets),
                Style::default().fg(if gpu_resets == "—" { theme::MUTED } else { theme::TEXT }),
            ),
            Span::styled(format!(" {:<24}", status_short), Style::default().fg(gpu_color)),
            Span::styled(format!(" {}", stream_summary(agent_id)), Style::default().fg(theme::QUIET)),
        ]));
    }
    for h in &state.fleet.usage.harnesses {
        if h.plan_id.is_some()
            || h.exclusive_slot.as_deref() == Some("gpu")
            || h.id == "opencode"
            || gpu_rows.iter().any(|(id, _)| id == &h.id)
        {
            continue;
        }
        let (window, meter, color, resets, status) = match &h.health {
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
        let label_short: String = h.name.chars().take(16).collect();
        let status_short: String = status.chars().take(24).collect();
        lines.push(Line::from(vec![
            Span::styled(format!(" {:<16}", label_short), Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)),
            Span::styled(format!(" {:<11}", window), Style::default().fg(theme::QUIET)),
            Span::styled(format!(" {:>5}", "—"), Style::default().fg(theme::MUTED)),
            Span::styled(format!("  {:<12}", meter), Style::default().fg(color)),
            Span::styled(
                format!(" {:<12}", resets),
                Style::default().fg(if resets == "—" { theme::MUTED } else { theme::TEXT }),
            ),
            Span::styled(format!(" {:<24}", status_short), Style::default().fg(color)),
            Span::styled(format!(" {}", stream_summary(&h.id)), Style::default().fg(theme::QUIET)),
        ]));
    }
    lines.push(Line::from(vec![
        Span::styled(format!(" {:<16}", "OpenCode"), Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" {:<11}", "—"), Style::default().fg(theme::MUTED)),
        Span::styled(format!(" {:>5}", "—"), Style::default().fg(theme::MUTED)),
        Span::styled(format!("  {:<12}", usage_bar(None, 10)), Style::default().fg(theme::MUTED)),
        Span::styled(format!(" {:<12}", "—"), Style::default().fg(theme::MUTED)),
        Span::styled(format!(" {:<24}", "no plan meter"), Style::default().fg(theme::MUTED)),
        Span::styled(format!(" {}", stream_summary("opencode")), Style::default().fg(theme::QUIET)),
    ]));

    if !state.fleet.usage.alerts.is_empty() {
        lines.push(Line::from(""));
        for alert in &state.fleet.usage.alerts {
            lines.push(Line::from(Span::styled(
                format!(" ⚠ {}", alert.text),
                Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD),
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
            Span::styled(" New name: ", Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD)),
            Span::styled(format!("{}/", f.project), Style::default().fg(theme::project_color(&f.project))),
            Span::styled(
                format!("{}█", f.new_name),
                Style::default().fg(theme::TEXT).bg(theme::RAISED).add_modifier(Modifier::BOLD),
            ),
        ]),
    ];
    if let Some(err) = &f.error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(format!(" ✕ {err}"), Style::default().fg(theme::CORAL))));
    } else {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            " Enter: rename live · Esc: cancel",
            Style::default().fg(theme::MUTED),
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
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
                Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("  [{}]", c.state_label), Style::default().fg(theme::QUIET)),
        ]),
    ];

    if c.is_busy {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" ⚠ Agent is currently {}! Closing stops its active turn.", c.state_label),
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
                Span::styled("  [p] ", Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD)),
                Span::styled("Park — stop agent, keep in Desk to restore later", Style::default().fg(theme::TEXT)),
            ]));
            lines.push(Line::from(vec![
                Span::styled("  [d] ", Style::default().fg(theme::CORAL).add_modifier(Modifier::BOLD)),
                Span::styled("Remove from Desk — stop & forget (conversation + files stay)", Style::default().fg(theme::TEXT)),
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
                        .fg(if c.gpu_conflict.is_some() { theme::AMBER } else { theme::MINT })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(restore_desc, Style::default().fg(theme::TEXT)),
            ]));
            lines.push(Line::from(vec![
                Span::styled("  [d] ", Style::default().fg(theme::CORAL).add_modifier(Modifier::BOLD)),
                Span::styled("Remove from Desk — forget parked stream (files stay)", Style::default().fg(theme::TEXT)),
            ]));
        }
    } else {
        lines.push(Line::from(vec![
            Span::styled("  [m] ", Style::default().fg(theme::MINT).add_modifier(Modifier::BOLD)),
            Span::styled("Move into Desk — adopt into a managed Desk stream", Style::default().fg(theme::TEXT)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  [e] ", Style::default().fg(theme::CORAL).add_modifier(Modifier::BOLD)),
            Span::styled(
                format!("End outside session ({}) — conversation stays on disk", c.heading),
                Style::default().fg(theme::TEXT),
            ),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled("  [Esc] Cancel", Style::default().fg(theme::MUTED))));

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_move_tab(frame: &mut Frame, area: Rect, f: &MoveTabForm) {
    let rect = centered(area, 66, 11);
    frame.render_widget(Clear, rect);
    let block = modal_block("Move Outside Tab into Desk");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let lines = vec![
        Line::from(""),
        Line::from(Span::styled(format!(" Session: {}", f.heading), Style::default().fg(theme::QUIET))),
        Line::from(""),
        field_line("Project", f.selected_project().to_string(), f.field == 0, "←/→ cycle"),
        field_line("Name", f.name.clone(), f.field == 1, "(blank: derive from title)"),
        Line::from(""),
        Line::from(Span::styled(" Enter: move · Esc: cancel", Style::default().fg(theme::MUTED))),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_switch(frame: &mut Frame, area: Rect, state: &AppState, f: &SwitchForm) {
    let rect = centered(area, 80, 15);
    frame.render_widget(Clear, rect);
    let block = modal_block("Switch Harness (direct if empty, else writes handoff)");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let target_hint = agent_status_hint(state, f.selected_target(), Some(&f.stream_id));
    let mut lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!(" Stream: {}  (currently {})", f.stream_id, f.from_agent),
            Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        field_line("Target", f.selected_target().to_string(), f.field == 0, &target_hint),
        field_line("Note", f.note.clone(), f.field == 1, "(optional note in handoff)"),
        field_line(
            "Interrupt",
            if f.now { "[x] interrupt if mid-turn (--now)" } else { "[ ] wait for idle" }.into(),
            f.field == 2,
            "Space",
        ),
        field_line(
            "Mode",
            if f.wait_only { "[x] read handoff only then park (--wait)" } else { "[ ] carry on with work (--carry-on)" }.into(),
            f.field == 3,
            "Space",
        ),
    ];
    if let Some(holder) = &f.park_holder_confirm {
        lines.push(Line::from(""));
        lines.push(park_confirm_line(state, holder, "switch"));
    } else if let Some(err) = &f.error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" ✕ {err}"),
            Style::default().fg(theme::CORAL).add_modifier(Modifier::BOLD),
        )));
    } else {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            " Enter: switch harness · Esc: cancel",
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
            if f.immediate { "Interrupt now" } else { "At next pause (Stop hook)" }.into(),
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
            Span::styled(" > ", Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD)),
            Span::styled(p.query.clone(), Style::default().fg(theme::TEXT)),
            Span::styled("█", Style::default().fg(theme::AMBER)),
        ]),
        Line::from(Span::styled("─".repeat(inner.width as usize), Style::default().fg(theme::LINE))),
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
                Span::styled(left, Style::default().fg(fg).add_modifier(if sel { Modifier::BOLD } else { Modifier::empty() })),
                Span::raw(" ".repeat(pad)),
                Span::styled(right, Style::default().fg(theme::QUIET)),
            ])
            .style(Style::default().bg(bg)),
        );
    }
    if items.is_empty() {
        lines.push(Line::from(Span::styled("  No matching streams or commands.", Style::default().fg(theme::MUTED))));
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
                .fg(if f.field == 0 { theme::AMBER } else { theme::QUIET })
                .add_modifier(if f.field == 0 { Modifier::BOLD } else { Modifier::empty() }),
        ),
        Span::styled(
            format!(" {proj_filter} "),
            Style::default()
                .fg(proj_color)
                .bg(theme::RAISED)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {proj_hint}   "), Style::default().fg(theme::MUTED)),
        Span::styled("Filter: ", Style::default().fg(theme::QUIET)),
        Span::styled(
            format!("{}{cursor_q}", f.query),
            Style::default().fg(theme::TEXT).add_modifier(if f.field == 0 {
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
            let badge_w = 5usize;
            let proj_w = 14usize;
            let age_str = format_rel_age(chat.updated_at);
            let live_tag = if chat.live { " ●live" } else { "" };
            let right = format!("{live_tag} {:>4} ", age_str);
            let prefix_w = 3 + badge_w + 1 + proj_w + 1;
            let title_w = w.saturating_sub(prefix_w + right.chars().count() + 1).max(12);
            let title_trim: String = if chat.title.chars().count() > title_w {
                format!(
                    "{}…",
                    chat.title.chars().take(title_w.saturating_sub(1)).collect::<String>()
                )
            } else {
                chat.title.clone()
            };
            let proj_trim: String = if chat.project.chars().count() > proj_w {
                format!(
                    "{}…",
                    chat.project.chars().take(proj_w.saturating_sub(1)).collect::<String>()
                )
            } else {
                chat.project.clone()
            };
            let agent_short = config::harness_tag(&chat.agent);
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
                    Span::styled(
                        format!("[{:<2}] ", agent_short.chars().take(2).collect::<String>()),
                        Style::default().fg(agent_col),
                    ),
                    Span::styled(format!("{:<width$} ", proj_trim, width = proj_w), Style::default().fg(pcol)),
                    Span::styled(
                        title_trim,
                        Style::default()
                            .fg(if sel { theme::TEXT } else { theme::QUIET })
                            .add_modifier(if sel { Modifier::BOLD } else { Modifier::empty() }),
                    ),
                    Span::raw(" ".repeat(pad)),
                    Span::styled(
                        live_tag.to_string(),
                        Style::default().fg(theme::MINT),
                    ),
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
    lines.push(field_line("Harness", agent.into(), f.field == 2, &agent_hint));

    if let Some(err) = &f.error {
        lines.push(Line::from(Span::styled(
            format!(" ✕ {err}"),
            Style::default().fg(theme::CORAL),
        )));
    } else if let Some(holder) = &f.park_holder_confirm {
        lines.push(Line::from(Span::styled(
            format!(" ⚠ Local GPU held by {holder}. Press Enter again to park it & resume, or Esc."),
            Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            " ↑↓ pick · ←/→ project/harness · Tab field · Enter resume into Desk · Esc cancel",
            Style::default().fg(theme::MUTED),
        )));
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_help(frame: &mut Frame, area: Rect) {
    let rect = centered(area, 88, 30);
    frame.render_widget(Clear, rect);
    let block = modal_block("Desk Harness Container — Shortcuts (Esc or ? to close)");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let rows = [
        ("Navigation & Views", ""),
        ("Alt+p", "Command Palette (fuzzy streams + all actions)"),
        ("Alt+w / Ctrl+Space w", "Mission Control Wall (simultaneous live terminal grid)"),
        ("Alt+j / Alt+k", "Next / previous stream"),
        ("Alt+1..9", "Jump directly to stream #1..#9"),
        ("Alt+a / Ctrl+Space a", "Next stream needing you (shell request → question → finished)"),
        ("Alt+b / Ctrl+Space s", "Focus Fleet Rail (↑↓ skim preview, Enter open, Esc back, P project)"),
        ("Alt+\\ / Alt+-", "Split 2–3 live harnesses side-by-side / top-bottom"),
        ("Alt+h / Alt+l / Alt+q", "Move focus between splits / close active split slot"),
        ("Alt+z / Ctrl+Space z", "Zen Zoom full-screen on active harness"),
        ("Mouse, Links & Layout", ""),
        ("Click / Ctrl+Click", "Open any URL or .md file across all harnesses in your browser"),
        ("Drag borders / Alt+[ ] { }", "Resize Left/Right sidebars (or < > in sidebar; Alt+0 reset)"),
        ("Drag / 2x / 3x click", "Select & auto-copy text inside any pane (logical UTF-8)"),
        ("Drawers & Fleet Ops", ""),
        ("Alt+i / Alt+d", "Toggle Right Inspector / Live Git Status & Unified Diff"),
        ("Alt+u / Ctrl+Space u", "Harness Consumption & Limits (Claude, Gemini, Codex, local)"),
        ("Alt+t / Ctrl+Space t", "Toggle per-stream Companion Shell (Alt+y pastes agent cmd)"),
        ("Alt+n / Alt+N", "New stream modal / New project modal (Ctrl+Space P)"),
        ("Alt+o / Ctrl+Space o", "Resume past chat (Claude, agy, Codex) into a Desk stream"),
        ("Alt+r / F2 / Ctrl+Space $", "Rename current stream live (zero agent restart)"),
        ("Alt+x / Ctrl+Space X", "Close modal (Park / Remove / End / Move)"),
        ("Alt+s", "Switch harness (claude ↔ codex ↔ agy ↔ local claude-like)"),
        ("Alt+g / Ctrl+Space b", "Broadcast directive (stream, project, or all)"),
        ("Alt+Enter / Alt+Shift+Q", "Raw tmux escape hatch / Quit container (streams stay alive)"),
        ("Reserved for agents", "Alt+m (agy), Ctrl+C/D/B/R/O, Shift+Enter, Shift+Tab, Esc"),
    ];

    let lines: Vec<Line<'static>> = rows
        .iter()
        .map(|(k, v)| {
            if v.is_empty() {
                Line::from(Span::styled(
                    format!(" {k}"),
                    Style::default().fg(theme::AMBER).add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(vec![
                    Span::styled(format!(" {:<26}", k), Style::default().fg(theme::MINT)),
                    Span::styled((*v).to_string(), Style::default().fg(theme::TEXT)),
                ])
            }
        })
        .collect();

    frame.render_widget(
        Paragraph::new(lines).alignment(Alignment::Left),
        inner,
    );
}
