use std::path::Path;
#[cfg(not(test))]
use std::process::{Command, Stdio};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use unicode_width::UnicodeWidthStr;

use crate::theme;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkHit {
    pub url: String,
    /// Screen-coordinate horizontal spans `(row, x_start, x_end_exclusive)`.
    /// Wrapped multi-line URLs carry one span per row so clicking any line opens the full URL.
    pub spans: Vec<(u16, u16, u16)>,
}

impl LinkHit {
    pub fn contains(&self, col: u16, row: u16) -> bool {
        self.spans
            .iter()
            .any(|&(y, x0, x1)| y == row && col >= x0 && col < x1)
    }
}

/// Scan every visible pane's inner rect for `http://` and `https://` URLs (including URLs that
/// soft-wrap across lines inside the pane), merge with explicit OSC 8 hyperlinks, style all link
/// cells underlined (and accented in link-blue when using default text fg), and return hit regions.
pub fn detect_and_style_links(
    buf: &mut Buffer,
    panes: &[Rect],
    osc8_links: Vec<LinkHit>,
) -> Vec<LinkHit> {
    let mut hits: Vec<LinkHit> = Vec::new();
    let area = buf.area;
    let max_x = area.x.saturating_add(area.width);
    let max_y = area.y.saturating_add(area.height);

    // 1) Style & retain valid OSC 8 hyperlinks first (they can bind arbitrary anchor text).
    for link in osc8_links {
        if !is_safe_http_url(&link.url) || link.spans.is_empty() {
            continue;
        }
        style_spans(buf, &link.spans, max_x, max_y);
        hits.push(link);
    }

    // 2) Auto-detect plain-text http(s):// URLs inside each pane.
    for &pane in panes {
        let px0 = pane.x.max(area.x);
        let px1 = pane.x.saturating_add(pane.width).min(max_x);
        let py0 = pane.y.max(area.y);
        let py1 = pane.y.saturating_add(pane.height).min(max_y);
        if px1 <= px0 + 7 || py1 <= py0 {
            continue;
        }

        let mut y = py0;
        while y < py1 {
            let mut x = px0;
            while x + 7 < px1 {
                if !starts_with_scheme(buf, x, y, px1) {
                    x += 1;
                    continue;
                }

                // Collect raw URL characters across this row and up to 3 soft-wrapped continuation rows.
                let mut raw = String::new();
                let mut cell_positions: Vec<(u16, u16)> = Vec::new();
                let mut cur_y = y;
                let mut cur_x = x;

                for wrap_step in 0..4 {
                    while cur_x < px1 {
                        let sym = buf[(cur_x, cur_y)].symbol();
                        let ch = sym.chars().next().unwrap_or(' ');
                        if sym.chars().count() != 1 || !is_url_char(ch) {
                            break;
                        }
                        raw.push(ch);
                        cell_positions.push((cur_y, cur_x));
                        cur_x += UnicodeWidthStr::width(sym).max(1) as u16;
                    }
                    // Continue onto next line ONLY if the URL hit the exact right edge of the pane
                    // and the next line immediately begins with a URL character at column `px0`.
                    if cur_x == px1
                        && cur_y + 1 < py1
                        && wrap_step < 3
                        && buf[(px0, cur_y + 1)]
                            .symbol()
                            .chars()
                            .next()
                            .is_some_and(is_url_char)
                    {
                        cur_y += 1;
                        cur_x = px0;
                    } else {
                        break;
                    }
                }

                let trimmed_len = trim_url_len(&raw);
                if trimmed_len >= 10 {
                    let url = raw[..trimmed_len].to_string();
                    if is_valid_detected_url(&url) {
                        let spans = positions_to_spans(&cell_positions[..trimmed_len]);
                        style_spans(buf, &spans, max_x, max_y);
                        hits.push(LinkHit { url, spans });
                    }
                }

                // Advance past this URL on the starting row.
                if cur_y > y {
                    break;
                }
                x = cur_x.max(x + 1);
            }
            y += 1;
        }
    }

    hits
}

fn starts_with_scheme(buf: &Buffer, x: u16, y: u16, px1: u16) -> bool {
    let matches_bytes = |pat: &[u8]| -> bool {
        if x.saturating_add(pat.len() as u16) > px1 {
            return false;
        }
        pat.iter().enumerate().all(|(i, &b)| {
            buf[(x + i as u16, y)].symbol().as_bytes() == [b]
        })
    };
    matches_bytes(b"https://") || matches_bytes(b"http://")
}

#[inline]
fn is_url_char(c: char) -> bool {
    c.is_ascii_graphic()
        && !matches!(
            c,
            '<' | '>' | '"' | '\'' | '`' | '{' | '}' | '|' | '^' | '\\'
        )
}

/// Trim trailing prose punctuation and unmatched closing brackets while keeping balanced `()` / `[]`
/// (e.g. Wikipedia URLs).
fn trim_url_len(raw: &str) -> usize {
    let bytes = raw.as_bytes();
    let mut len = bytes.len();
    while len > 0 {
        let last = bytes[len - 1];
        if matches!(last, b'.' | b',' | b';' | b':' | b'!' | b'?' | b'\'' | b'"') {
            len -= 1;
            continue;
        }
        if last == b')' {
            let opens = bytes[..len].iter().filter(|&&b| b == b'(').count();
            let closes = bytes[..len].iter().filter(|&&b| b == b')').count();
            if closes > opens {
                len -= 1;
                continue;
            }
        }
        if last == b']' {
            let opens = bytes[..len].iter().filter(|&&b| b == b'[').count();
            let closes = bytes[..len].iter().filter(|&&b| b == b']').count();
            if closes > opens {
                len -= 1;
                continue;
            }
        }
        break;
    }
    len
}

fn is_valid_detected_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    let Some(rest) = rest else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty() && (host.contains('.') || host.contains(':') || host == "localhost")
}

pub fn is_safe_http_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && !url.chars().any(char::is_control)
}

fn positions_to_spans(positions: &[(u16, u16)]) -> Vec<(u16, u16, u16)> {
    let mut spans: Vec<(u16, u16, u16)> = Vec::new();
    for &(y, x) in positions {
        if let Some(last) = spans.last_mut()
            && last.0 == y
            && last.2 == x
        {
            last.2 = x + 1;
        } else {
            spans.push((y, x, x + 1));
        }
    }
    spans
}

fn style_spans(buf: &mut Buffer, spans: &[(u16, u16, u16)], max_x: u16, max_y: u16) {
    for &(y, x0, x1) in spans {
        if y >= max_y {
            continue;
        }
        for x in x0..x1.min(max_x) {
            let cell = &mut buf[(x, y)];
            cell.modifier |= Modifier::UNDERLINED;
            if matches!(
                cell.fg,
                ratatui::style::Color::Reset | theme::TEXT | theme::QUIET
            ) {
                cell.set_fg(theme::BLUE);
            }
        }
    }
}

/// Resolve the browser launcher across macOS (`open`), WSL (Windows Chrome / `explorer.exe` / `wslview`),
/// and Linux (`xdg-open`), with `$DESK_BROWSER` taking precedence.
pub fn resolve_browser_launcher() -> Option<(String, &'static str)> {
    if let Ok(custom) = std::env::var("DESK_BROWSER")
        && !custom.trim().is_empty()
    {
        return Some((custom.trim().to_string(), "browser"));
    }

    #[cfg(target_os = "macos")]
    {
        if Path::new("/usr/bin/open").is_file() {
            return Some(("/usr/bin/open".to_string(), "browser"));
        }
    }

    const WIN_CHROME_PATHS: &[&str] = &[
        "/mnt/c/Program Files/Google/Chrome/Application/chrome.exe",
        "/mnt/c/Program Files (x86)/Google/Chrome/Application/chrome.exe",
    ];
    for path in WIN_CHROME_PATHS {
        if Path::new(path).is_file() {
            return Some(((*path).to_string(), "Windows Chrome"));
        }
    }
    if Path::new("/mnt/c/Windows/explorer.exe").is_file() {
        return Some(("/mnt/c/Windows/explorer.exe".to_string(), "Windows browser"));
    }
    if Path::new("/usr/bin/wslview").is_file() {
        return Some(("/usr/bin/wslview".to_string(), "Windows browser"));
    }
    if Path::new("/usr/bin/xdg-open").is_file() {
        return Some(("/usr/bin/xdg-open".to_string(), "browser"));
    }
    if Path::new("/usr/bin/open").is_file() {
        return Some(("/usr/bin/open".to_string(), "browser"));
    }
    None
}

/// Open an `http://` or `https://` URL in the host browser on a detached thread without blocking UI.
pub fn open_url(url: &str) -> Result<&'static str, String> {
    if !is_safe_http_url(url) {
        return Err("Only http:// and https:// links can be opened.".to_string());
    }
    let Some((exe, label)) = resolve_browser_launcher() else {
        return Err("No browser launcher found (set DESK_BROWSER to override).".to_string());
    };

    #[cfg(test)]
    {
        let _ = exe;
        return Ok(label);
    }

    #[cfg(not(test))]
    {
        let owned_url = url.to_string();
        let _ = std::thread::Builder::new()
            .name("open-url".into())
            .spawn(move || {
                let _ = Command::new(&exe)
                    .arg(&owned_url)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            });
        Ok(label)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    fn make_buf(lines: &[&str], width: u16) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, width, lines.len() as u16));
        for (i, line) in lines.iter().enumerate() {
            buf.set_string(0, i as u16, line, Style::default().fg(theme::TEXT));
        }
        buf
    }

    #[test]
    fn detects_github_pr_link_in_agy_output_and_strips_trailing_punctuation() {
        let lines = &[
            "  • PR: https://github.com/example/webapp/pull/348 (chore/sync-schema, waiting)",
            "  • Docs: (https://en.wikipedia.org/wiki/Rust_(programming_language)).",
        ];
        let mut buf = make_buf(lines, 100);
        let pane = Rect::new(0, 0, 100, 2);
        let hits = detect_and_style_links(&mut buf, &[pane], vec![]);

        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].url, "https://github.com/example/webapp/pull/348");
        assert!(hits[0].contains(12, 0));
        assert!(buf[(12, 0)].modifier.contains(Modifier::UNDERLINED));
        assert_eq!(buf[(12, 0)].fg, theme::BLUE);

        // Balanced parens inside Wikipedia URL preserved; outer wrapping `).` stripped!
        assert_eq!(
            hits[1].url,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
    }

    #[test]
    fn joins_soft_wrapped_urls_across_adjacent_pane_rows() {
        // 41-col narrow pane where URL wraps right at col 41 onto row 1 col 0.
        let mut buf = Buffer::empty(Rect::new(0, 0, 41, 2));
        buf.set_string(0, 0, "PR: https://github.com/example/webapp/pul", Style::default());
        buf.set_string(0, 1, "l/348/files?w=1 is ready", Style::default());
        let pane = Rect::new(0, 0, 41, 2);
        let hits = detect_and_style_links(&mut buf, &[pane], vec![]);

        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].url,
            "https://github.com/example/webapp/pull/348/files?w=1"
        );
        // Clickable on BOTH wrapped rows!
        assert!(hits[0].contains(10, 0));
        assert!(hits[0].contains(3, 1));
    }

    #[test]
    fn rejects_non_http_schemes_and_resolves_host_browser() {
        assert!(!is_safe_http_url("file:///etc/passwd"));
        assert!(!is_safe_http_url("javascript:alert(1)"));
        assert!(is_safe_http_url("https://github.com/example/webapp/pull/348"));
        if Path::new("/mnt/c/Program Files/Google/Chrome/Application/chrome.exe").is_file() {
            let (exe, label) = resolve_browser_launcher().expect("launcher");
            assert!(exe.ends_with("chrome.exe"), "got {exe}");
            assert_eq!(label, "Windows Chrome");
        }
    }
}
