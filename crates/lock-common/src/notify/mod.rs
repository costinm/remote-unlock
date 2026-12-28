//! Shared notification service and platform adapters. Renderers are supplied by the frontend.

pub mod config;
pub mod control;
pub mod ids;
pub mod inbox;
pub mod popup;
pub mod remote_display;
pub mod service;
pub mod tmux;
pub mod wire;

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Notification urgency levels defined by the Freedesktop specification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Urgency {
    Low = 0,
    #[default]
    Normal = 1,
    Critical = 2,
}

impl Urgency {
    /// Converts a wire byte urgency value to [`Urgency`].
    pub fn from_byte(val: u8) -> Self {
        match val {
            0 => Self::Low,
            2 => Self::Critical,
            _ => Self::Normal,
        }
    }

    /// Parses a case-insensitive urgency label (`low`, `normal`, `critical`).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "0" | "low" | "urgency_low" => Some(Self::Low),
            "1" | "normal" | "urgency_normal" => Some(Self::Normal),
            "2" | "critical" | "crit" | "high" | "urgency_critical" => Some(Self::Critical),
            _ => None,
        }
    }

    /// Canonical lowercase header/wire label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::Critical => "critical",
        }
    }

    /// Compact 3-character tag for terminal/ASCII rendering.
    pub fn tag(self) -> &'static str {
        match self {
            Self::Low => "LOW",
            Self::Normal => "MSG",
            Self::Critical => "CRT",
        }
    }

    /// Maps Freedesktop urgency to ntfy priority (`2=low`, `3=default`, `5=urgent`).
    pub fn to_priority(self) -> u8 {
        match self {
            Self::Low => 2,
            Self::Normal => 3,
            Self::Critical => 5,
        }
    }

    /// Maps ntfy priority (`1..=5`) to Freedesktop urgency.
    pub fn from_priority(priority: u8) -> Self {
        match priority {
            1 | 2 => Self::Low,
            4 | 5 => Self::Critical,
            _ => Self::Normal,
        }
    }
}

/// Parses an ntfy priority (`1..=5` or `min|low|default|normal|high|urgent|max|critical`).
pub fn parse_priority(s: &str) -> Option<u8> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "min" => Some(1),
        "2" | "low" => Some(2),
        "3" | "default" | "normal" => Some(3),
        "4" | "high" => Some(4),
        "5" | "max" | "urgent" | "critical" | "crit" => Some(5),
        _ => None,
    }
}

/// Interactive or ntfy notification action (`id`/`key`, human `label`, optional metadata).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Action {
    pub key: String,
    pub label: String,
    pub action: Option<String>,
    pub url: Option<String>,
    pub clear: bool,
    pub icon: String,
    pub disabled: bool,
}

impl Action {
    /// Creates a simple interactive key/label action button.
    pub fn simple(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            action: None,
            url: None,
            clear: false,
            icon: String::new(),
            disabled: false,
        }
    }
}

/// Normalized notification received from D-Bus or the local Unix socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncomingNotification {
    pub app_name: String,
    pub replaces_id: u32,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    pub actions: Vec<Action>,
    pub urgency: Urgency,
    pub priority: u8,
    pub topic: Option<String>,
    pub tags: Vec<String>,
    pub click: Option<String>,
    pub category: Option<String>,
    pub transient: bool,
    pub resident: bool,
    pub stack_tag: Option<String>,
    pub expire_timeout: i32,
    pub host: Option<String>,
}

impl Default for IncomingNotification {
    fn default() -> Self {
        Self {
            app_name: String::new(),
            replaces_id: 0,
            app_icon: String::new(),
            summary: String::new(),
            body: String::new(),
            actions: Vec::new(),
            urgency: Urgency::Normal,
            priority: 3,
            topic: None,
            tags: Vec::new(),
            click: None,
            category: None,
            transient: false,
            resident: false,
            stack_tag: None,
            expire_timeout: -1,
            host: None,
        }
    }
}

/// Persistent Maildir notification entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredMessage {
    pub id: u32,
    pub path: PathBuf,
    pub timestamp_secs: u64,
    pub app_name: String,
    pub host: String,
    pub channel: String,
    pub summary: String,
    pub body: String,
    pub urgency: Urgency,
    pub priority: u8,
    pub tags: Vec<String>,
    pub click: Option<String>,
    pub category: Option<String>,
    pub stack_tag: Option<String>,
    pub actions: Vec<Action>,
    pub read: bool,
    pub archived: bool,
}

/// Returns current UNIX epoch seconds.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Returns current UNIX epoch milliseconds.
pub fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Returns the local machine hostname (falling back to `"localhost"`).
pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return "localhost".to_string();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = String::from_utf8_lossy(&buf[..end]).trim().to_string();
    if name.is_empty() {
        "localhost".to_string()
    } else {
        sanitize_single_line(&name)
    }
}

/// Strips ANSI CSI/OSC escape sequences and non-printable control characters,
/// preserving newlines when `allow_newlines` is true and collapsing them to
/// spaces otherwise.
fn sanitize_text(input: &str, allow_newlines: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if ch == '\n' {
            if allow_newlines {
                out.push('\n');
            } else if !out.ends_with(' ') {
                out.push(' ');
            }
            continue;
        }
        if ch == '\r' || ch == '\t' {
            if !allow_newlines && !out.ends_with(' ') {
                out.push(' ');
            } else if allow_newlines && ch == '\t' {
                out.push(' ');
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        out.push(ch);
    }
    if allow_newlines {
        out
    } else {
        out.trim().to_string()
    }
}

/// Sanitizes untrusted text for single-line headers/titles (strips escapes,
/// CR/LF, and control characters).
pub fn sanitize_single_line(input: &str) -> String {
    sanitize_text(input, false)
}

/// Sanitizes untrusted text for terminal rendering while preserving `\n`.
pub fn sanitize_terminal_text(input: &str) -> String {
    sanitize_text(input, true)
}

/// Sanitizes text into strictly printable ASCII (`0x20..=0x7e` and `\n`) for
/// `lock-common::display` passive displays.
pub fn sanitize_ascii_lines(input: &str, allow_newlines: bool) -> String {
    let cleaned = sanitize_text(input, allow_newlines);
    cleaned
        .chars()
        .map(|c| {
            if c == '\n' || (' '..='~').contains(&c) {
                c
            } else {
                '?'
            }
        })
        .collect()
}

/// Strips simple HTML/Pango markup tags (`<b>`, `<i>`, `<a href=...>`, etc.)
/// and decodes common XML entities (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`).
pub fn strip_markup(input: &str) -> String {
    let mut no_tags = String::with_capacity(input.len());
    let mut in_tag = false;
    let mut tag_buf = String::new();
    for ch in input.chars() {
        if !in_tag && ch == '<' {
            in_tag = true;
            tag_buf.clear();
            tag_buf.push('<');
        } else if in_tag {
            tag_buf.push(ch);
            if ch == '>' {
                in_tag = false;
                let inner = tag_buf[1..tag_buf.len() - 1].trim().to_ascii_lowercase();
                if inner == "br" || inner == "br/" || inner == "br /" {
                    no_tags.push('\n');
                }
            } else if tag_buf.len() > 256 || ch == '\n' {
                // Not a short markup tag; emit literally.
                in_tag = false;
                no_tags.push_str(&tag_buf);
            }
        } else {
            no_tags.push(ch);
        }
    }
    if in_tag {
        no_tags.push_str(&tag_buf);
    }

    let mut out = String::with_capacity(no_tags.len());
    let mut rest = no_tags.as_str();
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        let after = &rest[idx..];
        if let Some(end) = after.find(';') {
            let entity = &after[1..end];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                _ => None,
            };
            if let Some(c) = decoded {
                out.push(c);
                rest = &after[end + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[idx + 1..];
    }
    out.push_str(rest);
    out
}

/// Converts days since 1970-01-01 to `(year, month, day)` in UTC using
/// Howard Hinnant's civil-from-days algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m, d)
}

fn utc_components(epoch_secs: u64) -> (i64, u32, u32, u32, u32, u32, usize) {
    let days = (epoch_secs / 86_400) as i64;
    let rem = epoch_secs % 86_400;
    let hour = (rem / 3600) as u32;
    let min = ((rem % 3600) / 60) as u32;
    let sec = (rem % 60) as u32;
    // 1970-01-01 was Thursday (index 4 in Sun=0..Sat=6).
    let wday = ((days + 4).rem_euclid(7)) as usize;
    let (year, month, day) = civil_from_days(days);
    (year, month, day, hour, min, sec, wday)
}

/// Formats an epoch timestamp as an RFC 5322 / RFC 2822 UTC date string.
pub fn format_rfc2822_utc(epoch_secs: u64) -> String {
    const WDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (year, month, day, hour, min, sec, wday) = utc_components(epoch_secs);
    let month_name = MONTHS
        .get(month.saturating_sub(1) as usize)
        .unwrap_or(&"Jan");
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} +0000",
        WDAYS[wday], day, month_name, year, hour, min, sec
    )
}

/// Formats a compact UTC timestamp (`HH:MM` if same UTC day as `now`, else `MM-DD HH:MM`).
pub fn format_short_time(epoch_secs: u64, now: u64) -> String {
    let (_, month, day, hour, min, _, _) = utc_components(epoch_secs);
    if epoch_secs / 86_400 == now / 86_400 {
        format!("{hour:02}:{min:02}")
    } else {
        format!("{month:02}-{day:02} {hour:02}:{min:02}")
    }
}

/// Wraps text to at most `max_cols` characters per line, honoring explicit `\n`.
pub fn wrap_lines(text: &str, max_cols: usize, max_lines: usize) -> Vec<String> {
    if max_cols == 0 || max_lines == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for raw_line in text.split('\n') {
        if lines.len() >= max_lines {
            break;
        }
        let trimmed = raw_line.trim_end();
        if trimmed.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in trimmed.split_whitespace() {
            let word_len = word.chars().count();
            if current.is_empty() {
                if word_len <= max_cols {
                    current.push_str(word);
                } else {
                    for chunk in chunk_chars(word, max_cols) {
                        if lines.len() >= max_lines {
                            break;
                        }
                        lines.push(chunk);
                    }
                }
            } else if current.chars().count() + 1 + word_len <= max_cols {
                current.push(' ');
                current.push_str(word);
            } else {
                lines.push(std::mem::take(&mut current));
                if lines.len() >= max_lines {
                    break;
                }
                if word_len <= max_cols {
                    current.push_str(word);
                } else {
                    for chunk in chunk_chars(word, max_cols) {
                        if lines.len() >= max_lines {
                            break;
                        }
                        lines.push(chunk);
                    }
                }
            }
        }
        if !current.is_empty() && lines.len() < max_lines {
            lines.push(current);
        }
    }
    lines
}

fn chunk_chars(word: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut count = 0;
    for ch in word.chars() {
        buf.push(ch);
        count += 1;
        if count >= width {
            out.push(std::mem::take(&mut buf));
            count = 0;
        }
    }
    if !buf.is_empty() {
        out.push(buf);
    }
    out
}

/// Truncates a string to at most `max_chars`, appending `"..."` if clipped.
pub fn truncate_chars(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = input.chars().count();
    if count <= max_chars {
        return input.to_string();
    }
    if max_chars <= 3 {
        return input.chars().take(max_chars).collect();
    }
    let mut out: String = input.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_ansi_and_control_bytes() {
        let evil = "hi\x1b[31mred\x1b]0;title\x07\r\nnext\x00line";
        assert_eq!(sanitize_single_line(evil), "hired nextline");
        assert_eq!(sanitize_terminal_text(evil), "hired\nnextline");
        assert_eq!(sanitize_ascii_lines("café\x1b[2J!", false), "caf?!");
    }

    #[test]
    fn strip_markup_handles_pango_and_entities() {
        let src = "<b>Build</b> &amp; <a href=\"https://x\">test</a><br/>&lt;ok&gt;";
        assert_eq!(strip_markup(src), "Build & test\n<ok>");
    }

    #[test]
    fn rfc2822_utc_formats_known_epoch() {
        assert_eq!(format_rfc2822_utc(0), "Thu, 01 Jan 1970 00:00:00 +0000");
        // 2026-12-13T16:00:00Z -> Sunday
        assert_eq!(
            format_rfc2822_utc(1_797_177_600),
            "Sun, 13 Dec 2026 16:00:00 +0000"
        );
        assert_eq!(format_short_time(1_797_177_600, 1_797_178_000), "16:00");
        assert_eq!(
            format_short_time(1_797_091_200, 1_797_178_000),
            "12-12 16:00"
        );
    }

    #[test]
    fn wrap_lines_honors_bounds() {
        let wrapped = wrap_lines("hello world from remote notify", 10, 4);
        assert_eq!(wrapped, vec!["hello", "world from", "remote", "notify"]);
    }

    #[test]
    fn maps_ntfy_priority_and_urgency_consistently() {
        assert_eq!(Urgency::Low.to_priority(), 2);
        assert_eq!(Urgency::Normal.to_priority(), 3);
        assert_eq!(Urgency::Critical.to_priority(), 5);
        assert_eq!(Urgency::from_priority(1), Urgency::Low);
        assert_eq!(Urgency::from_priority(2), Urgency::Low);
        assert_eq!(Urgency::from_priority(3), Urgency::Normal);
        assert_eq!(Urgency::from_priority(4), Urgency::Critical);
        assert_eq!(Urgency::from_priority(5), Urgency::Critical);
        assert_eq!(parse_priority("high"), Some(4));
        assert_eq!(parse_priority("urgent"), Some(5));
        assert_eq!(parse_priority("2"), Some(2));
        assert_eq!(parse_priority("9"), None);
    }
}
