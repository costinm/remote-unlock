//! Mako/INI-style configuration and criteria rule evaluation.

use super::{parse_priority, IncomingNotification, Urgency};
use anyhow::{bail, ensure, Context, Result};
use std::{
    env, fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PopupPosition {
    #[default]
    TopRight,
    TopLeft,
    BottomRight,
    BottomLeft,
}

impl PopupPosition {
    fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "top-right" | "topright" => Ok(Self::TopRight),
            "top-left" | "topleft" => Ok(Self::TopLeft),
            "bottom-right" | "bottomright" => Ok(Self::BottomRight),
            "bottom-left" | "bottomleft" => Ok(Self::BottomLeft),
            other => bail!("unknown popup_position: {other}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TmuxMode {
    #[default]
    Message,
    Popup,
    Off,
}

impl TmuxMode {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "message" | "display-message" => Ok(Self::Message),
            "popup" | "display-popup" => Ok(Self::Popup),
            "off" | "none" | "false" => Ok(Self::Off),
            other => bail!("unknown tmux_mode: {other}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Criterion {
    AppEq(String),
    AppContains(String),
    TopicEq(String),
    TopicContains(String),
    UrgencyEq(Urgency),
    PriorityEq(u8),
    PriorityGte(u8),
    TagContains(String),
    CategoryEq(String),
    CategoryContains(String),
    HostEq(String),
    SummaryContains(String),
    BodyContains(String),
    TransientEq(bool),
}

impl Criterion {
    fn matches(&self, notif: &IncomingNotification, host: &str) -> bool {
        match self {
            Self::AppEq(v) => notif.app_name.eq_ignore_ascii_case(v),
            Self::AppContains(v) => contains_ignore_case(&notif.app_name, v),
            Self::TopicEq(v) => notif
                .topic
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case(v)),
            Self::TopicContains(v) => notif
                .topic
                .as_deref()
                .is_some_and(|t| contains_ignore_case(t, v)),
            Self::UrgencyEq(u) => notif.urgency == *u,
            Self::PriorityEq(p) => effective_priority(notif) == *p,
            Self::PriorityGte(p) => effective_priority(notif) >= *p,
            Self::TagContains(v) => {
                notif.tags.iter().any(|t| contains_ignore_case(t, v))
                    || notif
                        .category
                        .as_deref()
                        .is_some_and(|c| contains_ignore_case(c, v))
            }
            Self::CategoryEq(v) => notif
                .category
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(v)),
            Self::CategoryContains(v) => notif
                .category
                .as_deref()
                .is_some_and(|c| contains_ignore_case(c, v)),
            Self::HostEq(v) => host.eq_ignore_ascii_case(v),
            Self::SummaryContains(v) => contains_ignore_case(&notif.summary, v),
            Self::BodyContains(v) => contains_ignore_case(&notif.body, v),
            Self::TransientEq(expected) => notif.transient == *expected,
        }
    }
}

fn effective_priority(notif: &IncomingNotification) -> u8 {
    if (1..=5).contains(&notif.priority) {
        notif.priority
    } else {
        notif.urgency.to_priority()
    }
}

fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForwardRule {
    Disabled,
    UseGlobal,
    Target(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardTarget {
    pub socket: PathBuf,
    pub to: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rule {
    pub criteria: Vec<Criterion>,
    pub drop: Option<bool>,
    pub store: Option<bool>,
    pub auto_read: Option<bool>,
    pub channel: Option<String>,
    pub timeout_ms: Option<u32>,
    pub popup: Option<bool>,
    pub tmux_mode: Option<TmuxMode>,
    pub exec: Option<String>,
    pub forward: Option<ForwardRule>,
}

/// Effective delivery policy computed for one notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectivePolicy {
    pub drop: bool,
    pub store: bool,
    pub auto_read: bool,
    pub channel: String,
    pub timeout_ms: u32,
    pub popup: bool,
    pub tmux_mode: TmuxMode,
    pub exec: Option<String>,
    pub forward: Option<ForwardTarget>,
}

/// Global daemon configuration and rule list.
#[derive(Clone, Debug)]
pub struct Config {
    pub inbox_dir: PathBuf,
    pub default_timeout_ms: u32,
    pub max_popups: usize,
    pub popup_position: PopupPosition,
    pub popup_width: u32,
    pub popup_scale: u32,
    pub strip_markup: bool,
    pub store_transient: bool,
    pub local_popups: bool,
    pub auto_detect_locked_displays: bool,
    pub display_sockets: Vec<PathBuf>,
    pub term_sockets: Vec<PathBuf>,
    pub forward_socket: Option<PathBuf>,
    pub forward_to: Option<String>,
    pub forward_all: bool,
    pub forward_only: bool,
    pub tmux_enabled: bool,
    pub tmux_mode: TmuxMode,
    pub tmux_timeout_ms: u32,
    pub tmux_socket: Option<String>,
    pub tmux_set_unread_option: bool,
    pub tmux_when_locked: bool,
    pub rules: Vec<Rule>,
}

impl Config {
    fn defaults() -> Result<Self> {
        Ok(Self {
            inbox_dir: default_inbox_dir()?,
            default_timeout_ms: 5000,
            max_popups: 5,
            popup_position: PopupPosition::TopRight,
            popup_width: 460,
            popup_scale: 2,
            strip_markup: true,
            store_transient: false,
            local_popups: true,
            auto_detect_locked_displays: true,
            display_sockets: Vec::new(),
            term_sockets: Vec::new(),
            forward_socket: None,
            forward_to: None,
            forward_all: true,
            forward_only: false,
            tmux_enabled: false,
            tmux_mode: TmuxMode::Message,
            tmux_timeout_ms: 4000,
            tmux_socket: None,
            tmux_set_unread_option: true,
            tmux_when_locked: true,
            rules: Vec::new(),
        })
    }
}

/// Default inbox directory respecting `REMOTE_NOTIFY_INBOX` then `XDG_DATA_HOME`.
pub fn default_inbox_dir() -> Result<PathBuf> {
    if let Some(dir) = env::var_os("REMOTE_NOTIFY_INBOX").filter(|v| !v.is_empty()) {
        return expand_home_path(&dir.to_string_lossy());
    }
    Ok(xdg_dir("XDG_DATA_HOME", ".local/share")?.join("remote-notify/inbox"))
}

fn absolute_dir(name: &str) -> Result<PathBuf> {
    let dir = PathBuf::from(env::var_os(name).with_context(|| format!("{name} is unset"))?);
    ensure!(dir.is_absolute(), "{name} must be absolute");
    Ok(dir)
}

fn xdg_dir(name: &str, fallback: &str) -> Result<PathBuf> {
    if env::var_os(name).is_some_and(|v| !v.is_empty()) {
        absolute_dir(name)
    } else {
        Ok(absolute_dir("HOME")?.join(fallback))
    }
}

pub fn default_config_path() -> Result<PathBuf> {
    Ok(xdg_dir("XDG_CONFIG_HOME", ".config")?.join("remote-notify/config"))
}

pub fn expand_home_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return absolute_dir("HOME");
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return Ok(absolute_dir("HOME")?.join(rest));
    }
    if let Some(rest) = trimmed.strip_prefix("$XDG_RUNTIME_DIR/") {
        return Ok(crate::runtime::path()?.join(rest));
    }
    Ok(PathBuf::from(trimmed))
}

impl Config {
    /// Only an absent default file may be ignored. Rules can run shell commands.
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let path = match explicit {
            Some(path) => path.to_owned(),
            None => default_config_path()?,
        };
        let mut file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if explicit.is_none() && e.kind() == std::io::ErrorKind::NotFound => {
                return Self::defaults()
            }
            Err(e) => return Err(e).with_context(|| format!("open config {}", path.display())),
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
            "{} must be a regular file owned by the current user and not writable by group or others",
            path.display()
        );
        let mut text = String::new();
        file.read_to_string(&mut text)
            .with_context(|| format!("read config {}", path.display()))?;
        Self::parse(&text)
    }

    /// Parses Mako-style global options and `[criteria]` sections.
    pub fn parse(input: &str) -> Result<Self> {
        let mut cfg = Self::defaults()?;
        let mut current_rule: Option<Rule> = None;

        for (line_no, raw_line) in input.lines().enumerate() {
            let line = strip_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                if let Some(rule) = current_rule.take() {
                    cfg.rules.push(rule);
                }
                let header = &line[1..line.len() - 1];
                let criteria = parse_criteria(header)
                    .with_context(|| format!("config line {}: invalid section", line_no + 1))?;
                current_rule = Some(Rule {
                    criteria,
                    ..Default::default()
                });
                continue;
            }
            let Some((key, val)) = line.split_once('=') else {
                bail!("config line {}: expected key=value", line_no + 1);
            };
            let key = key.trim();
            let val = val.trim();
            if let Some(rule) = current_rule.as_mut() {
                apply_rule_kv(rule, key, val)
                    .with_context(|| format!("config line {}", line_no + 1))?;
            } else {
                apply_global_kv(&mut cfg, key, val)
                    .with_context(|| format!("config line {}", line_no + 1))?;
            }
        }
        if let Some(rule) = current_rule.take() {
            cfg.rules.push(rule);
        }
        Ok(cfg)
    }

    /// Computes effective routing and storage policy for one notification.
    pub fn evaluate(&self, notif: &IncomingNotification, host: &str) -> EffectivePolicy {
        let default_app = if notif.app_name.trim().is_empty() {
            "unknown"
        } else {
            notif.app_name.trim()
        };
        let default_channel = notif
            .topic
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{host}/{default_app}"));
        let mut timeout_ms = if notif.expire_timeout > 0 {
            notif.expire_timeout as u32
        } else if notif.expire_timeout == 0 {
            0
        } else {
            self.default_timeout_ms
        };
        if effective_priority(notif) >= 4 && notif.expire_timeout < 0 {
            // High/urgent alerts remain visible until dismissed unless explicitly bounded.
            timeout_ms = 0;
        }
        let global_forward = self.forward_socket.as_ref().map(|sock| ForwardTarget {
            socket: sock.clone(),
            to: self.forward_to.clone(),
        });
        let mut policy = EffectivePolicy {
            drop: false,
            store: !notif.transient || self.store_transient,
            auto_read: false,
            channel: default_channel,
            timeout_ms,
            popup: self.local_popups,
            tmux_mode: self.tmux_mode,
            exec: None,
            forward: if self.forward_all {
                global_forward.clone()
            } else {
                None
            },
        };
        for rule in &self.rules {
            if rule.criteria.iter().all(|c| c.matches(notif, host)) {
                if let Some(v) = rule.drop {
                    policy.drop = v;
                }
                if let Some(v) = rule.store {
                    policy.store = v;
                }
                if let Some(v) = rule.auto_read {
                    policy.auto_read = v;
                }
                if let Some(ch) = &rule.channel {
                    policy.channel = ch.clone();
                }
                if let Some(ms) = rule.timeout_ms {
                    policy.timeout_ms = ms;
                }
                if let Some(v) = rule.popup {
                    policy.popup = v;
                }
                if let Some(m) = rule.tmux_mode {
                    policy.tmux_mode = m;
                }
                if let Some(cmd) = &rule.exec {
                    policy.exec = Some(cmd.clone());
                }
                if let Some(fwd) = &rule.forward {
                    policy.forward = resolve_forward_rule(fwd, self);
                }
            }
        }
        policy
    }
}

fn looks_like_socket_path(s: &str) -> bool {
    s.starts_with('/') || s.starts_with("~/") || s.starts_with("$XDG_RUNTIME_DIR/")
}

fn resolve_forward_rule(rule: &ForwardRule, cfg: &Config) -> Option<ForwardTarget> {
    match rule {
        ForwardRule::Disabled => None,
        ForwardRule::UseGlobal => cfg.forward_socket.as_ref().map(|sock| ForwardTarget {
            socket: sock.clone(),
            to: cfg.forward_to.clone(),
        }),
        ForwardRule::Target(t) => {
            if looks_like_socket_path(t) {
                Some(ForwardTarget {
                    socket: expand_home_path(t).ok()?,
                    to: cfg.forward_to.clone(),
                })
            } else {
                cfg.forward_socket.as_ref().map(|sock| ForwardTarget {
                    socket: sock.clone(),
                    to: Some(t.clone()),
                })
            }
        }
    }
}

fn strip_comment(line: &str) -> &str {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') || trimmed.starts_with(';') {
        ""
    } else {
        line
    }
}

fn parse_bool(val: &str) -> Result<bool> {
    match val.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => bail!("invalid boolean: {other}"),
    }
}

fn apply_global_kv(cfg: &mut Config, key: &str, val: &str) -> Result<()> {
    match key {
        "inbox_dir" => cfg.inbox_dir = expand_home_path(val)?,
        "default_timeout_ms" => cfg.default_timeout_ms = val.parse()?,
        "max_popups" => cfg.max_popups = val.parse::<usize>()?.clamp(1, 32),
        "popup_position" => cfg.popup_position = PopupPosition::parse(val)?,
        "popup_width" => cfg.popup_width = val.parse::<u32>()?.clamp(200, 1200),
        "popup_scale" => cfg.popup_scale = val.parse::<u32>()?.clamp(1, 2),
        "strip_markup" => cfg.strip_markup = parse_bool(val)?,
        "store_transient" => cfg.store_transient = parse_bool(val)?,
        "local_popups" => cfg.local_popups = parse_bool(val)?,
        "auto_detect_locked_displays" => cfg.auto_detect_locked_displays = parse_bool(val)?,
        "display_socket" => {
            if !val.is_empty() {
                cfg.display_sockets.push(expand_home_path(val)?);
            }
        }
        "term_socket" => {
            if !val.is_empty() {
                cfg.term_sockets.push(expand_home_path(val)?);
            }
        }
        "forward_socket" => {
            cfg.forward_socket = if val.is_empty() {
                None
            } else if val == "$MESH_GATEWAY_SOCKET" {
                env::var_os("MESH_GATEWAY_SOCKET")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            } else {
                Some(expand_home_path(val)?)
            };
        }
        "forward_to" => {
            cfg.forward_to = if val.is_empty() {
                None
            } else {
                Some(super::sanitize_single_line(val))
            };
        }
        "forward_encoding" if val == "fval" => {}
        "forward_all" => cfg.forward_all = parse_bool(val)?,
        "forward_only" => cfg.forward_only = parse_bool(val)?,
        "tmux_enabled" => cfg.tmux_enabled = parse_bool(val)?,
        "tmux_mode" => cfg.tmux_mode = TmuxMode::parse(val)?,
        "tmux_timeout_ms" => cfg.tmux_timeout_ms = val.parse()?,
        "tmux_socket" => {
            cfg.tmux_socket = if val.is_empty() {
                None
            } else {
                Some(val.to_string())
            };
        }
        "tmux_set_unread_option" => cfg.tmux_set_unread_option = parse_bool(val)?,
        "tmux_when_locked" => cfg.tmux_when_locked = parse_bool(val)?,
        other => bail!("unknown global key: {other}"),
    }
    Ok(())
}

fn parse_forward_rule(val: &str) -> Result<ForwardRule> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Ok(ForwardRule::Disabled);
    }
    if let Ok(b) = parse_bool(trimmed) {
        return Ok(if b {
            ForwardRule::UseGlobal
        } else {
            ForwardRule::Disabled
        });
    }
    Ok(ForwardRule::Target(super::sanitize_single_line(trimmed)))
}

fn apply_rule_kv(rule: &mut Rule, key: &str, val: &str) -> Result<()> {
    match key {
        "drop" => rule.drop = Some(parse_bool(val)?),
        "store" => rule.store = Some(parse_bool(val)?),
        "auto_read" => rule.auto_read = Some(parse_bool(val)?),
        "channel" | "topic" => rule.channel = Some(super::sanitize_single_line(val)),
        "timeout_ms" => rule.timeout_ms = Some(val.parse()?),
        "popup" => rule.popup = Some(parse_bool(val)?),
        "tmux_mode" => rule.tmux_mode = Some(TmuxMode::parse(val)?),
        "exec" => rule.exec = Some(val.to_string()),
        "forward" => rule.forward = Some(parse_forward_rule(val)?),
        other => bail!("unknown rule key: {other}"),
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum CmpOp {
    Eq,
    Contains,
    Gte,
}

fn parse_criteria(header: &str) -> Result<Vec<Criterion>> {
    let mut criteria = Vec::new();
    for raw_token in split_criteria_tokens(header) {
        let token = raw_token.trim();
        if token.is_empty() {
            continue;
        }
        let (field, op, val) = if let Some((f, v)) = token.split_once("~=") {
            (f.trim(), CmpOp::Contains, unquote(v.trim()))
        } else if let Some((f, v)) = token.split_once(">=") {
            (f.trim(), CmpOp::Gte, unquote(v.trim()))
        } else if let Some((f, v)) = token.split_once('=') {
            (f.trim(), CmpOp::Eq, unquote(v.trim()))
        } else {
            bail!("expected field=value in criterion: {token}");
        };
        let c = match (field, op) {
            ("app" | "app-name" | "app_name", CmpOp::Eq) => Criterion::AppEq(val),
            ("app" | "app-name" | "app_name", CmpOp::Contains) => Criterion::AppContains(val),
            ("topic" | "channel", CmpOp::Eq) => Criterion::TopicEq(val),
            ("topic" | "channel", CmpOp::Contains) => Criterion::TopicContains(val),
            ("urgency", CmpOp::Eq) => {
                let u = Urgency::parse(&val).context("invalid urgency")?;
                Criterion::UrgencyEq(u)
            }
            ("priority", CmpOp::Eq) => {
                let p = parse_priority(&val).context("invalid priority")?;
                Criterion::PriorityEq(p)
            }
            ("priority", CmpOp::Gte) => {
                let p = parse_priority(&val).context("invalid priority")?;
                Criterion::PriorityGte(p)
            }
            ("tag" | "tags", CmpOp::Eq | CmpOp::Contains) => Criterion::TagContains(val),
            ("category", CmpOp::Eq) => Criterion::CategoryEq(val),
            ("category", CmpOp::Contains) => Criterion::CategoryContains(val),
            ("host", CmpOp::Eq) => Criterion::HostEq(val),
            ("summary" | "title", CmpOp::Eq | CmpOp::Contains) => Criterion::SummaryContains(val),
            ("body" | "message", CmpOp::Eq | CmpOp::Contains) => Criterion::BodyContains(val),
            ("transient", CmpOp::Eq) => Criterion::TransientEq(parse_bool(&val)?),
            _ => bail!("unsupported criterion {token}"),
        };
        criteria.push(c);
    }
    Ok(criteria)
}

fn split_criteria_tokens(header: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut buf = String::new();
    let mut in_quotes = false;
    for ch in header.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                buf.push(ch);
            }
            ' ' | '\t' | ',' if !in_quotes => {
                if !buf.is_empty() {
                    tokens.push(std::mem::take(&mut buf));
                }
            }
            _ => buf.push(ch),
        }
    }
    if !buf.is_empty() {
        tokens.push(buf);
    }
    tokens
}

fn unquote(val: &str) -> String {
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        val[1..val.len() - 1].to_string()
    } else {
        val.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_requires_trusted_paths_and_permissions() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::process::Command;

        // Isolate environment changes from parallel tests.
        if env::var_os("NOTIFY_TEST_NO_HOME").is_some() {
            assert!(Config::load(None).is_err());
            assert!(default_inbox_dir().is_err());
            assert!(expand_home_path("~/file").is_err());
            return;
        }
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env_clear()
            .env("NOTIFY_TEST_NO_HOME", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );

        let dir = env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!("notify-config-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("config");
        fs::write(&path, "max_popups = 2\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(Config::load(Some(&path)).unwrap().max_popups, 2);
        let link = dir.join("link");
        symlink(&path, &link).unwrap();
        assert!(Config::load(Some(&link)).is_err());
        assert!(Config::load(Some(&dir)).is_err());
        for mode in [0o620, 0o602] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert!(Config::load(Some(&path)).is_err());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parses_global_and_rule_sections_and_evaluates_precedence() {
        let raw = r#"
# Comment line
inbox_dir = ~/my-inbox
default_timeout_ms = 7500
popup_position = bottom-right
display_socket = /tmp/disp1.sock
display_socket = /tmp/disp2.sock
term_socket = /tmp/term1.sock
tmux_mode = popup

[transient=true]
store = false
tmux_mode = off

[app="Signal" urgency=critical]
channel = chat/signal
timeout_ms = 0
auto_read = false
exec = echo alerted
"#;
        let cfg = Config::parse(raw).unwrap();
        assert!(cfg.inbox_dir.ends_with("my-inbox"));
        assert_eq!(cfg.default_timeout_ms, 7500);
        assert_eq!(cfg.popup_position, PopupPosition::BottomRight);
        assert_eq!(cfg.display_sockets.len(), 2);
        assert_eq!(cfg.term_sockets.len(), 1);
        assert_eq!(cfg.tmux_mode, TmuxMode::Popup);
        assert_eq!(cfg.rules.len(), 2);

        let osd = IncomingNotification {
            app_name: "osd".into(),
            summary: "Volume 50%".into(),
            transient: true,
            ..Default::default()
        };
        let p_osd = cfg.evaluate(&osd, "hostA");
        assert!(!p_osd.store);
        assert_eq!(p_osd.tmux_mode, TmuxMode::Off);

        let msg = IncomingNotification {
            app_name: "Signal".into(),
            summary: "Urgent ping".into(),
            urgency: Urgency::Critical,
            ..Default::default()
        };
        let p_msg = cfg.evaluate(&msg, "hostA");
        assert!(p_msg.store);
        assert_eq!(p_msg.channel, "chat/signal");
        assert_eq!(p_msg.timeout_ms, 0);
        assert_eq!(p_msg.exec.as_deref(), Some("echo alerted"));
    }

    #[test]
    fn rejects_invalid_config_keys() {
        assert!(Config::parse("unknown_key = 1").is_err());
        assert!(Config::parse("[app=test]\nunknown_rule = 1").is_err());
        assert!(Config::parse("forward_encoding = xml").is_err());
    }

    #[test]
    fn evaluates_ntfy_criteria_and_selective_mesh_forwarding() {
        let raw = r#"
forward_socket = /run/mesh/ssh-mesh.sock
forward_to = ntfy/alerts
forward_encoding = fval
forward_all = false

[topic=disk tag=storage]
topic = infra/disk
forward = true

[priority>=4]
forward = hermes@hub
"#;
        let cfg = Config::parse(raw).unwrap();
        assert!(!cfg.forward_all);

        let normal = IncomingNotification {
            app_name: "chat".into(),
            summary: "Hi".into(),
            ..Default::default()
        };
        let p_normal = cfg.evaluate(&normal, "h");
        assert_eq!(p_normal.forward, None);

        let disk = IncomingNotification {
            app_name: "mon".into(),
            topic: Some("disk".into()),
            tags: vec!["storage".into()],
            summary: "Low disk space".into(),
            ..Default::default()
        };
        let p_disk = cfg.evaluate(&disk, "h");
        assert_eq!(p_disk.channel, "infra/disk");
        assert_eq!(
            p_disk.forward,
            Some(ForwardTarget {
                socket: PathBuf::from("/run/mesh/ssh-mesh.sock"),
                to: Some("ntfy/alerts".into()),
            })
        );

        let urgent = IncomingNotification {
            app_name: "mon".into(),
            summary: "Root full".into(),
            priority: 4,
            urgency: Urgency::Critical,
            ..Default::default()
        };
        let p_urgent = cfg.evaluate(&urgent, "h");
        assert_eq!(
            p_urgent.forward,
            Some(ForwardTarget {
                socket: PathBuf::from("/run/mesh/ssh-mesh.sock"),
                to: Some("hermes@hub".into()),
            })
        );
    }
}
