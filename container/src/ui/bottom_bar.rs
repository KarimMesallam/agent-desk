use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::model::{AppState, FocusTarget, ResizeDrag, ToastKind, WorkspaceMode};
use crate::theme;

pub fn render(frame: &mut Frame, area: Rect, state: &AppState, skimming: bool) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    if let Some(drag) = state.resize_drag {
        let msg = match drag {
            ResizeDrag::RailBorder => format!(
                " ↔ Resizing Left Sidebar: {} cols  (release to keep · Alt+0 to reset) ",
                state.rail_width.unwrap_or(38)
            ),
            ResizeDrag::InspectorBorder => format!(
                " ↔ Resizing Right Sidebar: {} cols  (release to keep · Alt+0 to reset) ",
                state.inspector_width.unwrap_or(60)
            ),
            ResizeDrag::ShellBorder => format!(
                " ↕ Resizing Companion Shell: {} rows  (release to keep · Alt+0 to reset) ",
                state.shell_height.unwrap_or(12)
            ),
        };
        let line = Line::from(Span::styled(
            msg,
            Style::default()
                .fg(theme::AMBER)
                .add_modifier(Modifier::BOLD),
        ));
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(theme::WARM_BG)),
            area,
        );
        return;
    }

    if state.leader_since.is_some() {
        let line = Line::from(vec![
            Span::styled(
                " Leader ",
                Style::default()
                    .fg(theme::AMBER_INK)
                    .bg(theme::AMBER)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                " v:shot  m:mic  q:queue  s:rail  w:wall  a:next  u:usage  ,:settings  b:broadcast  P:new proj  n:new  t:shell  %:vsplit  z:zoom  $:rename  X:close  1-9:jump  d:quit ",
                Style::default().fg(theme::TEXT),
            ),
        ]);
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(theme::WARM_BG)),
            area,
        );
        return;
    }

    if let Some(toast) = &state.toast {
        let (icon, color) = match toast.kind {
            ToastKind::Info => ("ℹ", theme::BLUE),
            ToastKind::Success => ("✓", theme::MINT),
            ToastKind::Error => ("✕", theme::CORAL),
            ToastKind::Working => (theme::spinner(state.spinner_frame), theme::AMBER),
        };
        let line = Line::from(vec![
            Span::styled(
                format!(" {icon} "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(toast.text.clone(), Style::default().fg(theme::TEXT)),
        ]);
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(theme::BAR)),
            area,
        );
        return;
    }

    let hints = match (state.mode, state.focus) {
        _ if state.fleet.projects.is_empty() && state.fleet.streams.is_empty() => {
            " Alt+n Add project · Alt+? Help · Alt+Q Quit"
        }
        (WorkspaceMode::Wall, _) if state.wall_quick_send.is_some() => {
            " Quick send: type prompt · Enter: send · Esc: cancel "
        }
        (WorkspaceMode::Wall, _) if state.wall_filtering => {
            " Wall filter: type to search · Enter: done · Esc: clear "
        }
        (WorkspaceMode::Wall, _) => {
            " hjkl:select · Enter:focus · s:split · m:send · n:new · R:rename · x:close · [/]:zoom · f:filter · /:search · ?:help "
        }
        (_, FocusTarget::Rail) if state.filtering_rail => {
            " Filter: type to narrow · Enter: accept · Esc: clear "
        }
        (_, FocusTarget::Rail) if skimming => {
            " 👁 Skimming preview · ↑↓/jk:skim · Enter:open stream · Esc:back to active · /:filter · n:new · P:new project "
        }
        (_, FocusTarget::Rail) => {
            " ↑↓/jk:move · Enter:open · /:filter · n:new · P:proj · R:rename · x:close · r:restore · A:restore all · Space:collapse · ?:help "
        }
        (_, FocusTarget::Inspector) => {
            " Inspector: j/k:scroll · Tab:Overview/Diff · 1-9:answer question · g:refresh git · Esc:back to terminal "
        }
        (WorkspaceMode::Zen, _) => {
            " Zen mode · Alt+z:exit zoom · Alt+j/k:switch · Alt+a:next urgent · Alt+p:palette · Alt+Q:quit "
        }
        _ => {
            " Alt+p:palette · Alt+w:wall · Alt+u:usage · Alt+,:settings · Alt+n:new · Alt+t:shell · Alt+c:clear · F5:reload · Alt+r:rename · Alt+x:close · Alt+d:diff · Alt+s:switch · Alt+?:help "
        }
    };

    frame.render_widget(
        Paragraph::new(Span::styled(hints, Style::default().fg(theme::QUIET)))
            .style(Style::default().bg(theme::BAR)),
        area,
    );
}
