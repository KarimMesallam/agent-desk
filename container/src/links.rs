use std::collections::HashMap;
use std::path::{Path, PathBuf};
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
        } else if let Some((canon, fragment)) = resolve_file_url_path(&link.url) {
            if is_markdown_path(&canon) {
                style_md_spans(buf, &link.spans, max_x, max_y);
            } else {
                style_code_file_spans(buf, &link.spans, max_x, max_y);
            }
            link.url = format_deskfile_url(&canon, fragment.as_deref());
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

                // Collect raw URL characters across this row and up to 5 soft-wrapped continuation rows
                // (including indented wraps like Claude Code's 2-space left margin on narrow mobile screens).
                let line_indent = leading_space_indent(buf, y, px0, px1);
                let mut raw = String::new();
                let mut cell_positions: Vec<(u16, u16)> = Vec::new();
                let mut cur_y = y;
                let mut cur_x = x;

                for wrap_step in 0..6 {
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
                    if wrap_step < 5
                        && let Some(next_x) = soft_wrap_continuation_x(
                            buf,
                            (cur_x, cur_y),
                            (px0, px1, py1),
                            line_indent,
                        )
                    {
                        cur_y += 1;
                        cur_x = next_x;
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

fn leading_space_indent(buf: &Buffer, y: u16, px0: u16, px1: u16) -> u16 {
    let limit = px0.saturating_add(8).min(px1);
    let mut x = px0;
    while x < limit && buf[(x, y)].symbol() == " " {
        x += 1;
    }
    x - px0
}

fn is_markdown_bullet(buf: &Buffer, x: u16, y: u16, px1: u16) -> bool {
    if x + 1 >= px1 {
        return false;
    }
    matches!(buf[(x, y)].symbol(), "-" | "*" | "+") && buf[(x + 1, y)].symbol() == " "
}

fn is_label_token(buf: &Buffer, x: u16, y: u16, px1: u16) -> bool {
    let mut cx = x;
    let mut letters = 0u16;
    while cx < px1 && letters < 24 {
        let sym = buf[(cx, y)].symbol();
        if sym.len() == 1 && sym.as_bytes()[0].is_ascii_alphabetic() {
            letters += 1;
            cx += 1;
        } else {
            break;
        }
    }
    letters > 0
        && cx < px1
        && buf[(cx, y)].symbol() == ":"
        && (cx + 1 == px1 || buf[(cx + 1, y)].symbol() == " ")
}

fn soft_wrap_continuation_x(
    buf: &Buffer,
    (cur_x, cur_y): (u16, u16),
    (px0, px1, py1): (u16, u16, u16),
    line_indent: u16,
) -> Option<u16> {
    if cur_x != px1 || cur_y + 1 >= py1 {
        return None;
    }
    let next_y = cur_y + 1;
    let max_indent = px0.saturating_add(line_indent).saturating_add(4).min(px1);
    let mut next_x = px0;
    while next_x < max_indent && buf[(next_x, next_y)].symbol() == " " {
        next_x += 1;
    }
    if next_x >= px1 {
        return None;
    }
    let sym = buf[(next_x, next_y)].symbol();
    if sym.chars().count() != 1 || !sym.chars().next().is_some_and(is_url_char) {
        return None;
    }
    if starts_with_scheme(buf, next_x, next_y, px1)
        || is_markdown_bullet(buf, next_x, next_y, px1)
        || is_label_token(buf, next_x, next_y, px1)
    {
        return None;
    }
    Some(next_x)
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

fn style_code_file_spans(buf: &mut Buffer, spans: &[(u16, u16, u16)], max_x: u16, max_y: u16) {
    const FILE_ACCENT: ratatui::style::Color = ratatui::style::Color::Rgb(0x88, 0xC0, 0xD0);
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
                cell.set_fg(FILE_ACCENT);
            }
        }
    }
}

fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "md" | "markdown" | "mdx"))
}

fn is_image_extension(ext: &str) -> bool {
    matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg")
}

fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| is_image_extension(&ext.to_ascii_lowercase()))
}

fn is_viewable_file(path: &Path) -> bool {
    is_image_path(path) || is_likely_text_file(path)
}

fn is_binary_extension(ext: &str) -> bool {
    matches!(
        ext,
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "bmp"
            | "webp"
            | "ico"
            | "pdf"
            | "zip"
            | "gz"
            | "tar"
            | "bz2"
            | "xz"
            | "7z"
            | "wasm"
            | "so"
            | "dylib"
            | "dll"
            | "exe"
            | "bin"
            | "o"
            | "a"
            | "pyc"
            | "class"
            | "jar"
            | "db"
            | "sqlite"
            | "sqlite3"
            | "mp3"
            | "mp4"
            | "wav"
            | "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "eot"
    )
}

fn is_known_text_extension(ext: &str) -> bool {
    matches!(
        ext,
        "md" | "markdown"
            | "mdx"
            | "txt"
            | "json"
            | "jsonl"
            | "toml"
            | "yml"
            | "yaml"
            | "rs"
            | "py"
            | "ex"
            | "exs"
            | "heex"
            | "eex"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "css"
            | "scss"
            | "sass"
            | "html"
            | "htm"
            | "sql"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "php"
            | "go"
            | "rb"
            | "java"
            | "kt"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "cc"
            | "xml"
            | "csv"
            | "tsv"
            | "ini"
            | "conf"
            | "cfg"
            | "log"
            | "diff"
            | "patch"
            | "tf"
            | "nix"
            | "lua"
            | "svelte"
            | "vue"
            | "astro"
            | "prisma"
            | "graphql"
            | "proto"
            | "env"
    )
}

fn is_known_extensionless_filename(name: &str) -> bool {
    matches!(
        name,
        "Makefile" | "Dockerfile" | "Procfile" | "Justfile" | "Gemfile" | "Rakefile" | "LICENSE"
    )
}

fn is_likely_text_file(path: &Path) -> bool {
    if let Some(ext) = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
    {
        if is_binary_extension(&ext) {
            return false;
        }
        if is_known_text_extension(&ext) {
            return true;
        }
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    use std::io::Read;
    let mut buf = [0u8; 512];
    match f.read(&mut buf) {
        Ok(n) => !buf[..n].contains(&0),
        Err(_) => false,
    }
}

fn format_deskfile_url(canon: &Path, fragment: Option<&str>) -> String {
    match fragment {
        Some(frag) if !frag.is_empty() => format!("deskfile://{}#{frag}", canon.display()),
        _ => format!("deskfile://{}", canon.display()),
    }
}

fn resolve_file_url_path(url: &str) -> Option<(PathBuf, Option<String>)> {
    let raw = url
        .strip_prefix("file://localhost/")
        .map(|rest| format!("/{rest}"))
        .or_else(|| url.strip_prefix("file://").map(str::to_string))?;
    let (clean_len, fragment) = extract_file_path_and_line(&raw)?;
    let path = Path::new(&raw[..clean_len]);
    if !path.is_file() || !is_viewable_file(path) {
        return None;
    }
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Some((canon, fragment))
}

/// Scan every visible pane for existing local text/Markdown file paths (relative to that pane's
/// stream directory or its 1-level subdirectories, absolute, `~/...`, `file:///...`, or uniquely
/// matching another registered Desk project), including optional `:line[:col]` or `#L<n>[-L<m>]`
/// anchors. Styles Markdown files in mint + underline and other files underlined, returning
/// clickable `deskfile://` `LinkHit` regions. Skips spans already covered by HTTP URLs.
pub fn detect_and_style_file_links(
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
        if px1 <= px0 + 2 || py1 <= py0 {
            continue;
        }

        let mut y = py0;
        while y < py1 {
            let mut x = px0;
            while x < px1 {
                let sym = buf[(x, y)].symbol();
                let ch = sym.chars().next().unwrap_or(' ');
                if sym.chars().count() != 1 || !is_file_path_char(ch) {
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
                        if s.chars().count() != 1 || !is_file_path_char(c) {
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
                            .is_some_and(is_file_path_char)
                    {
                        cur_y += 1;
                        cur_x = px0;
                    } else {
                        break;
                    }
                }

                let next_x = if cur_y > y { px1 } else { cur_x.max(start_x + 1) };

                if let Some((clean_len, fragment)) = extract_file_path_and_line(&raw) {
                    let candidate = &raw[..clean_len];
                    if !candidate.contains("://") || candidate.starts_with("file://") {
                        // Highlight up through any `:line` / `#L42` suffix so clicking the line
                        // number works too, trimming only trailing prose punctuation.
                        let span_len = trim_trailing_prose_len(&raw).max(clean_len);
                        let spans = positions_to_spans(&positions[..span_len]);
                        let overlaps_existing = spans.iter().any(|&(sy, sx0, sx1)| {
                            (sx0..sx1).any(|cx| existing_hits.iter().any(|h| h.contains(cx, sy)))
                        });
                        if !overlaps_existing {
                            let cache_key = (base_dir.clone(), candidate.to_string());
                            let resolved = frame_cache
                                .entry(cache_key)
                                .or_insert_with(|| {
                                    resolve_existing_file_path_cached(
                                        candidate,
                                        base_dir.as_deref(),
                                        project_dirs,
                                    )
                                })
                                .clone();
                            if let Some(canon) = resolved {
                                if is_markdown_path(&canon) {
                                    style_md_spans(buf, &spans, max_x, max_y);
                                } else {
                                    style_code_file_spans(buf, &spans, max_x, max_y);
                                }
                                hits.push(LinkHit {
                                    url: format_deskfile_url(&canon, fragment.as_deref()),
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
fn is_file_path_char(c: char) -> bool {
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

fn trim_trailing_prose_len(raw: &str) -> usize {
    let mut s = raw;
    while let Some(last) = s.chars().next_back() {
        if matches!(last, '.' | ':' | '!' | '?') {
            s = &s[..s.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    s.len()
}

fn parse_line_fragment(frag: &str) -> Option<String> {
    let f = frag.strip_prefix('L').or_else(|| frag.strip_prefix('l'))?;
    if let Some((a, b)) = f.split_once('-') {
        let b_num = b.strip_prefix('L').or_else(|| b.strip_prefix('l')).unwrap_or(b);
        if !a.is_empty()
            && !b_num.is_empty()
            && a.bytes().all(|c| c.is_ascii_digit())
            && b_num.bytes().all(|c| c.is_ascii_digit())
        {
            return Some(format!("L{a}-L{b_num}"));
        }
        return None;
    }
    if !f.is_empty() && f.bytes().all(|c| c.is_ascii_digit()) {
        return Some(format!("L{f}"));
    }
    None
}

/// Returns `(path_byte_len, optional_L_anchor)` if `raw` looks like a plausible text/code/Markdown
/// file path (before touching disk), or `None` for non-path tokens and obvious binaries.
fn extract_file_path_and_line(raw: &str) -> Option<(usize, Option<String>)> {
    let mut s = &raw[..trim_trailing_prose_len(raw)];
    let mut fragment: Option<String> = None;

    // Extract optional `#L42` / `#L42-L55` or strip other `#anchor`
    if let Some(idx) = s.find('#') {
        let frag = &s[idx + 1..];
        fragment = parse_line_fragment(frag);
        s = &s[..idx];
    }

    // Extract optional `:line` or `:line:col` suffix
    if let Some((prefix, tail)) = s.rsplit_once(':')
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        let mut line_str = tail;
        s = prefix;
        if let Some((prefix2, tail2)) = s.rsplit_once(':')
            && !tail2.is_empty()
            && tail2.bytes().all(|b| b.is_ascii_digit())
        {
            line_str = tail2;
            s = prefix2;
        }
        if fragment.is_none() {
            fragment = Some(format!("L{line_str}"));
        }
    }

    let check_part = s
        .strip_prefix("file://localhost")
        .or_else(|| s.strip_prefix("file://"))
        .unwrap_or(s);

    if check_part.len() < 3
        || check_part.starts_with('-')
        || check_part.ends_with('/')
        || check_part.ends_with('.')
        || check_part.contains("://")
    {
        return None;
    }

    let last_seg = check_part.rsplit('/').next().unwrap_or("");
    if last_seg.is_empty() || last_seg == "." || last_seg == ".." {
        return None;
    }
    if !last_seg.bytes().any(|b| b.is_ascii_alphanumeric()) {
        return None;
    }

    let ext = last_seg
        .rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map(|(_, e)| e.to_ascii_lowercase());

    if let Some(ref e) = ext
        && !is_image_extension(e)
        && is_binary_extension(e)
    {
        return None;
    }

    let plausible = if check_part.contains('/') {
        true
    } else if let Some(ref e) = ext {
        is_known_text_extension(e) || is_image_extension(e)
    } else {
        is_known_extensionless_filename(last_seg)
    };

    if !plausible {
        return None;
    }

    Some((s.len(), fragment))
}

fn resolve_existing_file_path_cached(
    candidate: &str,
    base_dir: Option<&str>,
    project_dirs: &[String],
) -> Option<PathBuf> {
    #[cfg(test)]
    {
        resolve_existing_file_path(candidate, base_dir, project_dirs)
    }

    #[cfg(not(test))]
    {
        struct FileCache {
            entries: HashMap<(String, String), (Instant, Option<PathBuf>)>,
        }
        static CACHE: OnceLock<Mutex<FileCache>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| {
            Mutex::new(FileCache {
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
        let resolved = resolve_existing_file_path(candidate, base_dir, project_dirs);
        if let Ok(mut guard) = cache.lock() {
            if guard.entries.len() > 1024 {
                guard
                    .entries
                    .retain(|_, (ts, _)| now.duration_since(*ts) < Duration::from_secs(2));
            }
            guard.entries.insert(key, (now, resolved.clone()));
        }
        resolved
    }
}

fn is_generic_basename(candidate: &str) -> bool {
    if candidate.contains('/') {
        return false;
    }
    matches!(
        candidate.to_ascii_lowercase().as_str(),
        "readme.md"
            | "changelog.md"
            | "license.md"
            | "license"
            | "contributing.md"
            | "todo.md"
            | "notes.md"
            | "index.ts"
            | "index.tsx"
            | "index.js"
            | "main.rs"
            | "lib.rs"
            | "mod.rs"
            | "main.py"
            | "__init__.py"
            | "package.json"
            | "tsconfig.json"
            | "cargo.toml"
            | "mix.exs"
            | "makefile"
            | "dockerfile"
    )
}

fn verify_text_file(path: PathBuf) -> Option<PathBuf> {
    if !path.is_file() || !is_viewable_file(&path) {
        return None;
    }
    Some(std::fs::canonicalize(&path).unwrap_or(path))
}

fn resolve_existing_file_path(
    candidate: &str,
    base_dir: Option<&str>,
    project_dirs: &[String],
) -> Option<PathBuf> {
    let trimmed = candidate
        .strip_prefix("file://localhost")
        .or_else(|| candidate.strip_prefix("file://"))
        .unwrap_or(candidate);

    if trimmed.starts_with('/') {
        return verify_text_file(PathBuf::from(trimmed));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var("HOME").ok().filter(|h| !h.is_empty())?;
        return verify_text_file(PathBuf::from(home).join(rest));
    }

    // Tier 1: direct relative path under the active stream's directory.
    if let Some(base) = base_dir.filter(|d| !d.is_empty()) {
        if let Some(found) = verify_text_file(Path::new(base).join(trimmed)) {
            return Some(found);
        }

        // Tier 2: 1-level subdirectory under the active stream's directory
        // (e.g. agent cd'd into `bookstack-export/` or `container/` and printed a relative path).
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
                if sub.is_dir()
                    && let Some(found) = verify_text_file(sub.join(trimmed))
                {
                    return Some(found);
                }
            }
        }
    }

    // Tier 3: distinctive path (contains `/` or non-generic filename) inside another registered
    // Desk project — e.g. cross-project references like `drafts/2026-12-05-ask.md`.
    if !is_generic_basename(trimmed) {
        let mut matches: Vec<PathBuf> = Vec::new();
        for pdir in project_dirs {
            if Some(pdir.as_str()) == base_dir || pdir.is_empty() {
                continue;
            }
            if let Some(found) = verify_text_file(Path::new(pdir).join(trimmed)) {
                matches.push(found);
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

/// Open a local Markdown or text/code file in the browser (with optional `#L42` / `#L42-L55` anchor):
/// - When Desk's Phoenix server is connected, opens `/files?path=...[#L...]` (full MDEx viewer or
///   line-numbered code viewer with automatic hash-line highlighting).
/// - In standalone mode, renders a clean self-contained dark HTML preview in `/tmp/desk-md-preview/`
///   and opens it directly in the host browser (handling WSL `wslpath -w` UNC URLs automatically).
pub fn open_file_link(
    spec: &str,
    desk_connected: bool,
    desk_url: &str,
) -> Result<&'static str, String> {
    let (abs_path, fragment) = match spec.split_once('#') {
        Some((p, f)) if !f.is_empty() => (p, Some(f)),
        _ => (spec, None),
    };
    let path = Path::new(abs_path);
    if !path.is_file() {
        return Err(format!("File not found: {abs_path}"));
    }
    let is_image = is_image_path(path);
    if !is_image && !is_likely_text_file(path) {
        return Err("Binary files cannot be opened in the viewer.".into());
    }

    if !is_image && !is_markdown_path(path) && crate::config::code_opener() == "editor" {
        let template = crate::config::effective_editor_cmd();
        return open_in_editor(&template, abs_path, fragment);
    }

    if desk_connected {
        let base = desk_url.trim_end_matches('/');
        let hash = fragment.map(|f| format!("#{f}")).unwrap_or_default();
        let url = format!("{base}/files?path={}{hash}", percent_encode_query(abs_path));
        return open_url(&url);
    }

    #[cfg(not(test))]
    if is_ssh_session() && std::env::var("DESK_BROWSER").ok().filter(|v| !v.trim().is_empty()).is_none() {
        crate::terminal_guard::emit_osc52(abs_path);
        return Ok("phone clipboard (path)");
    }

    if is_image {
        return open_local_preview_file(path, None);
    }

    let content =
        std::fs::read_to_string(path).map_err(|e| format!("Could not read {abs_path}: {e}"))?;
    let title = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Document");
    let preview_path = write_standalone_file_preview(abs_path, title, &content, is_markdown_path(path))?;
    open_local_preview_file(&preview_path, fragment)
}

fn write_standalone_file_preview(
    abs_path: &str,
    title: &str,
    content: &str,
    is_md: bool,
) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join("desk-md-preview");
    std::fs::create_dir_all(&dir).map_err(|e| format!("Could not create preview dir: {e}"))?;
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in abs_path.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let out_path = dir.join(format!("{hash:016x}.html"));
    let html = if is_md {
        render_standalone_markdown_html(title, abs_path, content)
    } else {
        render_standalone_code_html(title, abs_path, content)
    };
    std::fs::write(&out_path, html).map_err(|e| format!("Could not write preview HTML: {e}"))?;
    Ok(out_path)
}

fn render_standalone_code_html(title: &str, abs_path: &str, content: &str) -> String {
    let mut rows = String::with_capacity(content.len() * 2 + 256);
    for (idx, line) in content.lines().enumerate() {
        let n = idx + 1;
        let safe = if line.is_empty() {
            " ".to_string()
        } else {
            html_escape(line)
        };
        rows.push_str(&format!(
            "<tr id=\"L{n}\"><td class=\"ln\"><a href=\"#L{n}\">{n}</a></td><td class=\"lc\">{safe}</td></tr>\n"
        ));
    }
    let raw_esc = html_escape(content);
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width, initial-scale=1"/>
<title>{title_esc} · Desk Preview</title>
<style>
:root{{--bg:#0F1113;--card:#15181C;--raised:#1C2026;--line:#262B33;--text:#E6E9EF;--quiet:#9DA5B4;--muted:#6C7484;--amber:#E5A93B}}
*{{box-sizing:border-box}}
body{{margin:0;background:var(--bg);color:var(--text);font-family:system-ui,-apple-system,sans-serif}}
.bar{{position:sticky;top:0;background:rgba(15,17,19,.92);backdrop-filter:blur(8px);border-bottom:1px solid var(--line);padding:10px 18px;display:flex;justify-content:space-between;align-items:center;gap:12px}}
.path{{font-size:13px;color:var(--quiet);font-family:ui-monospace,monospace;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}}
.btn{{border:1px solid var(--line);background:var(--raised);color:var(--text);font-size:12px;padding:5px 10px;border-radius:6px;cursor:pointer}}
.shell{{max-width:1040px;margin:18px auto 56px;padding:0 16px}}
.wrap{{overflow-x:auto;background:#0D0F12;border:1px solid var(--line);border-radius:10px}}
table{{width:100%;border-collapse:collapse;font-family:ui-monospace,monospace;font-size:13px;line-height:1.55}}
tr.hit{{background:rgba(229,169,59,.16)}}
td.ln{{width:1%;min-width:44px;padding:0 12px 0 10px;text-align:right;color:var(--muted);user-select:none;border-right:1px solid rgba(38,43,51,.7)}}
td.ln a{{color:inherit;text-decoration:none}} td.ln a:hover{{color:var(--amber)}}
td.lc{{padding:0 16px 0 14px;white-space:pre}}
</style>
</head>
<body>
<header class="bar"><span class="path">{path_esc}</span><button class="btn" id="cp">Copy File</button></header>
<main class="shell"><div class="wrap"><table><tbody>{rows}</tbody></table></div></main>
<textarea id="src" style="position:absolute;left:-9999px">{raw_esc}</textarea>
<script>
document.getElementById('cp').onclick=e=>navigator.clipboard&&navigator.clipboard.writeText(document.getElementById('src').value).then(()=>{{e.target.textContent='Copied ✓';setTimeout(()=>e.target.textContent='Copy File',1300)}});
const hi=()=>{{document.querySelectorAll('tr.hit').forEach(r=>r.classList.remove('hit'));const m=/^#L(\d+)(?:-L?(\d+))?$/.exec(location.hash||'');if(!m)return;let a=+m[1],b=m[2]?+m[2]:a,f=null;if(b<a)[a,b]=[b,a];for(let n=a;n<=b;n++){{const r=document.getElementById('L'+n);if(r){{r.classList.add('hit');if(!f)f=r}}}}if(f)f.scrollIntoView({{block:'center'}})}};
hi();window.addEventListener('hashchange',hi);
</script>
</body>
</html>"#,
        title_esc = html_escape(title),
        path_esc = html_escape(abs_path),
    )
}

fn open_local_preview_file(
    preview_path: &Path,
    fragment: Option<&str>,
) -> Result<&'static str, String> {
    let Some((exe, label)) = resolve_browser_launcher() else {
        return Err("No browser launcher found (set DESK_BROWSER to override).".to_string());
    };

    #[cfg(test)]
    {
        let _ = (exe, preview_path, fragment);
        Ok(label)
    }

    #[cfg(not(test))]
    {
        let base_url = if exe.starts_with("/mnt/c/") {
            wsl_path_to_file_url(preview_path)
                .unwrap_or_else(|| format!("file://{}", preview_path.display()))
        } else {
            format!("file://{}", preview_path.display())
        };
        let target_arg = match fragment {
            Some(f) if !f.is_empty() => format!("{base_url}#{f}"),
            _ => base_url,
        };
        let _ = std::thread::Builder::new()
            .name("open-file-preview".into())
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

fn build_editor_command(
    template: &str,
    abs_path: &str,
    fragment: Option<&str>,
) -> Result<(String, Vec<String>), String> {
    let line_num = fragment
        .and_then(|f| f.strip_prefix('L').or_else(|| f.strip_prefix('l')))
        .map(|rest| rest.split('-').next().unwrap_or("1"))
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));

    let raw_words = crate::config::split_shell_words(template)
        .map_err(|e| format!("Invalid editor command quoting: {e}"))?;
    if raw_words.is_empty() {
        return Err("Editor command is empty (configure in Settings -> Interface & Files).".into());
    }
    let mut has_path = false;
    let mut words: Vec<String> = Vec::with_capacity(raw_words.len() + 1);
    for w in raw_words {
        if w.contains("{path}") {
            has_path = true;
        }
        let replaced = if let Some(ln) = line_num {
            w.replace("{path}", abs_path).replace("{line}", ln)
        } else {
            w.replace(":{line}", "")
                .replace("{line}", "1")
                .replace("{path}", abs_path)
        };
        words.push(replaced);
    }
    if !has_path {
        words.push(abs_path.to_string());
    }
    let exe = words.remove(0);
    Ok((exe, words))
}

fn spawn_editor_command(exe: &str, args: &[String]) -> Result<&'static str, String> {
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Could not launch editor '{exe}': {e}"))?;
    let _ = std::thread::Builder::new()
        .name("reap-editor".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok("editor")
}

fn open_in_editor(
    template: &str,
    abs_path: &str,
    fragment: Option<&str>,
) -> Result<&'static str, String> {
    let (exe, args) = build_editor_command(template, abs_path, fragment)?;

    #[cfg(test)]
    {
        let _ = (exe, args);
        Ok("editor")
    }

    #[cfg(not(test))]
    {
        spawn_editor_command(&exe, &args)
    }
}

/// Resolve the browser launcher across macOS (`open`), WSL (Windows Chrome / `explorer.exe` / `wslview`),
/// and Linux (`xdg-open`), with `$DESK_BROWSER` and `config.json` `files.browser` taking precedence.
pub fn resolve_browser_launcher() -> Option<(String, &'static str)> {
    if let Ok(custom) = std::env::var("DESK_BROWSER")
        && !custom.trim().is_empty()
    {
        return Some((custom.trim().to_string(), "browser"));
    }
    if let Some(custom) = crate::config::browser_override() {
        return Some((custom, "browser"));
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

/// True when Desk is running inside an SSH session (e.g. Termux over Tailscale).
#[cfg(not(test))]
pub fn is_ssh_session() -> bool {
    std::env::var_os("SSH_CONNECTION").is_some_and(|v| !v.is_empty())
        || std::env::var_os("SSH_TTY").is_some_and(|v| !v.is_empty())
}

/// Base URL of the SSH-forwarded Termux/mobile companion bridge (`DESK_MOBILE_BRIDGE`).
pub fn mobile_bridge_url() -> String {
    std::env::var("DESK_MOBILE_BRIDGE")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:19876".to_string())
}

/// Parse `tailscale serve status` output into `local_port -> "https://<magicdns>[:<serve_port>]"`
/// (preferring a same-port mapping if a local port is exposed on multiple tailscale ports).
fn parse_tailscale_serve_map(output: &str) -> HashMap<u16, String> {
    let mut map: HashMap<u16, String> = HashMap::new();
    let mut current_base: Option<String> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            let base = trimmed
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_end_matches('/')
                .to_string();
            current_base = (!base.is_empty()).then_some(base);
            continue;
        }
        if let Some(ref base) = current_base
            && let Some(idx) = trimmed.find("proxy ")
        {
            let target = trimmed[idx + 6..].trim();
            let port_str = target
                .strip_prefix("http://127.0.0.1:")
                .or_else(|| target.strip_prefix("http://localhost:"))
                .or_else(|| target.strip_prefix("https://127.0.0.1:"))
                .or_else(|| target.strip_prefix("https://localhost:"))
                .and_then(|s| s.split(['/', ' ', '\t']).next());
            if let Some(Ok(local_port)) = port_str.map(str::parse::<u16>) {
                let same_port = base.ends_with(&format!(":{local_port}"));
                if same_port || !map.contains_key(&local_port) {
                    map.insert(local_port, base.clone());
                }
            }
        }
    }
    map
}

#[cfg(not(test))]
fn cached_tailscale_serve_map() -> &'static HashMap<u16, String> {
    static SERVE_MAP: OnceLock<HashMap<u16, String>> = OnceLock::new();
    SERVE_MAP.get_or_init(|| {
        let Ok(out) = Command::new("tailscale")
            .args(["serve", "status"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return HashMap::new();
        };
        if !out.status.success() {
            return HashMap::new();
        }
        parse_tailscale_serve_map(&String::from_utf8_lossy(&out.stdout))
    })
}

/// Rewrite `http(s)://localhost...` or `http(s)://127.0.0.1...` URLs for remote SSH clients:
/// 1) If the local port is published via `tailscale serve`, rewrite to its HTTPS MagicDNS URL
///    (e.g. `http://127.0.0.1:4475/files?...` -> `https://host.ts.net:4475/files?...`).
/// 2) Otherwise fall back to the SSH server's IP (3rd field of `$SSH_CONNECTION`).
pub fn rewrite_localhost_for_ssh(url: &str, ssh_connection: Option<&str>) -> String {
    #[cfg(not(test))]
    let serve_map = cached_tailscale_serve_map();
    #[cfg(test)]
    let empty_map = HashMap::new();
    #[cfg(test)]
    let serve_map = &empty_map;
    rewrite_localhost_for_ssh_with_serves(url, ssh_connection, serve_map)
}

fn rewrite_localhost_for_ssh_with_serves(
    url: &str,
    ssh_connection: Option<&str>,
    serve_map: &HashMap<u16, String>,
) -> String {
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https://", r)
    } else if let Some(r) = url.strip_prefix("http://") {
        ("http://", r)
    } else {
        return url.to_string();
    };
    let after_host = if let Some(tail) = rest.strip_prefix("localhost") {
        Some(tail)
    } else {
        rest.strip_prefix("127.0.0.1")
    };
    let Some(tail) = after_host else {
        return url.to_string();
    };
    if !tail.is_empty() && !matches!(tail.as_bytes()[0], b':' | b'/' | b'?' | b'#') {
        return url.to_string();
    }

    // 1) Prefer a verified `tailscale serve` HTTPS proxy for this local port.
    if let Some(port_and_path) = tail.strip_prefix(':') {
        let port_end = port_and_path
            .find(['/', '?', '#'])
            .unwrap_or(port_and_path.len());
        if let Ok(port) = port_and_path[..port_end].parse::<u16>()
            && let Some(ts_base) = serve_map.get(&port)
        {
            return format!("{ts_base}{}", &port_and_path[port_end..]);
        }
    }

    // 2) Fallback: rewrite host to SSH server IP (3rd field of `$SSH_CONNECTION`).
    let Some(conn) = ssh_connection else {
        return url.to_string();
    };
    let Some(server_ip) = conn.split_whitespace().nth(2) else {
        return url.to_string();
    };
    if server_ip.is_empty() || matches!(server_ip, "127.0.0.1" | "::1" | "localhost") {
        return url.to_string();
    }
    let host = if server_ip.contains(':') {
        format!("[{server_ip}]")
    } else {
        server_ip.to_string()
    };
    format!("{scheme}{host}{tail}")
}

#[cfg(not(test))]
fn try_open_via_mobile_bridge(url: &str, bridge_base: &str) -> Result<(), String> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_millis(900)))
            .build(),
    );
    let endpoint = format!("{}/open", bridge_base.trim_end_matches('/'));
    let mut req = agent.post(&endpoint).header("Content-Type", "application/json");
    if let Ok(tok) = std::env::var("DESK_BRIDGE_TOKEN")
        && !tok.trim().is_empty()
    {
        req = req.header("X-Desk-Token", tok.trim());
    }
    let body = serde_json::json!({ "url": url }).to_string();
    req.send(body.as_bytes())
        .map_err(|e| format!("bridge error: {e}"))?;
    Ok(())
}

fn sanitize_upload_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("screenshot.png");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let trimmed = cleaned.trim_start_matches('.');
    if trimmed.is_empty() {
        return "screenshot.png".to_string();
    }
    let ext = Path::new(trimmed)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    if matches!(ext.as_deref(), Some("png" | "jpg" | "jpeg" | "webp" | "gif")) {
        trimmed.to_string()
    } else {
        format!("{trimmed}.png")
    }
}

/// Pull the latest screenshot from the Termux/mobile companion bridge (`GET /latest-screenshot`)
/// and save it into `dest_dir` (e.g. `/tmp/desk-uploads`).
pub fn pull_mobile_screenshot(bridge_base: &str, dest_dir: &Path) -> Result<PathBuf, String> {
    const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(6)))
            .build(),
    );
    let endpoint = format!("{}/latest-screenshot", bridge_base.trim_end_matches('/'));
    let mut req = agent.get(&endpoint);
    if let Ok(tok) = std::env::var("DESK_BRIDGE_TOKEN")
        && !tok.trim().is_empty()
    {
        req = req.header("X-Desk-Token", tok.trim());
    }
    let mut resp = req.call().map_err(|e| {
        format!("Phone bridge offline ({e}). Start desk-bridge in Termux with RemoteForward.")
    })?;
    let raw_name = resp
        .headers()
        .get("x-filename")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("screenshot.png")
        .to_string();
    let bytes = resp
        .body_mut()
        .with_config()
        .limit(MAX_IMAGE_BYTES)
        .read_to_vec()
        .map_err(|e| format!("Failed reading screenshot from phone bridge: {e}"))?;
    if bytes.is_empty() {
        return Err("Phone bridge returned an empty screenshot.".to_string());
    }
    std::fs::create_dir_all(dest_dir)
        .map_err(|e| format!("Could not create {}: {e}", dest_dir.display()))?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let safe_name = sanitize_upload_filename(&raw_name);
    let out_path = dest_dir.join(format!("{ts}-{safe_name}"));
    std::fs::write(&out_path, &bytes)
        .map_err(|e| format!("Could not save {}: {e}", out_path.display()))?;
    Ok(out_path)
}

/// Open an `http://` or `https://` URL in the host browser on a detached thread without blocking UI.
/// Inside an SSH session (without `DESK_BROWSER`), rewrites `localhost`/`127.0.0.1` to the SSH
/// server IP, tries the SSH-forwarded Termux/mobile bridge, and falls back to OSC 52 clipboard.
pub fn open_url(url: &str) -> Result<&'static str, String> {
    if !is_safe_http_url(url) {
        return Err("Only http:// and https:// links can be opened.".to_string());
    }

    #[cfg(not(test))]
    if is_ssh_session() && std::env::var("DESK_BROWSER").ok().filter(|v| !v.trim().is_empty()).is_none() {
        let rewritten =
            rewrite_localhost_for_ssh(url, std::env::var("SSH_CONNECTION").ok().as_deref());
        let bridge = mobile_bridge_url();
        if try_open_via_mobile_bridge(&rewritten, &bridge).is_ok() {
            return Ok("phone browser");
        }
        crate::terminal_guard::emit_osc52(&rewritten);
        return Ok("phone clipboard");
    }

    let Some((exe, label)) = resolve_browser_launcher() else {
        return Err("No browser launcher found (set DESK_BROWSER to override).".to_string());
    };

    #[cfg(test)]
    {
        let _ = exe;
        Ok(label)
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
    fn joins_indented_soft_wrapped_urls_on_mobile_without_merging_labels_or_bullets() {
        // Reproduces narrow mobile Claude Code output (2-space left margin, wrapped at col 76).
        let row0 = "  Local: http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fproject%2F.planni";
        let row1 = "  ng%2F2026-12-08-model%2FTOWN_PLAN.html";
        let row2 = "  Mobile:";
        let row3 = "  https://workstation.example.ts.net:4475/files?path=%2Fhome%2Fuser%2Fproj%2";
        let row4 = "  F.planning%2F2026-12-08-model%2FTOWN_PLAN.html";
        let row5 = "  - next bullet item";
        let width = row0.len() as u16;
        assert_eq!(row3.len() as u16, width);

        let mut buf = Buffer::empty(Rect::new(0, 0, width, 6));
        for (y, text) in [row0, row1, row2, row3, row4, row5].iter().enumerate() {
            buf.set_string(0, y as u16, text, Style::default());
        }
        let pane = Rect::new(0, 0, width, 6);
        let hits = detect_and_style_links(&mut buf, &[pane], vec![]);

        assert_eq!(hits.len(), 2, "got hits: {hits:?}");
        assert_eq!(
            hits[0].url,
            "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fproject%2F.planning%2F2026-12-08-model%2FTOWN_PLAN.html"
        );
        assert!(hits[0].contains(12, 0));
        assert!(hits[0].contains(5, 1));
        assert!(!hits[0].contains(2, 2));

        assert_eq!(
            hits[1].url,
            "https://workstation.example.ts.net:4475/files?path=%2Fhome%2Fuser%2Fproj%2F.planning%2F2026-12-08-model%2FTOWN_PLAN.html"
        );
        assert!(hits[1].contains(10, 3));
        assert!(hits[1].contains(5, 4));
        assert!(!hits[1].contains(2, 5));

        // Negative guards: exact-edge URL followed immediately by `Mobile:`, `- bullet`,
        // or a second `https://` URL must NOT merge; and a URL ending 1 col before the right edge
        // must NOT fuse with the next row's prose.
        let exact = "  https://workstation.example.ts.net:4475/files?path=%2Fhome%2Fuser%2Fok.htm";
        let w2 = exact.len() as u16;
        let mut buf2 = Buffer::empty(Rect::new(0, 0, w2, 6));
        buf2.set_string(0, 0, exact, Style::default());
        buf2.set_string(0, 1, "  Mobile:", Style::default());
        buf2.set_string(0, 2, exact, Style::default());
        buf2.set_string(0, 3, "  - next bullet item", Style::default());
        buf2.set_string(0, 4, exact, Style::default());
        buf2.set_string(0, 5, "  https://example.org/second", Style::default());
        let hits2 = detect_and_style_links(&mut buf2, &[Rect::new(0, 0, w2, 6)], vec![]);
        assert_eq!(hits2.len(), 4, "got hits2: {hits2:?}");
        assert_eq!(hits2[0].url, exact.trim());
        assert_eq!(hits2[1].url, exact.trim());
        assert_eq!(hits2[2].url, exact.trim());
        assert_eq!(hits2[3].url, "https://example.org/second");

        // 1-col spare before right edge must NOT join next row's prose.
        let mut buf3 = Buffer::empty(Rect::new(0, 0, 30, 2));
        buf3.set_string(0, 0, "Docs: https://example.com/a/b", Style::default());
        buf3.set_string(0, 1, "is the reference.", Style::default());
        let hits3 = detect_and_style_links(&mut buf3, &[Rect::new(0, 0, 30, 2)], vec![]);
        assert_eq!(hits3.len(), 1);
        assert_eq!(hits3[0].url, "https://example.com/a/b");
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
    fn detects_existing_md_and_relative_code_files_with_line_numbers_and_skips_binaries() {
        let tmp = std::env::temp_dir().join(format!(
            "desk-file-links-test-{}",
            std::process::id()
        ));
        let proj_a = tmp.join("proj-a");
        let proj_b = tmp.join("proj-b");
        let sub_a = proj_a.join("export");
        let src_a = proj_a.join("src");
        let bin_a = proj_a.join("bin");
        let drafts_b = proj_b.join("drafts");
        let _ = std::fs::create_dir_all(&sub_a);
        let _ = std::fs::create_dir_all(&src_a);
        let _ = std::fs::create_dir_all(&bin_a);
        let _ = std::fs::create_dir_all(&drafts_b);
        let readme = proj_a.join("README.md");
        let runbook = sub_a.join("runbook.md");
        let links_rs = src_a.join("links.rs");
        let script = bin_a.join("tool");
        let binary = bin_a.join("compiled");
        let draft_b = drafts_b.join("2026-12-05-ask.md");
        std::fs::write(&readme, "# Readme\n").unwrap();
        std::fs::write(&runbook, "# Runbook\n").unwrap();
        std::fs::write(&links_rs, "fn main() {}\n").unwrap();
        std::fs::write(&script, "#!/usr/bin/env bash\necho hi\n").unwrap();
        std::fs::write(&binary, b"\x7fELF\x00\x00\x01binary").unwrap();
        std::fs::write(&draft_b, "# Draft Ask\n").unwrap();

        let query_line = format!("  Query link: /files?path={} and runbook.md", readme.display());
        let lines = &[
            "│ README.md                    │ Updated checklist                       │",
            "│ drafts/2026-12-05-ask.md     │ Review `README.md:12` & missing.md      │",
            "  Web link: https://example.com/README.md (keep as HTTP URL)",
            query_line.as_str(),
            "  Code: src/links.rs:42 and ./bin/tool and bin/compiled and src/missing.rs",
        ];
        let mut buf = make_buf(lines, 140);
        let pane = Rect::new(0, 0, 140, 5);
        let http_hits = detect_and_style_links(&mut buf, &[pane], vec![]);
        let proj_dirs = vec![
            proj_a.to_string_lossy().into_owned(),
            proj_b.to_string_lossy().into_owned(),
        ];
        let file_hits = detect_and_style_file_links(
            &mut buf,
            &[(pane, Some(proj_a.to_string_lossy().into_owned()))],
            &proj_dirs,
            &http_hits,
        );

        assert_eq!(http_hits.len(), 1);
        assert_eq!(http_hits[0].url, "https://example.com/README.md");

        // Expect 7 hits:
        // 0: README.md (row 0)
        // 1: drafts/2026-12-05-ask.md (row 1, cross-project)
        // 2: README.md:12 -> #L12 (row 1)
        // 3: /files?path=<readme> (row 3)
        // 4: runbook.md (row 3, 1-level subdir)
        // 5: src/links.rs:42 -> #L42 (row 4)
        // 6: ./bin/tool (row 4, extensionless text script; bin/compiled ELF skipped!)
        assert_eq!(file_hits.len(), 7, "got {file_hits:?}");
        let canon_readme = std::fs::canonicalize(&readme).unwrap();
        let canon_runbook = std::fs::canonicalize(&runbook).unwrap();
        let canon_draft = std::fs::canonicalize(&draft_b).unwrap();
        let canon_links = std::fs::canonicalize(&links_rs).unwrap();
        let canon_script = std::fs::canonicalize(&script).unwrap();
        assert_eq!(file_hits[0].url, format!("deskfile://{}", canon_readme.display()));
        assert_eq!(file_hits[1].url, format!("deskfile://{}", canon_draft.display()));
        assert_eq!(file_hits[2].url, format!("deskfile://{}#L12", canon_readme.display()));
        assert_eq!(file_hits[3].url, format!("deskfile://{}", canon_readme.display()));
        assert_eq!(file_hits[4].url, format!("deskfile://{}", canon_runbook.display()));
        assert_eq!(file_hits[5].url, format!("deskfile://{}#L42", canon_links.display()));
        assert_eq!(file_hits[6].url, format!("deskfile://{}", canon_script.display()));
        assert_eq!(buf[(3, 0)].fg, theme::MINT);
        assert!(buf[(3, 0)].modifier.contains(Modifier::UNDERLINED));
        assert!(buf[(10, 4)].modifier.contains(Modifier::UNDERLINED));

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

    #[test]
    fn builds_editor_command_with_line_anchors_and_reports_missing_binary_errors() {
        let (exe, args) = build_editor_command(
            crate::config::DEFAULT_EDITOR_CMD,
            "/tmp/my repo/main.rs",
            Some("L42-L55"),
        )
        .unwrap();
        assert_eq!(exe, "code");
        assert_eq!(args, vec!["-g", "/tmp/my repo/main.rs:42"]);

        let (exe2, args2) = build_editor_command(
            crate::config::DEFAULT_EDITOR_CMD,
            "/tmp/main.rs",
            None,
        )
        .unwrap();
        assert_eq!(exe2, "code");
        assert_eq!(args2, vec!["-g", "/tmp/main.rs"]);

        let (exe3, args3) = build_editor_command(
            "\"/opt/My Editor/bin/ed\" +{line}",
            "/tmp/app.py",
            Some("L19"),
        )
        .unwrap();
        assert_eq!(exe3, "/opt/My Editor/bin/ed");
        assert_eq!(args3, vec!["+19", "/tmp/app.py"]);

        assert!(build_editor_command("code \"unterminated", "/tmp/a.rs", None).is_err());

        let err = spawn_editor_command("desk-definitely-nonexistent-editor-xyz-999", &[])
            .unwrap_err();
        assert!(err.contains("Could not launch editor"));
    }

    #[test]
    fn rewrites_localhost_urls_to_ssh_tailscale_ip_and_sanitizes_filenames() {
        let ssh = Some("100.64.0.12 54321 100.88.1.9 22");
        assert_eq!(
            rewrite_localhost_for_ssh("http://127.0.0.1:7456/demo.html?x=1", ssh),
            "http://100.88.1.9:7456/demo.html?x=1"
        );
        assert_eq!(
            rewrite_localhost_for_ssh("http://localhost:4000/files?path=%2Ftmp%2Fa.md", ssh),
            "http://100.88.1.9:4000/files?path=%2Ftmp%2Fa.md"
        );
        assert_eq!(
            rewrite_localhost_for_ssh("https://localhost/app", ssh),
            "https://100.88.1.9/app"
        );
        // Non-localhost domains and localhost-prefix hostnames stay untouched.
        assert_eq!(
            rewrite_localhost_for_ssh("https://github.com/KarimMesallam/agent-desk", ssh),
            "https://github.com/KarimMesallam/agent-desk"
        );
        assert_eq!(
            rewrite_localhost_for_ssh("http://localhost.example.com:8080/", ssh),
            "http://localhost.example.com:8080/"
        );
        // IPv6 SSH server IP gets bracketed.
        assert_eq!(
            rewrite_localhost_for_ssh("http://127.0.0.1:3000", Some("fd7a::1 1234 fd7a::2 22")),
            "http://[fd7a::2]:3000"
        );
        assert_eq!(
            sanitize_upload_filename("../../Screenshot 2026-12-07.png"),
            "Screenshot_2026-12-07.png"
        );
        assert_eq!(sanitize_upload_filename("...hidden"), "hidden.png");

        // Tailscale serve status mapping prefers same-port HTTPS URL when exposed on multiple ports.
        let ts_out = "\
https://mybox.tail123.ts.net:8477 (tailnet only)
|-- / proxy http://127.0.0.1:4475

https://mybox.tail123.ts.net:4475 (tailnet only)
|-- / proxy http://127.0.0.1:4475

https://mybox.tail123.ts.net:7456 (tailnet only)
|-- / proxy http://127.0.0.1:7456
";
        let serves = parse_tailscale_serve_map(ts_out);
        assert_eq!(
            rewrite_localhost_for_ssh_with_serves(
                "http://127.0.0.1:4475/files?path=%2Ftmp%2Findex.html",
                ssh,
                &serves
            ),
            "https://mybox.tail123.ts.net:4475/files?path=%2Ftmp%2Findex.html"
        );
        assert_eq!(
            rewrite_localhost_for_ssh_with_serves("http://localhost:7456/demo", ssh, &serves),
            "https://mybox.tail123.ts.net:7456/demo"
        );
    }

    #[test]
    fn pulls_latest_screenshot_from_local_bridge_into_dest_dir() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let fake_png: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];
        let payload = fake_png.clone();
        let srv = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 512];
            let _ = stream.read(&mut req_buf);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nX-Filename: Screenshot_2026.png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(&payload).unwrap();
        });

        let tmp = std::env::temp_dir().join(format!("desk-mobile-shot-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let saved = pull_mobile_screenshot(&format!("http://127.0.0.1:{port}"), &tmp).unwrap();
        srv.join().unwrap();

        assert!(saved.is_file());
        assert!(saved.file_name().unwrap().to_string_lossy().ends_with("-Screenshot_2026.png"));
        assert_eq!(std::fs::read(&saved).unwrap(), fake_png);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn detects_osc8_and_plain_image_file_links_while_skipping_non_image_binaries() {
        let tmp = std::env::temp_dir().join(format!("desk-img-links-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let scratch = tmp.join(".hidden").join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let png = scratch.join("smoke_53.png");
        let bin = scratch.join("scene.bin");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR").unwrap();
        std::fs::write(&bin, b"\x7fELF\x00\x00\x01binary").unwrap();

        let osc8 = vec![
            LinkHit {
                url: format!("file://{}", png.display()),
                spans: vec![(0, 2, 14)],
            },
            LinkHit {
                url: format!("file://{}", bin.display()),
                spans: vec![(0, 16, 25)],
            },
        ];
        let line = format!("  smoke_53.png  scene.bin  {}", png.display());
        let mut buf = make_buf(&[line.as_str()], 140);
        let pane = Rect::new(0, 0, 140, 1);

        let osc_hits = detect_and_style_links(&mut buf, &[pane], osc8);
        let canon_png = std::fs::canonicalize(&png).unwrap();
        assert_eq!(osc_hits.len(), 1);
        assert_eq!(osc_hits[0].url, format!("deskfile://{}", canon_png.display()));

        let file_hits = detect_and_style_file_links(
            &mut buf,
            &[(pane, Some(tmp.to_string_lossy().into_owned()))],
            &[],
            &osc_hits,
        );
        assert_eq!(file_hits.len(), 1);
        assert_eq!(file_hits[0].url, format!("deskfile://{}", canon_png.display()));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
