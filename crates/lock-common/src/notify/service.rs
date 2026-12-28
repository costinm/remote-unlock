//! Embedded service routing incoming notifications between the Maildir
//! inbox, locked displays, Wayland-only local popups, and active `tmux` clients.

use super::{
    config::{Config, TmuxMode},
    control::{ControlServer, ForwardJob, ForwardWorker},
    hostname,
    inbox::Inbox,
    popup::{PopupCard, PopupConfig, PopupEvent, PopupHandle, Renderer},
    remote_display::RemoteDisplays,
    sanitize_single_line, strip_markup,
    tmux::{TmuxCmd, TmuxNotifier},
    wire::{self, Message, Reply, Status},
    Action, IncomingNotification,
};
use anyhow::{bail, Result};
use std::{
    collections::HashMap,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Default, PartialEq, Eq)]
pub struct BarNotifications {
    pub unseen: usize,
    pub summary: Option<Arc<Preview>>,
    pub recent: Arc<[BarMessage]>,
}

#[derive(Clone)]
pub struct BarMessage {
    pub id: u32,
    pub preview: Arc<Preview>,
    new_path: Option<PathBuf>,
}

impl PartialEq for BarMessage {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.new_path == other.new_path
            && (Arc::ptr_eq(&self.preview, &other.preview)
                || (self.preview.menu.is_empty() && self.preview == other.preview))
    }
}
impl Eq for BarMessage {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub title: String,
    pub body: String,
    pub icon: String,
    pub menu: Vec<Action>,
}

impl Preview {
    pub fn new(app: &str, summary: &str, body: &str) -> Self {
        let clean = |s: &str, n| {
            sanitize_single_line(s)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(n)
                .collect::<String>()
        };
        let app = clean(app, 48);
        let summary = clean(summary, 200);
        let title = if app.is_empty() || app == summary {
            summary
        } else if summary.is_empty() {
            app
        } else {
            format!("{app} · {summary}")
        };
        Self {
            title,
            body: clean(body, 640),
            icon: String::new(),
            menu: Vec::new(),
        }
    }

    pub fn from_notification(n: &IncomingNotification) -> Self {
        let mut p = Self::new(&n.app_name, &n.summary, &n.body);
        if n.app_icon.len() <= 80 {
            p.icon = n.app_icon.clone();
        }
        for action in n.actions.iter().take(wire::MAX_MENU) {
            if action.key.is_empty() || action.key.len() > 128 {
                continue;
            }
            let mut action = action.clone();
            action.label = sanitize_single_line(&action.label)
                .chars()
                .take(128)
                .collect();
            if action.label.trim().is_empty() {
                action.label = "Open".into();
            }
            p.menu.push(action);
        }
        p
    }
}

#[derive(Default)]
struct BarState {
    locked: bool,
    unseen: usize,
    summary: Option<(u32, Arc<Preview>, Instant)>,
    recent: Arc<[BarMessage]>,
    inbox_rows: Vec<BarMessage>,
    private_rows: Vec<BarMessage>,
    displayed: Vec<PathBuf>,
    selection: Option<(u32, Arc<Preview>, String)>,
}

impl BarState {
    fn refresh_rows(&mut self) {
        self.recent = self
            .private_rows
            .iter()
            .chain(&self.inbox_rows)
            .take(8)
            .cloned()
            .collect();
    }

    fn private_preview(&mut self, id: u32, preview: Option<Arc<Preview>>) {
        self.private_rows.retain(|row| row.id != id);
        if let Some(preview) = preview {
            self.private_rows.insert(
                0,
                BarMessage {
                    id,
                    preview,
                    new_path: None,
                },
            );
            self.private_rows.truncate(4);
        }
        self.refresh_rows();
    }

    fn access(state: &Mutex<Self>) -> std::sync::MutexGuard<'_, Self> {
        state.lock().unwrap_or_else(|poison| {
            let mut guard = poison.into_inner();
            *guard = Self {
                locked: true,
                ..Default::default()
            };
            state.clear_poison();
            guard
        })
    }
    fn update_inbox(state: &Mutex<Self>, inbox: &Inbox, live: &HashMap<u32, LiveMeta>) {
        let Ok(messages) = inbox.list(false) else {
            return;
        };
        let new = inbox.root().join("new");
        let is_new = |m: &super::StoredMessage| m.path.parent() == Some(&new);
        let unseen = messages.iter().filter(|m| is_new(m)).count();
        let recent = messages
            .iter()
            .filter(|m| is_new(m))
            .chain(messages.iter().filter(|m| !is_new(m)))
            .take(8)
            .map(|message| BarMessage {
                id: message.id,
                preview: live
                    .get(&message.id)
                    .map(|m| m.preview.clone())
                    .unwrap_or_else(|| {
                        Arc::new(Preview::new(
                            &message.app_name,
                            &message.summary,
                            &message.body,
                        ))
                    }),
                new_path: is_new(message).then(|| message.path.clone()),
            })
            .collect();
        let mut state = Self::access(state);
        state.unseen = unseen;
        state.inbox_rows = recent;
        state.refresh_rows();
    }
}

/// Notification service owned by the desktop bar.
pub struct BarService {
    private: mpsc::SyncSender<PrivateRequest>,
    state: Arc<Mutex<BarState>>,
    stop: Arc<AtomicBool>,
    worker: thread::Thread,
    done: mpsc::Receiver<()>,
}

/// The optional session adapter owns its connection until the sink is dropped.
pub enum SessionRequest {
    Notify(Box<IncomingNotification>, Box<dyn FnOnce(u32) + Send>),
    Close(u32),
}
pub type SessionSink = Box<dyn Fn(NotificationSignal) + Send>;
pub type StartSession = fn(mpsc::SyncSender<SessionRequest>) -> Result<Option<SessionSink>>;

/// Private buses use independent sender names and notification IDs. The
/// broker supplies the return channel; no message can choose another bus.
pub enum NotificationSignal {
    Action(u32, String),
    Closed(u32, u32),
}

pub type PrivateSink = dyn Fn(&str, NotificationSignal) + Send + Sync;

#[derive(Clone)]
pub struct PrivateOrigin {
    pub sender: String,
    pub id: u32,
    pub sink: std::sync::Weak<PrivateSink>,
}

impl PrivateOrigin {
    fn matches(&self, other: &Self) -> bool {
        self.id == other.id && self.sender == other.sender && self.sink.ptr_eq(&other.sink)
    }
}

#[test]
fn replacement_and_close_require_same_bus_sender_and_id() {
    let first: Arc<PrivateSink> = Arc::new(|_, _| {});
    let second: Arc<PrivateSink> = Arc::new(|_, _| {});
    let origin = |sink, sender: &str, id| PrivateOrigin {
        sender: sender.into(),
        id,
        sink: Arc::downgrade(sink),
    };
    let note = origin(&first, ":1.1", 1);
    assert!(note.matches(&origin(&first, ":1.1", 1)));
    assert!(!note.matches(&origin(&second, ":1.1", 1)));
    assert!(!note.matches(&origin(&first, ":1.2", 1)));
    assert!(!note.matches(&origin(&first, ":1.1", 2)));
}

#[test]
fn private_quota_spans_senders_but_preserves_desktop_actions() {
    let bus: Arc<PrivateSink> = Arc::new(|_, _| {});
    let now = Instant::now();
    let origin = |id| PrivateOrigin {
        sender: format!(":1.{id}"),
        id,
        sink: Arc::downgrade(&bus),
    };
    let live = (0..=16)
        .map(|id| {
            (
                id,
                LiveMeta {
                    updated: now + Duration::from_secs(id.into()),
                    preview: Arc::new(Preview::new("", "", "")),
                    client: None,
                    resident: true,
                    stack_tag: None,
                    private: (id != 0).then(|| origin(id)),
                },
            )
        })
        .collect();
    assert_eq!(eviction(&live, Some(&origin(17))), Some(1));
    assert_eq!(eviction(&live, None), None);
}

pub enum PrivateRequest {
    Notify(PrivateOrigin, Box<IncomingNotification>),
    Close(PrivateOrigin),
}

impl BarService {
    pub fn private_sender(&self) -> mpsc::SyncSender<PrivateRequest> {
        self.private.clone()
    }
    pub fn select(&self, id: u32, preview: Arc<Preview>, key: String) {
        let mut state = BarState::access(&self.state);
        if !state.locked {
            state.selection = Some((id, preview, key));
        }
    }
    pub fn start(locked: bool, renderer: Renderer, session: StartSession) -> Result<Self> {
        let state = Arc::new(Mutex::new(BarState {
            locked,
            ..Default::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_state = Arc::clone(&state);
        let worker_stop = Arc::clone(&stop);
        let config = Config::load(None)?;
        let (finished, done) = mpsc::channel();
        let (private, requests) = mpsc::sync_channel(64);
        let worker = thread::Builder::new()
            .name("bar-notifications".into())
            .spawn(move || {
                crate::worker::supervise(
                    "notifications",
                    || {
                        run_service(
                            config.clone(),
                            renderer,
                            &worker_stop,
                            worker_state.clone(),
                            &requests,
                            session,
                        )
                    },
                    |delay| {
                        {
                            let mut state = BarState::access(&worker_state);
                            *state = BarState {
                                locked: state.locked,
                                ..Default::default()
                            };
                        }
                        thread::park_timeout(delay);
                        !worker_stop.load(Ordering::Relaxed)
                    },
                );
                let _ = finished.send(());
            })?;
        Ok(Self {
            private,
            state,
            stop,
            worker: worker.thread().clone(),
            done,
        })
    }

    pub fn snapshot(&self, locked: bool) -> BarNotifications {
        let mut state = BarState::access(&self.state);
        state.locked = locked;
        if locked
            || state
                .summary
                .as_ref()
                .is_some_and(|(_, _, until)| Instant::now() >= *until)
        {
            state.summary = None;
        }
        BarNotifications {
            unseen: if locked { 0 } else { state.unseen },
            summary: state.summary.as_ref().map(|(_, text, _)| text.clone()),
            recent: if locked {
                Arc::default()
            } else {
                state.recent.clone()
            },
        }
    }

    /// Acknowledge only rows actually drawn in the unlocked inbox menu.
    pub fn shown(&self, rows: &[BarMessage]) {
        let mut state = BarState::access(&self.state);
        if !state.locked {
            state
                .displayed
                .extend(rows.iter().filter_map(|row| row.new_path.clone()));
        }
    }
}

impl Drop for BarService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.unpark();
        // Allow normal socket cleanup, but never wait indefinitely for a
        // stalled session bus handshake or a downstream notification sink.
        let _ = self.done.recv_timeout(Duration::from_secs(1));
    }
}

#[derive(Clone)]
struct LiveMeta {
    updated: Instant,
    preview: Arc<Preview>,
    client: Option<u64>,
    resident: bool,
    stack_tag: Option<String>,
    private: Option<PrivateOrigin>,
}

// A private bus cannot displace the desktop's actions. Apply the smaller
// per-bus quota before the aggregate private limit.
fn eviction(live: &HashMap<u32, LiveMeta>, origin: Option<&PrivateOrigin>) -> Option<u32> {
    let oldest = |limit, group: &dyn Fn(&LiveMeta) -> bool| {
        let entries = live.iter().filter(|(_, m)| group(m));
        if entries.clone().count() < limit {
            return None;
        }
        entries.min_by_key(|(_, m)| m.updated).map(|(&id, _)| id)
    };
    match origin {
        Some(p) => oldest(16, &|m| {
            m.private
                .as_ref()
                .is_some_and(|other| p.sink.ptr_eq(&other.sink))
        })
        .or_else(|| oldest(128, &|m| m.private.is_some())),
        None => oldest(256, &|m| m.private.is_none()),
    }
}

struct ServiceState {
    cfg: Config,
    host: String,
    inbox: Inbox,
    control: ControlServer,
    dbus: Option<SessionSink>,
    wayland: Option<PopupHandle>,
    wayland_connected: bool,
    remote_displays: RemoteDisplays,
    tmux: Option<TmuxNotifier>,
    forward: ForwardWorker,
    live: HashMap<u32, LiveMeta>,
    prev_locked_subscribers: usize,
    last_counts: (usize, usize),
    last_inbox_check: Instant,
    bar: Arc<Mutex<BarState>>,
    bar_was_locked: bool,
}

fn run_service(
    config: Config,
    renderer: Renderer,
    stop: &AtomicBool,
    bar: Arc<Mutex<BarState>>,
    requests: &mpsc::Receiver<PrivateRequest>,
    session: StartSession,
) -> Result<()> {
    let uid = unsafe { libc::getuid() };
    if uid == 0 || uid != unsafe { libc::geteuid() } {
        bail!("notification service must run as an unprivileged user with matching real and effective UIDs");
    }
    let inbox = Inbox::open(config.inbox_dir.clone())?;
    let control = ControlServer::bind()?;

    let (dbus_tx, dbus_rx) = mpsc::sync_channel(64);
    let dbus = session(dbus_tx).unwrap_or_else(|err| {
        crate::log_error!("notifications: D-Bus unavailable: {err:#}; using notify.sock");
        None
    });

    let (popup_tx, popup_rx) = mpsc::channel();
    let wayland = config.local_popups.then(|| {
        PopupHandle::spawn(
            renderer,
            PopupConfig {
                position: config.popup_position,
                width: config.popup_width,
                scale: config.popup_scale,
                max_popups: config.max_popups,
            },
            popup_tx,
        )
    });

    let tmux = if config.tmux_enabled {
        Some(TmuxNotifier::spawn(
            config.tmux_socket.clone(),
            config.tmux_set_unread_option,
        ))
    } else {
        None
    };

    let remote_displays = RemoteDisplays::from_config(&config);
    let forward = ForwardWorker::spawn();
    let last_counts = inbox.counts().unwrap_or((0, 0));
    BarState::update_inbox(&bar, &inbox, &HashMap::new());

    let mut state = ServiceState {
        cfg: config,
        host: hostname(),
        inbox,
        control,
        dbus,
        wayland,
        wayland_connected: false,
        remote_displays,
        tmux,
        forward,
        live: HashMap::new(),
        prev_locked_subscribers: 0,
        last_counts,
        last_inbox_check: Instant::now(),
        bar,
        bar_was_locked: false,
    };

    if let Some(tm) = &state.tmux {
        tm.notify(TmuxCmd::UpdateUnread {
            unread: state.last_counts.0,
            last_summary: None,
        });
    }

    while !stop.load(Ordering::Relaxed) {
        let mut pfd = libc::pollfd {
            fd: state.control.listener_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut pfd, 1, 50) };

        for request in requests.try_iter().take(64) {
            state.handle_private(request);
        }
        for _ in 0..64 {
            let msg = match dbus_rx.try_recv() {
                Ok(msg) => msg,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if state.dbus.take().is_some() {
                        crate::log_error!("notifications: D-Bus disconnected; using notify.sock");
                    }
                    break;
                }
            };
            match msg {
                SessionRequest::Notify(notif, reply) => {
                    reply(state.handle_incoming(*notif, None, None));
                }
                SessionRequest::Close(id) => {
                    if state.live.get(&id).is_some_and(|m| m.private.is_none()) {
                        state.close_notification(id, 3);
                    }
                }
            }
        }

        while let Ok(ev) = popup_rx.try_recv() {
            match ev {
                PopupEvent::StatusChanged { connected } => state.wayland_connected = connected,
                PopupEvent::Expired { id } => {
                    if let Some(meta) = state.live.get(&id).cloned() {
                        if !meta.resident {
                            state.close_notification(id, 1);
                        }
                    }
                }
                PopupEvent::Clicked { id, button } => state.handle_popup_click(id, button),
            }
        }

        for (client, message) in state.control.poll_requests() {
            state.handle_message(client, message);
        }
        let selection = BarState::access(&state.bar).selection.take();
        if let Some((id, preview, key)) = selection {
            if state
                .live
                .get(&id)
                .is_some_and(|m| Arc::ptr_eq(&m.preview, &preview))
            {
                state.handle_message(0, Message::Action(id, key));
            }
        }
        state.periodic_sync();
    }

    drop(dbus_rx);
    drop(state.dbus.take());
    if let Some(mut w) = state.wayland.take() {
        w.shutdown();
    }
    if let Some(t) = state.tmux.take() {
        t.shutdown();
    }
    drop(state.forward);
    Ok(())
}

impl ServiceState {
    fn handle_private(&mut self, request: PrivateRequest) {
        let (origin, notif) = match request {
            PrivateRequest::Notify(origin, n) => (origin, Some(n)),
            PrivateRequest::Close(origin) => (origin, None),
        };
        if origin.sink.upgrade().is_none() {
            return;
        }
        let existing = self.live.iter().find_map(|(&id, m)| {
            m.private
                .as_ref()
                .is_some_and(|p| p.matches(&origin))
                .then_some(id)
        });
        if let Some(mut n) = notif {
            n.stack_tag = None;
            n.replaces_id = existing.unwrap_or_default();
            self.handle_incoming(*n, None, Some(origin));
        } else if let Some(id) = existing {
            self.close_notification(id, 3);
        }
    }

    fn handle_incoming(
        &mut self,
        mut notif: IncomingNotification,
        client: Option<u64>,
        private: Option<PrivateOrigin>,
    ) -> u32 {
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

        let existing_id = self.resolve_existing_id(&notif).filter(|id| {
            private.is_some() || self.live.get(id).is_none_or(|m| m.private.is_none())
        });
        let id = existing_id.unwrap_or_else(|| self.inbox.allocate_id());

        if policy.drop {
            return id;
        }

        let compartment = private.is_some();
        let store = !compartment && policy.store && !self.cfg.forward_only;
        if store {
            if let Err(err) = self.inbox.deliver(
                id,
                &notif,
                &host,
                &policy.channel,
                policy.auto_read,
                existing_id,
            ) {
                crate::log_error!("notifications: failed writing Maildir inbox: {err:#}");
            }
        }

        if let Some(target) = policy.forward.as_ref().filter(|_| private.is_none()) {
            let payload = wire::publish(&notif, target.to.as_deref());
            match payload {
                Ok(payload) => self.forward.enqueue(ForwardJob {
                    socket: target.socket.clone(),
                    payload,
                }),
                Err(e) => crate::log_error!("notify: cannot encode notification: {e}"),
            }
        }

        if let Some(cmd_str) = policy.exec.as_ref().filter(|_| private.is_none()) {
            spawn_exec_hook(cmd_str, id, &notif, &host, &policy.channel);
        }

        let preview = Arc::new(Preview::from_notification(&notif));
        if !self.live.contains_key(&id) {
            if let Some(old) = eviction(&self.live, private.as_ref()) {
                self.close_notification(old, 1);
            }
        }
        self.live.insert(
            id,
            LiveMeta {
                updated: Instant::now(),
                preview: preview.clone(),
                client,
                resident: notif.resident,
                stack_tag: notif.stack_tag.clone(),
                private,
            },
        );

        let (unread, total) = if compartment {
            self.last_counts
        } else {
            self.inbox.counts().unwrap_or(self.last_counts)
        };
        self.last_counts = (unread, total);
        self.control.broadcast_delivery(&notif, &policy.channel);

        let (disp_count, _) = self.remote_displays.poll(true);
        let mut locked_active = disp_count > 0 || self.control.locked_subscriber_count() > 0;
        {
            let bar = &self.bar;
            if !compartment {
                BarState::update_inbox(bar, &self.inbox, &self.live);
            }
            let mut bar = BarState::access(bar);
            if compartment && policy.store && !self.cfg.forward_only {
                bar.private_preview(id, Some(preview.clone()));
            }
            locked_active |= bar.locked;
            if !locked_active && policy.popup && notif.urgency != super::Urgency::Critical {
                bar.summary = Some((id, preview, Instant::now() + Duration::from_secs(5)));
            }
        }

        if locked_active {
            if let Some(wl) = &self.wayland {
                wl.clear_all();
            }
            if disp_count > 0 && !compartment {
                if let Ok(msgs) = self.inbox.list(false) {
                    self.remote_displays.push_inbox(&msgs, unread, total);
                }
            }
        } else if policy.popup && self.cfg.local_popups && notif.urgency == super::Urgency::Critical
        {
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
                    id: if store { id } else { 0 },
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
        {
            let bar = &self.bar;
            let mut bar = BarState::access(bar);
            if bar
                .summary
                .as_ref()
                .is_some_and(|(shown, _, _)| *shown == id)
            {
                bar.summary = None;
            }
        }
        if let Some(wl) = &self.wayland {
            wl.close(id);
        }
        if let Some(meta) = self.live.remove(&id) {
            if let Some(p) = meta.private {
                BarState::access(&self.bar).private_preview(id, None);
                if let Some(send) = p.sink.upgrade() {
                    send(&p.sender, NotificationSignal::Closed(p.id, reason));
                }
            } else if meta.client.is_none() {
                if let Some(d) = &self.dbus {
                    d(NotificationSignal::Closed(id, reason));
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
                    if let Some(action) = meta.preview.menu.iter().find(|a| !a.disabled) {
                        return self.handle_message(0, Message::Action(id, action.key.clone()));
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
                    self.close_notification(active_id, 2);
                }
            }
            _ => {}
        }
    }

    fn handle_message(&mut self, client: u64, message: Message) {
        match message {
            Message::Publish(n) => {
                self.handle_incoming(n.into(), Some(client), None);
            }
            Message::Deliver(request, n) => {
                let assigned = self.handle_incoming(*n, Some(client), None);
                self.control
                    .reply(client, request, Reply::Assigned(assigned));
            }
            Message::Status(request) => {
                let (displays, _) = self.remote_displays.poll(false);
                let (unread, total) = self.inbox.counts().unwrap_or(self.last_counts);
                let status = Status {
                    unread,
                    total,
                    locked_displays: displays + self.control.locked_subscriber_count(),
                    wayland: self.wayland_connected,
                    tmux: self.tmux.as_ref().is_some_and(TmuxNotifier::is_active),
                    dbus: self.dbus.is_some(),
                };
                self.control.reply(client, request, Reply::Status(status));
            }
            Message::Refresh => self.sync_inbox_views(),
            Message::Dismiss(0) => {
                if let Some(wl) = &self.wayland {
                    wl.clear_all();
                }
                for id in self.live.keys().copied().collect::<Vec<_>>() {
                    self.close_notification(id, 2);
                }
            }
            Message::Dismiss(id) => self.close_notification(id, 2),
            Message::Action(id, key) => {
                let meta = self.live.get(&id);
                if !meta.is_some_and(|m| m.preview.menu.iter().any(|a| !a.disabled && a.key == key))
                {
                    return;
                }
                if let Some(p) = meta.and_then(|m| m.private.as_ref()) {
                    if let Some(send) = p.sink.upgrade() {
                        send(&p.sender, NotificationSignal::Action(p.id, key));
                    }
                } else if let Some(origin) = meta.and_then(|m| m.client) {
                    if !self.control.selection(origin, id, &key) {
                        return;
                    }
                } else if let Some(d) = &self.dbus {
                    d(NotificationSignal::Action(id, key));
                }
                let _ = self.inbox.mark_read(id);
                if !meta.is_some_and(|m| m.resident) {
                    self.close_notification(id, 2);
                }
                self.sync_inbox_views();
            }
            Message::Watch { .. } => unreachable!("handled by the connection"),
        }
    }

    fn sync_inbox_views(&mut self) {
        let (unread, total) = self.inbox.counts().unwrap_or(self.last_counts);
        self.last_counts = (unread, total);
        BarState::update_inbox(&self.bar, &self.inbox, &self.live);
        self.control.inbox_changed();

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
        let (bar_locked, displayed) = {
            let mut bar = BarState::access(&self.bar);
            (bar.locked, std::mem::take(&mut bar.displayed))
        };
        if !displayed.is_empty() {
            for path in displayed {
                if let Err(err) = self.inbox.mark_displayed(&path) {
                    crate::log_error!("notifications: acknowledge summary: {err:#}");
                }
            }
            BarState::update_inbox(&self.bar, &self.inbox, &self.live);
        }
        if bar_locked && !self.bar_was_locked {
            if let Some(wl) = &self.wayland {
                wl.clear_all();
            }
        }
        self.bar_was_locked = bar_locked;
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
                    BarState::update_inbox(&self.bar, &self.inbox, &self.live);
                    self.remote_displays.push_inbox(&msgs, unread, total);
                }
            }
        }

        if self.last_inbox_check.elapsed() >= Duration::from_secs(2) {
            self.last_inbox_check = Instant::now();
            let retired: Vec<_> = self
                .live
                .iter()
                .filter_map(|(&id, m)| {
                    m.private
                        .as_ref()
                        .is_some_and(|p| p.sink.strong_count() == 0)
                        .then_some(id)
                })
                .collect();
            for id in retired {
                self.close_notification(id, 1);
            }
            let mut changed = false;
            for meta in self.live.values_mut() {
                if !meta.preview.menu.is_empty()
                    && (meta.client.is_some_and(|id| !self.control.connected(id))
                        || meta
                            .private
                            .as_ref()
                            .is_some_and(|p| p.sink.strong_count() == 0))
                {
                    Arc::make_mut(&mut meta.preview).menu.clear();
                    changed = true;
                }
            }
            if changed {
                BarState::update_inbox(&self.bar, &self.inbox, &self.live);
            }
            if let Ok(counts) = self.inbox.counts() {
                if counts != self.last_counts {
                    self.sync_inbox_views();
                }
            }
        }
    }
}

fn spawn_exec_hook(cmd: &str, id: u32, notif: &IncomingNotification, host: &str, channel: &str) {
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
                crate::log_error!("notifications: hook failed: {e}");
                return;
            }
        };
        let _ = child.wait();
    });
}
