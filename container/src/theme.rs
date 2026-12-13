use ratatui::style::{Color, Modifier, Style};

use crate::config;

// Desk palette.
pub const GROUND: Color = Color::Rgb(0x0F, 0x11, 0x13);
pub const CARD: Color = Color::Rgb(0x17, 0x1A, 0x1E);
pub const RAISED: Color = Color::Rgb(0x1F, 0x23, 0x29);
pub const LINE: Color = Color::Rgb(0x2A, 0x2F, 0x36);
pub const BAR: Color = Color::Rgb(0x14, 0x17, 0x1A);

// Quiet Linear sidebar tokens (dedicated cooler-dark layer separated by a single hairline).
pub const RAIL_BG: Color = Color::Rgb(0x12, 0x15, 0x1A);
pub const RAIL_RULE: Color = Color::Rgb(0x22, 0x27, 0x30);
pub const RAIL_ACTIVE_BG: Color = Color::Rgb(0x1D, 0x24, 0x30);
pub const RAIL_CURSOR_BG: Color = Color::Rgb(0x25, 0x2E, 0x3D);
pub const RAIL_ATT_BG: Color = Color::Rgb(0x1F, 0x18, 0x0D);
pub const RAIL_ATT_PILL_BG: Color = Color::Rgb(0x3B, 0x2C, 0x0E);
pub const RAIL_DONE_PILL_BG: Color = Color::Rgb(0x13, 0x2B, 0x26);
pub const RAIL_DIM: Color = Color::Rgb(0x4F, 0x57, 0x65);
pub const RAIL_FAINT: Color = Color::Rgb(0x43, 0x4B, 0x57);

pub const TEXT: Color = Color::Rgb(0xED, 0xEF, 0xF2);
pub const QUIET: Color = Color::Rgb(0xA7, 0xAE, 0xB8);
pub const MUTED: Color = Color::Rgb(0x6E, 0x76, 0x81);

pub const AMBER: Color = Color::Rgb(0xF4, 0xB7, 0x40);
pub const AMBER_INK: Color = Color::Rgb(0x1A, 0x13, 0x00);
pub const WARM_BG: Color = Color::Rgb(0x23, 0x1C, 0x0A);
pub const WARM_LINE: Color = Color::Rgb(0x6B, 0x52, 0x15);

pub const BLUE: Color = Color::Rgb(0x8A, 0xB4, 0xFF);
pub const MINT: Color = Color::Rgb(0x6F, 0xD6, 0xC0);
pub const ROSE: Color = Color::Rgb(0xF2, 0x9B, 0xC0);
pub const CORAL: Color = Color::Rgb(0xFF, 0x7A, 0x70);

pub const SPINNER_FRAMES: [&str; 4] = ["◐", "◓", "◑", "◒"];

pub fn spinner(frame: usize) -> &'static str {
    SPINNER_FRAMES[frame % SPINNER_FRAMES.len()]
}

pub fn project_color(project: &str) -> Color {
    if let Some(custom) = config::project_color_override(project) {
        return custom;
    }
    match project {
        "desk" => AMBER,
        other => {
            // Deterministic soft accent for projects.
            let palette = [MINT, BLUE, ROSE, AMBER];
            let hash = other
                .bytes()
                .fold(0usize, |acc, b| acc.wrapping_add(b as usize));
            palette[hash % palette.len()]
        }
    }
}

/// Desaturated project accent for sidebar chevrons so project identity reads calmly
/// without competing against semantic status glyphs (`ask`, `run`, `✓`).
pub fn project_tint(project: &str) -> Color {
    if let Some(custom) = config::project_color_override(project) {
        return custom;
    }
    match project {
        "desk" => Color::Rgb(0xCC, 0xA6, 0x57),
        other => {
            let palette = [
                Color::Rgb(0x68, 0xB8, 0xA7), // sage mint
                Color::Rgb(0x7D, 0x9F, 0xD6), // slate blue
                Color::Rgb(0xC9, 0x8B, 0xA6), // muted rose
                Color::Rgb(0xCC, 0xA6, 0x57), // warm sand
            ];
            let hash = other
                .bytes()
                .fold(0usize, |acc, b| acc.wrapping_add(b as usize));
            palette[hash % palette.len()]
        }
    }
}

pub fn harness_tag(agent: &str) -> String {
    config::harness_tag(agent)
}

pub fn state_badge(state_label: &str, finished_mins: Option<i64>, spin: usize) -> (String, Style) {
    if state_label == "Needs you" {
        return (
            "● ask".to_string(),
            Style::default()
                .fg(AMBER_INK)
                .bg(AMBER)
                .add_modifier(Modifier::BOLD),
        );
    }
    if state_label == "Working" {
        return (
            format!("{} run", spinner(spin)),
            Style::default().fg(BLUE).add_modifier(Modifier::BOLD),
        );
    }
    if let Some(mins) = finished_mins {
        let label = if mins < 60 {
            format!("✓ {mins}m")
        } else if mins < 1440 {
            format!("✓ {}h", mins / 60)
        } else {
            format!("✓ {}d", mins / 1440)
        };
        return (
            label,
            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
        );
    }
    match state_label {
        "Idle" => ("○".to_string(), Style::default().fg(MUTED)),
        "Parked" => ("◌ park".to_string(), Style::default().fg(MUTED)),
        "Stopped" => ("✕".to_string(), Style::default().fg(CORAL)),
        _ => ("·".to_string(), Style::default().fg(MUTED)),
    }
}

pub fn state_border_color(state_label: &str, finished_recently: bool, focused: bool) -> Color {
    if focused {
        return AMBER;
    }
    match state_label {
        "Needs you" => WARM_LINE,
        "Working" => Color::Rgb(0x3B, 0x55, 0x80),
        "Stopped" => Color::Rgb(0x7A, 0x3A, 0x35),
        _ if finished_recently => Color::Rgb(0x30, 0x6B, 0x5F),
        _ => LINE,
    }
}
