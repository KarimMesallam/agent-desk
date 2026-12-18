use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(not(test))]
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;
#[cfg(not(test))]
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use unicode_width::UnicodeWidthStr;

use crate::theme;

const MAX_LINK_ROWS: usize = 10;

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

#[derive(Copy, Clone)]
enum Osc8Style {
    Http,
    Markdown,
    CodeFile,
}

fn osc8_contains(entries: &[(LinkHit, Osc8Style)], col: u16, row: u16) -> bool {
    entries.iter().any(|(h, _)| h.contains(col, row))
}

fn hits_contain(hits: &[LinkHit], col: u16, row: u16) -> bool {
    hits.iter().any(|h| h.contains(col, row))
}

/// In a table, the wrap edge is the column boundary, not the edge of the pane.
/// Follow a displayed (URL) across matching rows only when its closing delimiter
/// is visible. A partial match falls back to ordinary URL detection.
fn delimited_url(
    buf: &Buffer,
    pane: Rect,
    (x0, y0): (u16, u16),
    close: char,
    explicit: &[(LinkHit, Osc8Style)],
) -> Option<LinkHit> {
    let mut x = x0;
    let underlined = buf[(x, y0)].modifier.contains(Modifier::UNDERLINED);
    let mut url = String::new();
    let mut positions = Vec::new();
    let mut depth = 0;
    let open = if close == ')' { '(' } else { '[' };
    let mut continuation = None;
    for y in (y0..pane.bottom()).take(MAX_LINK_ROWS) {
        if y != y0 {
            x = (pane.x..pane.right()).find(|&i| buf[(i, y)].symbol() != " ")?;
            // The first continuation identifies the column. Never consume a new URL.
            if x > x0.saturating_add(4)
                || *continuation.get_or_insert(x) != x
                || starts_with_scheme(buf, x, y, pane.right())
            {
                return None;
            }
        }
        let left = x;
        while x < pane.right() {
            let cell = &buf[(x, y)];
            let sym = cell.symbol();
            if sym == " " {
                break;
            }
            if sym.len() != 1 || osc8_contains(explicit, x, y) {
                return None;
            }
            let ch = sym.as_bytes()[0] as char;
            if ch == close && depth == 0 {
                url.truncate(trim_url_len(&url));
                if !is_valid_detected_url(&url) {
                    return None;
                }
                let mut spans = positions_to_spans(&positions[..url.len()]);
                // Repeated labels such as "Play" must follow the visible destination
                // beside them, even if a transcript uses the same label many times.
                if open == '('
                    && x0.saturating_sub(pane.x) >= 3
                    && buf[(x0 - 2, y0)].symbol() == " "
                {
                    let end = x0 - 2;
                    let mut start = end;
                    while start > pane.x
                        && buf[(start - 1, y0)].modifier.contains(Modifier::UNDERLINED)
                        && !osc8_contains(explicit, start - 1, y0)
                    {
                        // Underlined whitespace in the gutter is not part of a label.
                        if buf[(start - 1, y0)].symbol() == " "
                            && (start == end
                                || start == pane.x + 1
                                || buf[(start - 2, y0)].symbol() == " ")
                        {
                            break;
                        }
                        start -= 1;
                    }
                    if start < end {
                        spans.push((y0, start, end));
                    }
                }
                return Some(LinkHit { url, spans });
            }
            if !is_url_char(ch) || cell.modifier.contains(Modifier::UNDERLINED) != underlined {
                return None;
            }
            if ch == open {
                depth += 1;
            } else if ch == close {
                depth -= 1;
            }
            positions.push((y, x));
            url.push(ch);
            x += 1;
        }
        if x == left || (pane.right() - x >= 2 && buf[(x + 1, y)].symbol() != " ") {
            return None;
        }
        // In plain text, require a reason to continue beyond a short row.
        if !underlined && pane.right() - x > 8 && !url.ends_with(['/', '?', '&', '=', '-', '%']) {
            return None;
        }
    }
    None
}

/// Scan every visible pane's inner rect for `http://` and `https://` URLs (including URLs that
/// soft-wrap across lines inside the pane), merge with explicit OSC 8 hyperlinks, style all link
/// cells underlined (and accented in link-blue when using default text fg), and return hit regions.
pub fn detect_and_style_links(
    buf: &mut Buffer,
    panes: &[Rect],
    osc8_links: Vec<LinkHit>,
) -> Vec<LinkHit> {
    let area = buf.area;
    let max_x = area.x.saturating_add(area.width);
    let max_y = area.y.saturating_add(area.height);

    // 1) Validate OSC 8 hyperlinks FIRST without mutating `buf` yet so plain-text wrap detection
    //    only inspects authentic terminal SGR underline (`\x1b[4m`), never Desk's own styling.
    let mut osc8_entries: Vec<(LinkHit, Osc8Style)> = Vec::new();
    for mut link in osc8_links {
        if link.spans.is_empty() {
            continue;
        }
        if is_safe_http_url(&link.url) {
            osc8_entries.push((link, Osc8Style::Http));
        } else if let Some((canon, fragment)) = resolve_file_url_path(&link.url) {
            let kind = if is_markdown_path(&canon) {
                Osc8Style::Markdown
            } else {
                Osc8Style::CodeFile
            };
            link.url = format_deskfile_url(&canon, fragment.as_deref());
            osc8_entries.push((link, kind));
        }
    }
    // 2) Auto-detect plain-text http(s):// URLs inside each pane using untouched buffer modifiers.
    let mut plain_hits: Vec<LinkHit> = Vec::new();
    for &pane in panes {
        let px0 = pane.x.max(area.x);
        let px1 = pane.x.saturating_add(pane.width).min(max_x);
        let py0 = pane.y.max(area.y);
        let py1 = pane.y.saturating_add(pane.height).min(max_y);
        if px1.saturating_sub(px0) < 7 || py1 <= py0 {
            continue;
        }

        let mut y = py0;
        while y < py1 {
            let mut x = px0;
            while px1.saturating_sub(x) >= 7 {
                if !starts_with_scheme(buf, x, y, px1)
                    || osc8_contains(&osc8_entries, x, y)
                    || hits_contain(&plain_hits, x, y)
                {
                    x += 1;
                    continue;
                }

                // Collect raw URL characters across this row and up to 9 soft-wrapped continuation rows
                // (including indented & right-padded markdown wraps like agy / Claude Code on mobile).
                let line_indent = leading_space_indent(buf, y, px0, px1);
                let url_closing_bracket =
                    (x > px0)
                        .then(|| buf[(x - 1, y)].symbol())
                        .and_then(|s| match s {
                            "(" => Some(')'),
                            "[" => Some(']'),
                            _ => None,
                        });
                if let Some(close) = url_closing_bracket
                    && let Some(hit) =
                        delimited_url(buf, pane.intersection(area), (x, y), close, &osc8_entries)
                {
                    x = hit.spans[0].2;
                    plain_hits.push(hit);
                    continue;
                }
                let mut raw = String::new();
                let mut cell_positions: Vec<(u16, u16)> = Vec::new();
                let mut cur_y = y;
                let mut cur_x = x;
                let mut wrap_col: Option<u16> = None;

                for wrap_step in 0..MAX_LINK_ROWS {
                    while cur_x < px1 {
                        if osc8_contains(&osc8_entries, cur_x, cur_y) {
                            break;
                        }
                        let sym = buf[(cur_x, cur_y)].symbol();
                        let ch = sym.chars().next().unwrap_or(' ');
                        if sym.chars().count() != 1 || !is_url_char(ch) {
                            break;
                        }
                        raw.push(ch);
                        cell_positions.push((cur_y, cur_x));
                        cur_x += UnicodeWidthStr::width(sym).max(1) as u16;
                    }
                    if wrap_step + 1 < MAX_LINK_ROWS
                        && let Some(next_x) = soft_wrap_continuation_x(
                            buf,
                            (cur_x, cur_y),
                            (px0, px1, py1),
                            (line_indent, x),
                            url_closing_bracket,
                            &raw,
                            wrap_step,
                            wrap_col,
                            &osc8_entries,
                        )
                    {
                        if wrap_col.is_none() {
                            wrap_col = Some(cur_x);
                        }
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
                        plain_hits.push(LinkHit { url, spans });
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

    // 3) Style both OSC 8 and plain-text hits now that all detection passes are complete.
    let mut hits: Vec<LinkHit> = Vec::with_capacity(osc8_entries.len() + plain_hits.len());
    for (link, kind) in osc8_entries {
        match kind {
            Osc8Style::Http => style_spans(buf, &link.spans, max_x, max_y),
            Osc8Style::Markdown => style_md_spans(buf, &link.spans, max_x, max_y),
            Osc8Style::CodeFile => style_code_file_spans(buf, &link.spans, max_x, max_y),
        }
        hits.push(link);
    }
    for link in plain_hits {
        style_spans(buf, &link.spans, max_x, max_y);
        hits.push(link);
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

/// Heading/field label like `Mobile:`, `Local:`, or (when `allow_extended` is true) `v2:`,
/// `next_step:`, `v2-draft:`. Keep `allow_extended = false` before exact-edge wraps so wrapped URL
/// tails like `oint2: returns 200` or `point_v2: returns 200` still join.
fn is_label_token(buf: &Buffer, x: u16, y: u16, px1: u16, allow_extended: bool) -> bool {
    let mut cx = x;
    let mut chars = 0u16;
    let mut has_alpha = false;
    while cx < px1 && chars < 24 {
        let sym = buf[(cx, y)].symbol();
        if sym.len() == 1 {
            let b = sym.as_bytes()[0];
            if b.is_ascii_alphabetic()
                || (allow_extended && (b.is_ascii_digit() || matches!(b, b'_' | b'-')))
            {
                if b.is_ascii_alphabetic() {
                    has_alpha = true;
                }
                chars += 1;
                cx += 1;
                continue;
            }
        }
        break;
    }
    has_alpha
        && cx < px1
        && buf[(cx, y)].symbol() == ":"
        && (cx.saturating_add(1) == px1 || buf[(cx + 1, y)].symbol() == " ")
}

fn is_numbered_list_item(buf: &Buffer, x: u16, y: u16, px1: u16) -> bool {
    let mut cx = x;
    let mut digits = 0u16;
    while cx < px1 && digits < 4 {
        let sym = buf[(cx, y)].symbol();
        if sym.len() == 1 && sym.as_bytes()[0].is_ascii_digit() {
            digits += 1;
            cx += 1;
        } else {
            break;
        }
    }
    digits > 0
        && cx.saturating_add(1) < px1
        && matches!(buf[(cx, y)].symbol(), "." | ")")
        && buf[(cx + 1, y)].symbol() == " "
        && !rest_of_row_is_spaces(buf, cx + 1, y, px1)
}

fn is_markdown_heading(buf: &Buffer, x: u16, y: u16, px1: u16) -> bool {
    if buf[(x, y)].symbol() != "#" {
        return false;
    }
    let mut cx = x + 1;
    while cx < px1 && buf[(cx, y)].symbol() == "#" {
        cx += 1;
    }
    cx < px1 && buf[(cx, y)].symbol() == " "
}

fn rest_of_row_is_spaces(buf: &Buffer, start_x: u16, y: u16, px1: u16) -> bool {
    (start_x..px1).all(|x| matches!(buf[(x, y)].symbol(), " " | ""))
}

fn is_complete_url_extension(ext: &str) -> bool {
    let lower = ext.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "svg"
            | "bmp"
            | "ico"
            | "pdf"
            | "html"
            | "htm"
            | "heex"
            | "eex"
            | "md"
            | "mdx"
            | "markdown"
            | "txt"
            | "json"
            | "jsonl"
            | "yaml"
            | "yml"
            | "toml"
            | "xml"
            | "csv"
            | "css"
            | "scss"
            | "sass"
            | "js"
            | "mjs"
            | "cjs"
            | "ts"
            | "tsx"
            | "jsx"
            | "vue"
            | "svelte"
            | "py"
            | "rs"
            | "go"
            | "ex"
            | "exs"
            | "rb"
            | "php"
            | "java"
            | "kt"
            | "cpp"
            | "hpp"
            | "lua"
            | "sh"
            | "sql"
            | "log"
            | "diff"
            | "patch"
            | "env"
            | "zip"
            | "gz"
            | "bz2"
            | "xz"
            | "zst"
            | "tgz"
            | "tar"
            | "glb"
            | "gltf"
            | "obj"
    )
}

/// True only for all-lowercase or all-uppercase file extensions (never TitleCase prose like
/// `Go`, `Log`, `Zip`, `Tar`, or `On`).
fn is_case_consistent_extension(ext: &str) -> bool {
    if ext.is_empty() {
        return false;
    }
    let all_lower = ext
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let all_upper = ext
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    (all_lower || all_upper) && is_complete_url_extension(ext)
}

fn is_rustdoc_item_prefix(path_without_dot: &str) -> bool {
    let seg = path_without_dot.rsplit('/').next().unwrap_or("");
    matches!(
        seg,
        "struct"
            | "enum"
            | "trait"
            | "fn"
            | "type"
            | "macro"
            | "constant"
            | "static"
            | "union"
            | "mod"
            | "primitive"
    )
}

fn is_common_tld(label: &str) -> bool {
    matches!(
        label,
        "com"
            | "net"
            | "org"
            | "io"
            | "dev"
            | "ai"
            | "app"
            | "co"
            | "edu"
            | "gov"
            | "rs"
            | "sh"
            | "so"
            | "to"
            | "cc"
            | "me"
            | "tv"
            | "gg"
            | "uk"
            | "de"
            | "fr"
            | "nl"
            | "se"
            | "ch"
            | "es"
            | "it"
            | "pl"
            | "jp"
            | "kr"
            | "in"
            | "br"
            | "ca"
            | "au"
            | "nz"
            | "sg"
            | "eg"
            | "cloud"
            | "site"
            | "land"
            | "xyz"
            | "info"
            | "tech"
            | "local"
            | "internal"
    )
}

fn is_cctld_two_letter(label: &str) -> bool {
    matches!(
        label,
        "uk" | "au"
            | "eg"
            | "jp"
            | "nz"
            | "za"
            | "il"
            | "in"
            | "kr"
            | "br"
            | "mx"
            | "tr"
            | "id"
            | "th"
            | "sg"
            | "hk"
            | "tw"
            | "my"
            | "pk"
            | "ke"
            | "ng"
            | "sa"
            | "ae"
    )
}

fn is_compound_middle_ext(stem: &str) -> bool {
    matches!(stem, "tar" | "min" | "d" | "module" | "stories" | "bundle")
}

fn strip_token_closing_punct(tok: &str) -> &str {
    tok.trim_end_matches(['.', ',', ';', '!', '?', ':'])
        .trim_end_matches(['.', ',', ';', '!', '?', ')', ']'])
}

fn is_title_prose_word(tok: &str) -> bool {
    let b = tok.as_bytes();
    b.len() >= 2 && b[0].is_ascii_uppercase() && b[1..].iter().all(u8::is_ascii_lowercase)
}

fn is_non_continuation_token(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    if bytes.is_empty() {
        return true;
    }
    // Nested/adjacent URLs, parenthesized/bracketed tokens, mentions, CLI flags, or horizontal rules.
    if matches!(bytes[0], b'(' | b'[' | b'@') || tok.starts_with("--") || tok.contains("://") {
        return true;
    }
    // Pure punctuation / horizontal rules (`---`, `===`, `___`, `***`).
    !bytes.iter().any(u8::is_ascii_alphanumeric)
}

fn has_percent_encoding(tok: &str) -> bool {
    let b = tok.as_bytes();
    b.windows(3)
        .any(|w| w[0] == b'%' && w[1].is_ascii_hexdigit() && w[2].is_ascii_hexdigit())
}

fn has_tier1_url_syntax(tok: &str) -> bool {
    let core = strip_token_closing_punct(tok);
    if core.is_empty() || core.starts_with("..") || is_non_continuation_token(tok) {
        return false;
    }
    if has_percent_encoding(core) {
        return true;
    }
    let bytes = core.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'=' && bytes[1] != b'=' {
        return true;
    }
    // Leading query param (`?v=1`, `&raw=1`) with `=` or line-anchor `#L<digits>` (`#L42`).
    if bytes.len() >= 3
        && matches!(bytes[0], b'?' | b'&')
        && bytes
            .iter()
            .position(|&b| b == b'=')
            .is_some_and(|eq| eq > 1 && eq + 1 < bytes.len() && bytes[eq + 1] != b'=')
    {
        return true;
    }
    if core
        .strip_prefix("#L")
        .is_some_and(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_digit))
    {
        return true;
    }
    false
}

fn token_has_url_syntax(tok: &str, url_ends_here: bool) -> bool {
    if has_tier1_url_syntax(tok) {
        return true;
    }
    let core = strip_token_closing_punct(tok);
    if core.is_empty() || core.starts_with("..") || is_non_continuation_token(tok) {
        return false;
    }
    let bytes = core.as_bytes();
    // Tier 2: General URL/path syntax ONLY when Row 1 ends the URL (EOL, `[HTTP 200]` tag, or
    // matching closing bracket), preventing word-wrapped prose/code tokens (`detect_and_style_links`,
    // `links.rs`, `container/src/links.rs`, `/clear`, `2-space`, `utf-8`, `&mut`, `width=62`) from
    // corrupting an extensionless URL on Row 0.
    if !url_ends_here {
        return false;
    }
    // Query assignment (`ath=...`, `w=1`), excluding `==` / `===` and `!=` / `<=` / `>=`.
    if let Some(eq) = bytes.iter().position(|&b| b == b'=')
        && eq + 1 < bytes.len()
        && bytes[eq + 1] != b'='
        && (eq == 0 || !matches!(bytes[eq - 1], b'!' | b'<' | b'>'))
    {
        return true;
    }
    // Query delimiters (`?v=1`, `&raw=1`, `html?v=1`, `a=1&b=2`) — excludes `Q&A`.
    if bytes.len() >= 2
        && bytes.iter().any(|&b| matches!(b, b'?' | b'&'))
        && (matches!(bytes[0], b'?' | b'&') || bytes.contains(&b'=') || bytes.contains(&b'/'))
    {
        return true;
    }
    // Fragment anchors (`#L42`, `#L42-L55`, `#section-1`, `ml#L42`) — excludes `##` headings.
    if bytes.len() >= 2
        && bytes.contains(&b'#')
        && !core.starts_with("##")
        && (bytes[0] != b'#' || bytes[1].is_ascii_alphanumeric())
    {
        return true;
    }
    // Snake-case / identifier underscore (`report_v1`, `build_log`), excluding markdown `_italic_`.
    if bytes.contains(&b'_')
        && !(bytes[0] == b'_' && bytes[bytes.len() - 1] == b'_')
        && bytes.iter().any(u8::is_ascii_alphanumeric)
    {
        return true;
    }
    // File extension or dot-segment (`.png`, `.gz`, `w.png`, `oblique.png`, `.planning`).
    if let Some(dot) = core.rfind('.')
        && (dot == 0 || bytes[dot - 1] != b'.')
    {
        let after = &core[dot + 1..];
        if after.len() >= 2
            && after.bytes().all(|b| b.is_ascii_alphanumeric())
            && after.bytes().any(|b| b.is_ascii_alphabetic())
        {
            return true;
        }
    }
    // Path slash (`/pull/12345/files`, `foo/bar`).
    if bytes.contains(&b'/') && bytes.iter().any(u8::is_ascii_alphanumeric) {
        return true;
    }
    // Internal hyphen (`2020-01-02`, `v2-draft`, `slug-tail`).
    let trimmed_h = core.trim_matches('-');
    if trimmed_h.contains('-') && trimmed_h.bytes().any(|b| b.is_ascii_alphanumeric()) {
        return true;
    }
    false
}

/// True ONLY when `raw` ended mid-percent-escape (`%`, `%2`), encoded slash (`%2F`), or
/// query continuation (`&`, `=`) — never on `.`, `:`, `?`, or plain `/`.
fn prev_ended_mid_escape_or_query(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let Some(&last) = bytes.last() else {
        return false;
    };
    if matches!(last, b'%' | b'&' | b'=') {
        return true;
    }
    if bytes.len() >= 2 && bytes[bytes.len() - 2] == b'%' && last.is_ascii_hexdigit() {
        return true;
    }
    if bytes.len() >= 3 && bytes[bytes.len() - 3..].eq_ignore_ascii_case(b"%2f") {
        return true;
    }
    false
}

/// True when `raw` ended with an unmatched closing delimiter (`)` / `]`) — including when followed
/// by sentence punctuation (`).`, `),`, `);`, `]:`) — which terminates the URL even at exact edge.
fn prev_ended_with_unmatched_bracket(raw: &str) -> bool {
    let trimmed = raw.trim_end_matches(['.', ',', ';', ':', '!', '?']);
    let bytes = trimmed.as_bytes();
    let Some(&last) = bytes.last() else {
        return false;
    };
    if last == b')' {
        let opens = bytes.iter().filter(|&&b| b == b'(').count();
        let closes = bytes.iter().filter(|&&b| b == b')').count();
        return closes > opens;
    }
    if last == b']' {
        let opens = bytes.iter().filter(|&&b| b == b'[').count();
        let closes = bytes.iter().filter(|&&b| b == b']').count();
        return closes > opens;
    }
    false
}

/// True when `raw` ended with prose-ending punctuation (`;`, `!`, `,`, or `:` after the path has
/// started) — checked only for right-padded plain text so exact-edge and underlined wraps of URLs
/// containing `,`, `;`, or `Category:` still join.
fn prev_ended_with_prose_punct(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let Some(&last) = bytes.last() else {
        return false;
    };
    if matches!(last, b';' | b'!' | b',') {
        return true;
    }
    if last == b':' {
        let after_scheme = raw
            .strip_prefix("https://")
            .or_else(|| raw.strip_prefix("http://"))
            .unwrap_or(raw);
        let before_last = &after_scheme[..after_scheme.len() - 1];
        // Ignore colons inside IPv6 bracketed literals (`http://[::1]:`).
        let after_ipv6 = before_last
            .rsplit_once(']')
            .map(|(_, rest)| rest)
            .unwrap_or(before_last);
        return after_scheme.contains('/') || after_ipv6.contains(':');
    }
    false
}

fn path_tail_extension(raw: &str) -> Option<&str> {
    let after_scheme = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
        .unwrap_or(raw);
    let dot_idx = after_scheme.rfind('.')?;
    if !after_scheme[..dot_idx].contains('/') {
        return None;
    }
    let after_dot = &after_scheme[dot_idx + 1..];
    if !after_dot.is_empty()
        && after_dot.len() <= 8
        && after_dot.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        Some(after_dot)
    } else {
        None
    }
}

fn prev_ended_with_complete_extension(raw: &str) -> bool {
    path_tail_extension(raw).is_some_and(is_complete_url_extension)
}

fn rest_is_end_or_tag(buf: &Buffer, next_end_x: u16, next_y: u16, px1: u16) -> bool {
    let mut cx = next_end_x;
    while cx < px1 && matches!(buf[(cx, next_y)].symbol(), " " | "") {
        cx += 1;
    }
    if cx >= px1 {
        return true;
    }
    // Trailing status badge like `  [HTTP 200]` preceded by >=2 spaces and ending the line.
    if cx >= next_end_x.saturating_add(2) && buf[(cx, next_y)].symbol() == "[" {
        let mut bx = cx + 1;
        while bx < px1 {
            if buf[(bx, next_y)].symbol() == "]" {
                return rest_of_row_is_spaces(buf, bx + 1, next_y, px1);
            }
            bx += 1;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn soft_wrap_continuation_x(
    buf: &Buffer,
    (cur_x, cur_y): (u16, u16),
    (px0, px1, py1): (u16, u16, u16),
    (line_indent, url_x): (u16, u16),
    url_closing_bracket: Option<char>,
    raw: &str,
    wrap_step: usize,
    wrap_col: Option<u16>,
    osc8_entries: &[(LinkHit, Osc8Style)],
) -> Option<u16> {
    if cur_y + 1 >= py1 || cur_x <= px0 || !rest_of_row_is_spaces(buf, cur_x, cur_y, px1) {
        return None;
    }
    let next_y = cur_y + 1;
    let max_indent = px0.saturating_add(line_indent).saturating_add(4).min(px1);
    let next_x = (px0..px1).find(|&i| buf[(i, next_y)].symbol() != " ")?;
    if osc8_contains(osc8_entries, next_x, next_y) {
        return None;
    }
    let sym = buf[(next_x, next_y)].symbol();
    if sym.chars().count() != 1 || !sym.chars().next().is_some_and(is_url_char) {
        return None;
    }
    let trailing_spaces = px1 - cur_x;
    let prev_underlined = buf[(cur_x - 1, cur_y)]
        .modifier
        .contains(Modifier::UNDERLINED);
    let next_underlined = buf[(next_x, next_y)]
        .modifier
        .contains(Modifier::UNDERLINED);
    let both_underlined = prev_underlined && next_underlined;
    // A table continuation can align with the URL, well beyond the left margin.
    if next_x > max_indent && next_x != url_x && !(both_underlined && next_x < url_x) {
        return None;
    }

    if starts_with_scheme(buf, next_x, next_y, px1)
        || is_markdown_bullet(buf, next_x, next_y, px1)
        || is_markdown_heading(buf, next_x, next_y, px1)
        || (!both_underlined && is_label_token(buf, next_x, next_y, px1, false))
    {
        return None;
    }

    let prev_ended_digit = raw.as_bytes().last().is_some_and(u8::is_ascii_digit);

    // Block numbered list items (`1. `, `2. `) EXCEPT when continuing a split number, query value
    // (`page_size=` + `25.`), host port (`127.0.0.1:` + `4475.`), or closing a parenthesized URL
    // (`(https://.../34` + `8) is ready`).
    let allow_numbered_cont = (prev_ended_digit && (trailing_spaces == 0 || both_underlined))
        || prev_ended_mid_escape_or_query(raw)
        || raw.ends_with(':')
        || (prev_ended_digit && url_closing_bracket == Some(')'));
    if is_numbered_list_item(buf, next_x, next_y, px1) && !allow_numbered_cont {
        return None;
    }

    // Collect the first URL-char token on `next_y` to inspect its structure.
    let mut next_tok = String::new();
    let mut next_end_x = next_x;
    while next_end_x < px1 {
        if osc8_contains(osc8_entries, next_end_x, next_y) {
            break;
        }
        let s = buf[(next_end_x, next_y)].symbol();
        let c = s.chars().next().unwrap_or(' ');
        if s.chars().count() != 1 || !is_url_char(c) {
            break;
        }
        next_tok.push(c);
        next_end_x += UnicodeWidthStr::width(s).max(1) as u16;
    }
    if next_tok.is_empty() || prev_ended_with_unmatched_bracket(raw) {
        return None;
    }

    // Formatters may put the entire hostname on the following row.
    if matches!(raw, "https://" | "http://")
        && (next_x == url_x || both_underlined)
        && is_valid_detected_url(&format!("{raw}{next_tok}"))
    {
        return Some(next_x);
    }

    let clean_tok = strip_token_closing_punct(&next_tok);
    let rest_is_end = rest_is_end_or_tag(buf, next_end_x, next_y, px1);
    let closed_url_bracket = url_closing_bracket.is_some_and(|close| {
        next_tok
            .trim_end_matches(['.', ',', ';', '!', '?', ':'])
            .ends_with(close)
    });
    let url_ends_here = rest_is_end || closed_url_bracket;

    // Deeply aligned plain text can also be the next sentence in a table.
    if next_x > max_indent
        && !both_underlined
        && !closed_url_bracket
        && !has_tier1_url_syntax(&next_tok)
        && !prev_ended_mid_escape_or_query(raw)
        && !raw.ends_with(['/', '-', '='])
    {
        return None;
    }

    // 1) Exact right-edge wrap (raw terminal / Claude Code), stopping on markdown horizontal rules
    //    or if a valid URL ended with a sentence-final `.` followed by a TitleCase prose word.
    if trailing_spaces == 0 {
        if !both_underlined
            && next_tok.len() >= 3
            && next_tok
                .bytes()
                .all(|b| matches!(b, b'-' | b'=' | b'_' | b'*'))
            && rest_is_end
        {
            return None;
        }
        if let Some(without_dot) = raw.strip_suffix('.')
            && !(raw.ends_with("/.") || raw.ends_with("%2F.") || raw.ends_with("%2f."))
            && is_valid_detected_url(without_dot)
            && !both_underlined
            && !clean_tok.is_empty()
            && (is_title_prose_word(clean_tok)
                || (clean_tok.len() == 1
                    && clean_tok.as_bytes()[0].is_ascii_uppercase()
                    && !rest_is_end))
        {
            return None;
        }
        return Some(next_x);
    }

    // 2) Authentic terminal underline continuation (`\x1b[4m` emitted by agy/glamour across wrapped
    //    rows): requires `cur_x` to be at a real wrap edge (<=8 trailing spaces, OR a consistent
    //    fixed-width wrap >=70 cols across rows, tolerating +/-2 cols for hyphen breaks).
    let at_desktop_wrap =
        cur_x.saturating_sub(px0) >= 70 && wrap_col.is_none_or(|wc| cur_x.abs_diff(wc) <= 2);
    if both_underlined && (trailing_spaces <= 8 || at_desktop_wrap) {
        return Some(next_x);
    }

    // 3) Right-padded plain-text markdown wrap (e.g. agy's 3-col right margin for `http://` links,
    //    or fixed-width desktop markdown wraps).
    if is_non_continuation_token(&next_tok)
        || is_label_token(buf, next_x, next_y, px1, true)
        || prev_ended_with_prose_punct(raw)
    {
        return None;
    }
    let same_wrap_edge = next_end_x.abs_diff(cur_x) <= 2
        && next_end_x.saturating_sub(next_x) >= 24
        && rest_of_row_is_spaces(buf, next_end_x, next_y, px1);
    let in_glamour_band = (74..=82).contains(&cur_x.saturating_sub(px0));
    let desktop_plain_ok = at_desktop_wrap
        && (same_wrap_edge
            || wrap_col.is_some_and(|wc| cur_x.abs_diff(wc) <= 2)
            || prev_ended_mid_escape_or_query(raw)
            || has_tier1_url_syntax(&next_tok)
            || (in_glamour_band && raw.len() >= 55 && !next_tok.contains('/')));
    if trailing_spaces > 8 && !desktop_plain_ok {
        return None;
    }

    // Trailing `:` on a host-only URL (`https://docs.rs:` vs `http://127.0.0.1:` + `4475/...`)
    // only continues into a genuine u16 non-zero numeric port (rejecting dates like `2026/12/09`,
    // fractions like `1/2`, and prose numbers like `https://docs.rs:` + `42` / `2026.`).
    if let Some(without_colon) = raw.strip_suffix(':') {
        let port = clean_tok.split(['/', '?', '#', '&']).next().unwrap_or("");
        let Ok(port_num) = port.parse::<u16>() else {
            return None;
        };
        if port_num == 0 {
            return None;
        }
        let after_port = &clean_tok[port.len()..];
        if !after_port.is_empty() {
            let numeric_slash_prose = after_port.bytes().all(|b| b.is_ascii_digit() || b == b'/');
            return (!numeric_slash_prose
                && (url_ends_here || has_percent_encoding(&next_tok) || port_num >= 80))
                .then_some(next_x);
        }
        let host = without_colon
            .strip_prefix("https://")
            .or_else(|| without_colon.strip_prefix("http://"))
            .unwrap_or(without_colon);
        let is_local_or_ip_host = host.eq_ignore_ascii_case("localhost")
            || (host.starts_with('[') && host.ends_with(']'))
            || host.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        return (is_local_or_ip_host
            && (url_ends_here || (next_tok.ends_with('.') && port_num >= 80)))
            .then_some(next_x);
    }

    // Trailing `?` in prose (`Did you open https://.../pull/348?`) only continues into a genuine
    // query string (`key=val`, `=val`, percent-encoding, or same-column wrapped line).
    if raw.ends_with('?') {
        let has_query_assign =
            next_tok.as_bytes().windows(3).any(|w| {
                w[1] == b'=' && !matches!(w[0], b'=' | b'!' | b'<' | b'>') && w[2] != b'='
            }) || (next_tok.starts_with('=') && !next_tok.starts_with("=="));
        return (same_wrap_edge || has_query_assign || has_percent_encoding(&next_tok))
            .then_some(next_x);
    }

    // Trailing `.` on `cur_y` is usually a sentence period (`https://docs.rs/ratatui.`), EXCEPT:
    // - dotfile/dotdir segments (`/.` or `%2F.`, e.g. `...%2F.` + `planning%2F...` / `gitignore`),
    // - split hostnames/IPs (`https://host.` / `app.staging.example.` / `http://127.0.`),
    // - version segments (`v2.` + `3/changelog`), percent-encoded tails, or genuine extensions.
    if let Some(without_dot) = raw.strip_suffix('.') {
        let is_dot_segment = raw.ends_with("/.") || raw.ends_with("%2F.") || raw.ends_with("%2f.");
        if is_dot_segment {
            let starts_alnum = clean_tok
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric);
            return (starts_alnum
                && (url_ends_here || has_percent_encoding(&next_tok) || same_wrap_edge))
                .then_some(next_x);
        }
        let after_scheme = without_dot
            .strip_prefix("https://")
            .or_else(|| without_dot.strip_prefix("http://"))
            .unwrap_or(without_dot);
        if !after_scheme.contains('/') {
            let host_is_ipv4_prefix = after_scheme
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'.');
            let host_has_port_or_localhost =
                after_scheme.contains(':') || after_scheme.eq_ignore_ascii_case("localhost");
            let last_host_label = after_scheme
                .rsplit_once('.')
                .map(|(_, l)| l.to_ascii_lowercase());
            let host_already_complete_tld = last_host_label.as_deref().is_some_and(is_common_tld);
            let host_already_full_ipv4 =
                host_is_ipv4_prefix && after_scheme.bytes().filter(|&b| b == b'.').count() >= 3;
            if host_has_port_or_localhost || host_already_full_ipv4 {
                return None;
            }
            if same_wrap_edge || has_percent_encoding(&next_tok) {
                return Some(next_x);
            }
            if !is_valid_detected_url(without_dot) {
                return (!is_title_prose_word(clean_tok)
                    && clean_tok
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_alphanumeric))
                .then_some(next_x);
            }
            let host_part = clean_tok.split(['/', '?', '#', '&']).next().unwrap_or("");
            let has_port = host_part.rsplit_once(':').is_some_and(|(h, p)| {
                let h_last = h.rsplit_once('.').map(|(_, l)| l).unwrap_or(h);
                let h_valid_tld = host_is_ipv4_prefix
                    || (!h_last.is_empty()
                        && h_last.bytes().all(|b| b.is_ascii_alphabetic())
                        && is_common_tld(h_last));
                !h.is_empty()
                    && h_valid_tld
                    && p.parse::<u16>().is_ok_and(|port| port > 0)
                    && h.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-')
                    })
                    && (host_is_ipv4_prefix || !h.bytes().all(|b| b.is_ascii_digit()))
                    && (clean_tok.contains('/') || (url_ends_here && !host_already_complete_tld))
            });
            // Subdomain label matching a TLD (`.dev.` + `tailnet.ts.net:4475/dashboard`) or
            // second-level ccTLD (`.co.` + `uk/docs/...`) still continues cleanly, while complete
            // domains (`docs.rs.` + `links.rs` / `app/page.tsx` / `dev/null`) stop.
            let cctld_second_level = matches!(
                last_host_label.as_deref(),
                Some("co" | "com" | "org" | "net" | "edu" | "gov" | "ac" | "ne" | "or")
            ) && clean_tok.contains('/')
                && is_cctld_two_letter(host_part);
            if host_already_complete_tld {
                return (has_port || cctld_second_level).then_some(next_x);
            }
            let lower_host_with_dot = host_part.rsplit_once('.').is_some_and(|(_, tld)| {
                !tld.is_empty()
                    && tld.bytes().all(|b| b.is_ascii_alphabetic())
                    && is_common_tld(tld)
                    && host_part.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-')
                    })
                    && (clean_tok.contains('/')
                        || (url_ends_here && host_part.bytes().filter(|&b| b == b'.').count() >= 2))
            });
            let tld_with_path = clean_tok.contains('/') && is_common_tld(host_part);
            let ipv4_cont = host_is_ipv4_prefix
                && !host_part.is_empty()
                && host_part.bytes().all(|b| b.is_ascii_digit() || b == b'.');
            return (has_port || lower_host_with_dot || tld_with_path || ipv4_cont)
                .then_some(next_x);
        }

        if prev_ended_with_complete_extension(without_dot) {
            return None;
        }
        if same_wrap_edge || has_percent_encoding(&next_tok) {
            return Some(next_x);
        }
        // Dotted version continuation (`releases/v2.` + `3/changelog` or `v1.0.` + `2`), never
        // merging bare numeric IDs like `pull/348.` with dates (`2026/12/09`) or prose decimals.
        let last_seg = after_scheme.rsplit('/').next().unwrap_or("");
        let version_seg =
            last_seg.starts_with('v') || last_seg.contains('.') || last_seg.contains("-v");
        if version_seg
            && without_dot
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_digit)
            && clean_tok.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && url_ends_here
        {
            return Some(next_x);
        }
        let ext_part = clean_tok.split(['?', '#', '&']).next().unwrap_or("");
        let has_query_or_frag = ext_part.len() < clean_tok.len();
        if !ext_part.is_empty() && !ext_part.contains('/') {
            if (url_ends_here || has_query_or_frag) && is_case_consistent_extension(ext_part) {
                return Some(next_x);
            }
            if url_ends_here
                && let Some((stem, last_ext)) = ext_part.rsplit_once('.')
                && !stem.is_empty()
                && is_case_consistent_extension(last_ext)
                && (is_compound_middle_ext(stem)
                    || is_rustdoc_item_prefix(without_dot)
                    || (stem
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                        && stem.bytes().any(|b| b == b'_' || b.is_ascii_digit())))
            {
                return Some(next_x);
            }
        }
        return None;
    }

    // Split extension completing a real case-consistent extension (`.htm`+`l`, `.htm`+`l?v=1`,
    // `.ts`+`x#L42`, `.js`+`on%2F...`, `.js`+`on.gz`, `.markdo`+`wn`), while preventing
    // `.js` + `on the staging server` prose merges.
    let ext_tail_len = clean_tok
        .bytes()
        .take_while(u8::is_ascii_alphanumeric)
        .count();
    let ext_tail = &clean_tok[..ext_tail_len];
    let tail_rest = &clean_tok[ext_tail_len..];
    let has_valid_ext_suffix = tail_rest.starts_with(['?', '#', '&', '/'])
        || (tail_rest.len() >= 3 && tail_rest.as_bytes()[..3].eq_ignore_ascii_case(b"%2f"))
        || tail_rest
            .strip_prefix('.')
            .and_then(|s| s.split(['?', '#', '&']).next())
            .is_some_and(is_case_consistent_extension);
    if !ext_tail.is_empty()
        && (tail_rest.is_empty() || has_valid_ext_suffix)
        && let Some(ext_prefix) = path_tail_extension(raw)
        && is_case_consistent_extension(&format!("{ext_prefix}{ext_tail}"))
        && (!is_complete_url_extension(ext_prefix)
            || has_valid_ext_suffix
            || url_ends_here
            || same_wrap_edge)
    {
        return Some(next_x);
    }

    // If `raw` already ends with a complete file extension (`.png`, `.html`, `.js`, `.tar`, etc.)
    // and Row 1 did not extend it above, only continue for queries/fragments (`?`, `#`, `&`),
    // path segments (`/` / `%2F`, e.g. `next.js/pull/123`), compound extensions (`.tar`+`.gz`),
    // or unambiguous wrapped percent-encoding / same-wrap-edge continuations (`proj.go`+`lang%2F...`).
    if prev_ended_with_complete_extension(raw) {
        let starts_query_or_path =
            matches!(next_tok.as_bytes().first(), Some(b'?' | b'#' | b'&' | b'/'))
                || (next_tok.len() >= 3 && next_tok.as_bytes()[..3].eq_ignore_ascii_case(b"%2f"));
        let starts_compound_ext = clean_tok
            .strip_prefix('.')
            .and_then(|s| s.split(['?', '#', '&']).next())
            .is_some_and(is_case_consistent_extension);
        if !(starts_query_or_path
            || starts_compound_ext
            || same_wrap_edge
            || has_percent_encoding(&next_tok))
        {
            return None;
        }
    }

    if same_wrap_edge {
        return Some(next_x);
    }

    if token_has_url_syntax(&next_tok, url_ends_here) {
        return Some(next_x);
    }

    if clean_tok.is_empty() {
        return None;
    }
    if prev_ended_mid_escape_or_query(raw) {
        return Some(next_x);
    }

    // Pure-alphanumeric final tail (allowing trailing `)` / `.` / `,` / `]`):
    // - 3rd+ row continuing from the exact prior wrap column, OR
    // - 2-row hash/id tail (>=4 chars mixing letters and digits, e.g. `commits/a8f9c2e4b1` + `d03f8a`).
    if clean_tok.bytes().all(|b| b.is_ascii_alphanumeric()) {
        if closed_url_bracket && prev_ended_digit && clean_tok.bytes().all(|b| b.is_ascii_digit()) {
            return Some(next_x);
        }
        if wrap_step >= 1
            && wrap_col.is_some_and(|wc| cur_x.abs_diff(wc) <= 2)
            && url_ends_here
            && !next_tok.ends_with('.')
            && !is_title_prose_word(clean_tok)
        {
            return Some(next_x);
        }
        let is_mixed_id = clean_tok.len() >= 4
            && clean_tok.bytes().any(|b| b.is_ascii_digit())
            && clean_tok.bytes().any(|b| b.is_ascii_lowercase());
        if is_mixed_id && !next_tok.ends_with('.') && url_ends_here {
            return Some(next_x);
        }
    }
    None
}

fn starts_with_scheme(buf: &Buffer, x: u16, y: u16, px1: u16) -> bool {
    let matches_bytes = |pat: &[u8]| -> bool {
        if x.saturating_add(pat.len() as u16) > px1 {
            return false;
        }
        pat.iter()
            .enumerate()
            .all(|(i, &b)| buf[(x + i as u16, y)].symbol().as_bytes() == [b])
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

fn is_pdf_extension(ext: &str) -> bool {
    ext == "pdf"
}

fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| is_pdf_extension(&ext.to_ascii_lowercase()))
}

fn is_viewable_file(path: &Path) -> bool {
    is_image_path(path) || is_pdf_path(path) || is_likely_text_file(path)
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

                let line_indent = leading_space_indent(buf, y, px0, px1);
                let start_x = x;
                let mut raw = String::new();
                let mut positions: Vec<(u16, u16)> = Vec::new();
                let mut cur_y = y;
                let mut cur_x = x;
                let mut row_lens: Vec<usize> = Vec::with_capacity(3);
                let mut row_exact_wrap: Vec<bool> = Vec::with_capacity(3);

                for wrap_step in 0..MAX_LINK_ROWS {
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
                    if row_lens.last().copied() != Some(raw.len()) {
                        row_lens.push(raw.len());
                        row_exact_wrap.push(cur_x == px1);
                    }
                    // Continue onto next line when wrapped at the right edge (or within a padded
                    // markdown margin of <=6 trailing spaces for a path containing `/`, or a long
                    // >=30-char path hitting a fixed-width desktop wrap >=70 cols), never
                    // continuing past a prose terminator or an already attached `#anchor`/`:line`.
                    let has_colon_digits = raw.rsplit_once(':').is_some_and(|(_, d)| {
                        !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())
                    });
                    let exact_edge = cur_x == px1;
                    let padded_ok = !raw.ends_with([':', '!', '?', ',', ';'])
                        && !raw.contains('#')
                        && !has_colon_digits
                        && raw.contains('/')
                        && (px1 - cur_x <= 6
                            || (cur_x.saturating_sub(px0) >= 70 && raw.len() >= 30));
                    // A file can break inside an indented table column far from the
                    // pane edge. Only follow the same column and still require an existing file.
                    let table_gap = start_x > px0
                        && raw.contains('/')
                        && px1 - cur_x >= 2
                        && buf[(cur_x, cur_y)].symbol() == " "
                        && buf[(cur_x + 1, cur_y)].symbol() == " ";
                    let edge_wrap =
                        (exact_edge || padded_ok) && rest_of_row_is_spaces(buf, cur_x, cur_y, px1);
                    if wrap_step + 1 < MAX_LINK_ROWS && cur_y + 1 < py1 && (edge_wrap || table_gap)
                    {
                        let next_y = cur_y + 1;
                        let max_indent = px0.saturating_add(line_indent).saturating_add(4).min(px1);
                        let mut cont_x = px0;
                        while cont_x < max_indent.max(start_x)
                            && buf[(cont_x, next_y)].symbol() == " "
                        {
                            cont_x += 1;
                        }
                        let raw_exact_cont = exact_edge && cont_x == px0;
                        let exact_anchor_guard_ok = raw_exact_cont
                            || (!raw.ends_with([':', '!', '?', ',', ';'])
                                && !raw.contains('#')
                                && !has_colon_digits);
                        if cont_x < px1
                            && ((edge_wrap && cont_x <= max_indent) || cont_x == start_x)
                            && exact_anchor_guard_ok
                            && {
                                let ns = buf[(cont_x, next_y)].symbol();
                                ns.chars().count() == 1
                                    && ((raw_exact_cont && !(has_colon_digits && ns == "#"))
                                        || !matches!(ns, "#" | ":"))
                                    && ns.chars().next().is_some_and(is_file_path_char)
                            }
                            && !starts_with_scheme(buf, cont_x, next_y, px1)
                            && !is_markdown_bullet(buf, cont_x, next_y, px1)
                            && !is_markdown_heading(buf, cont_x, next_y, px1)
                            && !is_numbered_list_item(buf, cont_x, next_y, px1)
                        {
                            cur_y = next_y;
                            cur_x = cont_x;
                            continue;
                        }
                    }
                    break;
                }

                let first_row_len = row_lens.first().copied().unwrap_or(0);
                let mut matched_len: Option<usize> = None;
                for (idx, &cand_len) in row_lens.iter().enumerate().rev() {
                    if cand_len == 0 {
                        continue;
                    }
                    let slice = &raw[..cand_len];
                    if let Some((clean_len, fragment)) = extract_file_path_and_line(slice) {
                        if idx > 0 && clean_len <= row_lens[idx - 1] {
                            let prev_slice = &raw[..row_lens[idx - 1]];
                            let added_fragment = row_exact_wrap[idx - 1]
                                && fragment.is_some()
                                && extract_file_path_and_line(prev_slice)
                                    != Some((clean_len, fragment.clone()));
                            if !added_fragment {
                                continue;
                            }
                        }
                        let candidate = &slice[..clean_len];
                        if !candidate.contains("://") || candidate.starts_with("file://") {
                            // Highlight up through any `:line` / `#L42` suffix so clicking the line
                            // number works too, trimming only trailing prose punctuation.
                            let span_len = trim_trailing_prose_len(slice).max(clean_len);
                            let spans = positions_to_spans(&positions[..span_len]);
                            let overlaps_existing = spans.iter().any(|&(sy, sx0, sx1)| {
                                (sx0..sx1).any(|cx| {
                                    existing_hits.iter().any(|h| h.contains(cx, sy))
                                        || hits.iter().any(|h| h.contains(cx, sy))
                                })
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
                                    matched_len = Some(cand_len);
                                    break;
                                }
                            }
                        }
                    }
                }
                let next_x = if matched_len.is_some_and(|l| l > first_row_len) {
                    px1
                } else if cur_y > y {
                    (start_x + first_row_len as u16).max(start_x + 1)
                } else {
                    cur_x.max(start_x + 1)
                };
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
        let b_num = b
            .strip_prefix('L')
            .or_else(|| b.strip_prefix('l'))
            .unwrap_or(b);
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
        && !is_pdf_extension(e)
        && is_binary_extension(e)
    {
        return None;
    }

    let plausible = if check_part.contains('/') {
        true
    } else if let Some(ref e) = ext {
        is_known_text_extension(e) || is_image_extension(e) || is_pdf_extension(e)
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

/// Resolve Codex's label-only underlined markdown links (`[label](target)`) back to their real
/// local file or HTTP targets using the active session's rollout JSONL transcript.
///
/// Codex's workspace TUI hides link targets on screen and opens its own right-hand preview pane
/// on click (which cannot render PDFs or interactive HTML). Matching underlined spans against
/// assistant markdown links lets Desk open them directly in the browser viewer instead.
pub fn detect_and_style_codex_markdown_links(
    buf: &mut Buffer,
    codex_panes: &[(Rect, Option<String>)],
    project_dirs: &[String],
    existing_hits: &[LinkHit],
) -> Vec<LinkHit> {
    let mut hits: Vec<LinkHit> = Vec::new();
    let mut dir_links_cache: HashMap<String, HashMap<String, String>> = HashMap::new();

    for (pane, base_dir) in codex_panes {
        let Some(dir) = base_dir.as_deref().filter(|d| !d.is_empty()) else {
            continue;
        };
        let label_targets = dir_links_cache
            .entry(dir.to_string())
            .or_insert_with(|| codex_markdown_links_for_dir_cached(dir));
        if label_targets.is_empty() {
            continue;
        }
        let mut combined_existing: Vec<LinkHit> =
            Vec::with_capacity(existing_hits.len() + hits.len());
        combined_existing.extend_from_slice(existing_hits);
        combined_existing.extend_from_slice(&hits);
        let pane_hits = detect_underlined_label_links(
            buf,
            *pane,
            Some(dir),
            project_dirs,
            label_targets,
            &combined_existing,
        );
        hits.extend(pane_hits);
    }

    hits
}

#[derive(Clone)]
struct UnderlinedRun {
    row: u16,
    x0: u16,
    x1: u16,
    text: String,
    reaches_line_end: bool,
    starts_line: bool,
}

fn rest_of_row_is_spaces_or_divider(buf: &Buffer, start_x: u16, y: u16, px1: u16) -> bool {
    for x in start_x..px1 {
        let sym = buf[(x, y)].symbol();
        if sym == "│" {
            return true;
        }
        if !matches!(sym, " " | "") {
            return false;
        }
    }
    true
}

fn collect_underlined_runs_in_row(
    buf: &Buffer,
    y: u16,
    px0: u16,
    px1: u16,
    existing_hits: &[LinkHit],
) -> Vec<UnderlinedRun> {
    let mut runs = Vec::new();
    let mut first_non_space_x: Option<u16> = None;
    for x in px0..px1 {
        if !matches!(buf[(x, y)].symbol(), " " | "") {
            first_non_space_x = Some(x);
            break;
        }
    }

    let mut x = px0;
    while x < px1 {
        if !buf[(x, y)].modifier.contains(Modifier::UNDERLINED) || hits_contain(existing_hits, x, y)
        {
            x += 1;
            continue;
        }
        let run_start = x;
        while x < px1
            && buf[(x, y)].modifier.contains(Modifier::UNDERLINED)
            && !hits_contain(existing_hits, x, y)
        {
            let w = UnicodeWidthStr::width(buf[(x, y)].symbol()).max(1) as u16;
            x = x.saturating_add(w).min(px1);
        }
        let run_end = x;

        // Trim leading/trailing whitespace cells from the underlined span.
        let mut t0 = run_start;
        while t0 < run_end && matches!(buf[(t0, y)].symbol(), " " | "") {
            t0 += 1;
        }
        let mut t1 = run_end;
        while t1 > t0 && matches!(buf[(t1 - 1, y)].symbol(), " " | "") {
            t1 -= 1;
        }
        if t1 <= t0 {
            continue;
        }

        let mut text = String::new();
        let mut cx = t0;
        while cx < t1 {
            let sym = buf[(cx, y)].symbol();
            if !sym.is_empty() {
                text.push_str(sym);
            }
            cx += UnicodeWidthStr::width(sym).max(1) as u16;
        }
        if text.trim().is_empty() {
            continue;
        }

        runs.push(UnderlinedRun {
            row: y,
            x0: t0,
            x1: t1,
            text,
            reaches_line_end: rest_of_row_is_spaces_or_divider(buf, run_end, y, px1),
            starts_line: first_non_space_x.is_some_and(|fx| fx == t0),
        });
    }
    runs
}

fn normalize_link_label(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '`' {
            continue;
        }
        if (c == '*' || c == '_') && chars.peek() == Some(&c) {
            chars.next();
            continue;
        }
        cleaned.push(c);
    }
    let trimmed = cleaned.trim().trim_matches('*').trim_matches('_').trim();
    trimmed.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn resolve_codex_link_target(
    raw_target: &str,
    base_dir: Option<&str>,
    project_dirs: &[String],
) -> Option<(String, Osc8Style)> {
    let trimmed = raw_target
        .trim()
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(raw_target.trim())
        .trim();
    if trimmed.is_empty() {
        return None;
    }
    if is_safe_http_url(trimmed) {
        return Some((trimmed.to_string(), Osc8Style::Http));
    }
    if let Some((canon, fragment)) = resolve_file_url_path(trimmed) {
        let kind = if is_markdown_path(&canon) {
            Osc8Style::Markdown
        } else {
            Osc8Style::CodeFile
        };
        return Some((format_deskfile_url(&canon, fragment.as_deref()), kind));
    }
    if let Some((clean_len, fragment)) = extract_file_path_and_line(trimmed) {
        let candidate = &trimmed[..clean_len];
        if let Some(canon) = resolve_existing_file_path_cached(candidate, base_dir, project_dirs) {
            let kind = if is_markdown_path(&canon) {
                Osc8Style::Markdown
            } else {
                Osc8Style::CodeFile
            };
            return Some((format_deskfile_url(&canon, fragment.as_deref()), kind));
        }
    }
    None
}

fn wrapped_label_target<'a>(
    parts: &[&str],
    targets: &'a HashMap<String, String>,
) -> Option<&'a String> {
    if let Some(target) = targets.get(&normalize_link_label(&parts.join(" "))) {
        return Some(target);
    }
    if parts.len() < 2 {
        return None;
    }
    if let Some(target) = targets.get(&normalize_link_label(&parts.concat())) {
        return Some(target);
    }
    if parts.len() < 3 {
        return None;
    }
    // A narrow pane can break both between and within words. Allow a missing
    // space only at a row boundary, and decline ambiguous mixed matches.
    let mut matches = targets.iter().filter(|(key, _)| {
        let mut rest = key.as_str();
        for &part in parts {
            let Some(tail) = rest.strip_prefix(part) else {
                return false;
            };
            rest = tail.trim_start();
        }
        rest.is_empty()
    });
    let (_, target) = matches.next()?;
    matches.next().is_none().then_some(target)
}

fn detect_underlined_label_links(
    buf: &mut Buffer,
    pane: Rect,
    base_dir: Option<&str>,
    project_dirs: &[String],
    label_targets: &HashMap<String, String>,
    existing_hits: &[LinkHit],
) -> Vec<LinkHit> {
    let area = buf.area;
    let max_x = area.x.saturating_add(area.width);
    let max_y = area.y.saturating_add(area.height);
    let px0 = pane.x.max(area.x);
    let px1 = pane.x.saturating_add(pane.width).min(max_x);
    let py0 = pane.y.max(area.y);
    let py1 = pane.y.saturating_add(pane.height).min(max_y);
    if px1 <= px0 + 2 || py1 <= py0 {
        return Vec::new();
    }

    let row_runs: Vec<Vec<UnderlinedRun>> = (py0..py1)
        .map(|y| collect_underlined_runs_in_row(buf, y, px0, px1, existing_hits))
        .collect();
    let mut consumed: Vec<Vec<bool>> = row_runs.iter().map(|r| vec![false; r.len()]).collect();
    let mut hits: Vec<LinkHit> = Vec::new();

    for r_idx in 0..row_runs.len() {
        for run_idx in 0..row_runs[r_idx].len() {
            if consumed[r_idx][run_idx] {
                continue;
            }
            // Bound the search to the same ten visible rows used for URL wrapping.
            let mut chain: Vec<(usize, usize)> = vec![(r_idx, run_idx)];
            let mut cur_r = r_idx;
            let mut cur_i = run_idx;
            while chain.len() < MAX_LINK_ROWS && row_runs[cur_r][cur_i].reaches_line_end {
                let next_r = cur_r + 1;
                if next_r >= row_runs.len() || row_runs[next_r].is_empty() {
                    break;
                }
                if consumed[next_r][0] || !row_runs[next_r][0].starts_line {
                    break;
                }
                chain.push((next_r, 0));
                cur_r = next_r;
                cur_i = 0;
            }

            // Try longest wrapped match first, falling back to single-row match.
            for take in (1..=chain.len()).rev() {
                let slice = &chain[..take];
                let parts: Vec<_> = slice
                    .iter()
                    .map(|&(ri, ii)| row_runs[ri][ii].text.as_str())
                    .collect();
                if let Some(target) = wrapped_label_target(&parts, label_targets)
                    && let Some((url, style_kind)) =
                        resolve_codex_link_target(target, base_dir, project_dirs)
                {
                    let spans: Vec<(u16, u16, u16)> = slice
                        .iter()
                        .map(|&(ri, ii)| {
                            let run = &row_runs[ri][ii];
                            (run.row, run.x0, run.x1)
                        })
                        .collect();
                    match style_kind {
                        Osc8Style::Http => style_spans(buf, &spans, max_x, max_y),
                        Osc8Style::Markdown => style_md_spans(buf, &spans, max_x, max_y),
                        Osc8Style::CodeFile => style_code_file_spans(buf, &spans, max_x, max_y),
                    }
                    hits.push(LinkHit { url, spans });
                    for &(ri, ii) in slice {
                        consumed[ri][ii] = true;
                    }
                    break;
                }
            }
        }
    }

    hits
}

fn extract_markdown_links_from_text(text: &str, out: &mut HashMap<String, String>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'[' {
            i += 1;
            continue;
        }
        // Skip markdown image syntax `![alt](src)`.
        if i > 0 && bytes[i - 1] == b'!' {
            i += 1;
            continue;
        }
        // Find matching `]` within a reasonable label length without crossing paragraph breaks.
        let label_start = i + 1;
        let mut j = label_start;
        let mut bracket_depth = 0usize;
        let mut label_end = None;
        while j < bytes.len() && j - label_start <= 240 {
            match bytes[j] {
                b'\n' if j + 1 < bytes.len() && bytes[j + 1] == b'\n' => break,
                b'[' => bracket_depth += 1,
                b']' => {
                    if bracket_depth == 0 {
                        label_end = Some(j);
                        break;
                    }
                    bracket_depth -= 1;
                }
                _ => {}
            }
            j += 1;
        }
        let Some(lend) = label_end else {
            i += 1;
            continue;
        };
        if lend + 1 >= bytes.len() || bytes[lend + 1] != b'(' {
            i = lend + 1;
            continue;
        }
        let target_start = lend + 2;
        if target_start >= bytes.len() {
            break;
        }

        // Parse either `(<path with spaces>)` or `(target)` with balanced nested parens.
        let (target_slice, after_close) = if bytes[target_start] == b'<' {
            let mut k = target_start + 1;
            let mut found = None;
            while k < bytes.len() && k - target_start <= 1024 {
                if bytes[k] == b'\n' {
                    break;
                }
                if bytes[k] == b'>' && k + 1 < bytes.len() && bytes[k + 1] == b')' {
                    found = Some((&text[target_start + 1..k], k + 2));
                    break;
                }
                k += 1;
            }
            let Some(pair) = found else {
                i = target_start;
                continue;
            };
            pair
        } else {
            let mut k = target_start;
            let mut paren_depth = 0usize;
            let mut found = None;
            while k < bytes.len() && k - target_start <= 1024 {
                match bytes[k] {
                    b'\n' => break,
                    b'(' => paren_depth += 1,
                    b')' => {
                        if paren_depth == 0 {
                            found = Some((&text[target_start..k], k + 1));
                            break;
                        }
                        paren_depth -= 1;
                    }
                    _ => {}
                }
                k += 1;
            }
            let Some(pair) = found else {
                i = target_start;
                continue;
            };
            // Drop optional markdown link title `[label](url "title")`.
            let raw_t = pair.0.trim();
            let clean_t = raw_t
                .split_once(|c: char| c.is_ascii_whitespace())
                .map_or(raw_t, |(head, _)| head);
            (clean_t, pair.1)
        };

        let label = normalize_link_label(&text[label_start..lend]);
        let target = target_slice.trim();
        if label.chars().count() >= 2 && !target.is_empty() {
            out.insert(label, target.to_string());
        }
        i = after_close;
    }
}

fn read_codex_rollout_cwd(path: &Path) -> Option<PathBuf> {
    let file = std::fs::File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut first_line = String::new();
    if reader.read_line(&mut first_line).ok()? == 0 {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(&first_line).ok()?;
    let cwd = val.get("payload")?.get("cwd")?.as_str()?;
    let p = Path::new(cwd);
    Some(std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
}

fn parse_codex_rollout_links(path: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(file) = std::fs::File::open(path) else {
        return out;
    };
    let reader = BufReader::new(file);
    for line in reader.lines().map_while(Result::ok) {
        if !line.contains("](") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let Some(kind) = val.get("type").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(payload) = val.get("payload") else {
            continue;
        };
        match kind {
            "event_msg" => match payload.get("type").and_then(|v| v.as_str()) {
                Some("item_completed") => {
                    if let Some(item) = payload.get("item")
                        && item.get("type").and_then(|v| v.as_str()) == Some("AgentMessage")
                        && let Some(content) = item.get("content").and_then(|v| v.as_array())
                    {
                        for part in content {
                            if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                                extract_markdown_links_from_text(text, &mut out);
                            }
                        }
                    }
                }
                Some("agent_message") => {
                    if let Some(msg) = payload.get("message").and_then(|v| v.as_str()) {
                        extract_markdown_links_from_text(msg, &mut out);
                    }
                }
                _ => {}
            },
            "response_item" => {
                if payload.get("type").and_then(|v| v.as_str()) == Some("message")
                    && payload.get("role").and_then(|v| v.as_str()) == Some("assistant")
                    && let Some(content) = payload.get("content").and_then(|v| v.as_array())
                {
                    for part in content {
                        if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                            extract_markdown_links_from_text(text, &mut out);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn collect_recent_codex_rollouts(sessions_dir: &Path) -> Vec<(SystemTime, u64, PathBuf)> {
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let Ok(years_rd) = std::fs::read_dir(sessions_dir) else {
        return files;
    };
    let mut years: Vec<PathBuf> = years_rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    years.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    years.truncate(2);

    for year_dir in years {
        let Ok(months_rd) = std::fs::read_dir(&year_dir) else {
            continue;
        };
        let mut months: Vec<PathBuf> = months_rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        months.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
        months.truncate(3);

        for month_dir in months {
            let Ok(days_rd) = std::fs::read_dir(&month_dir) else {
                continue;
            };
            let mut days: Vec<PathBuf> = days_rd
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir())
                .collect();
            days.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
            days.truncate(14);

            for day_dir in days {
                let Ok(entries) = std::fs::read_dir(&day_dir) else {
                    continue;
                };
                for entry in entries.filter_map(Result::ok) {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                        continue;
                    }
                    let Ok(meta) = entry.metadata() else {
                        continue;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    files.push((mtime, meta.len(), path));
                }
            }
        }
    }

    files.sort_by_key(|b| std::cmp::Reverse(b.0));
    files.truncate(32);
    files
}

fn codex_sessions_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(home).join("sessions"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".codex").join("sessions"))
}

#[cfg(test)]
fn load_codex_links_from_sessions_dir(
    sessions_dir: &Path,
    base_dir: &str,
) -> HashMap<String, String> {
    let target_dir = std::fs::canonicalize(base_dir).unwrap_or_else(|_| PathBuf::from(base_dir));
    let recent = collect_recent_codex_rollouts(sessions_dir);
    let mut matching: Vec<PathBuf> = recent
        .into_iter()
        .filter(|(_, _, p)| read_codex_rollout_cwd(p).as_ref() == Some(&target_dir))
        .take(3)
        .map(|(_, _, p)| p)
        .collect();
    matching.reverse();
    let mut merged = HashMap::new();
    for p in matching {
        merged.extend(parse_codex_rollout_links(&p));
    }
    merged
}

fn codex_markdown_links_for_dir_cached(base_dir: &str) -> HashMap<String, String> {
    #[cfg(test)]
    {
        let Some(dir) = codex_sessions_dir() else {
            return HashMap::new();
        };
        load_codex_links_from_sessions_dir(&dir, base_dir)
    }

    #[cfg(not(test))]
    {
        struct CachedRollout {
            mtime: SystemTime,
            len: u64,
            cwd: Option<PathBuf>,
            links: Option<HashMap<String, String>>,
        }
        struct CodexRolloutCache {
            last_scan: Option<Instant>,
            recent: Vec<(SystemTime, u64, PathBuf)>,
            files: HashMap<PathBuf, CachedRollout>,
        }
        static CACHE: OnceLock<Mutex<CodexRolloutCache>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| {
            Mutex::new(CodexRolloutCache {
                last_scan: None,
                recent: Vec::new(),
                files: HashMap::new(),
            })
        });
        let Some(sessions_dir) = codex_sessions_dir() else {
            return HashMap::new();
        };
        let target_dir =
            std::fs::canonicalize(base_dir).unwrap_or_else(|_| PathBuf::from(base_dir));
        let now = Instant::now();

        let Ok(mut guard) = cache.lock() else {
            return HashMap::new();
        };
        let needs_scan = guard
            .last_scan
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(2));
        if needs_scan {
            guard.recent = collect_recent_codex_rollouts(&sessions_dir);
            guard.last_scan = Some(now);
            if guard.files.len() > 64 {
                let keep: std::collections::HashSet<PathBuf> =
                    guard.recent.iter().map(|(_, _, p)| p.clone()).collect();
                guard.files.retain(|k, _| keep.contains(k));
            }
        }

        let recent_snapshot = guard.recent.clone();
        let mut exact_matches: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        let mut prefix_matches: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        for (mtime, len, path) in recent_snapshot {
            let entry = guard.files.entry(path.clone()).or_insert_with(|| {
                let cwd = read_codex_rollout_cwd(&path);
                CachedRollout {
                    mtime,
                    len,
                    cwd,
                    links: None,
                }
            });
            if entry.mtime != mtime || entry.len != len {
                entry.mtime = mtime;
                entry.len = len;
                entry.cwd = read_codex_rollout_cwd(&path);
                entry.links = None;
            }
            if let Some(ref cwd) = entry.cwd {
                if *cwd == target_dir {
                    exact_matches.push((mtime, len, path));
                } else if target_dir.starts_with(cwd) || cwd.starts_with(&target_dir) {
                    prefix_matches.push((mtime, len, path));
                }
            }
        }

        let mut chosen = if !exact_matches.is_empty() {
            exact_matches
        } else {
            prefix_matches
        };
        chosen.truncate(3);
        chosen.reverse(); // oldest -> newest so latest turn wins

        let mut merged = HashMap::new();
        for (_, _, path) in chosen {
            if let Some(entry) = guard.files.get_mut(&path) {
                let links = entry
                    .links
                    .get_or_insert_with(|| parse_codex_rollout_links(&path));
                for (k, v) in links.iter() {
                    merged.insert(k.clone(), v.clone());
                }
            }
        }
        merged
    }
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
    let is_pdf = is_pdf_path(path);
    if !is_image && !is_pdf && !is_likely_text_file(path) {
        return Err("Binary files cannot be opened in the viewer.".into());
    }

    if !is_image && !is_pdf && !is_markdown_path(path) && crate::config::code_opener() == "editor" {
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
    if is_ssh_session()
        && std::env::var("DESK_BROWSER")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .is_none()
    {
        crate::terminal_guard::emit_osc52(abs_path);
        return Ok("phone clipboard (path)");
    }

    if is_image || is_pdf {
        return open_local_preview_file(path, None);
    }

    let content =
        std::fs::read_to_string(path).map_err(|e| format!("Could not read {abs_path}: {e}"))?;
    let title = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Document");
    let preview_path =
        write_standalone_file_preview(abs_path, title, &content, is_markdown_path(path))?;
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
            body.push_str(&format!(
                "<h{level}>{}</h{level}>\n",
                render_inline_md(text)
            ));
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
                if let Some(rest) = item
                    .strip_prefix("[x] ")
                    .or_else(|| item.strip_prefix("[X] "))
                {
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
pub fn is_ssh_session() -> bool {
    std::env::var_os("SSH_CONNECTION").is_some_and(|v| !v.is_empty())
        || std::env::var_os("SSH_TTY").is_some_and(|v| !v.is_empty())
}

/// Resolve the SSH-forwarded Termux/mobile companion bridge URL.
/// Precedence: `DESK_MOBILE_BRIDGE` -> `LC_DESK_BRIDGE` (passed through default OpenSSH
/// `AcceptEnv LANG LC_*` via client `SetEnv LC_DESK_BRIDGE=http://127.0.0.1:19877` so
/// multiple mobile devices like phone + tablet can forward distinct ports without colliding)
/// -> `http://127.0.0.1:19876`.
fn resolve_mobile_bridge_url(desk_env: Option<&str>, lc_env: Option<&str>) -> String {
    desk_env
        .into_iter()
        .chain(lc_env)
        .map(|v| v.trim().trim_end_matches('/'))
        .find(|v| !v.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "http://127.0.0.1:19876".to_string())
}

/// Base URL of the SSH-forwarded Termux/mobile companion bridge (`DESK_MOBILE_BRIDGE` / `LC_DESK_BRIDGE`).
pub fn mobile_bridge_url() -> String {
    resolve_mobile_bridge_url(
        std::env::var("DESK_MOBILE_BRIDGE").ok().as_deref(),
        std::env::var("LC_DESK_BRIDGE").ok().as_deref(),
    )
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
            .timeout_global(Some(Duration::from_millis(2500)))
            .build(),
    );
    let endpoint = format!("{}/open", bridge_base.trim_end_matches('/'));
    let mut req = agent
        .post(&endpoint)
        .header("Content-Type", "application/json");
    if let Ok(tok) = crate::desk_api::bridge_token()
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
    if matches!(
        ext.as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp" | "gif")
    ) {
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
    if let Ok(tok) = crate::desk_api::bridge_token()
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
    if is_ssh_session()
        && std::env::var("DESK_BROWSER")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .is_none()
    {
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
        buf.set_string(
            0,
            0,
            "PR: https://github.com/example/webapp/pul",
            Style::default(),
        );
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
        let row1 = "  ng%2F2020-01-02-model%2FDEMO_PAGE.html";
        let row2 = "  Mobile:";
        let row3 = "  https://workstation.example.ts.net:4475/files?path=%2Fhome%2Fuser%2Fproj%2";
        let row4 = "  F.planning%2F2020-01-02-model%2FDEMO_PAGE.html";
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
            "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fproject%2F.planning%2F2020-01-02-model%2FDEMO_PAGE.html"
        );
        assert!(hits[0].contains(12, 0));
        assert!(hits[0].contains(5, 1));
        assert!(!hits[0].contains(2, 2));

        assert_eq!(
            hits[1].url,
            "https://workstation.example.ts.net:4475/files?path=%2Fhome%2Fuser%2Fproj%2F.planning%2F2020-01-02-model%2FDEMO_PAGE.html"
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

        // 1-col spare before right edge must NOT join next row's prose or trailing-dot words.
        let mut buf3 = Buffer::empty(Rect::new(0, 0, 30, 6));
        buf3.set_string(0, 0, "Docs: https://example.com/a/b", Style::default());
        buf3.set_string(0, 1, "is the reference.", Style::default());
        buf3.set_string(0, 2, "Docs: https://example.com/a/b", Style::default());
        buf3.set_string(0, 3, "done.", Style::default());
        buf3.set_string(0, 4, "See: https://example.com/v1.0", Style::default());
        buf3.set_string(0, 5, "is released today.", Style::default());
        let hits3 = detect_and_style_links(&mut buf3, &[Rect::new(0, 0, 30, 6)], vec![]);
        assert_eq!(hits3.len(), 3);
        assert_eq!(hits3[0].url, "https://example.com/a/b");
        assert_eq!(hits3[1].url, "https://example.com/a/b");
        assert_eq!(hits3[2].url, "https://example.com/v1.0");
    }

    #[test]
    fn joins_right_padded_agy_markdown_wrapped_urls_and_file_paths_on_mobile() {
        // Reproduces exact 62-col mobile `agy` output where markdown wraps at col 59 (3 trailing spaces):
        // - `Local:` is plain text across 3 rows
        // - `Mobile:` is underlined (`\x1b[4m`) across 3 rows
        // - Followed by numbered list item `2. Town Aerial Oblique` (must NOT merge)
        let width: u16 = 62;
        let rows: Vec<(&str, bool)> = vec![
            ("  Local:", false),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fscene%2",
                false,
            ),
            (
                "  F.planning%2F2020-01-02-toy-model%2FIMAGES_V2_DRAFT_VI.ht",
                false,
            ),
            ("  ml  [HTTP 200]", false),
            ("  Mobile:", false),
            (
                "  https://workstation.example.ts.net:4475/files?path=%2Fhom",
                true,
            ),
            (
                "  e%2Fuser%2Fscene%2F.planning%2F2020-01-02-toy-model%2FIMA",
                true,
            ),
            ("  GES_V2_DRAFT_VIEW.html", true),
            ("  1. Gulf Overview", false),
            ("  Local:", false),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fforks%2",
                false,
            ),
            (
                "  Fv2-draft-01%2Frenders%2Freference%2Frendered_map_top_dow",
                false,
            ),
            ("  n.png  [HTTP 200]", false),
            ("  Mobile:", false),
            (
                "  https://workstation.example.ts.net:4475/files?path=%2Fhom",
                true,
            ),
            (
                "  e%2Fuser%2Fforks%2Fv2-draft%2Frenders%2Freference%2Fdemo_",
                true,
            ),
            ("  overview.png", true),
            ("  2. Town Aerial Oblique", false),
        ];
        for idx in [1usize, 2, 5, 6, 10, 11, 14, 15] {
            assert_eq!(rows[idx].0.len(), 59, "row {idx} expected exact 59/62 wrap");
        }
        let mut buf = Buffer::empty(Rect::new(0, 0, width, rows.len() as u16));
        for (y, (text, ul)) in rows.iter().enumerate() {
            let style = if *ul {
                Style::default().add_modifier(Modifier::UNDERLINED)
            } else {
                Style::default()
            };
            buf.set_string(0, y as u16, *text, style);
            if *ul && (y == 7 || y == 16) {
                buf.set_string(
                    text.len() as u16,
                    y as u16,
                    "  [HTTP 200]",
                    Style::default(),
                );
            }
        }

        let pane = Rect::new(0, 0, width, rows.len() as u16);
        let hits = detect_and_style_links(&mut buf, &[pane], vec![]);
        assert_eq!(hits.len(), 4, "got hits: {hits:?}");

        assert_eq!(
            hits[0].url,
            "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fscene%2F.planning%2F2020-01-02-toy-model%2FIMAGES_V2_DRAFT_VI.html"
        );
        assert!(hits[0].contains(10, 1));
        assert!(hits[0].contains(10, 2));
        assert!(hits[0].contains(3, 3));
        assert_eq!(buf[(10, 2)].fg, theme::BLUE);
        assert_eq!(buf[(3, 3)].fg, theme::BLUE);
        assert!(!hits[0].contains(2, 4));

        assert_eq!(
            hits[1].url,
            "https://workstation.example.ts.net:4475/files?path=%2Fhome%2Fuser%2Fscene%2F.planning%2F2020-01-02-toy-model%2FIMAGES_V2_DRAFT_VIEW.html"
        );
        assert!(hits[1].contains(10, 5));
        assert!(hits[1].contains(10, 6));
        assert!(hits[1].contains(10, 7));
        assert_eq!(buf[(10, 6)].fg, theme::BLUE);
        assert_eq!(buf[(10, 7)].fg, theme::BLUE);
        assert!(!hits[1].contains(2, 8));

        assert_eq!(
            hits[2].url,
            "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fforks%2Fv2-draft-01%2Frenders%2Freference%2Frendered_map_top_down.png"
        );
        assert!(hits[2].contains(10, 10));
        assert!(hits[2].contains(10, 11));
        assert!(hits[2].contains(4, 12));

        assert_eq!(
            hits[3].url,
            "https://workstation.example.ts.net:4475/files?path=%2Fhome%2Fuser%2Fforks%2Fv2-draft%2Frenders%2Freference%2Fdemo_overview.png"
        );
        assert!(hits[3].contains(10, 14));
        assert!(hits[3].contains(10, 15));
        assert!(hits[3].contains(5, 16));
        assert!(!hits[3].contains(2, 17));

        // Additional true-positive wraps: trailing `)`/`.`, prefix-valid extension splits + query/
        // fragment, 2-row hex hash, `%2F`+`Makefile`, `.mark`+`down`, dotdir `%2F.`, multi-label
        // hostnames/IPs, compound extensions, rustdoc, `#L42`, `next.js/...`, leading `=25`,
        // underlined `Category:` / `,` URLs, and exact-edge split numeric PR.
        let ul_style = Style::default().add_modifier(Modifier::UNDERLINED);
        let pos_pairs: &[(&str, &str, bool, &str)] = &[
            (
                "  (http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fview.ht",
                "  ml) is live",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fview.html",
            ),
            (
                "  (http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fview.ht",
                "  ml): details",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fview.html",
            ),
            (
                "  (http://127.0.0.1:4475/files/renders/reference/demo_over",
                "  view.png). Next sentence continues here.",
                false,
                "http://127.0.0.1:4475/files/renders/reference/demo_overview.png",
            ),
            (
                "  (http://127.0.0.1:4475/files/renders/reference/demo_over",
                "  view.png): details",
                false,
                "http://127.0.0.1:4475/files/renders/reference/demo_overview.png",
            ),
            (
                "  http://127.0.0.1:4000/projects/alpha/commits/a8f9c2e4b1",
                "  d03f8a",
                false,
                "http://127.0.0.1:4000/projects/alpha/commits/a8f9c2e4b1d03f8a",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Frepo%2F",
                "  Makefile",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Frepo%2FMakefile",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Frepo%2F",
                "  Makefile.",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Frepo%2FMakefile",
            ),
            (
                "  http://127.0.0.1:4475/api/items?category=books&page_size=",
                "  25.",
                false,
                "http://127.0.0.1:4475/api/items?category=books&page_size=25",
            ),
            (
                "  http://127.0.0.1:4475/api/items?category=books&page_size=",
                "  25. Check the response.",
                false,
                "http://127.0.0.1:4475/api/items?category=books&page_size=25",
            ),
            (
                "  (https://github.com/example/webapp/issues/long-slug/34",
                "  8) is ready",
                false,
                "https://github.com/example/webapp/issues/long-slug/348",
            ),
            (
                "  (https://github.com/example/webapp/issues/long-slug/34",
                "  8): see below",
                false,
                "https://github.com/example/webapp/issues/long-slug/348",
            ),
            (
                "  Preview server is listening right here http://127.0.0.1:",
                "  4475. It serves the dashboard.",
                false,
                "http://127.0.0.1:4475",
            ),
            (
                "  IPv6 local preview server is listening on http://[::1]:",
                "  4475/api/health",
                false,
                "http://[::1]:4475/api/health",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fdoc.mark",
                "  down.",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fdoc.markdown",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fu%2Fdoc.markdo",
                "  wn",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fu%2Fdoc.markdown",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fpage.htm",
                "  l  [HTTP 200]",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fpage.html",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fpage.htm",
                "  l?v=1",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fpage.html?v=1",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2FApp.ts",
                "  x",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2FApp.tsx",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2FApp.ts",
                "  x#L42",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2FApp.tsx#L42",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fapp.js",
                "  on%2Fvery-long-next-segment-that-also-wraps-at-column-58",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fapp.json%2Fvery-long-next-segment-that-also-wraps-at-column-58",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fapp.js",
                "  on%2Ffoo",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fapp.json%2Ffoo",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fdmp.js",
                "  on.gz",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fdmp.json.gz",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fproj%2F.",
                "  planning%2Freport.html",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fproj%2F.planning%2Freport.html",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fproj%2F.",
                "  gitignore",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fproj%2F.gitignore",
            ),
            (
                "  Preview link: https://my-long-workstation-host-name-here.",
                "  tailnet.ts.net:4475/dashboard",
                false,
                "https://my-long-workstation-host-name-here.tailnet.ts.net:4475/dashboard",
            ),
            (
                "  Preview link: https://my-long-workstation-host-name.dev.",
                "  tailnet.ts.net:4475/files?path=%2Fa",
                false,
                "https://my-long-workstation-host-name.dev.tailnet.ts.net:4475/files?path=%2Fa",
            ),
            (
                "  Preview link: https://my-long-workstation-host-name.dev.",
                "  tailnet.ts.net:4475/dashboard",
                false,
                "https://my-long-workstation-host-name.dev.tailnet.ts.net:4475/dashboard",
            ),
            (
                "  Check the UK portal documentation at https://portal.co.",
                "  uk/docs/getting-started",
                false,
                "https://portal.co.uk/docs/getting-started",
            ),
            (
                "  Check the team preview link at https://workstation.example.",
                "  ts.net/dashboard",
                false,
                "https://workstation.example.ts.net/dashboard",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fproj.go",
                "  lang%2Frenders%2Freport.png",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fproj.golang%2Frenders%2Freport.png",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2F.ex",
                "  ample%2Frenders%2Foverview.png",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2F.example%2Frenders%2Foverview.png",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fmy.py",
                "  %20backup.txt",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fmy.py%20backup.txt",
            ),
            (
                "  Open preview at http://workstation-01.tailscale-example.",
                "  ts.net:4475/dashboard",
                false,
                "http://workstation-01.tailscale-example.ts.net:4475/dashboard",
            ),
            (
                "  Check the deployment logs at https://app.staging.example.",
                "  com/deployments/12345",
                false,
                "https://app.staging.example.com/deployments/12345",
            ),
            (
                "  Preview link on this host is available at http://127.0.",
                "  0.1:4475/dashboard",
                false,
                "http://127.0.0.1:4475/dashboard",
            ),
            (
                "  Preview link on this host is available at http://127.0.",
                "  0.1/status",
                false,
                "http://127.0.0.1/status",
            ),
            (
                "  Preview server is listening right here http://127.0.0.1:",
                "  4475/files?path=%2Fhome%2Fuser%2Findex.html",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Findex.html",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Farchive.",
                "  tar.gz",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Farchive.tar.gz",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fapp-v1.",
                "  2%2Frenders%2Foverview.png",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fapp-v1.2%2Frenders%2Foverview.png",
            ),
            (
                "  See API reference https://api.example.com/v1/releases/v2.",
                "  3/changelog",
                false,
                "https://api.example.com/v1/releases/v2.3/changelog",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fscene.",
                "  S1_DRAFT.png",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fscene.S1_DRAFT.png",
            ),
            (
                "  https://docs.rs/ratatui/latest/ratatui/buffer/struct.",
                "  Buffer.html",
                false,
                "https://docs.rs/ratatui/latest/ratatui/buffer/struct.Buffer.html",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Freport.",
                "  html?v=1",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Freport.html?v=1",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Freport.",
                "  html&raw=1",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Freport.html&raw=1",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Flinks.rs",
                "  #L42",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Flinks.rs#L42",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Flinks.rs",
                "  #L42 has the bug.",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Flinks.rs#L42",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Flinks.rs",
                "  ?v=1 is cached.",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Flinks.rs?v=1",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Flinks.rs",
                "  &raw=1 works.",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Flinks.rs&raw=1",
            ),
            (
                "  Upstream fix landed in https://github.com/vercel/next.js",
                "  /pull/12345/files",
                false,
                "https://github.com/vercel/next.js/pull/12345/files",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fnext.js",
                "  %2Fpackages%2Fnext%2Fpackage.json",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fnext.js%2Fpackages%2Fnext%2Fpackage.json",
            ),
            (
                "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fdump.tar",
                "  .gz",
                false,
                "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fdump.tar.gz",
            ),
            (
                "  http://127.0.0.1:4475/api/items?category=books&page_size",
                "  =25",
                false,
                "http://127.0.0.1:4475/api/items?category=books&page_size=25",
            ),
            (
                "  Read the docs https://en.wikipedia.org/wiki/Category:",
                "  Rust_programming_language",
                true,
                "https://en.wikipedia.org/wiki/Category:Rust_programming_language",
            ),
            (
                "  Location pin: https://maps.google.com/?q=30.0444,",
                "  31.2357",
                true,
                "https://maps.google.com/?q=30.0444,31.2357",
            ),
        ];
        for (r0, r1, ul, expected) in pos_pairs {
            if *ul {
                assert!(
                    r0.len() >= 49 && r0.len() <= 62,
                    "unexpected r0 len {} for {r0:?}",
                    r0.len()
                );
            } else {
                assert!(
                    r0.len() >= 54 && r0.len() < 62,
                    "right-padded r0 must be 54..62, got {} for {r0:?}",
                    r0.len()
                );
            }
            let w = if *ul { r0.len().max(54) + 3 } else { 62 };
            let mut pbuf = Buffer::empty(Rect::new(0, 0, w as u16, 2));
            let st = if *ul { ul_style } else { Style::default() };
            pbuf.set_string(0, 0, *r0, st);
            pbuf.set_string(0, 1, *r1, st);
            let phits = detect_and_style_links(&mut pbuf, &[Rect::new(0, 0, w as u16, 2)], vec![]);
            assert_eq!(
                phits.len(),
                1,
                "expected 1 hit for ({r0:?}, {r1:?}), got {phits:?}"
            );
            assert_eq!(phits[0].url, *expected, "failed join for ({r0:?}, {r1:?})");
        }

        // Exact-edge and SGR-underlined wraps that start Row 1 with `(`, `@`, `[`, `--`, `=https://`,
        // `_label:`, or a split PR number must ALL join cleanly with zero duplicate inner hits.
        let exact_and_ul_pairs: &[(&str, &str, &str)] = &[
            (
                "  (https://github.com/org/repo/pull/34",
                "  8) is ready",
                "https://github.com/org/repo/pull/348",
            ),
            (
                "Docs: https://en.wikipedia.org/wiki/Rust_",
                "(programming_language)",
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
            ),
            (
                "Pkg: https://www.npmjs.com/package/",
                "@types/node",
                "https://www.npmjs.com/package/@types/node",
            ),
            (
                "https://api.example.com/v1/items?filter",
                "[status]=open",
                "https://api.example.com/v1/items?filter[status]=open",
            ),
            (
                "https://example.com/docs/my-feature",
                "--design-notes.html",
                "https://example.com/docs/my-feature--design-notes.html",
            ),
            (
                "https://auth.example.com/login?next",
                "=https://app.example.com/callback",
                "https://auth.example.com/login?next=https://app.example.com/callback",
            ),
            (
                "  Check https://example.com/api/v2/my_end",
                "  point_v2: returns 200",
                "https://example.com/api/v2/my_endpoint_v2",
            ),
            (
                "  Check https://example.com/api/v2/myendp",
                "  oint2: returns 200",
                "https://example.com/api/v2/myendpoint2",
            ),
            (
                "See https://example.com/api/items?page_size=",
                "25. Check the response.",
                "https://example.com/api/items?page_size=25",
            ),
        ];
        for (r0, r1, expected) in exact_and_ul_pairs {
            // Exact right-edge wrap (trailing_spaces == 0).
            let w_exact = r0.len() as u16;
            let mut ebuf = Buffer::empty(Rect::new(0, 0, w_exact, 2));
            ebuf.set_string(0, 0, *r0, Style::default());
            ebuf.set_string(0, 1, *r1, Style::default());
            let ehits = detect_and_style_links(&mut ebuf, &[Rect::new(0, 0, w_exact, 2)], vec![]);
            assert_eq!(
                ehits.len(),
                1,
                "exact-edge expected 1 hit for ({r0:?}, {r1:?}), got {ehits:?}"
            );
            assert_eq!(
                ehits[0].url, *expected,
                "exact-edge failed for ({r0:?}, {r1:?})"
            );

            // Authentic SGR-underlined right-padded wrap (trailing_spaces == 3).
            let w_ul = r0.len() as u16 + 3;
            let mut ubuf = Buffer::empty(Rect::new(0, 0, w_ul, 2));
            ubuf.set_string(0, 0, *r0, ul_style);
            ubuf.set_string(0, 1, *r1, ul_style);
            let uhits = detect_and_style_links(&mut ubuf, &[Rect::new(0, 0, w_ul, 2)], vec![]);
            assert_eq!(
                uhits.len(),
                1,
                "underlined expected 1 hit for ({r0:?}, {r1:?}), got {uhits:?}"
            );
            assert_eq!(
                uhits[0].url, *expected,
                "underlined failed for ({r0:?}, {r1:?})"
            );
        }

        // Negative guards: trailing `.`/`:`/`/`/`?`/unmatched `)` + prose/files, case-sensitive
        // extensions (`.js`+`on`, `.`+`Go`/`Log`/`Done.`), ellipsis/decimals/prose tokens, rules,
        // flags, short tags (`v2`), hyphenated/snake labels, complete `.png` + path.
        let neg_pairs: &[(&str, &str, &str)] = &[
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  The buffer layout matches.",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  Cargo.toml pins it.",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  detect_and_style_links handles it.",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  Log into the portal.",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  log output is clean.",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  README.md#L42 explains how it works.",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  src/links.rs#L42 fixes it.",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  README.md",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  links.rs",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  src/links.rs",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  desk_api.rs",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  test.rs",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  config.toml",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the docs at https://docs.rs/ratatui/latest/ratatui.",
                "  v2.md",
                "https://docs.rs/ratatui/latest/ratatui",
            ),
            (
                "  Check the bundle at https://cdn.example.com/dist/index.js",
                "  on the staging server before deploying.",
                "https://cdn.example.com/dist/index.js",
            ),
            (
                "  Check the bundle at https://cdn.example.com/dist/index.js",
                "  On the staging server before deploying.",
                "https://cdn.example.com/dist/index.js",
            ),
            (
                "  Check the bundle at https://cdn.example.com/dist/index.js",
                "  on (staging)",
                "https://cdn.example.com/dist/index.js",
            ),
            (
                "  Visit the official crate registry now at https://docs.rs.",
                "  The docs are great.",
                "https://docs.rs",
            ),
            (
                "  Visit the official crate registry now at https://docs.rs.",
                "  Go ahead and run cargo test.",
                "https://docs.rs",
            ),
            (
                "  Visit the official crate registry now at https://docs.rs.",
                "  09:30 standup starts soon.",
                "https://docs.rs",
            ),
            (
                "  Visit the official crate registry now at https://docs.rs.",
                "  README.md:42 explains it.",
                "https://docs.rs",
            ),
            (
                "  Visit the official crate registry now at https://docs.rs.",
                "  links.rs:12 has the bug.",
                "https://docs.rs",
            ),
            (
                "  Visit the official crate registry now at https://docs.rs.",
                "  app/page.tsx renders the UI.",
                "https://docs.rs",
            ),
            (
                "  Visit the official crate registry now at https://docs.rs.",
                "  dev/null is empty.",
                "https://docs.rs",
            ),
            (
                "  Visit the official crate registry now at https://docs.rs.",
                "  links.rs",
                "https://docs.rs",
            ),
            (
                "  Visit the official crate registry now at https://DOCS.RS.",
                "  links.rs",
                "https://DOCS.RS",
            ),
            (
                "  Check the deployment status right now at https://app.sh.",
                "  links.rs:12 has the bug.",
                "https://app.sh",
            ),
            (
                "  Check the deployment status right now at https://app.sh.",
                "  links.rs",
                "https://app.sh",
            ),
            (
                "  Check the deployment status right now at https://app.sh.",
                "  links.rs:12",
                "https://app.sh",
            ),
            (
                "  Check the deployment status right now at https://app.sh.",
                "  package.json",
                "https://app.sh",
            ),
            (
                "  Check the deployment status right now at https://app.sh.",
                "  v2.0/notes explains the migration.",
                "https://app.sh",
            ),
            (
                "  See https://github.com/org/repo/blob/main/src/index.heex",
                "  src/other.heex",
                "https://github.com/org/repo/blob/main/src/index.heex",
            ),
            (
                "  The local server is running right now at http://127.0.0.1.",
                "  100 requests succeeded.",
                "http://127.0.0.1",
            ),
            (
                "  The local server is running right now at http://127.0.0.1.",
                "  3.14 is pi",
                "http://127.0.0.1",
            ),
            (
                "  The dev server is listening at http://127.0.0.1:4475.",
                "  links.rs:12 has the bug.",
                "http://127.0.0.1:4475",
            ),
            (
                "  The dev server is listening at http://127.0.0.1:4475.",
                "  dev/null is empty.",
                "http://127.0.0.1:4475",
            ),
            (
                "  The dev server is listening at http://127.0.0.1:4475.",
                "  links.rs",
                "http://127.0.0.1:4475",
            ),
            (
                "  Open preview at https://workstation.example.ts.net:4475.",
                "  links.rs:12 has the bug.",
                "https://workstation.example.ts.net:4475",
            ),
            (
                "  The local preview server is running at http://localhost.",
                "  links.rs:12 has the bug.",
                "http://localhost",
            ),
            (
                "  Details at https://github.com/example/webapp/pull/348.",
                "  2026/12/09 release is live.",
                "https://github.com/example/webapp/pull/348",
            ),
            (
                "  Details at https://github.com/example/webapp/pull/348.",
                "  3.14 is pi",
                "https://github.com/example/webapp/pull/348",
            ),
            (
                "  See https://example.com/renders/reference/overview.png.",
                "  README.md",
                "https://example.com/renders/reference/overview.png",
            ),
            (
                "  See https://example.com/renders/reference/overview.png.",
                "  links.rs",
                "https://example.com/renders/reference/overview.png",
            ),
            (
                "  See https://example.com/renders/reference/overview.png.",
                "  html",
                "https://example.com/renders/reference/overview.png",
            ),
            (
                "  See [PR](https://github.com/org/repo/pull/348000000000).",
                "  report.html",
                "https://github.com/org/repo/pull/348000000000",
            ),
            (
                "  See [PR](https://github.com/org/repo/pull/348000000000).",
                "  html",
                "https://github.com/org/repo/pull/348000000000",
            ),
            (
                "  Visit the official crate registry online at https://docs.rs.",
                "  The docs are great.",
                "https://docs.rs",
            ),
            (
                "  Visit the official crate registry online at https://docs.rs.",
                "  Go ahead and run cargo test.",
                "https://docs.rs",
            ),
            (
                "  Visit the official crate registry online at https://docs.rs.",
                "  Done.",
                "https://docs.rs",
            ),
            (
                "  Open http://127.0.0.1:4000/projects/workspace/dashboard/",
                "  and check the sidebar.",
                "http://127.0.0.1:4000/projects/workspace/dashboard/",
            ),
            (
                "  Details at https://github.com/org/repo/pull/34800000000:",
                "  CI is green.",
                "https://github.com/org/repo/pull/34800000000",
            ),
            (
                "  Details at https://github.com/org/repo/pull/34800000000:",
                "  container/src/links.rs — fixed wrap",
                "https://github.com/org/repo/pull/34800000000",
            ),
            (
                "  Read the official crate documentation at https://docs.rs:",
                "  container/src/links.rs shows how",
                "https://docs.rs",
            ),
            (
                "  Read the official crate documentation at https://docs.rs:",
                "  42 crates were updated",
                "https://docs.rs",
            ),
            (
                "  Read the official crate documentation at https://docs.rs:",
                "  99999 items",
                "https://docs.rs",
            ),
            (
                "  Read the official crate documentation at https://docs.rs:",
                "  2026/12/09 release notes",
                "https://docs.rs",
            ),
            (
                "  Read the official crate documentation at https://docs.rs:",
                "  0/5 failures",
                "https://docs.rs",
            ),
            (
                "  Read the official crate documentation at https://docs.rs:",
                "  1/2 of crates updated",
                "https://docs.rs",
            ),
            (
                "  Read the official crate documentation at https://docs.rs:",
                "  42",
                "https://docs.rs",
            ),
            (
                "  Read the official crate documentation at https://docs.rs:",
                "  2026. All rights reserved.",
                "https://docs.rs",
            ),
            (
                "  The preview server is listening at http://127.0.0.1:4475:",
                "  42",
                "http://127.0.0.1:4475",
            ),
            (
                "  The preview server is listening at http://127.0.0.1:4475:",
                "  2026/12/09 release",
                "http://127.0.0.1:4475",
            ),
            (
                "  Did you open https://github.com/org/repo/pull/3480000000?",
                "  Let me know if it works.",
                "https://github.com/org/repo/pull/3480000000",
            ),
            (
                "  Did you open https://github.com/org/repo/pull/3480000000?",
                "  a!=b fails",
                "https://github.com/org/repo/pull/3480000000",
            ),
            (
                "  Did you open https://github.com/org/repo/pull/3480000000?",
                "  Cargo.toml has the change.",
                "https://github.com/org/repo/pull/3480000000",
            ),
            (
                "  Did you open https://github.com/org/repo/pull/3480000000?",
                "  src/links.rs needs a fix.",
                "https://github.com/org/repo/pull/3480000000",
            ),
            (
                "  Did you open https://github.com/org/repo/pull/3480000000?",
                "  detect_and_style_links handles it.",
                "https://github.com/org/repo/pull/3480000000",
            ),
            (
                "  See [PR](https://github.com/org/repo/pull/3480000000000)",
                "  src/links.rs was updated.",
                "https://github.com/org/repo/pull/3480000000000",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  (https://github.com/example/webapp/pull/349)",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  ---",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  --verbose output",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  detect_and_style_links handles it.",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  DESK_BROWSER overrides it.",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  _note_ that it wraps.",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  links.rs was updated.",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  links.rs (updated)",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  links.rs [see diff](https://example.com/diff)",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  follow-up (PR #349)",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  follow-up [PR #349] needs review",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  detect_and_style_links (in links.rs)",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  detect_and_style_links [1] handles it",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  &mut (borrowed)",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  console.log prints it.",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  .env holds secrets.",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  container/src/links.rs fixes wrap",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  /clear resets session",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  2026/12/09 release",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  frontend/backend split",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  2-space indent",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  utf-8 encoding",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  2026-12-09 release",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  right-padded-markdown wrap",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  &mut buf is mutated",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  width=62 in tests",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  a!=b fails",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  follow-up PR will fix it",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  end-to-end tests pass",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  and/or check logs",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  read/write access granted",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  ...and more details",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  v1.23 fixes it",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  3.14 is pi",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  Q&A session starts soon",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  UTF-8 encoding enabled",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  Cargo.toml pins it.",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  e.g. run tests",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  100% done",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  @alice review",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  v2: next draft",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  next_step: run tests",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  v2-draft: see below",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  See https://github.com/example/webapp/pull/348/files/12",
                "  v2",
                "https://github.com/example/webapp/pull/348/files/12",
            ),
            (
                "  Preview: https://example.com/renders/reference/overview.png",
                "  Summary",
                "https://example.com/renders/reference/overview.png",
            ),
            (
                "  Preview: https://example.com/renders/reference/overview.png",
                "  renders/reference/overview.png",
                "https://example.com/renders/reference/overview.png",
            ),
            (
                "  Preview: https://example.com/renders/reference/overview.png",
                "  draft_preview looks sharp",
                "https://example.com/renders/reference/overview.png",
            ),
        ];
        for (r0, r1, expected) in neg_pairs {
            assert!(
                r0.len() >= 54 && r0.len() <= 62,
                "unexpected neg r0 len {} for {r0:?}",
                r0.len()
            );
            let mut nbuf = Buffer::empty(Rect::new(0, 0, 62, 2));
            nbuf.set_string(0, 0, *r0, Style::default());
            nbuf.set_string(0, 1, *r1, Style::default());
            let nhits = detect_and_style_links(&mut nbuf, &[Rect::new(0, 0, 62, 2)], vec![]);
            assert_eq!(
                nhits[0].url, *expected,
                "false merge for ({r0:?}, {r1:?}): {nhits:?}"
            );
            assert!(
                !nhits[0].spans.iter().any(|&(y, _, _)| y == 1),
                "row 1 highlighted on false merge for ({r0:?}, {r1:?}): {nhits:?}"
            );
        }

        // Exact-edge unmatched `)` (including `),` and `).`) terminates before Row 1 prose.
        for (r0, r1) in [
            ("See (https://github.com/org/repo/pull/348)", "is ready"),
            (
                "See (https://github.com/org/repo/pull/348),",
                "The fix is live",
            ),
            ("See (https://github.com/org/repo/pull/348).", "it works"),
        ] {
            let mut epbuf = Buffer::empty(Rect::new(0, 0, r0.len() as u16, 2));
            epbuf.set_string(0, 0, r0, Style::default());
            epbuf.set_string(0, 1, r1, Style::default());
            let ephits =
                detect_and_style_links(&mut epbuf, &[Rect::new(0, 0, r0.len() as u16, 2)], vec![]);
            assert_eq!(ephits.len(), 1, "expected 1 hit for ({r0:?}, {r1:?})");
            assert_eq!(
                ephits[0].url, "https://github.com/org/repo/pull/348",
                "failed for ({r0:?}, {r1:?})"
            );
        }

        // 90-col split pane (78-col fixed-width wrap, 12 trailing spaces) must NOT hit a dead zone.
        let ul_90_0 =
            "  https://workstation.example.ts.net:4475/files?path=%2Fhome%2Fuser%2Fproject%";
        let ul_90_1 = "  2Frenders%2Foverview.png";
        assert_eq!(ul_90_0.len(), 78);
        let mut buf90 = Buffer::empty(Rect::new(0, 0, 90, 2));
        buf90.set_string(0, 0, ul_90_0, ul_style);
        buf90.set_string(0, 1, ul_90_1, ul_style);
        let hits90 = detect_and_style_links(&mut buf90, &[Rect::new(0, 0, 90, 2)], vec![]);
        assert_eq!(hits90.len(), 1);
        assert_eq!(
            hits90[0].url,
            format!("{}{}", ul_90_0.trim(), ul_90_1.trim())
        );

        // OSC 8 deferral + overlap guard on BOTH 62-col (trailing_spaces=3) and 186-col desktop
        // wrap (cur_x=78 >= 70, exercising `at_desktop_wrap`!).
        let ul_62 = "  https://github.com/example/webapp/pull/348000000000000000";
        assert_eq!(ul_62.len(), 59);
        let mut obuf62 = Buffer::empty(Rect::new(0, 0, 62, 2));
        obuf62.set_string(0, 0, ul_62, ul_style);
        obuf62.set_string(0, 1, "  View deployment logs", Style::default());
        let ohits62 = detect_and_style_links(
            &mut obuf62,
            &[Rect::new(0, 0, 62, 2)],
            vec![LinkHit {
                url: "https://ci.example.com/logs/1".into(),
                spans: vec![(1, 2, 22)],
            }],
        );
        assert_eq!(ohits62.len(), 2, "got ohits62: {ohits62:?}");
        assert!(ohits62.iter().any(|h| h.url == ul_62.trim()));
        assert!(
            ohits62
                .iter()
                .any(|h| h.url == "https://ci.example.com/logs/1")
        );

        let ul_186 =
            "  https://github.com/example/webapp/pull/3480000000000000000000000000000000000";
        assert_eq!(ul_186.len(), 78);
        let mut wbuf = Buffer::empty(Rect::new(0, 0, 186, 2));
        wbuf.set_string(0, 0, ul_186, ul_style);
        wbuf.set_string(0, 1, "  View deployment logs", Style::default());
        let whits = detect_and_style_links(
            &mut wbuf,
            &[Rect::new(0, 0, 186, 2)],
            vec![LinkHit {
                url: "https://ci.example.com/logs/2".into(),
                spans: vec![(1, 2, 22)],
            }],
        );
        assert_eq!(whits.len(), 2, "got whits: {whits:?}");
        assert!(whits.iter().any(|h| h.url == ul_186.trim()));
        assert!(
            whits
                .iter()
                .any(|h| h.url == "https://ci.example.com/logs/2")
        );

        // Adjacent mid-line OSC 8 span stops plain-text URL collection cleanly without dropping it.
        let mut adj_buf = Buffer::empty(Rect::new(0, 0, 50, 1));
        adj_buf.set_string(0, 0, "https://example.com/a/bCLICK", Style::default());
        let adj_hits = detect_and_style_links(
            &mut adj_buf,
            &[Rect::new(0, 0, 50, 1)],
            vec![LinkHit {
                url: "https://other.example.com".into(),
                spans: vec![(0, 23, 28)],
            }],
        );
        assert_eq!(adj_hits.len(), 2, "got adj_hits: {adj_hits:?}");
        assert!(adj_hits.iter().any(|h| h.url == "https://example.com/a/b"));
        assert!(
            adj_hits
                .iter()
                .any(|h| h.url == "https://other.example.com")
        );

        // Positive desktop fixed-width wrap tests (`pane_width=120 > 90`, `cur_x=77..=78 >= 70`):
        // 3-row underlined wrap with 1-col hyphen-break variance, 2-row plain-text wrap, and
        // 3-row plain-text wrap ALL join cleanly.
        let dt_ul0 =
            "  https://workstation.example.ts.net:4475/files?path=%2Fhome%2Fuser%2Fproject";
        let dt_ul1 =
            "  %2Frenders%2Freference%2F2020-01-02-draft-render-pass-final-highres-output-0";
        let dt_ul2 = "  1.png";
        let dt_pl2_0 =
            "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fworkspace%2Fproject-alpha%";
        let dt_pl2_1 = "  2Frenders%2Foverview.png";
        let dt_pl2b_0 =
            "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Frenders%2Fdemo_overview_pr";
        let dt_pl2b_1 = "  eview.png";
        let dt_pl2c_0 =
            "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fscene%2Freport_final_01.ht";
        let dt_pl2c_1 = "  ml  [HTTP 200]";
        let dt_pl2d_0 =
            "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fscene%2Freport_final_v1.";
        let dt_pl2d_1 = "  html  [HTTP 200]";
        let dt_pl2e_0 =
            "  Local preview: http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fproj%2F.";
        let dt_pl2e_1 = "  gitignore";
        let dt_pl3_0 =
            "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fworkspace%2Fproject-alpha%";
        let dt_pl3_1 =
            "  2Frenders%2Freference%2F2020-01-02-draft-render-pass-final-highres-output-01";
        let dt_pl3_2 = "  .png";
        assert_eq!(dt_ul0.len(), 77);
        assert_eq!(dt_ul1.len(), 78);
        assert_eq!(dt_pl2_0.len(), 78);
        assert_eq!(dt_pl2b_0.len(), 78);
        assert_eq!(dt_pl2c_0.len(), 78);
        assert_eq!(dt_pl2d_0.len(), 76);
        assert_eq!(dt_pl2e_0.len(), 75);
        assert_eq!(dt_pl3_0.len(), 78);
        assert_eq!(dt_pl3_1.len(), 78);
        let mut dtbuf = Buffer::empty(Rect::new(0, 0, 120, 22));
        dtbuf.set_string(0, 0, dt_ul0, ul_style);
        dtbuf.set_string(0, 1, dt_ul1, ul_style);
        dtbuf.set_string(0, 2, dt_ul2, ul_style);
        dtbuf.set_string(0, 4, dt_pl2_0, Style::default());
        dtbuf.set_string(0, 5, dt_pl2_1, Style::default());
        dtbuf.set_string(0, 7, dt_pl2b_0, Style::default());
        dtbuf.set_string(0, 8, dt_pl2b_1, Style::default());
        dtbuf.set_string(0, 10, dt_pl2c_0, Style::default());
        dtbuf.set_string(0, 11, dt_pl2c_1, Style::default());
        dtbuf.set_string(0, 13, dt_pl2d_0, Style::default());
        dtbuf.set_string(0, 14, dt_pl2d_1, Style::default());
        dtbuf.set_string(0, 16, dt_pl2e_0, Style::default());
        dtbuf.set_string(0, 17, dt_pl2e_1, Style::default());
        dtbuf.set_string(0, 19, dt_pl3_0, Style::default());
        dtbuf.set_string(0, 20, dt_pl3_1, Style::default());
        dtbuf.set_string(0, 21, dt_pl3_2, Style::default());
        let dthits = detect_and_style_links(&mut dtbuf, &[Rect::new(0, 0, 120, 22)], vec![]);
        assert_eq!(dthits.len(), 7, "got dthits: {dthits:?}");
        assert_eq!(
            dthits[0].url,
            format!("{}{}{}", dt_ul0.trim(), dt_ul1.trim(), dt_ul2.trim())
        );
        assert_eq!(
            dthits[1].url,
            format!("{}{}", dt_pl2_0.trim(), dt_pl2_1.trim())
        );
        assert_eq!(
            dthits[2].url,
            format!("{}{}", dt_pl2b_0.trim(), dt_pl2b_1.trim())
        );
        assert_eq!(dthits[3].url, format!("{}ml", dt_pl2c_0.trim()));
        assert_eq!(dthits[4].url, format!("{}html", dt_pl2d_0.trim()));
        assert_eq!(
            dthits[5].url,
            "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fproj%2F.gitignore"
        );
        assert_eq!(
            dthits[6].url,
            format!("{}{}{}", dt_pl3_0.trim(), dt_pl3_1.trim(), dt_pl3_2.trim())
        );

        // Wide 180-col desktop negative guards: unwrapped URLs at col 74 or col 114 must NOT
        // fuse onto a Row 1 local file path or trailing prose token.
        for (r0, r1, expected) in [
            (
                "  https://github.com/example/webapp/blob/main/container/src/ui/layout_pane",
                "  container/src/links.rs",
                "https://github.com/example/webapp/blob/main/container/src/ui/layout_pane",
            ),
            (
                "  Check the preview at https://github.com/example/webapp/pull/12345/commits/deadbeef1234567890abcdef1234567890ab",
                "  follow-up.",
                "https://github.com/example/webapp/pull/12345/commits/deadbeef1234567890abcdef1234567890ab",
            ),
            (
                "  Check the preview at https://github.com/example/webapp/pull/12345/commits/deadbeef1234567890abcdef1234567890ab",
                "  detect_and_style_links.",
                "https://github.com/example/webapp/pull/12345/commits/deadbeef1234567890abcdef1234567890ab",
            ),
        ] {
            let mut wide_neg = Buffer::empty(Rect::new(0, 0, 180, 2));
            wide_neg.set_string(0, 0, r0, Style::default());
            wide_neg.set_string(0, 1, r1, Style::default());
            let wnhits = detect_and_style_links(&mut wide_neg, &[Rect::new(0, 0, 180, 2)], vec![]);
            assert_eq!(
                wnhits.len(),
                1,
                "unexpected hits on 180-col neg: {wnhits:?}"
            );
            assert_eq!(
                wnhits[0].url, expected,
                "180-col false merge for ({r0:?}, {r1:?})"
            );
            assert!(!wnhits[0].spans.iter().any(|&(y, _, _)| y == 1));
        }

        // Sidebar-offset pane (`px0 = 24, py0 = 3`): right-padded wrap works identically with offsets.
        let mut off_buf = Buffer::empty(Rect::new(0, 0, 90, 8));
        let off_pane = Rect::new(24, 3, 62, 3);
        off_buf.set_string(
            24,
            3,
            "  http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fpage.htm",
            Style::default(),
        );
        off_buf.set_string(24, 4, "  l  [HTTP 200]", Style::default());
        let off_hits = detect_and_style_links(&mut off_buf, &[off_pane], vec![]);
        assert_eq!(off_hits.len(), 1, "offset pane hits: {off_hits:?}");
        assert_eq!(
            off_hits[0].url,
            "http://127.0.0.1:4475/files?path=%2Fhome%2Fuser%2Fpage.html"
        );
        assert!(off_hits[0].contains(30, 3) && off_hits[0].contains(26, 4));

        // UTF-8 safety: calling token_has_url_syntax on multi-byte UTF-8 never panics.
        assert!(!token_has_url_syntax("—", false));
        assert!(!token_has_url_syntax("café", false));

        // Wrapped file path inside 62-col right-padded markdown (`demo_overvi` + `ew.png`),
        // plus heading (`## Next Steps`), `:42`, `#L42` / `:42` preservation, and overlap guards.
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let tmp_guard = TempDirGuard(
            std::env::temp_dir().join(format!("desk-links-wrap-{}", std::process::id())),
        );
        let tmp = &tmp_guard.0;
        let nested = tmp.join("renders/reference");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(
            nested.join("demo_overview_highres_preview_render_final.png"),
            b"png",
        )
        .unwrap();
        std::fs::write(nested.join("overview.md"), b"# hi").unwrap();
        std::fs::create_dir_all(tmp.join("docs")).unwrap();
        std::fs::write(tmp.join("docs/README.md"), b"# docs").unwrap();
        std::fs::write(tmp.join("README.md"), b"# root").unwrap();

        let rel = "renders/reference/demo_overview_highres_preview_render_final.png";
        let split_at = 56;
        let line0 = format!("  ({}", &rel[..split_at]);
        let line1 = format!("  {})", &rel[split_at..]);
        assert_eq!(line0.len(), 59);
        let md_row = "  See the full report inside renders/reference/overview.md";
        let md_colon = "  See the full report inside renders/reference/overview.md:";
        let md_hash_l42 = "  Inspect the section in renders/reference/overview.md#L42";
        let md_colon_42 = "  Check the reported bug in renders/reference/overview.md:42";
        let docs_line = format!("  {} docs/", "x".repeat(51));
        assert!(
            md_row.len() >= 58 && md_row.len() <= 59,
            "len={}",
            md_row.len()
        );
        assert_eq!(md_colon.len(), 59);
        assert_eq!(md_hash_l42.len(), 58);
        assert_eq!(md_colon_42.len(), 60);
        assert_eq!(docs_line.len(), 59);

        let mut fbuf = Buffer::empty(Rect::new(0, 0, 62, 14));
        fbuf.set_string(0, 0, &line0, Style::default());
        fbuf.set_string(0, 1, &line1, Style::default());
        fbuf.set_string(0, 2, md_row, Style::default());
        fbuf.set_string(0, 3, "  ## Next Steps", Style::default());
        fbuf.set_string(0, 4, md_row, Style::default());
        fbuf.set_string(0, 5, "  :42 is the port", Style::default());
        fbuf.set_string(0, 6, md_colon, Style::default());
        fbuf.set_string(0, 7, "  42 items were updated", Style::default());
        fbuf.set_string(0, 8, md_hash_l42, Style::default());
        fbuf.set_string(0, 9, "  looks wrong", Style::default());
        fbuf.set_string(0, 10, md_colon_42, Style::default());
        fbuf.set_string(0, 11, "  10 items failed", Style::default());
        fbuf.set_string(0, 12, &docs_line, Style::default());
        fbuf.set_string(0, 13, "  README.md", Style::default());

        let fhits = detect_and_style_file_links(
            &mut fbuf,
            &[(
                Rect::new(0, 0, 62, 14),
                Some(tmp.to_string_lossy().to_string()),
            )],
            &[],
            &[],
        );
        // 1) Wrapped PNG resolves on both rows.
        let png_hit = fhits
            .iter()
            .find(|h| {
                h.url
                    .ends_with("demo_overview_highres_preview_render_final.png")
            })
            .expect("wrapped png hit");
        assert!(png_hit.contains(10, 0));
        assert!(png_hit.contains(4, 1));
        // 2) `overview.md` at col 58-60 does NOT bleed `##`, `:42`, trailing `:` + `42`, or
        //    corrupt existing `#L42` / `:42` anchors into dropped anchors or `#L4210`.
        let md_hits: Vec<&LinkHit> = fhits
            .iter()
            .filter(|h| h.url.contains("overview.md"))
            .collect();
        assert_eq!(md_hits.len(), 5, "got md_hits: {md_hits:?}");
        assert!(!md_hits[0].contains(2, 3));
        assert!(!md_hits[1].contains(2, 5));
        assert!(
            !md_hits[1].url.contains("#L42"),
            "bogus #L42 attached: {:?}",
            md_hits[1]
        );
        assert!(!md_hits[2].contains(2, 7));
        assert!(
            !md_hits[2].url.contains("#L42"),
            "bogus #L42 from trailing colon: {:?}",
            md_hits[2]
        );
        assert!(
            md_hits[3].url.ends_with("overview.md#L42"),
            "lost #L42 anchor: {:?}",
            md_hits[3]
        );
        assert!(
            !md_hits[3].contains(2, 9),
            "highlighted row 9 prose: {:?}",
            md_hits[3]
        );
        assert!(
            md_hits[4].url.ends_with("overview.md#L42"),
            "corrupted :42 anchor: {:?}",
            md_hits[4]
        );
        assert!(
            !md_hits[4].contains(2, 11),
            "highlighted row 11 prose: {:?}",
            md_hits[4]
        );
        // 3) Wrapped `docs/README.md` resolves cleanly with NO duplicate root `README.md` hit on row 13.
        let row13_hits: Vec<&LinkHit> = fhits.iter().filter(|h| h.contains(3, 13)).collect();
        assert_eq!(
            row13_hits.len(),
            1,
            "overlapping file hits on row 13: {row13_hits:?}"
        );
        assert!(
            row13_hits[0].url.ends_with("docs/README.md"),
            "expected docs/README.md, got {:?}",
            row13_hits[0]
        );

        // 4) Desktop 90-col & 120-col right-padded wrapped file paths (wrapping at col 78 >= 70)
        //    plus `path/file.` + `md: description` (both exact-edge and right-padded) join cleanly.
        let dt_f0 = format!(
            "  {} renders/reference/demo_overview_highres_preview_",
            "x".repeat(27)
        );
        let dt_f1 = "  render_final.png";
        assert_eq!(dt_f0.len(), 78);
        for w in [90u16, 120u16] {
            let mut dtfbuf = Buffer::empty(Rect::new(0, 0, w, 2));
            dtfbuf.set_string(0, 0, &dt_f0, Style::default());
            dtfbuf.set_string(0, 1, dt_f1, Style::default());
            let dtfhits = detect_and_style_file_links(
                &mut dtfbuf,
                &[(
                    Rect::new(0, 0, w, 2),
                    Some(tmp.to_string_lossy().to_string()),
                )],
                &[],
                &[],
            );
            assert_eq!(
                dtfhits.len(),
                1,
                "expected 1 desktop wrapped file hit at w={w}: {dtfhits:?}"
            );
            assert!(
                dtfhits[0]
                    .url
                    .ends_with("demo_overview_highres_preview_render_final.png")
            );
            assert!(dtfhits[0].contains(40, 0) && dtfhits[0].contains(4, 1));
        }

        let exact_md_desc = "See the file renders/reference/overview.";
        let mut ex_fbuf = Buffer::empty(Rect::new(0, 0, exact_md_desc.len() as u16, 2));
        ex_fbuf.set_string(0, 0, exact_md_desc, Style::default());
        ex_fbuf.set_string(0, 1, "md: updated layout", Style::default());
        let ex_fhits = detect_and_style_file_links(
            &mut ex_fbuf,
            &[(
                Rect::new(0, 0, exact_md_desc.len() as u16, 2),
                Some(tmp.to_string_lossy().to_string()),
            )],
            &[],
            &[],
        );
        assert_eq!(
            ex_fhits.len(),
            1,
            "exact-edge `overview.`+`md:` failed: {ex_fhits:?}"
        );
        assert!(ex_fhits[0].url.ends_with("renders/reference/overview.md"));

        let pad_md_desc = "  Inspect the file located at renders/reference/overview.";
        assert_eq!(pad_md_desc.len(), 57);
        let mut pad_fbuf = Buffer::empty(Rect::new(0, 0, 62, 2));
        pad_fbuf.set_string(0, 0, pad_md_desc, Style::default());
        pad_fbuf.set_string(0, 1, "  md: updated layout", Style::default());
        let pad_fhits = detect_and_style_file_links(
            &mut pad_fbuf,
            &[(
                Rect::new(0, 0, 62, 2),
                Some(tmp.to_string_lossy().to_string()),
            )],
            &[],
            &[],
        );
        assert_eq!(
            pad_fhits.len(),
            1,
            "right-padded `overview.`+`md:` failed: {pad_fhits:?}"
        );
        assert!(pad_fhits[0].url.ends_with("renders/reference/overview.md"));

        // 5) Wide 180-col pane prose ending with short `docs/` at col 73 must NOT hijack root `README.md`.
        let wide_prose =
            "  All architecture and deployment documentation lives inside folder docs/";
        assert_eq!(wide_prose.len(), 73);
        let mut wpbuf = Buffer::empty(Rect::new(0, 0, 180, 2));
        wpbuf.set_string(0, 0, wide_prose, Style::default());
        wpbuf.set_string(
            0,
            1,
            "  README.md at the repository root has quickstart steps.",
            Style::default(),
        );
        let wphits = detect_and_style_file_links(
            &mut wpbuf,
            &[(
                Rect::new(0, 0, 180, 2),
                Some(tmp.to_string_lossy().to_string()),
            )],
            &[],
            &[],
        );
        assert_eq!(
            wphits.len(),
            1,
            "expected only root README.md hit: {wphits:?}"
        );
        assert!(
            !wphits[0].url.ends_with("docs/README.md"),
            "hijacked root README.md: {:?}",
            wphits[0]
        );
        assert!(wphits[0].url.ends_with("/README.md"));
        assert!(!wphits[0].contains(68, 0));

        // 6) Exact-edge wrapped `:line` and `#L` anchors stay intact (and prose after `#L42` stays clean).
        for (r0, r1, expected_suffix, expect_row1) in [
            (
                "Check renders/reference/overview.md",
                ":42 has the notes",
                "overview.md#L42",
                true,
            ),
            (
                "Check renders/reference/overview.md:",
                "42 has the notes",
                "overview.md#L42",
                true,
            ),
            (
                "Check renders/reference/overview.md:1",
                "42 has the notes",
                "overview.md#L142",
                true,
            ),
            (
                "Check renders/reference/overview.md#L",
                "42 has the notes",
                "overview.md#L42",
                true,
            ),
            (
                "Check renders/reference/overview.md#L1",
                "42 has the notes",
                "overview.md#L142",
                true,
            ),
            (
                "Check renders/reference/overview.md#L42",
                "-L55 has the notes",
                "overview.md#L42-L55",
                true,
            ),
            (
                "Check renders/reference/overview.md#L42",
                "looks wrong",
                "overview.md#L42",
                false,
            ),
            (
                "Check renders/reference/overview.md:42",
                "## Next Steps",
                "overview.md#L42",
                false,
            ),
            (
                "Check renders/reference/overview.md:42",
                "#123 is closed",
                "overview.md#L42",
                false,
            ),
            (
                "Check renders/reference/overview.md:42",
                "#L99",
                "overview.md#L42",
                false,
            ),
        ] {
            let mut eabuf = Buffer::empty(Rect::new(0, 0, r0.len() as u16, 2));
            eabuf.set_string(0, 0, r0, Style::default());
            eabuf.set_string(0, 1, r1, Style::default());
            let eahits = detect_and_style_file_links(
                &mut eabuf,
                &[(
                    Rect::new(0, 0, r0.len() as u16, 2),
                    Some(tmp.to_string_lossy().to_string()),
                )],
                &[],
                &[],
            );
            assert_eq!(
                eahits.len(),
                1,
                "exact-edge anchor failed for ({r0:?}, {r1:?}): {eahits:?}"
            );
            assert!(
                eahits[0].url.ends_with(expected_suffix),
                "expected suffix {expected_suffix:?} for ({r0:?}, {r1:?}), got {:?}",
                eahits[0]
            );
            assert_eq!(
                eahits[0].contains(0, 1),
                expect_row1,
                "row 1 highlight mismatch for ({r0:?}, {r1:?}): {:?}",
                eahits[0]
            );
        }
    }

    #[test]
    fn rejects_non_http_schemes_and_resolves_host_browser() {
        assert!(!is_safe_http_url("file:///etc/passwd"));
        assert!(!is_safe_http_url("javascript:alert(1)"));
        assert!(is_safe_http_url(
            "https://github.com/example/webapp/pull/348"
        ));
        if Path::new("/mnt/c/Program Files/Google/Chrome/Application/chrome.exe").is_file() {
            let (exe, label) = resolve_browser_launcher().expect("launcher");
            assert!(exe.ends_with("chrome.exe"), "got {exe}");
            assert_eq!(label, "Windows Chrome");
        }
    }

    #[test]
    fn detects_existing_md_and_relative_code_files_with_line_numbers_and_skips_binaries() {
        let tmp = std::env::temp_dir().join(format!("desk-file-links-test-{}", std::process::id()));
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

        let query_line = format!(
            "  Query link: /files?path={} and runbook.md",
            readme.display()
        );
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
        assert_eq!(
            file_hits[0].url,
            format!("deskfile://{}", canon_readme.display())
        );
        assert_eq!(
            file_hits[1].url,
            format!("deskfile://{}", canon_draft.display())
        );
        assert_eq!(
            file_hits[2].url,
            format!("deskfile://{}#L12", canon_readme.display())
        );
        assert_eq!(
            file_hits[3].url,
            format!("deskfile://{}", canon_readme.display())
        );
        assert_eq!(
            file_hits[4].url,
            format!("deskfile://{}", canon_runbook.display())
        );
        assert_eq!(
            file_hits[5].url,
            format!("deskfile://{}#L42", canon_links.display())
        );
        assert_eq!(
            file_hits[6].url,
            format!("deskfile://{}", canon_script.display())
        );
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

        let (exe2, args2) =
            build_editor_command(crate::config::DEFAULT_EDITOR_CMD, "/tmp/main.rs", None).unwrap();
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

        let err =
            spawn_editor_command("desk-definitely-nonexistent-editor-xyz-999", &[]).unwrap_err();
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

        let tmp =
            std::env::temp_dir().join(format!("desk-mobile-shot-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let saved = pull_mobile_screenshot(&format!("http://127.0.0.1:{port}"), &tmp).unwrap();
        srv.join().unwrap();

        assert!(saved.is_file());
        assert!(
            saved
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-Screenshot_2026.png")
        );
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
        assert_eq!(
            osc_hits[0].url,
            format!("deskfile://{}", canon_png.display())
        );

        let file_hits = detect_and_style_file_links(
            &mut buf,
            &[(pane, Some(tmp.to_string_lossy().into_owned()))],
            &[],
            &osc_hits,
        );
        assert_eq!(file_hits.len(), 1);
        assert_eq!(
            file_hits[0].url,
            format!("deskfile://{}", canon_png.display())
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolves_mobile_bridge_url_from_desk_env_then_lc_env_then_default() {
        assert_eq!(
            resolve_mobile_bridge_url(None, None),
            "http://127.0.0.1:19876"
        );
        assert_eq!(
            resolve_mobile_bridge_url(Some("  "), Some("http://127.0.0.1:19877/")),
            "http://127.0.0.1:19877"
        );
        assert_eq!(
            resolve_mobile_bridge_url(
                Some("http://127.0.0.1:19878/"),
                Some("http://127.0.0.1:19877")
            ),
            "http://127.0.0.1:19878"
        );
    }

    #[test]
    fn detects_osc8_and_plain_pdf_links_while_skipping_non_viewable_binaries() {
        let tmp = std::env::temp_dir().join(format!("desk-pdf-links-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let review = tmp.join(".planning").join("review");
        std::fs::create_dir_all(&review).unwrap();
        let pdf = review.join("Site-UX-review.pdf");
        let bin = review.join("blob.bin");
        std::fs::write(&pdf, b"%PDF-1.4\n\x00\x01binary").unwrap();
        std::fs::write(&bin, b"\x7fELF\x00\x00\x01binary").unwrap();

        let osc8 = vec![
            LinkHit {
                url: format!("file://{}", pdf.display()),
                spans: vec![(0, 2, 16)],
            },
            LinkHit {
                url: format!("file://{}", bin.display()),
                spans: vec![(0, 18, 26)],
            },
        ];
        let line = format!("  Read 12-page  blob.bin  {}", pdf.display());
        let mut buf = make_buf(&[line.as_str()], 140);
        let pane = Rect::new(0, 0, 140, 1);

        let osc_hits = detect_and_style_links(&mut buf, &[pane], osc8);
        let canon_pdf = std::fs::canonicalize(&pdf).unwrap();
        assert_eq!(osc_hits.len(), 1);
        assert_eq!(
            osc_hits[0].url,
            format!("deskfile://{}", canon_pdf.display())
        );

        let file_hits = detect_and_style_file_links(
            &mut buf,
            &[(pane, Some(tmp.to_string_lossy().into_owned()))],
            &[],
            &osc_hits,
        );
        assert_eq!(file_hits.len(), 1);
        assert_eq!(
            file_hits[0].url,
            format!("deskfile://{}", canon_pdf.display())
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolves_codex_underlined_markdown_links_including_wrapped_and_pdf_html() {
        let tmp =
            std::env::temp_dir().join(format!("desk-codex-links-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let proj = tmp.join("site");
        let review = proj.join(".planning").join("review");
        let docs = proj.join("docs");
        let sess_day = tmp
            .join("codex-home")
            .join("sessions")
            .join("2026")
            .join("12")
            .join("13");
        std::fs::create_dir_all(&review).unwrap();
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::create_dir_all(&sess_day).unwrap();

        let pdf = review.join("Site-UX-review.pdf");
        let html = review.join("Compare-first-screens.html");
        let notes = docs.join("My Notes.md");
        std::fs::write(&pdf, b"%PDF-1.4\n\x00\x01").unwrap();
        std::fs::write(&html, "<!doctype html><h1>Compare</h1>").unwrap();
        std::fs::write(&notes, "# Notes\n").unwrap();

        let meta_line = serde_json::json!({
            "type": "session_meta",
            "payload": { "id": "sess-1", "cwd": proj.to_string_lossy() }
        });
        let msg_line = serde_json::json!({
            "type": "event_msg",
            "payload": {
                "type": "item_completed",
                "item": {
                    "type": "AgentMessage",
                    "content": [{
                        "type": "Text",
                        "text": "**[Read the full 12-page analysis](.planning/review/Site-UX-review.pdf)** \u{00b7} **[Compare the current and proposed homepage interactively](.planning/review/Compare-first-screens.html)**\n\nSee [My Notes](<docs/My Notes.md>) and [Project docs](https://example.com/docs)."
                    }]
                }
            }
        });
        let rollout = sess_day.join("rollout-2026-12-13T16-30-30-sess-1.jsonl");
        std::fs::write(&rollout, format!("{meta_line}\n{msg_line}\n")).unwrap();

        let label_map = load_codex_links_from_sessions_dir(
            &tmp.join("codex-home").join("sessions"),
            proj.to_str().unwrap(),
        );
        assert_eq!(
            label_map
                .get("Read the full 12-page analysis")
                .map(String::as_str),
            Some(".planning/review/Site-UX-review.pdf")
        );
        assert_eq!(
            label_map
                .get("Compare the current and proposed homepage interactively")
                .map(String::as_str),
            Some(".planning/review/Compare-first-screens.html")
        );
        assert_eq!(
            label_map.get("My Notes").map(String::as_str),
            Some("docs/My Notes.md")
        );

        // Render Codex-style underlined labels: row 0 has two links where the 2nd wraps onto row 1
        // right before Codex's vertical `│` sidebar divider, and row 2 has spaces-in-path + web link.
        let lines = [
            "  Read the full 12-page analysis \u{00b7} Compare the current and    \u{2502} sidebar",
            "  proposed homepage interactively                              \u{2502} sidebar",
            "  See My Notes and Project docs.                               \u{2502} sidebar",
        ];
        let mut buf = make_buf(&lines, 74);
        let underline_span = |buf: &mut Buffer, y: u16, x0: u16, x1: u16| {
            for x in x0..x1 {
                buf[(x, y)].modifier |= Modifier::UNDERLINED;
            }
        };
        // "Read the full 12-page analysis" -> cols 2..32
        underline_span(&mut buf, 0, 2, 32);
        // "Compare the current and" -> cols 35..58 (wrapped before `│` at col 63)
        underline_span(&mut buf, 0, 35, 58);
        // "proposed homepage interactively" -> cols 2..33 on row 1
        underline_span(&mut buf, 1, 2, 33);
        // "My Notes" -> cols 6..14 on row 2
        underline_span(&mut buf, 2, 6, 14);
        // "Project docs" -> cols 19..31 on row 2
        underline_span(&mut buf, 2, 19, 31);

        let pane = Rect::new(0, 0, 74, 3);
        let hits =
            detect_underlined_label_links(&mut buf, pane, proj.to_str(), &[], &label_map, &[]);

        let canon_pdf = std::fs::canonicalize(&pdf).unwrap();
        let canon_html = std::fs::canonicalize(&html).unwrap();
        let canon_notes = std::fs::canonicalize(&notes).unwrap();
        assert_eq!(hits.len(), 4);
        assert_eq!(hits[0].url, format!("deskfile://{}", canon_pdf.display()));
        assert_eq!(hits[0].spans, vec![(0, 2, 32)]);
        assert_eq!(hits[1].url, format!("deskfile://{}", canon_html.display()));
        assert_eq!(hits[1].spans, vec![(0, 35, 58), (1, 2, 33)]);
        assert_eq!(hits[2].url, format!("deskfile://{}", canon_notes.display()));
        assert_eq!(hits[2].spans, vec![(2, 6, 14)]);
        assert_eq!(hits[3].url, "https://example.com/docs");
        assert_eq!(hits[3].spans, vec![(2, 19, 31)]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn underlined_url_wraps_within_a_table_column() {
        let lines = [
            "   Run checks (https://github.com/        7/7 passed",
            "   sample/project/actions/",
            "   runs/12345)                       done",
            "   Other (https://example.org/)      next",
        ];
        let mut buf = make_buf(&lines, 57);
        for (y, part) in [
            "https://github.com/",
            "sample/project/actions/",
            "runs/12345",
            "https://example.org/",
        ]
        .iter()
        .enumerate()
        {
            let x = lines[y].find(part).unwrap();
            for col in x..x + part.len() {
                buf[(col as u16, y as u16)].modifier |= Modifier::UNDERLINED;
            }
        }
        let pane = buf.area;
        let hits = detect_and_style_links(&mut buf, &[pane], vec![]);
        assert_eq!(hits.len(), 2);
        assert_eq!(
            hits[0].url,
            "https://github.com/sample/project/actions/runs/12345"
        );
        assert_eq!(hits[0].spans, [(0, 15, 34), (1, 3, 26), (2, 3, 13)]);
        assert!(!hits[0].contains(42, 0));
        assert_eq!(hits[1].url, "https://example.org/");
    }

    #[test]
    fn table_url_does_not_take_unrelated_text_links_or_panes() {
        for (second, underlined, rows) in [
            ("  unrelated)", false, 2),
            ("  new-item", true, 2),
            ("  https://elsewhere.example/path)", true, 2),
            ("  other-pane)", true, 1),
            ("  detached)", true, 2),
        ] {
            let mut buf = make_buf(&["  (https://example.org/      OK", second], 50);
            for x in 3..23 {
                buf[(x, 0)].modifier |= Modifier::UNDERLINED;
            }
            if underlined {
                for x in 2..second.trim_end_matches(')').len() {
                    buf[(x as u16, 1)].modifier |= Modifier::UNDERLINED;
                }
            }
            let explicit = if second.contains("detached") {
                vec![LinkHit {
                    url: "https://explicit.example/".into(),
                    spans: vec![(1, 2, 10)],
                }]
            } else {
                vec![]
            };
            let hits = detect_and_style_links(&mut buf, &[Rect::new(0, 0, 50, rows)], explicit);
            assert_eq!(
                hits.iter().find(|h| h.contains(4, 0)).unwrap().url,
                "https://example.org/",
                "{second}"
            );
        }
    }

    #[test]
    fn codex_underlined_label_accepts_word_and_midword_wraps() {
        let lines = ["  Read the", "  deploymen", "  t", "  report"];
        let mut buf = make_buf(&lines, 24);
        for (y, line) in lines.iter().enumerate() {
            for x in 2..line.len() {
                buf[(x as u16, y as u16)].modifier |= Modifier::UNDERLINED;
            }
        }
        let pane = buf.area;
        let targets = HashMap::from([(
            "Read the deployment report".into(),
            "https://example.org/report".into(),
        )]);
        let hits = detect_underlined_label_links(&mut buf, pane, None, &[], &targets, &[]);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, "https://example.org/report");
        assert!((0..4).all(|row| hits[0].contains(2, row)));
    }

    #[test]
    fn repeated_play_labels_follow_their_own_deeply_indented_links() {
        for underlined in [true, false] {
            let lines = [
                "   Desktop    Play (http://127.0.0.1:8189/arbiter/file?",
                "              path=/project/assets/long-",
                "              path/motion/Turtle/index.html)",
                "   Mobile     Play (https://",
                "              workstation.example.net:8189/",
                "              arbiter/file?path=/project/assets/long-",
                "              path/motion/TurtleAI/",
                "              index.html)",
            ];
            let mut buf = make_buf(&lines, 57);
            if underlined {
                for (y, line) in lines.iter().enumerate() {
                    for x in 14..line.trim_end_matches(')').len() {
                        if line.contains("Play") && (18..20).contains(&x) {
                            continue;
                        }
                        buf[(x as u16, y as u16)].modifier |= Modifier::UNDERLINED;
                    }
                }
            }
            let pane = buf.area;
            let mut hits = detect_and_style_links(&mut buf, &[pane], vec![]);
            let labels = HashMap::from([("Play".into(), "https://wrong.example/".into())]);
            hits.extend(detect_underlined_label_links(
                &mut buf,
                pane,
                None,
                &[],
                &labels,
                &hits,
            ));
            assert_eq!(hits.len(), 2, "{hits:?}");
            assert_eq!(
                hits[0].url,
                "http://127.0.0.1:8189/arbiter/file?path=/project/assets/long-path/motion/Turtle/index.html"
            );
            assert_eq!(
                hits[1].url,
                "https://workstation.example.net:8189/arbiter/file?path=/project/assets/long-path/motion/TurtleAI/index.html"
            );
            for (y, line) in lines.iter().enumerate() {
                let hit = &hits[usize::from(y >= 3)];
                let label = line.contains("Play");
                for x in (if label { 20 } else { 14 })..line.trim_end_matches(')').len() {
                    assert!(hit.contains(x as u16, y as u16), "{x} {y}");
                }
                if label && underlined {
                    assert!(hit.contains(16, y as u16));
                }
                assert!(!hit.contains(5, y as u16));
            }
        }
    }

    #[test]
    fn bare_table_links_can_wrap_after_the_scheme_or_a_query() {
        for underlined in [false, true] {
            for prefix in ["http://", "https://"] {
                let first = format!("   Mobile     {prefix}");
                let lines = [
                    first.as_str(),
                    "              workstation.example.net:8189/",
                    "              arbiter/file?path=/project/",
                    "              motion/model/index.html",
                ];
                let mut buf = make_buf(&lines, 44);
                if underlined {
                    for (y, line) in lines.iter().enumerate() {
                        for x in 14..line.len() {
                            buf[(x as u16, y as u16)].modifier |= Modifier::UNDERLINED;
                        }
                    }
                }
                let pane = buf.area;
                let hits = detect_and_style_links(&mut buf, &[pane], vec![]);
                assert_eq!(hits.len(), 1, "{hits:?}");
                assert_eq!(
                    hits[0].url,
                    format!(
                        "{prefix}workstation.example.net:8189/arbiter/file?path=/project/motion/model/index.html"
                    )
                );
                assert!((0..4).all(|row| hits[0].contains(14, row)));
            }
        }
    }

    #[test]
    fn deeply_indented_file_link_can_span_four_rows() {
        let tmp = std::env::temp_dir().join(format!("desk-wrapped-file-{}", std::process::id()));
        let path = tmp.join("some-folder/another-dir/nested-path/test.html");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "test").unwrap();
        let lines = [
            "   Report     some-folder/",
            "              another-dir/",
            "              nested-path/",
            "              test.html",
        ];
        for width in [28, 100] {
            let mut buf = make_buf(&lines, width);
            if width == 100 {
                buf.set_string(49, 0, "File ready", Style::default());
            }
            let pane = buf.area;
            let hits = detect_and_style_file_links(
                &mut buf,
                &[(pane, Some(tmp.to_string_lossy().into_owned()))],
                &[],
                &[],
            );
            assert_eq!(hits.len(), 1, "{hits:?}");
            assert!((0..4).all(|row| hits[0].contains(14, row)));
            assert_eq!(
                hits[0].url,
                format_deskfile_url(&path.canonicalize().unwrap(), None)
            );
            assert!(!hits[0].contains(50, 0));
        }
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn delimited_links_exclude_prose_and_adjacent_underlined_columns() {
        let mut buf = make_buf(
            &[
                "Other    Play (https://example.org/docs.)",
                "   [https://example.org/x;]",
            ],
            60,
        );
        for x in 0..13 {
            buf[(x, 0)].modifier |= Modifier::UNDERLINED;
        }
        let pane = buf.area;
        let hits = detect_and_style_links(&mut buf, &[pane], vec![]);
        assert_eq!(hits[0].url, "https://example.org/docs");
        assert!(hits[0].contains(10, 0));
        assert!(!hits[0].contains(1, 0));
        assert!(!hits[0].contains(39, 0));
        assert_eq!(hits[1].url, "https://example.org/x");
    }

    #[test]
    fn aligned_prose_does_not_extend_a_complete_url() {
        let lines = [
            "   Link       https://example.org/docs",
            "              Unrelated words",
        ];
        let mut buf = make_buf(&lines, lines[0].len() as u16);
        let pane = buf.area;
        let hits = detect_and_style_links(&mut buf, &[pane], vec![]);
        assert_eq!(hits[0].url, "https://example.org/docs");
        assert!(!hits[0].contains(14, 1));
    }
}
