//! CLI entrypoint for `remote-notify`.

use anyhow::{bail, Context, Result};
use remote_notify::{
    config::{default_inbox_dir, Config},
    control, daemon, dbus, format_short_time, hostname,
    inbox::Inbox,
    json::{self, JsonValue},
    now_secs, parse_priority, sanitize_single_line, sanitize_terminal_text,
    tui::{self, TuiOptions, ViewMode},
    Action, IncomingNotification, Urgency,
};
use std::{
    io::{self, Read, Write},
    os::fd::AsRawFd,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

const USAGE: &str = "usage: remote-notify <command> [options]

Commands:
  daemon [OPTIONS]    Run D-Bus notification daemon, Maildir inbox, and router
  send [OPTIONS] SUMMARY [BODY]
                      Send a notification (control socket, D-Bus, or direct Maildir)
  tui [OPTIONS]       Interactive console Mail/Chat inbox TUI
  list [OPTIONS]      List stored inbox messages
  show [--inbox DIR] [--read] <ID>
                      Display one message in full
  read [--inbox DIR] <ID|all>
                      Mark message(s) read
  unread [--inbox DIR] <ID>
                      Mark message unread
  archive [--inbox DIR] <ID>
                      Move message to Maildir archive
  delete [--inbox DIR] <ID>
                      Delete message permanently
  dismiss [ID|all]    Dismiss active Wayland popup(s)
  action <ID> <KEY>   Invoke a notification action key via daemon
  status [--json]     Query running daemon status
  events [--as-locked-display]
                      Stream live JSONL events from notify.sock
  bridge              Bidirectional stdio relay to notify.sock (for ssh -T)

Daemon options:
  --config PATH       Explicit Mako-style config file
  --replace           Take over org.freedesktop.Notifications if another daemon runs
  --no-dbus           Do not connect to session D-Bus
  --no-wayland        Disable Wayland local popup fallback
  --no-tmux           Disable active tmux notifications
  --display-socket P  Additional passive display socket (repeatable)
  --term-socket P     Raw-VT lock-console --term socket (repeatable)

Send options:
  --topic TOPIC       ntfy topic / channel name
  -p, --priority LVL  1..5 or min | low | default | high | urgent
  --tag TAG           Comma-separated or repeatable ntfy tag
  --click URL         Notification click URL
  -a, --app NAME      Application name (default: remote-notify)
  -u, --urgency LVL   low | normal | critical (maps to priority 2 | 3 | 5)
  -c, --category CAT  Freedesktop category (e.g. im.received)
  -t, --timeout MS    Popup timeout in ms (-1 daemon default, 0 sticky)
  -r, --replaces ID   Replace an existing notification ID
  -A, --action K=LBL  Add interactive action button (repeatable)
  -H, --host HOST     Override source host label
  --stack-tag TAG     Coalesce notifications sharing TAG / sequence_id
  --transient         Mark notification transient (skip inbox by default)
  --via-dbus          Send exclusively over session D-Bus
  --direct            Deliver directly to Maildir inbox without daemon

TUI options:
  --inbox DIR         Override Maildir inbox directory
  --view mail|chat    Initial layout (default: mail)
  --unread            Show unread messages only
  --as-locked-display Register TUI as an active locked display subscriber";

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(cmd) = args.next() else {
        println!("{USAGE}");
        return Ok(());
    };
    match cmd.as_str() {
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        "daemon" => cmd_daemon(args.collect()),
        "send" => cmd_send(args.collect()),
        "tui" => cmd_tui(args.collect()),
        "list" => cmd_list(args.collect()),
        "show" => cmd_show(args.collect()),
        "read" => cmd_read(args.collect()),
        "unread" => cmd_unread(args.collect()),
        "archive" => cmd_archive(args.collect()),
        "delete" => cmd_delete(args.collect()),
        "dismiss" => cmd_dismiss(args.collect()),
        "action" => cmd_action(args.collect()),
        "status" => cmd_status(args.collect()),
        "events" => cmd_events(args.collect()),
        "bridge" => cmd_bridge(args.collect()),
        other => bail!("unknown command '{other}'\n\n{USAGE}"),
    }
}

fn cmd_daemon(args: Vec<String>) -> Result<()> {
    let mut config_path: Option<PathBuf> = None;
    let mut replace = false;
    let mut no_dbus = false;
    let mut no_wayland = false;
    let mut no_tmux = false;
    let mut extra_displays: Vec<PathBuf> = Vec::new();
    let mut extra_terms: Vec<PathBuf> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                config_path = Some(PathBuf::from(args.get(i).context("missing --config path")?));
            }
            "--replace" => replace = true,
            "--no-dbus" => no_dbus = true,
            "--no-wayland" => no_wayland = true,
            "--no-tmux" => no_tmux = true,
            "--display-socket" => {
                i += 1;
                extra_displays.push(PathBuf::from(
                    args.get(i).context("missing --display-socket path")?,
                ));
            }
            "--term-socket" => {
                i += 1;
                extra_terms.push(PathBuf::from(
                    args.get(i).context("missing --term-socket path")?,
                ));
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => bail!("unknown daemon option '{other}'"),
        }
        i += 1;
    }

    let mut config = Config::load(config_path.as_deref())?;
    config.display_sockets.extend(extra_displays);
    config.term_sockets.extend(extra_terms);

    daemon::run(daemon::DaemonOptions {
        config,
        replace,
        no_dbus,
        no_wayland,
        no_tmux,
    })
}

fn cmd_send(args: Vec<String>) -> Result<()> {
    let mut notif = IncomingNotification {
        app_name: "remote-notify".to_string(),
        ..Default::default()
    };
    let mut via_dbus = false;
    let mut direct = false;
    let mut inbox_dir: Option<PathBuf> = None;
    let mut positional = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-a" | "--app" => {
                i += 1;
                notif.app_name = args.get(i).context("missing --app value")?.clone();
            }
            "--topic" => {
                i += 1;
                notif.topic = Some(args.get(i).context("missing --topic value")?.clone());
            }
            "-p" | "--priority" => {
                i += 1;
                let val = args.get(i).context("missing --priority value")?;
                let p = parse_priority(val).context("invalid priority (use 1..5 or min|low|default|high|urgent)")?;
                notif.priority = p;
                notif.urgency = Urgency::from_priority(p);
            }
            "--tag" => {
                i += 1;
                let raw = args.get(i).context("missing --tag value")?;
                for part in raw.split(',') {
                    let clean = sanitize_single_line(part.trim());
                    if !clean.is_empty() {
                        notif.tags.push(clean);
                    }
                }
            }
            "--click" => {
                i += 1;
                notif.click = Some(args.get(i).context("missing --click value")?.clone());
            }
            "-u" | "--urgency" => {
                i += 1;
                let val = args.get(i).context("missing --urgency value")?;
                notif.urgency = Urgency::parse(val).context("invalid urgency")?;
                notif.priority = notif.urgency.to_priority();
            }
            "-c" | "--category" => {
                i += 1;
                notif.category = Some(args.get(i).context("missing --category value")?.clone());
            }
            "-t" | "--timeout" => {
                i += 1;
                notif.expire_timeout = args
                    .get(i)
                    .context("missing --timeout value")?
                    .parse()
                    .context("invalid timeout ms")?;
            }
            "-r" | "--replaces" => {
                i += 1;
                notif.replaces_id = args
                    .get(i)
                    .context("missing --replaces id")?
                    .parse()
                    .context("invalid replaces id")?;
            }
            "-A" | "--action" => {
                i += 1;
                let raw = args.get(i).context("missing --action KEY=LABEL")?;
                let (k, l) = raw
                    .split_once('=')
                    .context("action must have KEY=LABEL format")?;
                notif.actions.push(Action::simple(k, l));
            }
            "-H" | "--host" => {
                i += 1;
                notif.host = Some(args.get(i).context("missing --host value")?.clone());
            }
            "--stack-tag" => {
                i += 1;
                notif.stack_tag = Some(args.get(i).context("missing --stack-tag value")?.clone());
            }
            "--transient" => notif.transient = true,
            "--via-dbus" => via_dbus = true,
            "--direct" => direct = true,
            "--inbox" => {
                i += 1;
                inbox_dir = Some(PathBuf::from(args.get(i).context("missing --inbox dir")?));
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "--" => {
                positional.extend(args[i + 1..].iter().cloned());
                break;
            }
            s if s.starts_with('-') => bail!("unknown send option '{s}'"),
            other => positional.push(other.to_string()),
        }
        i += 1;
    }

    if positional.is_empty() {
        bail!("send requires SUMMARY [BODY]");
    }
    notif.summary = positional[0].clone();
    if positional.len() > 1 {
        notif.body = positional[1..].join(" ");
    }

    let id = if via_dbus {
        dbus::send_via_dbus(&notif)?
    } else if direct {
        let dir = inbox_dir.unwrap_or_else(default_inbox_dir);
        let inbox = Inbox::open(dir)?;
        let host = notif.host.clone().unwrap_or_else(hostname);
        let app = if notif.app_name.is_empty() {
            "remote-notify"
        } else {
            &notif.app_name
        };
        let channel = notif
            .topic
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{host}/{app}"));
        let existing_id = if notif.replaces_id > 0 {
            inbox
                .find_by_id(notif.replaces_id, false)?
                .map(|m| m.id)
        } else if let Some(tag) = &notif.stack_tag {
            inbox.find_by_stack_tag(tag)?.map(|m| m.id)
        } else {
            None
        };
        let id = existing_id.unwrap_or_else(|| inbox.allocate_id());
        inbox.deliver(id, &notif, &host, &channel, false, existing_id)?;
        id
    } else {
        match control::send_notification(None, &notif, None) {
            Ok(id) => id,
            Err(_) => dbus::send_via_dbus(&notif)
                .context("neither notify.sock nor session D-Bus notification daemon is reachable")?,
        }
    };
    println!("{id}");
    Ok(())
}

fn cmd_tui(args: Vec<String>) -> Result<()> {
    let mut inbox_dir: Option<PathBuf> = None;
    let mut view = ViewMode::Mail;
    let mut unread_only = false;
    let mut as_locked_display = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--inbox" => {
                i += 1;
                inbox_dir = Some(PathBuf::from(args.get(i).context("missing --inbox dir")?));
            }
            "--view" => {
                i += 1;
                match args.get(i).context("missing --view value")?.as_str() {
                    "mail" => view = ViewMode::Mail,
                    "chat" => view = ViewMode::Chat,
                    other => bail!("invalid --view '{other}' (expected mail or chat)"),
                }
            }
            "--unread" => unread_only = true,
            "--as-locked-display" => as_locked_display = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => bail!("unknown tui option '{other}'"),
        }
        i += 1;
    }

    tui::run(TuiOptions {
        inbox_dir: inbox_dir.unwrap_or_else(default_inbox_dir),
        initial_view: view,
        unread_only,
        as_locked_display,
    })
}

fn cmd_list(args: Vec<String>) -> Result<()> {
    let mut inbox_dir: Option<PathBuf> = None;
    let mut unread_only = false;
    let mut include_archived = false;
    let mut topic_filter: Option<String> = None;
    let mut app_filter: Option<String> = None;
    let mut limit: Option<usize> = None;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--inbox" => {
                i += 1;
                inbox_dir = Some(PathBuf::from(args.get(i).context("missing --inbox dir")?));
            }
            "--unread" => unread_only = true,
            "--archived" => include_archived = true,
            "--json" => json_out = true,
            "--topic" => {
                i += 1;
                topic_filter = Some(args.get(i).context("missing --topic value")?.clone());
            }
            "--app" => {
                i += 1;
                app_filter = Some(args.get(i).context("missing --app value")?.clone());
            }
            "--limit" => {
                i += 1;
                limit = Some(args.get(i).context("missing --limit value")?.parse()?);
            }
            other => bail!("unknown list option '{other}'"),
        }
        i += 1;
    }

    let inbox = Inbox::open(inbox_dir.unwrap_or_else(default_inbox_dir))?;
    let mut msgs = inbox.list(include_archived)?;
    if unread_only {
        msgs.retain(|m| !m.read);
    }
    if let Some(topic) = &topic_filter {
        msgs.retain(|m| m.channel.eq_ignore_ascii_case(topic));
    }
    if let Some(app) = &app_filter {
        msgs.retain(|m| m.app_name.eq_ignore_ascii_case(app));
    }
    if let Some(n) = limit {
        msgs.truncate(n);
    }

    let now = now_secs();
    for msg in msgs {
        if json_out {
            println!("{}", json::stored_message_json(&msg));
            continue;
        }
        let state = if msg.archived {
            "A"
        } else if msg.read {
            " "
        } else {
            "*"
        };
        let ts = format_short_time(msg.timestamp_secs, now);
        println!(
            "{state} #{:<4} [{}] {:<11} {:<20} {}",
            msg.id,
            msg.urgency.tag(),
            ts,
            sanitize_single_line(&msg.channel),
            sanitize_single_line(&msg.summary)
        );
    }
    Ok(())
}

fn cmd_show(args: Vec<String>) -> Result<()> {
    let mut inbox_dir: Option<PathBuf> = None;
    let mut mark_read = false;
    let mut id: Option<u32> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--inbox" => {
                i += 1;
                inbox_dir = Some(PathBuf::from(args.get(i).context("missing --inbox dir")?));
            }
            "--read" => mark_read = true,
            other if !other.starts_with('-') && id.is_none() => {
                id = Some(other.parse().context("invalid notification ID")?);
            }
            other => bail!("unexpected show argument '{other}'"),
        }
        i += 1;
    }

    let id = id.context("show requires <ID>")?;
    let dir = inbox_dir.unwrap_or_else(default_inbox_dir);
    let inbox = Inbox::open(dir)?;
    let msg = inbox
        .find_by_id(id, true)?
        .with_context(|| format!("notification #{id} not found"))?;
    println!("ID:       #{}", msg.id);
    println!("Priority: {} ({})", msg.priority, msg.urgency.as_str());
    println!("Topic:    {}", sanitize_single_line(&msg.channel));
    println!("Host:     {}", sanitize_single_line(&msg.host));
    println!("App:      {}", sanitize_single_line(&msg.app_name));
    println!("Title:    {}", sanitize_single_line(&msg.summary));
    if !msg.tags.is_empty() {
        let tags: Vec<String> = msg.tags.iter().map(|t| sanitize_single_line(t)).collect();
        println!("Tags:     {}", tags.join(", "));
    }
    if let Some(click) = &msg.click {
        println!("Click:    {}", sanitize_single_line(click));
    }
    if !msg.actions.is_empty() {
        let acts: Vec<String> = msg
            .actions
            .iter()
            .map(|a| format!("{}={}", a.key, a.label))
            .collect();
        println!("Actions:  {}", acts.join(", "));
    }
    if !msg.body.is_empty() {
        println!();
        println!("{}", sanitize_terminal_text(&msg.body));
    }

    if mark_read && !msg.read && !msg.archived {
        if control::call(
            None,
            "notify.read",
            &json::obj(vec![("id", JsonValue::Int(i64::from(id)))]),
        )
        .is_err()
        {
            let _ = inbox.mark_read(id);
        }
    }
    Ok(())
}

fn parse_inbox_and_target(args: Vec<String>, name: &str) -> Result<(Option<PathBuf>, String)> {
    let mut inbox_dir = None;
    let mut target = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--inbox" => {
                i += 1;
                inbox_dir = Some(PathBuf::from(args.get(i).context("missing --inbox dir")?));
            }
            other if !other.starts_with('-') && target.is_none() => {
                target = Some(other.to_string());
            }
            other => bail!("unexpected {name} argument '{other}'"),
        }
        i += 1;
    }
    Ok((inbox_dir, target.with_context(|| format!("{name} requires <ID>"))?))
}

fn cmd_read(args: Vec<String>) -> Result<()> {
    let (inbox_dir, target) = parse_inbox_and_target(args, "read")?;
    let rpc_id = if target == "all" {
        0u32
    } else {
        target.parse().context("invalid notification ID")?
    };
    if inbox_dir.is_none()
        && control::call(
            None,
            "notify.read",
            &json::obj(vec![("id", JsonValue::Int(i64::from(rpc_id)))]),
        )
        .is_ok()
    {
        return Ok(());
    }
    let inbox = Inbox::open(inbox_dir.unwrap_or_else(default_inbox_dir))?;
    if target == "all" {
        inbox.mark_all_read(None)?;
    } else {
        let id: u32 = rpc_id;
        if !inbox.mark_read(id)? {
            bail!("notification #{id} not found");
        }
    }
    Ok(())
}

fn cmd_unread(args: Vec<String>) -> Result<()> {
    let (inbox_dir, target) = parse_inbox_and_target(args, "unread")?;
    let id: u32 = target.parse().context("invalid notification ID")?;
    if inbox_dir.is_none()
        && control::call(
            None,
            "notify.unread",
            &json::obj(vec![("id", JsonValue::Int(i64::from(id)))]),
        )
        .is_ok()
    {
        return Ok(());
    }
    let inbox = Inbox::open(inbox_dir.unwrap_or_else(default_inbox_dir))?;
    if !inbox.mark_unread(id)? {
        bail!("notification #{id} not found");
    }
    Ok(())
}

fn cmd_archive(args: Vec<String>) -> Result<()> {
    let (inbox_dir, target) = parse_inbox_and_target(args, "archive")?;
    let id: u32 = target.parse().context("invalid notification ID")?;
    if inbox_dir.is_none()
        && control::call(
            None,
            "notify.archive",
            &json::obj(vec![("id", JsonValue::Int(i64::from(id)))]),
        )
        .is_ok()
    {
        return Ok(());
    }
    let inbox = Inbox::open(inbox_dir.unwrap_or_else(default_inbox_dir))?;
    if !inbox.archive(id)? {
        bail!("notification #{id} not found");
    }
    Ok(())
}

fn cmd_delete(args: Vec<String>) -> Result<()> {
    let (inbox_dir, target) = parse_inbox_and_target(args, "delete")?;
    let id: u32 = target.parse().context("invalid notification ID")?;
    if inbox_dir.is_none()
        && control::call(
            None,
            "notify.delete",
            &json::obj(vec![("id", JsonValue::Int(i64::from(id)))]),
        )
        .is_ok()
    {
        return Ok(());
    }
    let inbox = Inbox::open(inbox_dir.unwrap_or_else(default_inbox_dir))?;
    if !inbox.delete(id)? {
        bail!("notification #{id} not found");
    }
    Ok(())
}

fn cmd_dismiss(args: Vec<String>) -> Result<()> {
    let id: u32 = match args.as_slice() {
        [] => 0,
        [one] if one == "all" => 0,
        [one] => one.parse().context("invalid notification ID")?,
        _ => bail!("usage: remote-notify dismiss [ID|all]"),
    };
    control::call(
        None,
        "notify.dismiss",
        &json::obj(vec![("id", JsonValue::Int(i64::from(id)))]),
    )?;
    Ok(())
}

fn cmd_action(args: Vec<String>) -> Result<()> {
    if args.len() != 2 {
        bail!("usage: remote-notify action <ID> <KEY>");
    }
    let id: u32 = args[0].parse().context("invalid notification ID")?;
    control::call(
        None,
        "notify.action",
        &json::obj(vec![
            ("id", JsonValue::Int(i64::from(id))),
            ("key", JsonValue::Str(args[1].clone())),
        ]),
    )?;
    Ok(())
}

static EVENTS_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop_events(_: libc::c_int) {
    EVENTS_STOP.store(true, Ordering::Relaxed);
}

fn cmd_status(args: Vec<String>) -> Result<()> {
    let mut json_out = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json_out = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => bail!("unknown status option '{other}'"),
        }
    }
    let status = control::call(None, "notify.status", &json::obj(vec![]))?;
    if json_out {
        println!("{}", status.to_json_string());
    } else {
        let unread = status.get("unread").and_then(JsonValue::as_u64).unwrap_or(0);
        let total = status.get("total").and_then(JsonValue::as_u64).unwrap_or(0);
        let locked = status
            .get("locked_displays")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let wayland = status
            .get("wayland")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let tmux = status
            .get("tmux")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let dbus = status
            .get("dbus")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        println!(
            "unread={unread}\ttotal={total}\tlocked_displays={locked}\twayland={wayland}\ttmux={tmux}\tdbus={dbus}"
        );
    }
    Ok(())
}

fn cmd_events(args: Vec<String>) -> Result<()> {
    let mut as_locked = false;
    let mut topics = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--as-locked-display" => as_locked = true,
            "--topic" => {
                i += 1;
                let t = args.get(i).context("missing --topic value")?;
                topics.push(sanitize_single_line(t));
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => bail!("unknown events option '{other}'"),
        }
        i += 1;
    }
    EVENTS_STOP.store(false, Ordering::Relaxed);
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = stop_events as *const () as usize;
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaction(sig, &action, std::ptr::null_mut());
        }
    }

    let mut stream = control::subscribe_topics(None, as_locked, &topics)?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut stdout = io::stdout();

    while !EVENTS_STOP.load(Ordering::Relaxed) {
        let mut pfd = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 250) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if rc == 0 {
            continue;
        }
        let mut eof = false;
        loop {
            match stream.read(&mut tmp) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            stdout.write_all(&line)?;
            stdout.flush()?;
        }
        if eof {
            return Ok(());
        }
    }
    Ok(())
}

fn cmd_bridge(args: Vec<String>) -> Result<()> {
    if !args.is_empty() {
        bail!("bridge takes no arguments");
    }
    control::bridge_stdio(None)
}
