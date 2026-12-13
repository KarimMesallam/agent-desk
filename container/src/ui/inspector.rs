use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};

use crate::model::{AppState, ClickTarget, FocusTarget, HitRegion, InspectorTab};
use crate::theme;

pub fn render(frame: &mut Frame, area: Rect, state: &mut AppState) {
    let focused = state.focus == FocusTarget::Inspector;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused { theme::AMBER } else { theme::LINE }))
        .style(Style::default().bg(theme::CARD));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 12 || inner.height < 4 {
        return;
    }

    let [tabs_area, body_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(2)])
        .areas(inner);

    // Clickable tab strip: [Overview] [Git Diff]
    let ov_text = " Overview ";
    let diff_text = " Git Diff (Alt+d) ";
    let ov_w = ov_text.chars().count() as u16;
    let diff_w = diff_text.chars().count() as u16;

    state.hit_regions.push(HitRegion {
        rect: Rect::new(tabs_area.x, tabs_area.y, ov_w, 1),
        target: ClickTarget::InspectorTab(InspectorTab::Overview),
    });
    state.hit_regions.push(HitRegion {
        rect: Rect::new(tabs_area.x + ov_w + 1, tabs_area.y, diff_w, 1),
        target: ClickTarget::InspectorTab(InspectorTab::GitDiff),
    });

    let active_style = Style::default()
        .fg(theme::AMBER_INK)
        .bg(theme::AMBER)
        .add_modifier(Modifier::BOLD);
    let inactive_style = Style::default().fg(theme::QUIET).bg(theme::RAISED);

    let tab_line = Line::from(vec![
        Span::styled(
            ov_text,
            if state.inspector_tab == InspectorTab::Overview {
                active_style
            } else {
                inactive_style
            },
        ),
        Span::raw(" "),
        Span::styled(
            diff_text,
            if state.inspector_tab == InspectorTab::GitDiff {
                active_style
            } else {
                inactive_style
            },
        ),
    ]);
    frame.render_widget(
        Paragraph::new(tab_line).style(Style::default().bg(theme::BAR)),
        tabs_area,
    );

    match state.inspector_tab {
        InspectorTab::Overview => render_overview(frame, body_area, state),
        InspectorTab::GitDiff => render_git_diff(frame, body_area, state),
    }
}

fn render_overview(frame: &mut Frame, area: Rect, state: &mut AppState) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let collisions = state.fleet.checkout_collisions();

    if let Some(s) = state.active_stream().cloned() {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(
                s.id.clone(),
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  [{}]", s.agent),
                Style::default().fg(theme::QUIET),
            ),
        ]));
        if let Some(dir) = &s.dir {
            lines.push(Line::from(Span::styled(
                dir.clone(),
                Style::default().fg(theme::MUTED),
            )));
            let shared = collisions.get(dir.as_str()).copied().unwrap_or(0);
            if s.worktree.is_some() {
                lines.push(Line::from(Span::styled(
                    format!(
                        "⎇ isolated worktree ({})",
                        s.worktree.as_deref().unwrap_or("")
                    ),
                    Style::default().fg(theme::MINT),
                )));
            } else if s.is_open_live() && shared > 1 {
                lines.push(Line::from(Span::styled(
                    format!("⚠ {shared} live streams share this checkout"),
                    Style::default().fg(theme::AMBER),
                )));
            }
        }

        // Git branch summary line (from async cached snapshot if available)
        if let Some(dir) = &s.dir
            && let Some(git) = state.git_cache.get(dir)
            && git.is_repo
        {
            let dirty = git.files.len();
            let mut spans = vec![Span::styled(
                format!(
                    "⎇ {} · {}s ago",
                    git.branch,
                    git.refreshed.map_or(0, |t| t.elapsed().as_secs())
                ),
                Style::default().fg(theme::BLUE),
            )];
            if git.ahead > 0 {
                spans.push(Span::styled(
                    format!(" ↑{}", git.ahead),
                    Style::default().fg(theme::MINT),
                ));
            }
            if git.behind > 0 {
                spans.push(Span::styled(
                    format!(" ↓{}", git.behind),
                    Style::default().fg(theme::AMBER),
                ));
            }
            if dirty > 0 {
                spans.push(Span::styled(
                    format!(" · {dirty} changed"),
                    Style::default().fg(theme::AMBER),
                ));
            } else {
                spans.push(Span::styled(" · clean", Style::default().fg(theme::MUTED)));
            }
            lines.push(Line::from(spans));

            let md_docs: Vec<(&str, &str)> = git
                .files
                .iter()
                .filter(|f| {
                    let low = f.path.to_ascii_lowercase();
                    low.ends_with(".md") || low.ends_with(".markdown")
                })
                .take(6)
                .map(|f| (f.xy.as_str(), f.path.as_str()))
                .collect();
            if !md_docs.is_empty() {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "CHANGED DOCS (click to open)",
                    Style::default()
                        .fg(theme::QUIET)
                        .add_modifier(Modifier::BOLD),
                )));
                for (st, p) in md_docs {
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("{:<2} ", st.trim()),
                            Style::default().fg(theme::AMBER),
                        ),
                        Span::styled(p.to_string(), Style::default().fg(theme::TEXT)),
                    ]));
                }
            }
        }

        if let Some(limit) = &s.limit {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!("⚠ {limit}"),
                Style::default()
                    .fg(theme::CORAL)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(Span::styled(
                "Press Alt+s to switch harness with handoff.",
                Style::default().fg(theme::AMBER),
            )));
        }

        // Inline Held Question Card (answerable right here with 1-9!)
        if let Some(req) = state.fleet.request_for_stream(&s.id).cloned() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!("● QUESTION ({}) — 1–9 answer · x dismiss", req.status),
                Style::default()
                    .fg(theme::AMBER_INK)
                    .bg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            )));
            for q in &req.questions {
                lines.push(Line::from(Span::styled(
                    q.question.clone(),
                    Style::default()
                        .fg(theme::TEXT)
                        .add_modifier(Modifier::BOLD),
                )));
                for (i, opt) in q.options.iter().enumerate() {
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("  [{}] ", i + 1),
                            Style::default()
                                .fg(theme::AMBER)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(opt.label.clone(), Style::default().fg(theme::TEXT)),
                    ]));
                    if let Some(desc) = &opt.description
                        && !desc.is_empty()
                    {
                        lines.push(Line::from(Span::styled(
                            format!("      {desc}"),
                            Style::default().fg(theme::MUTED),
                        )));
                    }
                }
            }
            if let Some(op) = &req.second_opinion {
                let color = match req.second_agrees {
                    Some(true) => theme::MINT,
                    Some(false) => theme::AMBER,
                    None => theme::BLUE,
                };
                lines.push(Line::from(Span::styled(
                    format!("Gemini 2nd opinion: {op}"),
                    Style::default().fg(color),
                )));
            }
            if let Some(why) = &req.waits_because {
                lines.push(Line::from(Span::styled(
                    format!("Waits for you ({why})"),
                    Style::default().fg(theme::CORAL),
                )));
            }
        }

        // Compact 2-line Queued Directive preview (veto with `X` before it delivers at next pause).
        if let Some(q) = state.fleet.queued_directive_for_stream(&s.id).cloned() {
            let mut tags: Vec<String> = Vec::new();
            if let Some(from) = &q.from {
                tags.push(format!("from {from}"));
            }
            if q.read_only {
                tags.push("ask".into());
            }
            if let Some(hop) = q.hop {
                tags.push(format!("hop {hop}/2"));
            }
            let meta = if tags.is_empty() {
                String::new()
            } else {
                format!(" ({})", tags.join(" · "))
            };
            let preview_line = q
                .text
                .lines()
                .find(|l| {
                    let t = l.trim();
                    !t.is_empty() && !t.starts_with("(From ") && !t.starts_with("(Reply from ")
                })
                .unwrap_or(&q.summary)
                .chars()
                .take(72)
                .collect::<String>();
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!("✉ QUEUED{meta} — X cancel"),
                Style::default()
                    .fg(theme::BLUE)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(Span::styled(
                format!("  {preview_line}"),
                Style::default().fg(theme::TEXT),
            )));
        }

        // Recent transcript steps from Desk
        if !s.recent.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "RECENT STEPS",
                Style::default()
                    .fg(theme::QUIET)
                    .add_modifier(Modifier::BOLD),
            )));
            for step in s.recent.iter().rev().take(6) {
                let preview: String = step
                    .text
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(100)
                    .collect();
                let color = match step.kind.as_str() {
                    "asked" => theme::AMBER,
                    "changed" => theme::MINT,
                    "ran" => theme::BLUE,
                    _ => theme::QUIET,
                };
                let step_label = if step.label.is_empty() {
                    if step.kind == "said" {
                        "Said"
                    } else {
                        step.kind.as_str()
                    }
                } else {
                    step.label.as_str()
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("{:<8}", step_label), Style::default().fg(color)),
                    Span::styled(preview, Style::default().fg(theme::TEXT)),
                ]));
            }
        }
    }

    // Peripheral active radar (clickable to jump!)
    let active_others: Vec<_> = state
        .fleet
        .ranked_streams("", true, None)
        .into_iter()
        .filter(|s| Some(s.id.as_str()) != state.active_stream_id())
        .take(6)
        .cloned()
        .collect();
    if !active_others.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "ALSO ACTIVE",
            Style::default()
                .fg(theme::QUIET)
                .add_modifier(Modifier::BOLD),
        )));
        for other in active_others {
            let (badge, badge_style) = theme::state_badge(
                other.normalized_label(),
                other.finished_mins_ago(),
                state.spinner_frame,
            );
            lines.push(Line::from(vec![
                Span::styled(badge, badge_style),
                Span::raw(" "),
                Span::styled(
                    other.id.clone(),
                    Style::default().fg(theme::project_color(&other.project)),
                ),
            ]));
        }
    }

    // Compact per-harness consumption summary (Alt+u opens full dashboard).
    if !state.fleet.usage.plans.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "HARNESS CONSUMPTION (Alt+u)",
            Style::default()
                .fg(theme::QUIET)
                .add_modifier(Modifier::BOLD),
        )));
        for plan in &state.fleet.usage.plans {
            if plan.id == "openrouter" {
                continue;
            }
            for w in &plan.windows {
                let pct = if w.reset { 0 } else { w.used.unwrap_or(0) };
                let filled = ((pct.clamp(0, 100) as usize) * 8 + 50) / 100;
                let bar = format!("{}{}", "█".repeat(filled), "░".repeat(8 - filled));
                let color = if pct >= 90 {
                    theme::CORAL
                } else if pct >= 75 {
                    theme::AMBER
                } else {
                    theme::MINT
                };
                let label = format!("{} {}", plan.name, w.name);
                let pace = w
                    .pace
                    .as_ref()
                    .and_then(|p| p.word.as_deref())
                    .or(if w.reset { Some("reset") } else { None })
                    .unwrap_or("");
                lines.push(Line::from(vec![
                    Span::styled(format!("{:<20} ", label), Style::default().fg(theme::TEXT)),
                    Span::styled(
                        format!("{pct:>3}% "),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(bar, Style::default().fg(color)),
                    Span::styled(format!(" {pace}"), Style::default().fg(theme::QUIET)),
                ]));
            }
        }
    }

    let avail_w = area.width.max(1) as usize;
    let total_lines: usize = lines
        .iter()
        .map(|l| l.width().max(1).div_ceil(avail_w))
        .sum();
    state.inspector_max_scroll = total_lines
        .saturating_sub(area.height as usize)
        .min(u16::MAX as usize) as u16;
    state.inspector_scroll = state.inspector_scroll.min(state.inspector_max_scroll);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((state.inspector_scroll, 0)),
        area,
    );
}

fn render_git_diff(frame: &mut Frame, area: Rect, state: &mut AppState) {
    let Some(dir) = state.active_stream().and_then(|s| s.dir.as_deref()) else {
        state.inspector_max_scroll = 0;
        state.inspector_scroll = 0;
        frame.render_widget(
            Paragraph::new(Span::styled(
                "No stream folder.",
                Style::default().fg(theme::MUTED),
            )),
            area,
        );
        return;
    };

    let Some(git) = state.git_cache.get(dir) else {
        frame.render_widget(
            Paragraph::new(Span::styled(
                format!("Loading git status for {dir}…"),
                Style::default().fg(theme::QUIET),
            )),
            area,
        );
        return;
    };

    if !git.is_repo {
        frame.render_widget(
            Paragraph::new(Span::styled(
                format!("{dir} is not a git repository."),
                Style::default().fg(theme::MUTED),
            )),
            area,
        );
        return;
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!(
                "⎇ {} · {}s ago",
                git.branch,
                git.refreshed.map_or(0, |t| t.elapsed().as_secs())
            ),
            Style::default()
                .fg(theme::BLUE)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "  ↑{} ↓{}  ({} files · g:refresh)",
                git.ahead,
                git.behind,
                git.files.len()
            ),
            Style::default().fg(theme::QUIET),
        ),
    ]));

    if !git.files.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "CHANGED FILES",
            Style::default()
                .fg(theme::QUIET)
                .add_modifier(Modifier::BOLD),
        )));
        for f in git.files.iter().take(20) {
            let color = if f.xy.contains('?') || f.xy.contains('A') {
                theme::MINT
            } else if f.xy.contains('D') {
                theme::CORAL
            } else {
                theme::AMBER
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{:<3}", f.xy), Style::default().fg(color)),
                Span::styled(f.path.clone(), Style::default().fg(theme::TEXT)),
            ]));
        }
    }

    if !git.diff_lines.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "UNIFIED DIFF (j/k scroll)",
            Style::default()
                .fg(theme::QUIET)
                .add_modifier(Modifier::BOLD),
        )));
        for dl in &git.diff_lines {
            let style =
                if dl.starts_with("diff --git") || dl.starts_with("+++") || dl.starts_with("---") {
                    Style::default()
                        .fg(theme::AMBER)
                        .add_modifier(Modifier::BOLD)
                } else if dl.starts_with("@@") {
                    Style::default().fg(theme::BLUE)
                } else if dl.starts_with('+') {
                    Style::default().fg(theme::MINT)
                } else if dl.starts_with('-') {
                    Style::default().fg(theme::CORAL)
                } else {
                    Style::default().fg(theme::QUIET)
                };
            lines.push(Line::from(Span::styled(dl.clone(), style)));
        }
    } else if git.files.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Working tree clean.",
            Style::default().fg(theme::MINT),
        )));
    }

    if !git.commits.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "RECENT COMMITS",
            Style::default()
                .fg(theme::QUIET)
                .add_modifier(Modifier::BOLD),
        )));
        for c in &git.commits {
            lines.push(Line::from(Span::styled(
                c.clone(),
                Style::default().fg(theme::QUIET),
            )));
        }
    }

    let total_lines = lines.len();
    state.inspector_max_scroll = total_lines
        .saturating_sub(area.height as usize)
        .min(u16::MAX as usize) as u16;
    state.inspector_scroll = state.inspector_scroll.min(state.inspector_max_scroll);
    frame.render_widget(
        Paragraph::new(lines).scroll((state.inspector_scroll, 0)),
        area,
    );
}
