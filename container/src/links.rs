use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::process::{Command, Stdio};
#[cfg(not(test))]
use std::sync::{Mutex, OnceLock};
#[cfg(not(test))]
use std::time::{Duration, Instant};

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
    for mut link in osc8_links {
        if link.spans.is_empty() {
            continue;
        }
        if is_safe_http_url(&link.url) {
            style_spans(buf, &link.spans, max_x, max_y);
            hits.push(link);
        } else if let Some(canon) = resolve_file_url_md(&link.url) {
            style_md_spans(buf, &link.spans, max_x, max_y);
            link.url = format!("md://{}", canon.display());
            hits.push(link);
        }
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

fn style_md_spans(buf: &mut Buffer, spans: &[(u16, u16, u16)], max_x: u16, max_y: u16) {
    for &(y, x0, x1) in spans {
        if y >= max_y {
            continue;
        }
        for x in x0..x1.min(max_x) {
            let cell = &mut buf[(x, y)];
            cell.modifier |= Modifier::UNDERLINED;
            cell.set_fg(theme::MINT);
        }
    }
}

fn resolve_file_url_md(url: &str) -> Option<PathBuf> {
    let raw = url
        .strip_prefix("file://localhost/")
        .map(|rest| format!("/{rest}"))
        .or_else(|| url.strip_prefix("file://").map(str::to_string))?;
    let clean_len = extract_md_path_len(&raw)?;
    let path = Path::new(&raw[..clean_len]);
    if !path.is_file() {
        return None;
    }
    Some(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

/// Scan every visible pane for existing `.md` / `.markdown` file paths (absolute, `~/...`,
/// `file:///...`, relative to that pane's stream directory or its immediate subdirectories, or
/// uniquely matching another registered Desk project), underline them in mint, and return
/// clickable `md://` `LinkHit` regions. Skips spans already covered by HTTP URLs.
pub fn detect_and_style_md_links(
    buf: &mut Buffer,
    pane_dirs: &[(Rect, Option<String>)],
    project_dirs: &[String],
    existing_hits: &[LinkHit],
) -> Vec<LinkHit> {
    let mut hits: Vec<LinkHit> = Vec::new();
    let mut frame_cache: HashMap<(Option<String>, String), Option<PathBuf>> = HashMap::new();
    let area = buf.area;
    let max_x = area.x.saturating_add(area.width);
    let max_y = area.y.saturating_add(area.height);

    for (pane, base_dir) in pane_dirs {
        let px0 = pane.x.max(area.x);
        let px1 = pane.x.saturating_add(pane.width).min(max_x);
        let py0 = pane.y.max(area.y);
        let py1 = pane.y.saturating_add(pane.height).min(max_y);
        if px1 <= px0 + 3 || py1 <= py0 {
            continue;
        }

        let mut y = py0;
        while y < py1 {
            let mut x = px0;
            while x < px1 {
                let sym = buf[(x, y)].symbol();
                let ch = sym.chars().next().unwrap_or(' ');
                if sym.chars().count() != 1 || !is_md_path_char(ch) {
                    x += 1;
                    continue;
                }

                let start_x = x;
                let mut raw = String::new();
                let mut positions: Vec<(u16, u16)> = Vec::new();
                let mut cur_y = y;
                let mut cur_x = x;

                for wrap_step in 0..2 {
                    while cur_x < px1 {
                        let s = buf[(cur_x, cur_y)].symbol();
                        let c = s.chars().next().unwrap_or(' ');
                        if s.chars().count() != 1 || !is_md_path_char(c) {
                            break;
                        }
                        raw.push(c);
                        positions.push((cur_y, cur_x));
                        cur_x += UnicodeWidthStr::width(s).max(1) as u16;
                    }
                    // Continue onto next line ONLY if the token reached the exact right edge of
                    // the pane and the next row starts immediately with a path char at `px0`.
                    if cur_x == px1
                        && cur_y + 1 < py1
                        && wrap_step == 0
                        && buf[(px0, cur_y + 1)]
                            .symbol()
                            .chars()
                            .next()
                            .is_some_and(is_md_path_char)
                    {
                        cur_y += 1;
                        cur_x = px0;
                    } else {
                        break;
                    }
                }

                let next_x = if cur_y > y { px1 } else { cur_x.max(start_x + 1) };

                if let Some(clean_len) = extract_md_path_len(&raw) {
                    let candidate = &raw[..clean_len];
                    if !candidate.contains("://") || candidate.starts_with("file://") {
                        let spans = positions_to_spans(&positions[..clean_len]);
                        let overlaps_existing = spans.iter().any(|&(sy, sx0, sx1)| {
                            (sx0..sx1).any(|cx| existing_hits.iter().any(|h| h.contains(cx, sy)))
                        });
                        if !overlaps_existing {
                            let cache_key = (base_dir.clone(), candidate.to_string());
                            let resolved = frame_cache
                                .entry(cache_key)
                                .or_insert_with(|| {
                                    resolve_existing_md_path_cached(
                                        candidate,
                                        base_dir.as_deref(),
                                        project_dirs,
                                    )
                                })
                                .clone();
                            if let Some(canon) = resolved {
                                style_md_spans(buf, &spans, max_x, max_y);
                                hits.push(LinkHit {
                                    url: format!("md://{}", canon.display()),
                                    spans,
                                });
                            }
                        }
                    }
                }
                x = next_x;
            }
            y += 1;
        }
    }

    hits
}

#[inline]
fn is_md_path_char(c: char) -> bool {
    c.is_ascii_graphic()
        && !matches!(
            c,
            '<' | '>'
                | '"'
                | '\''
                | '`'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '|'
                | ','
                | ';'
                | '?'
                | '='
        )
}

/// Returns the byte length of the clean `.md` / `.markdown` path prefix inside `raw`
/// (stripping trailing punctuation, optional `#fragment`, and optional `:line[:col]`),
/// or `None` if `raw` does not refer to a Markdown filename.
fn extract_md_path_len(raw: &str) -> Option<usize> {
    let mut s = raw;
    // Strip trailing prose punctuation
    while let Some(last) = s.chars().next_back() {
        if matches!(last, '.' | ':' | '!' | '?') {
            s = &s[..s.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    // Strip optional `#anchor`
    if let Some(idx) = s.find('#') {
        s = &s[..idx];
    }
    // Strip optional `:line` or `:line:col` suffix
    if let Some((prefix, tail)) = s.rsplit_once(':')
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        s = prefix;
        if let Some((prefix2, tail2)) = s.rsplit_once(':')
            && !tail2.is_empty()
            && tail2.bytes().all(|b| b.is_ascii_digit())
        {
            s = prefix2;
        }
    }

    let lower = s.to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".markdown")
        .or_else(|| lower.strip_suffix(".md"))?;
    // Require a real filename before `.md` (reject bare `.md` or `/.md`).
    let last_seg = stem.rsplit('/').next().unwrap_or("");
    if last_seg.is_empty() || last_seg == "." {
        return None;
    }
    Some(s.len())
}

fn resolve_existing_md_path_cached(
    candidate: &str,
    base_dir: Option<&str>,
    project_dirs: &[String],
) -> Option<PathBuf> {
    #[cfg(test)]
    {
        return resolve_existing_md_path(candidate, base_dir, project_dirs);
    }

    #[cfg(not(test))]
    {
        struct MdCache {
            entries: HashMap<(String, String), (Instant, Option<PathBuf>)>,
        }
        static CACHE: OnceLock<Mutex<MdCache>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| {
            Mutex::new(MdCache {
                entries: HashMap::new(),
            })
        });
        let key = (base_dir.unwrap_or("").to_string(), candidate.to_string());
        let now = Instant::now();
        if let Ok(guard) = cache.lock()
            && let Some((ts, val)) = guard.entries.get(&key)
            && now.duration_since(*ts) < Duration::from_secs(2)
        {
            return val.clone();
        }
        let resolved = resolve_existing_md_path(candidate, base_dir, project_dirs);
        if let Ok(mut guard) = cache.lock() {
            if guard.entries.len() > 512 {
                guard
                    .entries
                    .retain(|_, (ts, _)| now.duration_since(*ts) < Duration::from_secs(2));
            }
            guard.entries.insert(key, (now, resolved.clone()));
        }
        resolved
    }
}

fn is_generic_md_basename(candidate: &str) -> bool {
    matches!(
        candidate.to_ascii_lowercase().as_str(),
        "readme.md" | "changelog.md" | "license.md" | "contributing.md" | "todo.md" | "notes.md"
    )
}

fn resolve_existing_md_path(
    candidate: &str,
    base_dir: Option<&str>,
    project_dirs: &[String],
) -> Option<PathBuf> {
    let trimmed = candidate
        .strip_prefix("file://localhost")
        .or_else(|| candidate.strip_prefix("file://"))
        .unwrap_or(candidate);

    if trimmed.starts_with('/') {
        let path = PathBuf::from(trimmed);
        return path
            .is_file()
            .then(|| std::fs::canonicalize(&path).unwrap_or(path));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var("HOME").ok().filter(|h| !h.is_empty())?;
        let path = PathBuf::from(home).join(rest);
        return path
            .is_file()
            .then(|| std::fs::canonicalize(&path).unwrap_or(path));
    }

    // Tier 1: direct relative path under the active stream's directory.
    if let Some(base) = base_dir.filter(|d| !d.is_empty()) {
        let direct = Path::new(base).join(trimmed);
        if direct.is_file() {
            return Some(std::fs::canonicalize(&direct).unwrap_or(direct));
        }

        // Tier 2: 1-level subdirectory under the active stream's directory
        // (e.g. agent cd'd into `bookstack-export/` and printed `runbook.md`).
        if let Ok(rd) = std::fs::read_dir(base) {
            for ent in rd.flatten() {
                let name = ent.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with('.')
                    || matches!(
                        name_str.as_ref(),
                        "node_modules" | "target" | "_build" | "deps" | "venv" | "__pycache__"
                    )
                {
                    continue;
                }
                let sub = ent.path();
                if sub.is_dir() {
                    let cand = sub.join(trimmed);
                    if cand.is_file() {
                        return Some(std::fs::canonicalize(&cand).unwrap_or(cand));
                    }
                }
            }
        }
    }

    // Tier 3: distinctive path (contains `/` or non-generic filename) inside another registered
    // Desk project — e.g. cross-project references like `drafts/2026-12-05-ask.md`.
    if !is_generic_md_basename(trimmed) {
        let mut matches: Vec<PathBuf> = Vec::new();
        for pdir in project_dirs {
            if Some(pdir.as_str()) == base_dir || pdir.is_empty() {
                continue;
            }
            let cand = Path::new(pdir).join(trimmed);
            if cand.is_file() {
                matches.push(std::fs::canonicalize(&cand).unwrap_or(cand));
                if matches.len() > 1 {
                    break;
                }
            }
        }
        if matches.len() == 1 {
            return matches.pop();
        }
    }

    None
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Open a local Markdown file in the browser:
/// - When Desk's Phoenix server is connected, opens `/files?path=...` (full MDEx GFM viewer).
/// - In standalone mode, renders a clean self-contained dark HTML preview in `/tmp/desk-md-preview/`
///   and opens it directly in the host browser (handling WSL `wslpath -w` UNC URLs automatically).
pub fn open_md_file(
    abs_path: &str,
    desk_connected: bool,
    desk_url: &str,
) -> Result<&'static str, String> {
    let path = Path::new(abs_path);
    if !path.is_file() {
        return Err(format!("Markdown file not found: {abs_path}"));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !matches!(ext.as_str(), "md" | "markdown" | "mdx") {
        return Err("Only Markdown (.md / .markdown) files can be opened here.".into());
    }

    if desk_connected {
        let base = desk_url.trim_end_matches('/');
        let url = format!("{base}/files?path={}", percent_encode_query(abs_path));
        return open_url(&url);
    }

    let content =
        std::fs::read_to_string(path).map_err(|e| format!("Could not read {abs_path}: {e}"))?;
    let title = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Document");
    let preview_path = write_standalone_md_preview(abs_path, title, &content)?;
    open_local_preview_file(&preview_path)
}

fn write_standalone_md_preview(
    abs_path: &str,
    title: &str,
    markdown: &str,
) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join("desk-md-preview");
    std::fs::create_dir_all(&dir).map_err(|e| format!("Could not create preview dir: {e}"))?;
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in abs_path.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let out_path = dir.join(format!("{hash:016x}.html"));
    let html = render_standalone_markdown_html(title, abs_path, markdown);
    std::fs::write(&out_path, html).map_err(|e| format!("Could not write preview HTML: {e}"))?;
    Ok(out_path)
}

fn open_local_preview_file(preview_path: &Path) -> Result<&'static str, String> {
    let Some((exe, label)) = resolve_browser_launcher() else {
        return Err("No browser launcher found (set DESK_BROWSER to override).".to_string());
    };

    #[cfg(test)]
    {
        let _ = (exe, preview_path);
        return Ok(label);
    }

    #[cfg(not(test))]
    {
        let target_arg = if exe.starts_with("/mnt/c/") {
            wsl_path_to_file_url(preview_path)
                .unwrap_or_else(|| format!("file://{}", preview_path.display()))
        } else {
            format!("file://{}", preview_path.display())
        };
        let _ = std::thread::Builder::new()
            .name("open-md-preview".into())
            .spawn(move || {
                let _ = Command::new(&exe)
                    .arg(&target_arg)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            });
        Ok(label)
    }
}

#[cfg(not(test))]
fn wsl_path_to_file_url(path: &Path) -> Option<String> {
    let out = Command::new("wslpath").arg("-w").arg(path).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let win = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if win.is_empty() {
        return None;
    }
    let slashed = win.replace('\\', "/");
    if slashed.starts_with("//") {
        Some(format!("file:{slashed}"))
    } else {
        Some(format!("file:///{slashed}"))
    }
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn render_inline_md(s: &str) -> String {
    let escaped = html_escape(s);
    // Inline code spans first so markers inside backticks stay literal.
    let mut out = String::with_capacity(escaped.len() + 32);
    let mut rest = escaped.as_str();
    while let Some(start) = rest.find('`') {
        out.push_str(&format_inline_noncode(&rest[..start]));
        let after = &rest[start + 1..];
        if let Some(end) = after.find('`') {
            out.push_str("<code>");
            out.push_str(&after[..end]);
            out.push_str("</code>");
            rest = &after[end + 1..];
        } else {
            out.push('`');
            rest = after;
        }
    }
    out.push_str(&format_inline_noncode(rest));
    out
}

fn format_inline_noncode(s: &str) -> String {
    // Convert **bold** and [label](https://...) links cleanly.
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if s[i..].starts_with("**")
            && let Some(end) = s[i + 2..].find("**")
            && end > 0
        {
            out.push_str("<strong>");
            out.push_str(&s[i + 2..i + 2 + end]);
            out.push_str("</strong>");
            i += end + 4;
            continue;
        }
        if bytes[i] == b'['
            && let Some(mid) = s[i + 1..].find("](")
            && let Some(close) = s[i + 1 + mid + 2..].find(')')
        {
            let label = &s[i + 1..i + 1 + mid];
            let href = &s[i + 1 + mid + 2..i + 1 + mid + 2 + close];
            if href.starts_with("http://") || href.starts_with("https://") {
                out.push_str("<a href=\"");
                out.push_str(href);
                out.push_str("\" target=\"_blank\" rel=\"noopener\">");
                out.push_str(label);
                out.push_str("</a>");
                i = i + 1 + mid + 2 + close + 1;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_table_sep_line(line: &str) -> bool {
    let trimmed = line.trim().trim_matches('|');
    if !trimmed.contains('-') {
        return false;
    }
    trimmed.split('|').all(|cell| {
        let c = cell.trim();
        !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':'))
    })
}

fn split_table_cells(line: &str) -> Vec<&str> {
    let trimmed = line.trim();
    let inner = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .strip_suffix('|')
        .unwrap_or(trimmed);
    inner.split('|').map(str::trim).collect()
}

/// Lightweight zero-dependency Markdown → HTML renderer for standalone Core preview mode
/// (supports headings, GFM pipe tables, fenced code, blockquotes, task/bullet/numbered lists).
pub fn render_standalone_markdown_html(title: &str, abs_path: &str, md: &str) -> String {
    let lines: Vec<&str> = md.lines().collect();
    let mut body = String::with_capacity(md.len() + 512);
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block
        if trimmed.starts_with("```") {
            body.push_str("<pre><code>");
            i += 1;
            while i < lines.len() && !lines[i].trim().starts_with("```") {
                body.push_str(&html_escape(lines[i]));
                body.push('\n');
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            body.push_str("</code></pre>\n");
            continue;
        }

        // Horizontal rule
        if trimmed.len() >= 3
            && (trimmed.chars().all(|c| c == '-' || c == ' ')
                || trimmed.chars().all(|c| c == '*' || c == ' '))
            && trimmed.chars().filter(|&c| c == '-' || c == '*').count() >= 3
        {
            body.push_str("<hr/>\n");
            i += 1;
            continue;
        }

        // ATX Heading
        if let Some(level) = trimmed
            .bytes()
            .take_while(|&b| b == b'#')
            .count()
            .checked_sub(0)
            .filter(|&n| (1..=6).contains(&n) && trimmed.as_bytes().get(n) == Some(&b' '))
        {
            let text = trimmed[level + 1..].trim();
            body.push_str(&format!("<h{level}>{}</h{level}>\n", render_inline_md(text)));
            i += 1;
            continue;
        }

        // GFM Pipe Table
        if line.contains('|') && i + 1 < lines.len() && is_table_sep_line(lines[i + 1]) {
            let headers = split_table_cells(line);
            body.push_str("<div class=\"table-wrap\"><table><thead><tr>");
            for h in headers {
                body.push_str(&format!("<th>{}</th>", render_inline_md(h)));
            }
            body.push_str("</tr></thead><tbody>\n");
            i += 2;
            while i < lines.len() && lines[i].contains('|') && !lines[i].trim().is_empty() {
                body.push_str("<tr>");
                for cell in split_table_cells(lines[i]) {
                    body.push_str(&format!("<td>{}</td>", render_inline_md(cell)));
                }
                body.push_str("</tr>\n");
                i += 1;
            }
            body.push_str("</tbody></table></div>\n");
            continue;
        }

        // Blockquote
        if trimmed.starts_with('>') {
            body.push_str("<blockquote>");
            let mut q_lines = Vec::new();
            while i < lines.len() && lines[i].trim().starts_with('>') {
                let stripped = lines[i].trim().strip_prefix('>').unwrap_or("").trim_start();
                q_lines.push(render_inline_md(stripped));
                i += 1;
            }
            body.push_str(&format!("<p>{}</p></blockquote>\n", q_lines.join("<br/>")));
            continue;
        }

        // Unordered list / tasklist
        if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
            body.push_str("<ul>\n");
            while i < lines.len() {
                let t = lines[i].trim();
                let item = t.strip_prefix("- ").or_else(|| t.strip_prefix("* "));
                let Some(item) = item else { break };
                if let Some(rest) = item.strip_prefix("[x] ").or_else(|| item.strip_prefix("[X] ")) {
                    body.push_str(&format!(
                        "<li><input type=\"checkbox\" checked disabled/> {}</li>\n",
                        render_inline_md(rest)
                    ));
                } else if let Some(rest) = item.strip_prefix("[ ] ") {
                    body.push_str(&format!(
                        "<li><input type=\"checkbox\" disabled/> {}</li>\n",
                        render_inline_md(rest)
                    ));
                } else {
                    body.push_str(&format!("<li>{}</li>\n", render_inline_md(item)));
                }
                i += 1;
            }
            body.push_str("</ul>\n");
            continue;
        }

        // Ordered list
        if let Some((num, rest)) = trimmed.split_once(". ")
            && !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
        {
            let _ = rest;
            body.push_str("<ol>\n");
            while i < lines.len() {
                let t = lines[i].trim();
                let Some((n, r)) = t.split_once(". ") else {
                    break;
                };
                if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
                    break;
                }
                body.push_str(&format!("<li>{}</li>\n", render_inline_md(r)));
                i += 1;
            }
            body.push_str("</ol>\n");
            continue;
        }

        // Paragraph
        let mut p_lines = Vec::new();
        while i < lines.len() {
            let t = lines[i].trim();
            if t.is_empty()
                || t.starts_with('#')
                || t.starts_with("```")
                || t.starts_with('>')
                || t.starts_with("- ")
                || t.starts_with("* ")
                || (lines[i].contains('|')
                    && i + 1 < lines.len()
                    && is_table_sep_line(lines[i + 1]))
            {
                break;
            }
            p_lines.push(render_inline_md(t));
            i += 1;
        }
        body.push_str(&format!("<p>{}</p>\n", p_lines.join(" ")));
    }

    let raw_esc = html_escape(md);
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width, initial-scale=1"/>
<title>{title_esc} · Desk Preview</title>
<style>
:root{{--bg:#0F1113;--card:#15181C;--raised:#1C2026;--line:#262B33;--text:#E6E9EF;--quiet:#9DA5B4;--muted:#6C7484;--amber:#E5A93B;--mint:#4EC994;--blue:#6CB2FF}}
*{{box-sizing:border-box}}
body{{margin:0;background:var(--bg);color:var(--text);font-family:system-ui,-apple-system,sans-serif;line-height:1.65}}
.bar{{position:sticky;top:0;background:rgba(15,17,19,.92);backdrop-filter:blur(8px);border-bottom:1px solid var(--line);padding:10px 18px;display:flex;justify-content:space-between;align-items:center;gap:12px}}
.path{{font-size:13px;color:var(--quiet);font-family:ui-monospace,monospace;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}}
.btn{{border:1px solid var(--line);background:var(--raised);color:var(--text);font-size:12px;padding:5px 10px;border-radius:6px;cursor:pointer}}
.btn:hover{{border-color:var(--muted)}}
.shell{{max-width:940px;margin:20px auto 56px;padding:0 16px}}
.card{{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:26px 30px}}
.hidden{{display:none}}
h1,h2,h3{{color:#F4F6FA;line-height:1.3}}
h1{{border-bottom:1px solid var(--line);padding-bottom:.3em}}
h3{{color:var(--amber)}}
a{{color:var(--blue);text-decoration:none}} a:hover{{text-decoration:underline}}
code{{font-family:ui-monospace,monospace;font-size:.88em;background:var(--raised);color:#F0C674;padding:2px 5px;border-radius:4px}}
pre{{position:relative;background:#0D0F12;border:1px solid var(--line);border-radius:8px;padding:14px 16px;overflow-x:auto;font-family:ui-monospace,monospace;font-size:13px}}
pre code{{background:transparent;color:inherit;padding:0}}
blockquote{{position:relative;margin:1em 0;padding:10px 44px 10px 16px;border-left:3px solid var(--amber);background:rgba(229,169,59,.05);border-radius:0 8px 8px 0}}
.table-wrap{{overflow-x:auto;border:1px solid var(--line);border-radius:8px;margin:1em 0}}
table{{width:100%;border-collapse:collapse;font-size:13.5px}}
th{{background:var(--raised);text-align:left;padding:9px 12px;border-bottom:1px solid var(--line)}}
td{{padding:9px 12px;border-bottom:1px solid rgba(38,43,51,.75);vertical-align:top}}
.chip{{position:absolute;top:8px;right:8px;border:1px solid var(--line);background:var(--raised);color:var(--quiet);font-size:11px;padding:3px 8px;border-radius:5px;cursor:pointer}}
</style>
</head>
<body>
<header class="bar"><span class="path">{path_esc}</span><div><button class="btn" id="tog">Raw</button> <button class="btn" id="cp">Copy Markdown</button></div></header>
<main class="shell"><article class="card"><div id="v">{body}</div><pre id="r" class="hidden"><code>{raw_esc}</code></pre></article></main>
<textarea id="src" style="position:absolute;left:-9999px">{raw_esc}</textarea>
<script>
const cp=(t,b,l)=>navigator.clipboard&&navigator.clipboard.writeText(t).then(()=>{{b.textContent='Copied ✓';setTimeout(()=>b.textContent=l,1300)}});
document.getElementById('cp').onclick=e=>cp(document.getElementById('src').value,e.target,'Copy Markdown');
document.getElementById('tog').onclick=e=>{{const r=document.getElementById('r'),v=document.getElementById('v'),s=!r.classList.contains('hidden');r.classList.toggle('hidden',s);v.classList.toggle('hidden',!s);e.target.textContent=s?'Raw':'Rendered'}};
document.querySelectorAll('#v pre,#v blockquote').forEach(el=>{{const b=document.createElement('button');b.className='chip';b.textContent='Copy';b.onclick=()=>{{const c=el.cloneNode(true);c.querySelectorAll('.chip').forEach(x=>x.remove());cp(c.innerText.trim(),b,'Copy')}};el.appendChild(b)}});
</script>
</body>
</html>"#,
        title_esc = html_escape(title),
        path_esc = html_escape(abs_path),
    )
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

    #[test]
    fn detects_existing_md_files_inside_tables_and_backticks_without_false_positives() {
        let tmp = std::env::temp_dir().join(format!(
            "desk-md-links-test-{}",
            std::process::id()
        ));
        let proj_a = tmp.join("proj-a");
        let proj_b = tmp.join("proj-b");
        let sub_a = proj_a.join("export");
        let drafts_b = proj_b.join("drafts");
        let _ = std::fs::create_dir_all(&sub_a);
        let _ = std::fs::create_dir_all(&drafts_b);
        let readme = proj_a.join("README.md");
        let runbook = sub_a.join("runbook.md");
        let draft_b = drafts_b.join("2026-12-05-ask.md");
        std::fs::write(&readme, "# Readme\n").unwrap();
        std::fs::write(&runbook, "# Runbook\n").unwrap();
        std::fs::write(&draft_b, "# Draft Ask\n").unwrap();

        let query_line = format!("  Query link: /files?path={} and runbook.md", readme.display());
        let lines = &[
            "│ README.md                    │ Updated checklist                       │",
            "│ drafts/2026-12-05-ask.md     │ Review `README.md:12` & missing.md      │",
            "  Web link: https://example.com/README.md (keep as HTTP URL)",
            query_line.as_str(),
        ];
        let mut buf = make_buf(lines, 140);
        let pane = Rect::new(0, 0, 140, 4);
        let http_hits = detect_and_style_links(&mut buf, &[pane], vec![]);
        let proj_dirs = vec![
            proj_a.to_string_lossy().into_owned(),
            proj_b.to_string_lossy().into_owned(),
        ];
        let md_hits = detect_and_style_md_links(
            &mut buf,
            &[(pane, Some(proj_a.to_string_lossy().into_owned()))],
            &proj_dirs,
            &http_hits,
        );

        assert_eq!(http_hits.len(), 1);
        assert_eq!(http_hits[0].url, "https://example.com/README.md");

        // Expect:
        // 0: README.md (row 0, Tier 1 in proj-a)
        // 1: drafts/2026-12-05-ask.md (row 1, Tier 3 cross-project match in proj-b!)
        // 2: README.md:12 (row 1, Tier 1 in proj-a)
        // 3: /files?path=<readme> (row 3, delimiter `=` extracts abs path!)
        // 4: runbook.md (row 3, Tier 2 1-level subdir `export/runbook.md`!)
        assert_eq!(md_hits.len(), 5, "got {md_hits:?}");
        let canon_readme = std::fs::canonicalize(&readme).unwrap();
        let canon_runbook = std::fs::canonicalize(&runbook).unwrap();
        let canon_draft = std::fs::canonicalize(&draft_b).unwrap();
        assert_eq!(md_hits[0].url, format!("md://{}", canon_readme.display()));
        assert_eq!(md_hits[1].url, format!("md://{}", canon_draft.display()));
        assert_eq!(md_hits[2].url, format!("md://{}", canon_readme.display()));
        assert_eq!(md_hits[3].url, format!("md://{}", canon_readme.display()));
        assert_eq!(md_hits[4].url, format!("md://{}", canon_runbook.display()));
        assert_eq!(buf[(3, 0)].fg, theme::MINT);
        assert!(buf[(3, 0)].modifier.contains(Modifier::UNDERLINED));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn renders_standalone_markdown_preview_with_tables_and_escapes_html() {
        let md = "# Summary\n\n| File | Change |\n| --- | --- |\n| `README.md` | **Updated** <script>alert(1)</script> |\n\n> Copyable draft\n";
        let html = render_standalone_markdown_html("README.md", "/tmp/demo/README.md", md);
        assert!(html.contains("<h1>Summary</h1>"));
        assert!(html.contains("<div class=\"table-wrap\"><table>"));
        assert!(html.contains("<td><code>README.md</code></td>"));
        assert!(html.contains("<strong>Updated</strong>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("<blockquote><p>Copyable draft</p></blockquote>"));
    }
}
