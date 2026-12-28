//! Persistent Maildir notification inbox (`tmp/`, `new/`, `cur/`, `archive/`).

use super::{
    format_rfc2822_utc, now_millis, now_secs, parse_priority, sanitize_single_line, Action,
    IncomingNotification, StoredMessage, Urgency,
};
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
};

/// Durable Maildir-backed store for notifications.
pub struct Inbox {
    root: PathBuf,
    next_id: AtomicU32,
    seq: AtomicU64,
}

impl Inbox {
    /// Opens or initializes a Maildir inbox at `root` (and `root/archive`).
    pub fn open(root: PathBuf) -> Result<Self> {
        for sub in [
            "tmp",
            "new",
            "cur",
            "archive",
            "archive/tmp",
            "archive/new",
            "archive/cur",
        ] {
            ensure_private_dir(&root.join(sub))?;
        }
        let max_id = scan_max_id(&root)?;
        Ok(Self {
            root,
            next_id: AtomicU32::new(max_id.saturating_add(1).max(1)),
            seq: AtomicU64::new(1),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Allocates the next unique positive notification ID.
    pub fn allocate_id(&self) -> u32 {
        loop {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                return id;
            }
        }
    }

    /// Atomically delivers a notification into `new/` (or `cur/:2,S` when
    /// `auto_read`), optionally replacing any existing message with
    /// `replace_existing_id`.
    pub fn deliver(
        &self,
        id: u32,
        notif: &IncomingNotification,
        host: &str,
        channel: &str,
        auto_read: bool,
        replace_existing_id: Option<u32>,
    ) -> Result<StoredMessage> {
        let ts_secs = now_secs();
        let ts_ms = now_millis();
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let safe_host = sanitize_filename_part(host);
        let unique = format!("{ts_ms}.{}.{}.{}", std::process::id(), seq, safe_host);

        let old_paths = match replace_existing_id {
            Some(old_id) => self.find_paths_by_id(old_id, false)?,
            None => Vec::new(),
        };

        let raw = format_eml(id, ts_secs, ts_ms, notif, host, channel);
        let tmp_path = self.root.join("tmp").join(&unique);
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)
                .with_context(|| format!("create maildir temp {}", tmp_path.display()))?;
            file.write_all(raw.as_bytes())?;
            file.sync_data()?;
        }

        let dest = if auto_read {
            self.root.join("cur").join(format!("{unique}:2,S"))
        } else {
            self.root.join("new").join(&unique)
        };
        if let Err(err) = fs::rename(&tmp_path, &dest) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err).with_context(|| format!("deliver maildir {}", dest.display()));
        }

        for old in old_paths {
            if old != dest {
                let _ = fs::remove_file(old);
            }
        }

        parse_eml(&dest, &raw, auto_read, false)
    }

    /// Lists all messages in the inbox (and optionally `archive/`), sorted
    /// newest-first by `(timestamp_secs, id)`.
    pub fn list(&self, include_archived: bool) -> Result<Vec<StoredMessage>> {
        let mut msgs = Vec::new();
        collect_dir(&self.root.join("new"), false, false, &mut msgs)?;
        collect_dir(&self.root.join("cur"), false, false, &mut msgs)?;
        if include_archived {
            collect_dir(&self.root.join("archive/new"), false, true, &mut msgs)?;
            collect_dir(&self.root.join("archive/cur"), false, true, &mut msgs)?;
        }
        msgs.sort_by(|a, b| {
            b.timestamp_secs
                .cmp(&a.timestamp_secs)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(msgs)
    }

    /// Returns `(unread, total)` counts for the active inbox (excluding archive).
    pub fn counts(&self) -> Result<(usize, usize)> {
        let mut unread = 0usize;
        let mut total = 0usize;
        for entry in read_dir_files(&self.root.join("new"))? {
            let _ = entry;
            unread += 1;
            total += 1;
        }
        for entry in read_dir_files(&self.root.join("cur"))? {
            total += 1;
            if !maildir_is_seen(&entry) {
                unread += 1;
            }
        }
        Ok((unread, total))
    }

    /// Finds a message by notification ID (searching active inbox, or also
    /// archive if `include_archived`).
    pub fn find_by_id(&self, id: u32, include_archived: bool) -> Result<Option<StoredMessage>> {
        Ok(self
            .list(include_archived)?
            .into_iter()
            .find(|m| m.id == id))
    }

    /// Finds the newest active (non-archived) message with a matching stack tag.
    pub fn find_by_stack_tag(&self, tag: &str) -> Result<Option<StoredMessage>> {
        if tag.is_empty() {
            return Ok(None);
        }
        Ok(self
            .list(false)?
            .into_iter()
            .find(|m| m.stack_tag.as_deref() == Some(tag)))
    }

    /// A displayed summary leaves new/ without acquiring the read flag.
    /// Use the exact delivery path: a replacement may reuse the numeric ID.
    pub(super) fn mark_displayed(&self, path: &Path) -> Result<()> {
        ensure!(
            path.parent() == Some(self.root.join("new").as_path()),
            "not a new delivery"
        );
        let (base, flags) = split_maildir_name(path)?;
        let dest = self.root.join("cur").join(format!("{base}:2,{flags}"));
        match fs::rename(path, dest) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => Ok(result?),
        }
    }

    /// Marks message `id` as read (`cur/<base>:2,S`).
    pub fn mark_read(&self, id: u32) -> Result<bool> {
        let Some(msg) = self.find_by_id(id, false)? else {
            return Ok(false);
        };
        if msg.read {
            return Ok(true);
        }
        let (base, flags) = split_maildir_name(&msg.path)?;
        let new_flags = add_flag(&flags, 'S');
        let dest = self.root.join("cur").join(format!("{base}:2,{new_flags}"));
        fs::rename(&msg.path, &dest)?;
        Ok(true)
    }

    /// Marks message `id` as unread (`new/<base>`).
    pub fn mark_unread(&self, id: u32) -> Result<bool> {
        let Some(msg) = self.find_by_id(id, false)? else {
            return Ok(false);
        };
        if !msg.read {
            return Ok(true);
        }
        let (base, _) = split_maildir_name(&msg.path)?;
        let dest = self.root.join("new").join(base);
        fs::rename(&msg.path, &dest)?;
        Ok(true)
    }

    /// Marks all unread active messages (optionally restricted to `channel`) read.
    pub fn mark_all_read(&self, channel: Option<&str>) -> Result<usize> {
        let msgs = self.list(false)?;
        let mut changed = 0usize;
        for msg in msgs {
            if msg.read {
                continue;
            }
            if let Some(ch) = channel {
                if msg.channel != ch {
                    continue;
                }
            }
            let (base, flags) = split_maildir_name(&msg.path)?;
            let new_flags = add_flag(&flags, 'S');
            let dest = self.root.join("cur").join(format!("{base}:2,{new_flags}"));
            fs::rename(&msg.path, &dest)?;
            changed += 1;
        }
        Ok(changed)
    }

    /// Moves message `id` into `archive/cur/<base>:2,S`.
    pub fn archive(&self, id: u32) -> Result<bool> {
        let Some(msg) = self.find_by_id(id, false)? else {
            return Ok(false);
        };
        let (base, flags) = split_maildir_name(&msg.path)?;
        let new_flags = add_flag(&flags, 'S');
        let dest = self
            .root
            .join("archive/cur")
            .join(format!("{base}:2,{new_flags}"));
        fs::rename(&msg.path, &dest)?;
        Ok(true)
    }

    /// Permanently deletes message `id` from active inbox or archive.
    pub fn delete(&self, id: u32) -> Result<bool> {
        let paths = self.find_paths_by_id(id, true)?;
        if paths.is_empty() {
            return Ok(false);
        }
        for path in paths {
            fs::remove_file(path)?;
        }
        Ok(true)
    }

    fn find_paths_by_id(&self, target_id: u32, include_archived: bool) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for msg in self.list(include_archived)? {
            if msg.id == target_id {
                out.push(msg.path);
            }
        }
        Ok(out)
    }
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("create directory {}", path.display()))
}

fn scan_max_id(root: &Path) -> Result<u32> {
    let mut max_id = 0u32;
    for dir in [
        root.join("new"),
        root.join("cur"),
        root.join("archive/new"),
        root.join("archive/cur"),
    ] {
        for path in read_dir_files(&dir)? {
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Some(id) = extract_notify_id(&raw) {
                    max_id = max_id.max(id);
                }
            }
        }
    }
    Ok(max_id)
}

fn extract_notify_id(raw: &str) -> Option<u32> {
    let head = raw.split("\n\n").next().unwrap_or(raw);
    for line in head.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("X-Notify-Id") {
                return v.trim().parse().ok();
            }
        }
    }
    None
}

fn read_dir_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_file()) {
            out.push(path);
        }
    }
    Ok(out)
}

fn collect_dir(
    dir: &Path,
    default_read: bool,
    archived: bool,
    out: &mut Vec<StoredMessage>,
) -> Result<()> {
    for path in read_dir_files(dir)? {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let is_cur = dir.file_name().is_some_and(|n| n == "cur");
        let read = if is_cur {
            maildir_is_seen(&path)
        } else {
            default_read
        };
        if let Ok(msg) = parse_eml(&path, &raw, read, archived) {
            out.push(msg);
        }
    }
    Ok(())
}

fn maildir_is_seen(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if let Some((_, info)) = name.split_once(":2,") {
        info.contains('S')
    } else {
        false
    }
}

fn split_maildir_name(path: &Path) -> Result<(String, String)> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid maildir filename")?;
    if let Some((base, flags)) = name.split_once(":2,") {
        Ok((base.to_string(), flags.to_string()))
    } else {
        Ok((name.to_string(), String::new()))
    }
}

fn add_flag(existing: &str, flag: char) -> String {
    let mut chars: Vec<char> = existing.chars().collect();
    if !chars.contains(&flag) {
        chars.push(flag);
        chars.sort_unstable();
    }
    chars.into_iter().collect()
}

fn sanitize_filename_part(input: &str) -> String {
    let clean: String = input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    if clean.is_empty() {
        "local".to_string()
    } else {
        clean
    }
}

fn escape_action_token(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '%' => out.push_str("%25"),
            ';' => out.push_str("%3B"),
            '=' => out.push_str("%3D"),
            '\r' | '\n' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_action_token(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let code = &bytes[i + 1..i + 3];
            match code {
                b"25" => {
                    out.push('%');
                    i += 3;
                    continue;
                }
                b"3B" | b"3b" => {
                    out.push(';');
                    i += 3;
                    continue;
                }
                b"3D" | b"3d" => {
                    out.push('=');
                    i += 3;
                    continue;
                }
                _ => {}
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn format_actions_header(actions: &[Action]) -> String {
    actions
        .iter()
        .map(|a| {
            format!(
                "{}={}",
                escape_action_token(&a.key),
                escape_action_token(&a.label)
            )
        })
        .collect::<Vec<_>>()
        .join(";")
}

fn parse_actions_header(raw: &str) -> Vec<Action> {
    raw.split(';')
        .filter(|part| !part.trim().is_empty())
        .filter_map(|part| {
            let (k, l) = part.split_once('=')?;
            Some(Action::simple(
                unescape_action_token(k),
                unescape_action_token(l),
            ))
        })
        .collect()
}

/// Serializes a notification into an RFC 5322 Maildir message.
pub fn format_eml(
    id: u32,
    ts_secs: u64,
    ts_ms: u128,
    notif: &IncomingNotification,
    host: &str,
    channel: &str,
) -> String {
    let app = if notif.app_name.trim().is_empty() {
        "unknown".to_string()
    } else {
        sanitize_single_line(&notif.app_name)
    };
    let host_clean = sanitize_single_line(host);
    let channel_clean = sanitize_single_line(channel);
    let summary_clean = sanitize_single_line(&notif.summary);
    let app_addr: String = app
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let app_display = app.replace('"', "'");

    let mut out = String::new();
    out.push_str(&format!("Message-ID: <{ts_ms}-{id}@{host_clean}>\n"));
    out.push_str(&format!("Date: {}\n", format_rfc2822_utc(ts_secs)));
    out.push_str(&format!(
        "From: \"{app_display}\" <{app_addr}@{host_clean}>\n"
    ));
    out.push_str("To: inbox@local\n");
    out.push_str(&format!("Subject: {summary_clean}\n"));
    out.push_str("MIME-Version: 1.0\n");
    out.push_str("Content-Type: text/plain; charset=utf-8\n");
    let priority = if (1..=5).contains(&notif.priority) {
        notif.priority
    } else {
        notif.urgency.to_priority()
    };
    out.push_str(&format!("X-Notify-Id: {id}\n"));
    out.push_str(&format!("X-Notify-Timestamp: {ts_secs}\n"));
    out.push_str(&format!("X-Notify-App: {app}\n"));
    out.push_str(&format!("X-Notify-Host: {host_clean}\n"));
    out.push_str(&format!("X-Notify-Channel: {channel_clean}\n"));
    out.push_str(&format!("X-Notify-Urgency: {}\n", notif.urgency.as_str()));
    out.push_str(&format!("X-Notify-Priority: {priority}\n"));
    if !notif.tags.is_empty() {
        let clean_tags: Vec<String> = notif
            .tags
            .iter()
            .map(|t| sanitize_single_line(t).replace(',', "_"))
            .filter(|t| !t.is_empty())
            .collect();
        if !clean_tags.is_empty() {
            out.push_str(&format!("X-Notify-Tags: {}\n", clean_tags.join(",")));
        }
    }
    if let Some(click) = &notif.click {
        let clean = sanitize_single_line(click);
        if !clean.is_empty() {
            out.push_str(&format!("X-Notify-Click: {clean}\n"));
        }
    }
    if let Some(cat) = &notif.category {
        let clean = sanitize_single_line(cat);
        if !clean.is_empty() {
            out.push_str(&format!("X-Notify-Category: {clean}\n"));
        }
    }
    if let Some(tag) = &notif.stack_tag {
        let clean = sanitize_single_line(tag);
        if !clean.is_empty() {
            out.push_str(&format!("X-Notify-Stack-Tag: {clean}\n"));
        }
    }
    if !notif.actions.is_empty() {
        out.push_str(&format!(
            "X-Notify-Actions: {}\n",
            format_actions_header(&notif.actions)
        ));
    }
    out.push('\n');
    out.push_str(&notif.body.replace("\r\n", "\n"));
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Parses an RFC 5322 Maildir file back into a [`StoredMessage`].
pub fn parse_eml(path: &Path, raw: &str, read: bool, archived: bool) -> Result<StoredMessage> {
    let normalized = raw.replace("\r\n", "\n");
    let (header_block, body_raw) = normalized
        .split_once("\n\n")
        .unwrap_or((normalized.as_str(), ""));

    let mut id: Option<u32> = None;
    let mut timestamp_secs: u64 = 0;
    let mut app_name = String::from("unknown");
    let mut host = String::from("localhost");
    let mut channel = String::new();
    let mut summary = String::new();
    let mut urgency_hdr: Option<Urgency> = None;
    let mut priority_hdr: Option<u8> = None;
    let mut tags: Vec<String> = Vec::new();
    let mut click: Option<String> = None;
    let mut category: Option<String> = None;
    let mut stack_tag: Option<String> = None;
    let mut actions = Vec::new();

    for line in header_block.lines() {
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let val = val.trim();
        if name.eq_ignore_ascii_case("Subject") {
            summary = val.to_string();
        } else if name.eq_ignore_ascii_case("X-Notify-Id") {
            id = val.parse().ok();
        } else if name.eq_ignore_ascii_case("X-Notify-Timestamp") {
            timestamp_secs = val.parse().unwrap_or(0);
        } else if name.eq_ignore_ascii_case("X-Notify-App") {
            app_name = val.to_string();
        } else if name.eq_ignore_ascii_case("X-Notify-Host") {
            host = val.to_string();
        } else if name.eq_ignore_ascii_case("X-Notify-Channel") {
            channel = val.to_string();
        } else if name.eq_ignore_ascii_case("X-Notify-Urgency") {
            urgency_hdr = Some(Urgency::parse(val).unwrap_or(Urgency::Normal));
        } else if name.eq_ignore_ascii_case("X-Notify-Priority") {
            priority_hdr = parse_priority(val);
        } else if name.eq_ignore_ascii_case("X-Notify-Tags") && !val.is_empty() {
            tags = val
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
        } else if name.eq_ignore_ascii_case("X-Notify-Click") && !val.is_empty() {
            click = Some(val.to_string());
        } else if name.eq_ignore_ascii_case("X-Notify-Category") && !val.is_empty() {
            category = Some(val.to_string());
        } else if name.eq_ignore_ascii_case("X-Notify-Stack-Tag") && !val.is_empty() {
            stack_tag = Some(val.to_string());
        } else if name.eq_ignore_ascii_case("X-Notify-Actions") {
            actions = parse_actions_header(val);
        }
    }
    let Some(id) = id else {
        bail!("missing X-Notify-Id in {}", path.display());
    };
    if channel.is_empty() {
        channel = format!("{host}/{app_name}");
    }
    let urgency = urgency_hdr.unwrap_or_else(|| {
        priority_hdr
            .map(Urgency::from_priority)
            .unwrap_or(Urgency::Normal)
    });
    let priority = priority_hdr.unwrap_or_else(|| urgency.to_priority());
    let body = body_raw.trim_end_matches('\n').to_string();
    Ok(StoredMessage {
        id,
        path: path.to_path_buf(),
        timestamp_secs,
        app_name,
        host,
        channel,
        summary,
        body,
        urgency,
        priority,
        tags,
        click,
        category,
        stack_tag,
        actions,
        read,
        archived,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_inbox(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rn-inbox-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn displayed_summaries_stay_unread_and_do_not_acknowledge_replacements() {
        let root = temp_inbox("displayed");
        let inbox = Inbox::open(root.clone()).unwrap();
        let n = IncomingNotification {
            summary: "Build".into(),
            ..Default::default()
        };
        let old = inbox.deliver(1, &n, "host", "build", false, None).unwrap();
        let current = inbox
            .deliver(1, &n, "host", "build", false, Some(1))
            .unwrap();
        inbox.mark_displayed(&old.path).unwrap();
        assert!(current.path.exists());
        inbox.mark_displayed(&current.path).unwrap();
        let reopened = Inbox::open(root.clone()).unwrap();
        let msg = reopened.find_by_id(1, false).unwrap().unwrap();
        assert!(msg.path.starts_with(root.join("cur")));
        assert!(!msg.read);
        assert_eq!(reopened.counts().unwrap(), (1, 1));
        reopened.mark_read(1).unwrap();
        assert_eq!(reopened.counts().unwrap(), (0, 1));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn delivers_marks_read_unread_archives_and_deletes() {
        let root = temp_inbox("lifecycle");
        let inbox = Inbox::open(root.clone()).unwrap();
        let n1 = IncomingNotification {
            app_name: "mail\r\nBcc: evil".into(),
            summary: "Hello\nworld".into(),
            body: "Body line 1\nBody line 2".into(),
            urgency: Urgency::Critical,
            priority: 5,
            topic: Some("email".into()),
            tags: vec!["mail".into()],
            click: Some("https://mail.local/1".into()),
            category: Some("email.arrived".into()),
            actions: vec![
                Action::simple("open=1", "Open; Now%"),
                Action::simple("dismiss", "Dismiss"),
            ],
            ..Default::default()
        };

        let id1 = inbox.allocate_id();
        let m1 = inbox
            .deliver(id1, &n1, "host1", "host1/mail", false, None)
            .unwrap();
        assert_eq!(m1.id, 1);
        assert!(!m1.read);
        assert_eq!(m1.app_name, "mail Bcc: evil");
        assert_eq!(m1.summary, "Hello world");
        assert_eq!(m1.actions.len(), 2);
        assert_eq!(m1.actions[0].key, "open=1");
        assert_eq!(m1.actions[0].label, "Open; Now%");
        assert_eq!(inbox.counts().unwrap(), (1, 1));

        // Verify no header injection happened.
        let raw = fs::read_to_string(&m1.path).unwrap();
        let headers = raw.split("\n\n").next().unwrap();
        assert!(!headers.lines().any(|l| l.starts_with("Bcc:")));

        assert!(inbox.mark_read(id1).unwrap());
        assert_eq!(inbox.counts().unwrap(), (0, 1));
        let m1_read = inbox.find_by_id(id1, false).unwrap().unwrap();
        assert!(m1_read.read);
        assert!(m1_read.path.to_string_lossy().ends_with(":2,S"));

        assert!(inbox.mark_unread(id1).unwrap());
        assert_eq!(inbox.counts().unwrap(), (1, 1));
        assert!(!inbox.find_by_id(id1, false).unwrap().unwrap().read);

        assert!(inbox.archive(id1).unwrap());
        assert_eq!(inbox.counts().unwrap(), (0, 0));
        assert!(inbox.find_by_id(id1, false).unwrap().is_none());
        let m1_arch = inbox.find_by_id(id1, true).unwrap().unwrap();
        assert!(m1_arch.archived);

        assert!(inbox.delete(id1).unwrap());
        assert!(inbox.find_by_id(id1, true).unwrap().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn coalesces_by_replace_id_and_stack_tag_across_reopen() {
        let root = temp_inbox("coalesce");
        let inbox = Inbox::open(root.clone()).unwrap();
        let mut n = IncomingNotification {
            app_name: "cargo".into(),
            summary: "Building...".into(),
            stack_tag: Some("build-1".into()),
            ..Default::default()
        };
        let id = inbox.allocate_id();
        inbox
            .deliver(id, &n, "dev", "dev/cargo", false, None)
            .unwrap();
        assert_eq!(inbox.counts().unwrap(), (1, 1));

        n.summary = "Build finished!".into();
        let found = inbox.find_by_stack_tag("build-1").unwrap().unwrap();
        inbox
            .deliver(found.id, &n, "dev", "dev/cargo", false, Some(found.id))
            .unwrap();
        assert_eq!(inbox.counts().unwrap(), (1, 1));
        let listed = inbox.list(false).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].summary, "Build finished!");

        // Re-opening restores next_id past existing entries.
        let inbox2 = Inbox::open(root.clone()).unwrap();
        assert!(inbox2.allocate_id() > found.id);
        fs::remove_dir_all(root).unwrap();
    }
}
