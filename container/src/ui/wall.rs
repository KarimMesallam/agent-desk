use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};

use crate::layout::wall_grid;
use crate::model::{AppState, ClickTarget, HitRegion, StreamInfo};
use crate::theme;
use crate::wall_poller::{WallPlan, WallTarget};

/// Render Mission Control Wall and return the exact `WallPlan` for the currently visible tiles
/// so the adaptive batched poller captures ONLY what's on screen. Also appends inner rects of
/// tiles whose harness handles BiDi natively (Claude Code) to `skip_bidi_rects`.
pub fn render(
    frame: &mut Frame,
    area: Rect,
    state: &mut AppState,
    skip_bidi_rects: &mut Vec<Rect>,
) -> WallPlan {
    if area.width < 10 || area.height < 4 {
        return WallPlan::default();
    }

    let has_quick_send = state.wall_quick_send.is_some();
    let mut constraints = vec![Constraint::Length(1), Constraint::Min(3)];
    if has_quick_send {
        constraints.push(Constraint::Length(3));
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let toolbar_area = chunks[0];
    let grid_area = chunks[1];

    let matching: Vec<StreamInfo> = state
        .fleet
        .ranked_streams(
            &state.wall_filter_text,
            state.wall_active_only,
            state.wall_project.as_deref(),
        )
        .into_iter()
        .cloned()
        .collect();

    let (cols, rows, tile_rects) = wall_grid(grid_area, state.wall_cols);
    let per_page = tile_rects.len().max(1);
    let total = matching.len();
    let total_pages = total.div_ceil(per_page).max(1);

    if total == 0 {
        state.wall_cursor = 0;
        state.wall_page = 0;
    } else {
        if state.wall_cursor >= total {
            state.wall_cursor = total - 1;
        }
        state.wall_page = state.wall_cursor / per_page;
        if state.wall_page >= total_pages {
            state.wall_page = total_pages - 1;
        }
    }

    // Toolbar: filter pills + search + grid density + pagination
    render_toolbar(
        frame,
        toolbar_area,
        state,
        cols,
        rows,
        total,
        state.wall_page,
        total_pages,
        per_page,
    );

    if matching.is_empty() {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme::LINE))
            .style(Style::default().bg(theme::GROUND));
        let inner = block.inner(grid_area);
        frame.render_widget(block, grid_area);
        frame.render_widget(
            Paragraph::new(Span::styled(
                "No streams match this Wall filter. Press f to cycle filters or Esc to clear.",
                Style::default().fg(theme::QUIET),
            ))
            .alignment(Alignment::Center),
            inner,
        );
        return WallPlan {
            active: true,
            targets: vec![],
        };
    }

    let start = state.wall_page * per_page;
    let end = (start + per_page).min(total);
    let visible = &matching[start..end];
    let collisions = state.fleet.checkout_collisions();

    let mut targets = Vec::with_capacity(visible.len());

    for (offset, stream) in visible.iter().enumerate() {
        let global_idx = start + offset;
        let rect = tile_rects[offset];
        let selected = global_idx == state.wall_cursor;

        state.hit_regions.push(HitRegion {
            rect,
            target: ClickTarget::WallTile(stream.id.clone()),
        });

        let label = stream.normalized_label();
        let fin_mins = stream.finished_mins_ago();
        let border_color = theme::state_border_color(label, fin_mins.is_some(), selected);

        let mut header = vec![Span::raw(" ")];
        if let Some(n) = stream.number {
            header.push(Span::styled(
                format!("#{n} "),
                Style::default().fg(theme::QUIET),
            ));
        }
        header.push(Span::styled(
            stream.project.clone(),
            Style::default()
                .fg(theme::project_color(&stream.project))
                .add_modifier(Modifier::BOLD),
        ));
        header.push(Span::styled("/", Style::default().fg(theme::MUTED)));
        header.push(Span::styled(
            stream.heading().to_string(),
            Style::default()
                .fg(theme::TEXT)
                .add_modifier(Modifier::BOLD),
        ));
        header.push(Span::styled(
            format!(" [{}]", theme::harness_tag(&stream.agent)),
            Style::default().fg(theme::MUTED),
        ));
        if stream.is_open_live() && state.draft_streams.contains(&stream.id) {
            header.push(Span::styled(
                " ✎",
                Style::default()
                    .fg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if stream.attached {
            header.push(Span::styled(" ◉", Style::default().fg(theme::BLUE)));
        }
        if stream.worktree.is_some() {
            header.push(Span::styled(" ⎇", Style::default().fg(theme::MINT)));
        } else if stream.is_open_live()
            && stream
                .dir
                .as_deref()
                .is_some_and(|d| collisions.get(d).copied().unwrap_or(0) > 1)
        {
            header.push(Span::styled(" ⚠", Style::default().fg(theme::AMBER)));
        }
        header.push(Span::raw(" "));

        let (badge, badge_style) = theme::state_badge(label, fin_mins, state.spinner_frame);
        let mut right: Vec<Span<'static>> = Vec::new();
        let captured_opt = state.wall_tiles.get(&stream.id);
        let cleaned_capture =
            captured_opt.map(|txt| clean_wall_capture_for(txt, Some(&stream.agent)));
        if let Some((_, Some(ctx_pct))) = &cleaned_capture {
            let pct_color = if *ctx_pct >= 90 {
                theme::CORAL
            } else if *ctx_pct >= 75 {
                theme::AMBER
            } else if *ctx_pct >= 50 {
                theme::BLUE
            } else {
                theme::MINT
            };
            right.push(Span::styled(
                format!("{ctx_pct}% "),
                Style::default().fg(pct_color),
            ));
        }
        right.push(Span::styled(badge, badge_style));
        if let Some(dur) = stream.busy_duration_label() {
            right.push(Span::styled(
                format!(" {dur}"),
                Style::default().fg(theme::BLUE),
            ));
        }
        right.push(Span::raw(" "));

        let mut block = Block::default()
            .title(Line::from(header))
            .title_top(Line::from(right).alignment(Alignment::Right))
            .borders(Borders::ALL)
            .border_type(if selected {
                BorderType::Thick
            } else {
                BorderType::Rounded
            })
            .border_style(Style::default().fg(border_color))
            .style(Style::default().bg(theme::GROUND));

        if let Some(req) = state.fleet.request_for_stream(&stream.id)
            && let Some(first_q) = req.questions.first()
        {
            block = block.title_bottom(Line::from(vec![
                Span::styled(
                    " ASK: ",
                    Style::default()
                        .fg(theme::AMBER_INK)
                        .bg(theme::AMBER)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" {} ", first_q.question),
                    Style::default().fg(theme::AMBER).bg(theme::WARM_BG),
                ),
            ]));
        } else if let Some(limit) = &stream.limit {
            block = block.title_bottom(Line::from(Span::styled(
                format!(" ⚠ {limit} "),
                Style::default().fg(theme::CORAL),
            )));
        }

        let inner = block.inner(rect);
        frame.render_widget(block, rect);

        if inner.width == 0 || inner.height == 0 {
            continue;
        }
        if stream.is_open_live() && crate::bidi::harness_handles_bidi_natively(&stream.agent) {
            skip_bidi_rects.push(inner);
        }

        if stream.is_open_live() && stream.steerable {
            let pane_target = stream
                .pane
                .clone()
                .or_else(|| stream.session_target().map(|s| format!("={s}:")));
            if let Some(pane) = pane_target {
                targets.push(WallTarget {
                    stream_id: stream.id.clone(),
                    pane_target: pane,
                    fast: selected || matches!(label, "Needs you" | "Working"),
                });
            }

            if let Some((cleaned, _)) = &cleaned_capture {
                render_bottom_anchored(frame, inner, cleaned);
            } else {
                let loading = stream
                    .doing
                    .as_deref()
                    .unwrap_or("Capturing live terminal…");
                frame.render_widget(
                    Paragraph::new(Span::styled(loading, Style::default().fg(theme::MUTED))),
                    inner,
                );
            }
        } else {
            let msg = if state.restoring_streams.contains(&stream.id) {
                "⟳ Restoring on saved conversation…"
            } else if label == "Parked" {
                "⏸ Parked — press r to restore"
            } else if !stream.in_desk {
                stream
                    .doing
                    .as_deref()
                    .unwrap_or("Bare terminal tab — press Alt+x → M to move into Desk")
            } else {
                "✕ Stopped — press r to restore, A to restore all, or Alt+x to remove"
            };
            frame.render_widget(
                Paragraph::new(Span::styled(msg, Style::default().fg(theme::MUTED)))
                    .alignment(Alignment::Center)
                    .wrap(Wrap { trim: true }),
                inner,
            );
        }
    }

    // Optional inline quick-send input bar at the bottom of the Wall
    if has_quick_send && let Some(qs_area) = chunks.get(2) {
        let target_id = matching
            .get(state.wall_cursor)
            .map(|s| s.id.as_str())
            .unwrap_or("");
        let buf = state.wall_quick_send.as_deref().unwrap_or("");
        let block = Block::default()
            .title(Span::styled(
                format!(" Quick send → {target_id} (Enter: send · Esc: cancel) "),
                Style::default()
                    .fg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme::AMBER))
            .style(Style::default().bg(theme::CARD));
        let inner = block.inner(*qs_area);
        frame.render_widget(block, *qs_area);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("> ", Style::default().fg(theme::AMBER)),
                Span::styled(buf.to_string(), Style::default().fg(theme::TEXT)),
                Span::styled("█", Style::default().fg(theme::AMBER)),
            ])),
            inner,
        );
    }

    WallPlan {
        active: true,
        targets,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_toolbar(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    cols: usize,
    rows: usize,
    total: usize,
    page: usize,
    total_pages: usize,
    per_page: usize,
) {
    let mut left: Vec<Span<'static>> = vec![Span::styled(
        " WALL ",
        Style::default()
            .fg(theme::AMBER)
            .add_modifier(Modifier::BOLD),
    )];

    let filter_label = if state.wall_active_only {
        "Active"
    } else if let Some(proj) = &state.wall_project {
        proj.as_str()
    } else {
        "All"
    };
    left.push(Span::styled(
        format!(" [f: {filter_label}] "),
        Style::default().fg(theme::TEXT).bg(theme::RAISED),
    ));

    if state.wall_filtering || !state.wall_filter_text.is_empty() {
        left.push(Span::raw(" "));
        left.push(Span::styled(
            format!(" /{} ", state.wall_filter_text),
            Style::default()
                .fg(theme::AMBER)
                .bg(theme::WARM_BG)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let shown_from = if total == 0 { 0 } else { page * per_page + 1 };
    let shown_to = ((page + 1) * per_page).min(total);
    let right_text = format!(
        " {cols}×{rows} ([/] zoom) · {shown_from}–{shown_to} of {total} · pg {}/{total_pages} · Enter:focus · s:split · m:send · Esc:back ",
        page + 1
    );

    let left_len: usize = left.iter().map(|s| s.content.chars().count()).sum();
    let pad = (area.width as usize).saturating_sub(left_len + right_text.chars().count());
    let mut spans = left;
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    spans.push(Span::styled(right_text, Style::default().fg(theme::QUIET)));

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(theme::CARD)),
        area,
    );
}

/// Draw the bottom-most lines of a cleaned live ANSI capture so the agent's latest output
/// fills compact Wall tiles cleanly without multi-line Claude/agy statusline clutter.
fn render_bottom_anchored(frame: &mut Frame, area: Rect, lines: &[Line<'static>]) {
    let h = area.height as usize;
    let start = lines.len().saturating_sub(h);
    let slice = Text::from(lines[start..].to_vec());
    frame.render_widget(Paragraph::new(slice), area);
}

/// Strip repetitive bottom harness chrome (empty prompt boxes, `─────` dividers, Claude Code's
/// multi-line statusline / bypass-permissions bar, and `? for shortcuts`) from Wall previews,
/// while extracting context usage `%` (e.g. `27%`) for the tile header and preserving real drafts
/// and numbered approval/question dialogs.
#[cfg(test)]
pub fn clean_wall_capture(text: &Text<'static>) -> (Vec<Line<'static>>, Option<u8>) {
    clean_wall_capture_for(text, None)
}

pub fn clean_wall_capture_for(
    text: &Text<'static>,
    agent: Option<&str>,
) -> (Vec<Line<'static>>, Option<u8>) {
    let mut end = text.lines.len();
    while end > 0 && line_plain(&text.lines[end - 1]).trim().is_empty() {
        end -= 1;
    }
    if end == 0 {
        return (Vec::new(), None);
    }

    let raw = &text.lines[..end];
    let plains: Vec<String> = raw.iter().map(line_plain).collect();
    let ctx_pct = extract_ctx_pct(&plains[plains.len().saturating_sub(10)..], agent);

    let mut cut = raw.len();

    // 1) Look for a harness input box (`───` or `╭─`/`╰─` … `❯`/`>`/`›` … `───` or `╰─`) near the bottom.
    let search_from = raw.len().saturating_sub(18);
    let rules: Vec<usize> = (search_from..raw.len())
        .filter(|&i| is_box_rule_line(&plains[i]))
        .collect();

    let mut matched_box = false;
    for pair in rules.windows(2).rev() {
        let top = pair[0];
        let bot = pair[1];
        if bot <= top + 1 || bot - top > 10 || raw.len() - bot > 9 {
            continue;
        }
        let first_trimmed = plains[top + 1]
            .trim_start()
            .trim_start_matches('│')
            .trim_start();
        let is_pi = agent.is_some_and(crate::config::harness_is_pi_like);
        let first_ch = first_trimmed.chars().next();
        let has_prompt_marker = first_ch.is_some_and(|ch| matches!(ch, '❯' | '>' | '›'));
        if !has_prompt_marker && !is_pi {
            continue;
        }
        matched_box = true;

        let is_choice_menu = if let Some(ch) = first_ch
            && has_prompt_marker
        {
            looks_like_numbered_option(&first_trimmed[ch.len_utf8()..])
                && top + 2 < bot
                && looks_like_numbered_option(plains[top + 2].trim_start())
        } else {
            false
        };
        let has_draft = if is_choice_menu {
            false
        } else if has_prompt_marker {
            prompt_box_has_draft(&raw[top + 1..bot], &plains[top + 1..bot])
        } else {
            // Pi markerless prompt box: any non-whitespace inner text is a draft.
            plains[top + 1..bot].iter().any(|l| !l.trim().is_empty())
        };

        if is_choice_menu || has_draft {
            // Keep the active question menu or user draft; strip only the footer chrome below `bot`.
            cut = bot;
        } else {
            // Empty prompt box + footer chrome: strip the entire box so real output fills the tile.
            cut = top;
        }
        break;
    }

    // 2) OpenCode input box (`┃` left-bar rows ending with a `╹▀▀▀▀…` bottom border + status bar).
    if !matched_box
        && let Some(bot) = (raw.len().saturating_sub(6)..raw.len())
            .rev()
            .find(|&i| is_opencode_bottom_rule(&plains[i]))
    {
        let mut top = bot;
        while top > 0 && is_opencode_box_row(&plains[top - 1]) && bot - (top - 1) <= 12 {
            top -= 1;
        }
        if top < bot {
            matched_box = true;
            // The last `┃` row right above `╹▀▀▀` is OpenCode's `Build · Model` byline.
            let input_end = if bot - top >= 2 { bot - 1 } else { top };
            let has_draft = input_end > top
                && opencode_box_has_draft(&raw[top..input_end], &plains[top..input_end]);
            cut = if has_draft { input_end } else { top };
        }
    }

    // 3) Fallback: strip standalone trailing harness footer / statusline rows even without rules.
    if !matched_box {
        while cut > 0 && is_footer_chrome(&plains[cut - 1]) {
            cut -= 1;
        }
        if let Some(a) = agent {
            let extra_trim = crate::config::harness_wall_trim_bottom(a);
            if extra_trim > 0 && cut > extra_trim {
                cut = cut.saturating_sub(extra_trim);
            }
        }
    }

    // Strip any blank spacer rows left right above the stripped prompt box.
    while cut > 0 && plains[cut - 1].trim().is_empty() {
        cut -= 1;
    }

    // Also drop trailing orphan Claude token-counter / rule divider line right above the prompt box.
    while cut > 0 && is_rule_line(&plains[cut - 1]) {
        cut -= 1;
    }
    while cut > 0 && plains[cut - 1].trim().is_empty() {
        cut -= 1;
    }

    // Safety fallback for brand-new empty sessions: keep original lines instead of a blank tile.
    let result = if cut == 0 {
        raw.to_vec()
    } else {
        raw[..cut].to_vec()
    };
    (result, ctx_pct)
}

fn line_plain(line: &Line<'_>) -> String {
    let mut s = String::new();
    for sp in &line.spans {
        s.push_str(&sp.content);
    }
    s
}

fn is_rule_line(s: &str) -> bool {
    let mut rule_chars = 0usize;
    let mut non_ws = 0usize;
    for ch in s.chars() {
        if matches!(ch, '╭' | '╮' | '╰' | '╯' | '┌' | '┐' | '└' | '┘') {
            return false;
        }
        if matches!(ch, '─' | '━' | '═') {
            rule_chars += 1;
            non_ws += 1;
        } else if !ch.is_whitespace() {
            non_ws += 1;
        }
    }
    rule_chars >= 16 && rule_chars * 2 >= non_ws
}

fn is_box_rule_line(s: &str) -> bool {
    let mut rule_chars = 0usize;
    let mut non_ws = 0usize;
    for ch in s.chars() {
        if matches!(
            ch,
            '─' | '━' | '═' | '╭' | '╮' | '╰' | '╯' | '┌' | '┐' | '└' | '┘'
        ) {
            rule_chars += 1;
            non_ws += 1;
        } else if !ch.is_whitespace() {
            non_ws += 1;
        }
    }
    rule_chars >= 16 && rule_chars * 2 >= non_ws
}

fn looks_like_numbered_option(s: &str) -> bool {
    let t = s.trim_start();
    let mut chars = t.chars();
    matches!(
        (chars.next(), chars.next(), chars.next()),
        (Some('1'..='9'), Some('.'), Some(' '))
    )
}

fn prompt_box_has_draft(lines: &[Line<'static>], plains: &[String]) -> bool {
    for (idx, (line, plain)) in lines.iter().zip(plains.iter()).enumerate() {
        let trimmed = plain
            .trim()
            .trim_start_matches('│')
            .trim_end_matches('│')
            .trim_start();
        let rest = if idx == 0 {
            let skip = trimmed.chars().next().map_or(0, char::len_utf8);
            trimmed[skip..].trim_matches(|c: char| c.is_whitespace() || c == '\u{a0}')
        } else {
            trimmed.trim_matches(|c: char| c.is_whitespace() || c == '\u{a0}')
        };
        if rest.is_empty() {
            continue;
        }
        // Ignore Claude Code's dim/muted `Try "..."` placeholder suggestions.
        if rest.starts_with("Try \"") || rest.starts_with("Type a message") {
            let all_dim_or_muted = line.spans.iter().all(|sp| {
                let t = sp.content.trim_matches(|c: char| {
                    c.is_whitespace() || c == '\u{a0}' || matches!(c, '❯' | '>' | '›')
                });
                t.is_empty()
                    || sp.style.add_modifier.contains(Modifier::DIM)
                    || matches!(
                        sp.style.fg,
                        Some(
                            ratatui::style::Color::DarkGray
                                | ratatui::style::Color::Indexed(8 | 238..=248)
                        )
                    )
            });
            if all_dim_or_muted {
                continue;
            }
        }
        return true;
    }
    false
}

fn is_opencode_bottom_rule(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return false;
    }
    let bar_chars = trimmed.chars().filter(|&ch| ch == '▀').count();
    bar_chars >= 16 && (trimmed.starts_with('╹') || trimmed.starts_with('▀'))
}

fn is_opencode_box_row(s: &str) -> bool {
    let mut leading_ws = 0usize;
    for ch in s.chars() {
        if ch == ' ' {
            leading_ws += 1;
            if leading_ws > 4 {
                return false;
            }
            continue;
        }
        return ch == '┃';
    }
    false
}

fn opencode_box_has_draft(lines: &[Line<'static>], plains: &[String]) -> bool {
    for (line, plain) in lines.iter().zip(plains.iter()) {
        let trimmed = plain.trim_start();
        let rest = trimmed
            .strip_prefix('┃')
            .unwrap_or(trimmed)
            .trim_matches(|c: char| c.is_whitespace() || c == '\u{a0}');
        if rest.is_empty() {
            continue;
        }
        let all_dim_or_muted = line.spans.iter().all(|sp| {
            let t = sp
                .content
                .trim_matches(|c: char| c.is_whitespace() || c == '\u{a0}' || c == '┃');
            t.is_empty()
                || sp.style.add_modifier.contains(Modifier::DIM)
                || matches!(
                    sp.style.fg,
                    Some(
                        ratatui::style::Color::DarkGray
                            | ratatui::style::Color::Indexed(8 | 238..=248)
                    )
                )
        });
        if all_dim_or_muted {
            continue;
        }
        return true;
    }
    false
}

fn is_footer_chrome(plain: &str) -> bool {
    let t = plain.trim();
    if t.is_empty() {
        return true;
    }
    if is_rule_line(t) {
        return true;
    }
    if t.starts_with("⏵⏵")
        || t == "? for shortcuts"
        || t.starts_with("? for shortcuts ")
        || t.starts_with("INSERT ◐")
        || t.starts_with("NORMAL ◐")
        || t.starts_with("VISUAL ◐")
        || t.starts_with("◐ ")
        || t.starts_with("[PLAN] ")
        || t.starts_with("[AUTO] ")
        || t.starts_with("[ACCEPT-EDITS] ")
        || t.starts_with("[DONT-ASK] ")
        || t.starts_with("[MANUAL] ")
    {
        return true;
    }
    if (t.contains("██") || t.contains("░░")) && t.contains('%') {
        return true;
    }
    if (t.starts_with("5h ") || t.starts_with("7d ")) && t.contains('%') {
        return true;
    }
    false
}

fn extract_ctx_pct(tail: &[String], agent: Option<&str>) -> Option<u8> {
    for line in tail.iter().rev() {
        let t = line.trim();
        // Match Claude Code statusline's context bar row (`████░░░░ 27% 274k/1M`), not `5h`/`7d` rate rows.
        if t.starts_with("5h ") || t.starts_with("7d ") {
            continue;
        }
        if t.contains('█') || t.contains('░') {
            for tok in t.split_whitespace() {
                if let Some(num) = tok.strip_suffix('%')
                    && let Ok(pct) = num.parse::<u8>()
                    && pct <= 100
                {
                    return Some(pct);
                }
            }
        }
        // Match OpenCode's status footer (`53.5K (20%)  ctrl+p commands`).
        let lower = t.to_ascii_lowercase();
        if lower.contains("ctrl+p commands") || lower.contains("tab agents") {
            for tok in t.split_whitespace() {
                if let Some(inner) = tok.strip_prefix('(').and_then(|s| s.strip_suffix("%)"))
                    && let Ok(pct) = inner.parse::<u8>()
                    && pct <= 100
                {
                    return Some(pct);
                }
            }
        }
        // Match Pi's status footer (`24%/200k` or `24.3%/200k`), gated on `pi`/`pi_like` so prose never matches.
        if agent.is_some_and(crate::config::harness_is_pi_like) {
            for tok in t.split_whitespace() {
                if let Some((pct_part, win)) = tok.split_once("%/") {
                    let win_ok = win.chars().next().is_some_and(|c| c.is_ascii_digit())
                        && (win.contains('k') || win.contains('K') || win.contains('M'));
                    let whole = pct_part.split('.').next().unwrap_or("");
                    if win_ok
                        && let Ok(pct) = whole.parse::<u8>()
                        && pct <= 100
                    {
                        return Some(pct);
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_claude_code_bylines_and_extracts_ctx_pct_on_wall_tiles() {
        let rule = "─".repeat(70);
        let text = Text::from(vec![
            Line::from("  • PR: https://github.com/example/webapp/pull/348"),
            Line::from("  • CI / checks is running now."),
            Line::from(""),
            Line::from(format!("{} webapp/hotfixes-2 ─", "─".repeat(50))),
            Line::from("❯\u{a0}"),
            Line::from(rule),
            Line::from("  INSERT ◐ Opus 5.5 1M · xhigh · think   ~/webapp   main"),
            Line::from("  █████░░░░░░░░░░░░░░░ 27%  274k/1M   $63.69 · 97h28m  +1322/-214"),
            Line::from("  7d ██████░░ 81% ↻22h21m"),
            Line::from("  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← 3 agents"),
        ]);

        let (cleaned, ctx_pct) = clean_wall_capture(&text);
        assert_eq!(ctx_pct, Some(27));
        let rendered: Vec<String> = cleaned.iter().map(line_plain).collect();
        assert_eq!(
            rendered,
            vec![
                "  • PR: https://github.com/example/webapp/pull/348",
                "  • CI / checks is running now.",
            ]
        );
    }

    #[test]
    fn strips_agy_empty_prompt_and_keeps_claude_choice_dialogs() {
        let rule = "─".repeat(60);
        let agy = Text::from(vec![
            Line::from("Finished fixing migration drift."),
            Line::from(rule.clone()),
            Line::from(">"),
            Line::from(rule.clone()),
            Line::from("? for shortcuts"),
        ]);
        let (c_agy, pct) = clean_wall_capture(&agy);
        assert_eq!(pct, None);
        assert_eq!(c_agy.len(), 1);
        assert_eq!(line_plain(&c_agy[0]), "Finished fixing migration drift.");

        // Numbered approval/question menu stays visible while statusline below it is stripped.
        let menu = Text::from(vec![
            Line::from("Run database migration?"),
            Line::from(rule.clone()),
            Line::from("❯ 1. Yes"),
            Line::from("  2. No"),
            Line::from(rule),
            Line::from("  INSERT ◐ Opus 5.5 1M"),
            Line::from("  █████░░░░░░░░░░ 42%  420k/1M"),
        ]);
        let (c_menu, pct_m) = clean_wall_capture(&menu);
        assert_eq!(pct_m, Some(42));
        let joined: Vec<String> = c_menu.iter().map(line_plain).collect();
        assert!(joined.iter().any(|l| l.contains("1. Yes")));
        assert!(!joined.iter().any(|l| l.contains("INSERT ◐")));
    }

    #[test]
    fn strips_opencode_chrome_and_extracts_ctx_pct_while_keeping_drafts() {
        let bar = format!("  ╹{}", "▀".repeat(60));
        let empty = Text::from(vec![
            Line::from("  The village section is ready."),
            Line::from(""),
            Line::from("  ┃"),
            Line::from("  ┃  Build · Local Model · high"),
            Line::from(bar.clone()),
            Line::from("   ⬝⬝⬝⬝⬝⬝⬝⬝ esc interrupt    53.5K (20%)  ctrl+p commands"),
        ]);
        let (cleaned, pct) = clean_wall_capture(&empty);
        assert_eq!(pct, Some(20));
        let rendered: Vec<String> = cleaned.iter().map(line_plain).collect();
        assert_eq!(rendered, vec!["  The village section is ready."]);

        let with_draft = Text::from(vec![
            Line::from("  Done."),
            Line::from("  ┃  now add snow particles"),
            Line::from("  ┃  Build · Local Model · high"),
            Line::from(bar),
            Line::from("                             53.5K (20%)  ctrl+p commands"),
        ]);
        let (cleaned_d, pct_d) = clean_wall_capture(&with_draft);
        assert_eq!(pct_d, Some(20));
        let rendered_d: Vec<String> = cleaned_d.iter().map(line_plain).collect();
        assert!(
            rendered_d
                .iter()
                .any(|l| l.contains("now add snow particles"))
        );
        assert!(!rendered_d.iter().any(|l| l.contains("Build · Local Model")));
    }

    #[test]
    fn strips_rounded_gemini_box_extracts_pi_ctx_and_honors_wall_trim_bottom() {
        let top = format!("╭{}╮", "─".repeat(40));
        let bot = format!("╰{}╯", "─".repeat(40));
        let gemini = Text::from(vec![
            Line::from("All 12 unit tests passed."),
            Line::from(top),
            Line::from("│ >                                      │"),
            Line::from(bot),
        ]);
        let (cleaned_g, _) = clean_wall_capture(&gemini);
        let rendered_g: Vec<String> = cleaned_g.iter().map(line_plain).collect();
        assert_eq!(rendered_g, vec!["All 12 unit tests passed."]);

        // Pi context percentage `24.3%/200k (auto)` — gated on `pi` so prose never matches.
        let pi_text = Text::from(vec![
            Line::from("Updated parser."),
            Line::from("24.3%/200k (auto)  sonnet"),
        ]);
        let (_, pct_pi) = clean_wall_capture_for(&pi_text, Some("pi"));
        assert_eq!(pct_pi, Some(24));
        let prose_pct = Text::from(vec![Line::from("coverage 85%/90% target")]);
        assert_eq!(clean_wall_capture_for(&prose_pct, Some("claude")).1, None);
        assert_eq!(clean_wall_capture_for(&prose_pct, Some("pi")).1, None);

        // Standalone tool/code `╰────╯` box at the end of output must NOT be stripped as chrome.
        let tool_box = Text::from(vec![
            Line::from("Done."),
            Line::from(format!("╰{}╯", "─".repeat(30))),
        ]);
        let (cleaned_tb, _) = clean_wall_capture(&tool_box);
        assert_eq!(cleaned_tb.len(), 2);

        // Custom `wall_trim_bottom` trims N trailing lines when no box matched.
        let mut cfg = crate::config::UserConfig::default();
        cfg.harnesses.insert(
            "custom-tui".into(),
            crate::config::HarnessConfig {
                wall_trim_bottom: Some(2),
                ..Default::default()
            },
        );
        crate::config::apply_in_memory(cfg);
        let custom = Text::from(vec![
            Line::from("Real output line"),
            Line::from("custom status bar 1"),
            Line::from("custom status bar 2"),
        ]);
        let (cleaned_c, _) = clean_wall_capture_for(&custom, Some("custom-tui"));
        let rendered_c: Vec<String> = cleaned_c.iter().map(line_plain).collect();
        assert_eq!(rendered_c, vec!["Real output line"]);

        // Pi 1.8+ markerless empty prompt box + footer are stripped cleanly on Wall tiles.
        let pi_wall = Text::from(vec![
            Line::from("Finished updating router."),
            Line::from("────────────────────────────────────────"),
            Line::from(""),
            Line::from("────────────────────────────────────────"),
            Line::from("~"),
            Line::from("↑73k ↓78k 39.6%/262k (auto)  (local) my-model · xhigh"),
        ]);
        let (pi_cleaned, pi_ctx) = clean_wall_capture_for(&pi_wall, Some("pi"));
        assert_eq!(pi_ctx, Some(39));
        assert_eq!(pi_cleaned.len(), 1);
        assert_eq!(line_plain(&pi_cleaned[0]), "Finished updating router.");

        crate::config::apply_in_memory(crate::config::UserConfig::default());
    }
}
