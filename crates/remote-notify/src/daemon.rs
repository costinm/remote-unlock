//! Main daemon coordinator routing incoming notifications between the Maildir
//! inbox, locked displays, Wayland-only local popups, and active `tmux` clients.

use crate::{
    config::{Config, TmuxMode},
    control::{ControlServer, ForwardJob, ForwardWorker, IncomingRpc},
    dbus::{self, DbusHandle, DbusInbound},
    hostname,
    inbox::Inbox,
    json::{self, JsonValue},
    now_secs,
    remote_display::RemoteDisplays,
    sanitize_single_line, strip_markup,
    tmux::{TmuxCmd, TmuxNotifier},
    wayland_popup::{self, PopupCard, PopupConfig, PopupEvent, WaylandPopupHandle},
    Action, IncomingNotification,
};
use anyhow::{bail, Result};
use lock_common::runtime;
use std::{
    collections::HashMap,
    env, io,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const TOOLS_JSON: &str = include_str!("../schema/tools.json");
const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn install_signals() -> io::Result<()> {
    STOP.store(false, Ordering::Relaxed);
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handle_signal as *const () as usize;
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            if libc::sigaction(sig, &action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// Runtime options passed from the CLI `daemon` subcommand.
pub struct DaemonOptions {
    pub config: Config,
    pub replace: bool,
    pub no_dbus: bool,
    pub no_wayland: bool,
    pub no_tmux: bool,
}

#[derive(Clone, Debug)]
struct LiveMeta {
    actions: Vec<Action>,
    resident: bool,
    stack_tag: Option<String>,
    from_dbus: bool,
}

struct DaemonState {
    cfg: Config,
    host: String,
    inbox: Inbox,
    control: ControlServer,
    dbus: Option<DbusHandle>,
    wayland: Option<WaylandPopupHandle>,
    wayland_connected: bool,
    remote_displays: RemoteDisplays,
    tmux: Option<TmuxNotifier>,
    forward: ForwardWorker,
    tools: JsonValue,
    live: HashMap<u32, LiveMeta>,
    prev_locked_subscribers: usize,
    last_counts: (usize, usize),
    last_inbox_check: Instant,
}

pub fn run(opts: DaemonOptions) -> Result<()> {
    let uid = unsafe { libc::getuid() };
    if uid == 0 || uid != unsafe { libc::geteuid() } {
        bail!("remote-notify daemon must run as an unprivileged user with matching real and effective UIDs");
    }
    install_signals()?;

    let inbox = Inbox::open(opts.config.inbox_dir.clone())?;
    let control = ControlServer::bind()?;

    let (dbus_tx, dbus_rx) = mpsc::channel();
    let dbus = if opts.no_dbus {
        None
    } else if !session_bus_likely_present() {
        eprintln!("remote-notify: session D-Bus unavailable; running socket-only");
        None
    } else {
        Some(dbus::spawn(opts.replace, dbus_tx)?)
    };

    let (popup_tx, popup_rx) = mpsc::channel();
    let wayland = if !opts.no_wayland && opts.config.local_popups {
        Some(wayland_popup::spawn(
            PopupConfig {
                position: opts.config.popup_position,
                width: opts.config.popup_width,
                scale: opts.config.popup_scale,
                max_popups: opts.config.max_popups,
            },
            popup_tx,
        ))
    } else {
        None
    };

    let tmux = if !opts.no_tmux && opts.config.tmux_enabled {
        Some(TmuxNotifier::spawn(
            opts.config.tmux_socket.clone(),
            opts.config.tmux_set_unread_option,
        ))
    } else {
        None
    };

    let remote_displays = RemoteDisplays::from_config(&opts.config);
    let forward = ForwardWorker::spawn();
    let tools = JsonValue::parse(TOOLS_JSON).expect("embedded schema/tools.json is valid");
    let last_counts = inbox.counts().unwrap_or((0, 0));

    let mut state = DaemonState {
        cfg: opts.config,
        host: hostname(),
        inbox,
        control,
        dbus,
        wayland,
        wayland_connected: false,
        remote_displays,
        tmux,
        forward,
        tools,
        live: HashMap::new(),
        prev_locked_subscribers: 0,
        last_counts,
        last_inbox_check: Instant::now(),
    };

    if let Some(tm) = &state.tmux {
        tm.notify(TmuxCmd::UpdateUnread {
            unread: state.last_counts.0,
            last_summary: None,
        });
    }

    while !STOP.load(Ordering::Relaxed) {
        let mut pfd = libc::pollfd {
            fd: state.control.listener_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut pfd, 1, 50) };

        while let Ok(msg) = dbus_rx.try_recv() {
            match msg {
                DbusInbound::Notify { notif, reply } => {
                    let id = state.handle_incoming(notif, true);
                    let _ = reply.send(id);
                }
                DbusInbound::Close(id) => state.close_notification(id, 3),
                DbusInbound::Disconnected(reason) => {
                    eprintln!("remote-notify: D-Bus disconnected: {reason}");
                    state.dbus = None;
                }
            }
        }

        while let Ok(ev) = popup_rx.try_recv() {
            match ev {
                PopupEvent::StatusChanged { connected } => state.wayland_connected = connected,
                PopupEvent::Expired { id } => {
                    if let Some(meta) = state.live.get(&id).cloned() {
                        if !meta.resident {
                            if meta.from_dbus {
                                if let Some(d) = &state.dbus {
                                    d.emit_closed(id, 1);
                                }
                            }
                            state.live.remove(&id);
                        }
                    }
                }
                PopupEvent::Clicked { id, button } => state.handle_popup_click(id, button),
            }
        }

        for rpc in state.control.poll_requests() {
            state.handle_rpc(rpc);
        }

        state.periodic_sync();
    }

    if let Some(mut d) = state.dbus.take() {
        d.shutdown();
    }
    if let Some(mut w) = state.wayland.take() {
        w.shutdown();
    }
    if let Some(t) = state.tmux.take() {
        t.shutdown();
    }
    state.forward.shutdown();
    Ok(())
}

fn session_bus_likely_present() -> bool {
    if env::var("DBUS_SESSION_BUS_ADDRESS")
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    runtime::path()
        .map(|rt| rt.join("bus").exists())
        .unwrap_or(false)
}

impl DaemonState {
    fn handle_incoming(&mut self, mut notif: IncomingNotification, from_dbus: bool) -> u32 {
        if self.cfg.strip_markup {
            notif.summary = strip_markup(&notif.summary);
            notif.body = strip_markup(&notif.body);
        }
        notif.app_name = sanitize_single_line(&notif.app_name);
        notif.summary = sanitize_single_line(&notif.summary);

        let host = notif
            .host
            .as_deref()
            .map(sanitize_single_line)
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| self.host.clone());

        let policy = self.cfg.evaluate(&notif, &host);

        let existing_id = self.resolve_existing_id(&notif);
        let id = existing_id.unwrap_or_else(|| self.inbox.allocate_id());

        if policy.drop {
            return id;
        }

        if policy.store && !self.cfg.forward_only {
            if let Err(err) = self.inbox.deliver(
                id,
                &notif,
                &host,
                &policy.channel,
                policy.auto_read,
                existing_id,
            ) {
                eprintln!("remote-notify: failed writing Maildir inbox: {err:#}");
            }
        }

        if let Some(target) = &policy.forward {
            let params = json::incoming_to_params(&notif, Some(&host), Some(&policy.channel));
            self.forward.enqueue(ForwardJob {
                socket: target.socket.clone(),
                params,
                to: target.to.clone(),
                encoding: target.encoding,
            });
        }

        if let Some(cmd_str) = &policy.exec {
            spawn_exec_hook(cmd_str, id, &notif, &host, &policy.channel);
        }

        self.live.insert(
            id,
            LiveMeta {
                actions: notif.actions.clone(),
                resident: notif.resident,
                stack_tag: notif.stack_tag.clone(),
                from_dbus,
            },
        );

        let (unread, total) = self.inbox.counts().unwrap_or(self.last_counts);
        self.last_counts = (unread, total);
        let ts_secs = now_secs();
        let event_val = json::notification_event_value(
            id,
            &notif,
            &host,
            &policy.channel,
            ts_secs,
            unread,
            total,
        );
        self.control.broadcast_notification(
            "notifications/received",
            Some(&policy.channel),
            &event_val,
        );

        let (disp_count, _) = self.remote_displays.poll(true);
        let locked_active = disp_count > 0 || self.control.locked_subscriber_count() > 0;

        if locked_active {
            if let Some(wl) = &self.wayland {
                wl.clear_all();
            }
            if disp_count > 0 {
                if let Ok(msgs) = self.inbox.list(false) {
                    self.remote_displays.push_inbox(&msgs, unread, total);
                }
            }
        } else if policy.popup && self.cfg.local_popups {
            if let Some(wl) = &self.wayland {
                wl.show(PopupCard {
                    id,
                    app_name: notif.app_name.clone(),
                    summary: notif.summary.clone(),
                    body: notif.body.clone(),
                    urgency: notif.urgency,
                    unread_count: unread,
                    action_label: notif.actions.first().map(|a| a.label.clone()),
                    timeout_ms: policy.timeout_ms,
                    expires_at: None,
                });
            }
        }

        if let Some(tm) = &self.tmux {
            if policy.tmux_mode != TmuxMode::Off && (!locked_active || self.cfg.tmux_when_locked) {
                tm.notify(TmuxCmd::Notify {
                    id: if policy.store && !self.cfg.forward_only {
                        id
                    } else {
                        0
                    },
                    app_name: notif.app_name,
                    summary: notif.summary,
                    body: notif.body,
                    urgency: notif.urgency,
                    unread,
                    mode: policy.tmux_mode,
                    timeout_ms: self.cfg.tmux_timeout_ms,
                });
            } else {
                tm.notify(TmuxCmd::UpdateUnread {
                    unread,
                    last_summary: Some(notif.summary),
                });
            }
        }

        id
    }

    fn resolve_existing_id(&self, notif: &IncomingNotification) -> Option<u32> {
        if notif.replaces_id > 0 {
            if self.live.contains_key(&notif.replaces_id)
                || self
                    .inbox
                    .find_by_id(notif.replaces_id, false)
                    .ok()
                    .flatten()
                    .is_some()
            {
                return Some(notif.replaces_id);
            }
        }
        if let Some(tag) = &notif.stack_tag {
            if let Some((&id, _)) = self
                .live
                .iter()
                .find(|(_, m)| m.stack_tag.as_deref() == Some(tag.as_str()))
            {
                return Some(id);
            }
            if let Ok(Some(msg)) = self.inbox.find_by_stack_tag(tag) {
                return Some(msg.id);
            }
        }
        None
    }

    fn close_notification(&mut self, id: u32, reason: u32) {
        if let Some(wl) = &self.wayland {
            wl.close(id);
        }
        if let Some(meta) = self.live.remove(&id) {
            if meta.from_dbus {
                if let Some(d) = &self.dbus {
                    d.emit_closed(id, reason);
                }
            }
        }
    }

    fn handle_popup_click(&mut self, id: u32, button: u32) {
        match button {
            0x110 => {
                // Left click: invoke first action if any, mark read, dismiss unless resident.
                let meta = self.live.get(&id).cloned();
                if let Some(meta) = &meta {
                    if let Some(action) = meta.actions.first() {
                        if meta.from_dbus {
                            if let Some(d) = &self.dbus {
                                d.emit_action(id, action.key.clone());
                            }
                        }
                    }
                }
                let _ = self.inbox.mark_read(id);
                if !meta.as_ref().is_some_and(|m| m.resident) {
                    self.close_notification(id, 2);
                }
                self.sync_inbox_views();
            }
            0x111 => {
                // Right click: dismiss popup, keep unread in inbox.
                self.close_notification(id, 2);
            }
            0x112 => {
                // Middle click: clear all active popups.
                if let Some(wl) = &self.wayland {
                    wl.clear_all();
                }
                let ids: Vec<u32> = self.live.keys().copied().collect();
                for active_id in ids {
                    if let Some(meta) = self.live.remove(&active_id) {
                        if meta.from_dbus {
                            if let Some(d) = &self.dbus {
                                d.emit_closed(active_id, 2);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_rpc(&mut self, rpc: IncomingRpc) {
        if rpc.method == "notifications/initialized" {
            return;
        }
        let outcome = match rpc.method.as_str() {
            "initialize" => Ok(json::obj(vec![
                (
                    "protocolVersion",
                    JsonValue::Str(MCP_PROTOCOL_VERSION.into()),
                ),
                (
                    "capabilities",
                    json::obj(vec![(
                        "tools",
                        json::obj(vec![("listChanged", JsonValue::Bool(false))]),
                    )]),
                ),
                (
                    "serverInfo",
                    json::obj(vec![
                        ("name", JsonValue::Str("remote-notify".into())),
                        (
                            "version",
                            JsonValue::Str(env!("CARGO_PKG_VERSION").into()),
                        ),
                    ]),
                ),
            ])),
            "tools/list" => Ok(json::obj(vec![("tools", self.tools.clone())])),
            "tools/call" => {
                let Some(tool_name) = rpc.params.get("name").and_then(JsonValue::as_str) else {
                    if let Some(id) = &rpc.id {
                        self.control
                            .reply_error(rpc.client_id, Some(id), -32602, "tools/call requires name");
                    }
                    return;
                };
                let args = rpc
                    .params
                    .get("arguments")
                    .filter(|v| v.as_object().is_some())
                    .cloned()
                    .unwrap_or_else(|| JsonValue::Object(Vec::new()));
                let short = tool_name.strip_prefix("notify.").unwrap_or(tool_name);
                let tool_res = match self.dispatch_notify_method(rpc.client_id, short, &args) {
                    Ok(val) => json::obj(vec![
                        (
                            "content",
                            JsonValue::Array(vec![json::obj(vec![
                                ("type", JsonValue::Str("text".into())),
                                ("text", JsonValue::Str(val.to_json_string())),
                            ])]),
                        ),
                        ("structuredContent", val),
                        ("isError", JsonValue::Bool(false)),
                    ]),
                    Err((_, msg)) => json::obj(vec![
                        (
                            "content",
                            JsonValue::Array(vec![json::obj(vec![
                                ("type", JsonValue::Str("text".into())),
                                ("text", JsonValue::Str(msg)),
                            ])]),
                        ),
                        ("isError", JsonValue::Bool(true)),
                    ]),
                };
                Ok(tool_res)
            }
            method => {
                let short = method.strip_prefix("notify.").unwrap_or(method);
                self.dispatch_notify_method(rpc.client_id, short, &rpc.params)
            }
        };

        if let Some(id) = &rpc.id {
            match outcome {
                Ok(val) => self.control.reply_result(rpc.client_id, id, &val),
                Err((code, msg)) => self
                    .control
                    .reply_error(rpc.client_id, Some(id), code, &msg),
            }
        }
    }

    fn dispatch_notify_method(
        &mut self,
        client_id: u64,
        method: &str,
        params: &JsonValue,
    ) -> std::result::Result<JsonValue, (i32, String)> {
        match method {
            "send" => {
                let notif = json::incoming_from_params(params)
                    .map_err(|e| (-32602, format!("invalid send params: {e}")))?;
                let id = self.handle_incoming(notif, false);
                Ok(json::obj(vec![("id", JsonValue::Int(i64::from(id)))]))
            }
            "list" => {
                let unread_only = params
                    .get("unread_only")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                let include_archived = params
                    .get("include_archived")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                let app_filter = params
                    .get("app")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty());
                let topic_filter = params
                    .get("topic")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty());
                let limit = params
                    .get("limit")
                    .and_then(JsonValue::as_u32)
                    .filter(|&n| n > 0)
                    .map(|n| n as usize);

                let mut msgs = self
                    .inbox
                    .list(include_archived)
                    .map_err(|e| (-32000, e.to_string()))?;
                if unread_only {
                    msgs.retain(|m| !m.read);
                }
                if let Some(topic) = topic_filter {
                    msgs.retain(|m| m.channel.eq_ignore_ascii_case(topic));
                }
                if let Some(app) = app_filter {
                    msgs.retain(|m| m.app_name.eq_ignore_ascii_case(app));
                }
                if let Some(n) = limit {
                    msgs.truncate(n);
                }
                let encoded = msgs.iter().map(json::stored_message_value).collect();
                Ok(json::obj(vec![("messages", JsonValue::Array(encoded))]))
            }
            "read" => {
                let id = params.get("id").and_then(JsonValue::as_u32).unwrap_or(0);
                if id == 0 {
                    self.inbox
                        .mark_all_read(None)
                        .map_err(|e| (-32000, e.to_string()))?;
                } else {
                    let found = self
                        .inbox
                        .mark_read(id)
                        .map_err(|e| (-32000, e.to_string()))?;
                    if !found {
                        return Err((-32000, format!("notification #{id} not found")));
                    }
                }
                self.sync_inbox_views();
                Ok(json::obj(vec![("ok", JsonValue::Bool(true))]))
            }
            "unread" => {
                let id = params
                    .get("id")
                    .and_then(JsonValue::as_u32)
                    .filter(|&v| v > 0)
                    .ok_or_else(|| (-32602, "unread requires positive id".to_string()))?;
                let found = self
                    .inbox
                    .mark_unread(id)
                    .map_err(|e| (-32000, e.to_string()))?;
                if !found {
                    return Err((-32000, format!("notification #{id} not found")));
                }
                self.sync_inbox_views();
                Ok(json::obj(vec![("ok", JsonValue::Bool(true))]))
            }
            "archive" => {
                let id = params
                    .get("id")
                    .and_then(JsonValue::as_u32)
                    .filter(|&v| v > 0)
                    .ok_or_else(|| (-32602, "archive requires positive id".to_string()))?;
                let found = self
                    .inbox
                    .archive(id)
                    .map_err(|e| (-32000, e.to_string()))?;
                self.close_notification(id, 2);
                if !found {
                    return Err((-32000, format!("notification #{id} not found")));
                }
                self.sync_inbox_views();
                Ok(json::obj(vec![("ok", JsonValue::Bool(true))]))
            }
            "delete" => {
                let id = params
                    .get("id")
                    .and_then(JsonValue::as_u32)
                    .filter(|&v| v > 0)
                    .ok_or_else(|| (-32602, "delete requires positive id".to_string()))?;
                let found = self
                    .inbox
                    .delete(id)
                    .map_err(|e| (-32000, e.to_string()))?;
                self.close_notification(id, 2);
                if !found {
                    return Err((-32000, format!("notification #{id} not found")));
                }
                self.sync_inbox_views();
                Ok(json::obj(vec![("ok", JsonValue::Bool(true))]))
            }
            "dismiss" => {
                let id = params.get("id").and_then(JsonValue::as_u32).unwrap_or(0);
                if id == 0 {
                    if let Some(wl) = &self.wayland {
                        wl.clear_all();
                    }
                    let ids: Vec<u32> = self.live.keys().copied().collect();
                    for active_id in ids {
                        self.close_notification(active_id, 2);
                    }
                } else {
                    self.close_notification(id, 2);
                }
                Ok(json::obj(vec![("ok", JsonValue::Bool(true))]))
            }
            "action" => {
                let id = params
                    .get("id")
                    .and_then(JsonValue::as_u32)
                    .filter(|&v| v > 0)
                    .ok_or_else(|| (-32602, "action requires positive id".to_string()))?;
                let key = params
                    .get("key")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (-32602, "action requires key".to_string()))?;
                let meta = self.live.get(&id).cloned();
                let valid = meta
                    .as_ref()
                    .is_some_and(|m| m.actions.iter().any(|a| a.key == key))
                    || self
                        .inbox
                        .find_by_id(id, false)
                        .ok()
                        .flatten()
                        .is_some_and(|m| m.actions.iter().any(|a| a.key == key));
                if !valid {
                    return Err((-32000, "unknown action".to_string()));
                }
                if let Some(d) = &self.dbus {
                    d.emit_action(id, key.to_string());
                }
                let _ = self.inbox.mark_read(id);
                if !meta.as_ref().is_some_and(|m| m.resident) {
                    self.close_notification(id, 2);
                }
                self.sync_inbox_views();
                Ok(json::obj(vec![("ok", JsonValue::Bool(true))]))
            }
            "subscribe" => {
                let locked_display = params
                    .get("locked_display")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                let topics: Vec<String> = params
                    .get("topics")
                    .and_then(JsonValue::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(JsonValue::as_str)
                            .map(sanitize_single_line)
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                self.control
                    .mark_subscribed(client_id, locked_display, topics);
                let (unread, total) = self.inbox.counts().unwrap_or(self.last_counts);
                Ok(json::obj(vec![
                    ("subscribed", JsonValue::Bool(true)),
                    ("locked_display", JsonValue::Bool(locked_display)),
                    ("unread", JsonValue::Int(unread as i64)),
                    ("total", JsonValue::Int(total as i64)),
                ]))
            }
            "status" => {
                let (disp_count, _) = self.remote_displays.poll(false);
                let locked_subs = self.control.locked_subscriber_count();
                let locked_total = disp_count + locked_subs;
                let (unread, total) = self.inbox.counts().unwrap_or(self.last_counts);
                let tmux_active = self.tmux.as_ref().is_some_and(TmuxNotifier::is_active);
                let dbus_active = self.dbus.is_some();
                Ok(json::status_value(
                    unread,
                    total,
                    locked_total,
                    self.wayland_connected,
                    tmux_active,
                    dbus_active,
                ))
            }
            other => Err((-32601, format!("unknown method '{other}'"))),
        }
    }

    fn sync_inbox_views(&mut self) {
        let (unread, total) = self.inbox.counts().unwrap_or(self.last_counts);
        self.last_counts = (unread, total);
        self.control.broadcast_notification(
            "notifications/inbox_updated",
            None,
            &json::inbox_update_value(unread, total),
        );

        let (disp_count, _) = self.remote_displays.poll(false);
        if disp_count > 0 {
            if let Ok(msgs) = self.inbox.list(false) {
                self.remote_displays.push_inbox(&msgs, unread, total);
            }
        }
        if let Some(tm) = &self.tmux {
            tm.notify(TmuxCmd::UpdateUnread {
                unread,
                last_summary: None,
            });
        }
    }

    fn periodic_sync(&mut self) {
        let (disp_count, became_active) = self.remote_displays.poll(false);
        let locked_subs = self.control.locked_subscriber_count();
        let locked_subs_increased = locked_subs > self.prev_locked_subscribers;
        self.prev_locked_subscribers = locked_subs;

        if became_active || locked_subs_increased || self.remote_displays.any_term_needs_redraw() {
            if let Some(wl) = &self.wayland {
                wl.clear_all();
            }
            if disp_count > 0 {
                if let Ok(msgs) = self.inbox.list(false) {
                    let (unread, total) = self.inbox.counts().unwrap_or(self.last_counts);
                    self.last_counts = (unread, total);
                    self.remote_displays.push_inbox(&msgs, unread, total);
                }
            }
        }

        if self.last_inbox_check.elapsed() >= Duration::from_secs(2) {
            self.last_inbox_check = Instant::now();
            if let Ok(counts) = self.inbox.counts() {
                if counts != self.last_counts {
                    self.sync_inbox_views();
                }
            }
        }
    }
}

fn spawn_exec_hook(
    cmd: &str,
    id: u32,
    notif: &IncomingNotification,
    host: &str,
    channel: &str,
) {
    let cmd_owned = cmd.to_string();
    let app = notif.app_name.clone();
    let sum = notif.summary.clone();
    let body = notif.body.clone();
    let urg = notif.urgency.as_str().to_string();
    let cat = notif.category.clone().unwrap_or_default();
    let host_owned = host.to_string();
    let chan_owned = channel.to_string();

    thread::spawn(move || {
        let mut child = match Command::new("sh")
            .arg("-c")
            .arg(&cmd_owned)
            .env("NOTIFY_ID", id.to_string())
            .env("NOTIFY_APP", app)
            .env("NOTIFY_HOST", host_owned)
            .env("NOTIFY_CHANNEL", chan_owned)
            .env("NOTIFY_SUMMARY", sum)
            .env("NOTIFY_BODY", body)
            .env("NOTIFY_URGENCY", urg)
            .env("NOTIFY_CATEGORY", cat)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                eprintln!("remote-notify: hook failed: {e}");
                return;
            }
        };
        let _ = child.wait();
    });
}
