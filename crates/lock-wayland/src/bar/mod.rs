//! A Wayland status strip with optional, locally configured action menus.

mod actions;
mod broker;
mod config;
mod desktop;
mod input;
mod power;
use mesh_bus::{private_bus, tray};
mod render;
mod search;
use search::{Search, Selection};
mod windows;

use crate::{
    keyboard::{self, Keyboard},
    settings::Settings,
    watch, LockOptions,
};
use anyhow::{ensure, Context, Result};
use config::{Behavior, Choice, Config, Item, ItemId, TextInput};
use input::Input;
use kbvm::{syms, GroupIndex, Keysym, ModifierMask};
use lock_common::bar::{Menu, MenuOrigin, Selection as MenuSelection, Slot, Status};
use lock_common::json::JsonValue;
use lock_common::notify::service::{BarMessage, BarNotifications, Preview};
use render::{Rect, Target};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_layer, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    reexports::calloop::{channel, generic::Generic, EventLoop, Interest, Mode, PostAction},
    reexports::calloop_wayland_source::WaylandSource,
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use std::sync::Arc;
use std::{
    os::fd::AsFd,
    sync::{mpsc::SyncSender, Mutex},
    time::{Duration, Instant},
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
};

const HEIGHT: u32 = 24;
const MAX_PIXELS: u64 = 4 * 1024 * 1024;
const MAX_HEIGHT: u32 = HEIGHT + search::ROW_HEIGHT * (1 + search::PAGE as u32);

// During a resize the most recent configure can still describe the old,
// taller panel. Render it at a lower scale while the new size is negotiated.
fn buffer_scale(width: u32, height: u32, preferred: i32) -> Option<u32> {
    if !(1..=16_384).contains(&width) || !(1..=MAX_HEIGHT).contains(&height) {
        return None;
    }
    (1..=preferred.clamp(1, 8) as u32)
        .rev()
        .find(|&s| u64::from(width) * u64::from(height) * u64::from(s).pow(2) <= MAX_PIXELS)
}

#[test]
fn transient_panel_sizes_never_exceed_buffer_budget() {
    assert_eq!(buffer_scale(3840, HEIGHT, 2), Some(2));
    assert_eq!(buffer_scale(3840, MAX_HEIGHT, 2), Some(1));
    assert_eq!(buffer_scale(16384, MAX_HEIGHT, 8), None);
    assert_eq!(buffer_scale(u32::MAX, u32::MAX, i32::MAX), None);
}
pub use desktop::activation::{launch_desktop, run as activate_desktop};
pub fn rebuild_desktop_cache() -> Result<()> {
    desktop::rebuild(&bar_config().app_dirs)
}
fn bar_config() -> Config {
    Config::load().unwrap_or_else(|err| {
        lock_common::log_error!("lock-wayland bar: menus disabled: {err:#}");
        Config::default()
    })
}
/// # Safety
/// Call at single-threaded startup so libc's timezone can be configured.
pub unsafe fn run() -> Result<()> {
    let mut config = bar_config();
    let timezone = lock_common::bar::clock_timezone(config.timezone.as_deref());
    // SAFETY: the caller guarantees no concurrent environment readers.
    unsafe { std::env::set_var("TZ", timezone) };
    // The watcher and each lock have their own compositor connections.
    ensure!(
        std::env::var_os("WAYLAND_SOCKET").is_none(),
        "bar requires a named WAYLAND_DISPLAY (or wayland-0), not WAYLAND_SOCKET"
    );
    let settings = Settings::load_for_bar()?;
    watch::install_signals()?;
    let mut session = watch::Session::in_bar(settings, LockOptions::default())?;
    let (events, results) = channel::channel();
    let actions = actions::start(
        config.gateway.take(),
        std::mem::take(&mut config.app_dirs),
        events,
    )?;

    let link = crate::wayland::connect()?;
    let (globals, mut queue) = registry_queue_init(&link)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh)?;
    let shm = Shm::bind(&globals, &qh)?;
    let input = Input::bind()?;
    let font = render::Typeface::new(18.);
    let search_font = render::Typeface::new(21.);
    let mut app = Bar {
        power_changed: false,
        overlay: None,
        windows: windows::Windows::new(&globals, &qh),
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        seats: SeatState::new(&globals, &qh),
        pointers: Vec::new(),
        last_surface: None,
        children: Vec::new(),
        keyboards: Vec::new(),
        repeat: None,
        shell: LayerShell::bind(&globals, &qh).context("bar requires wlr layer-shell")?,
        empty_region: Region::new(&compositor)?,
        compositor,
        pool: SlotPool::new(1, &shm)?,
        shm,
        surfaces: Vec::new(),
        slot: Slot::default(),
        input,
        config,
        actions,
        scan: 0,
        action_error: None,
        locked: session.is_locked(),
        notification_item: None,
        recent: Arc::default(),
        selected_action: None,
    };
    // Collect existing foreign toplevels before accepting initial subscriptions.
    queue.roundtrip(&mut app)?;
    for output in app.outputs.outputs() {
        app.add_output(&qh, output);
    }
    let mut event_loop = EventLoop::<Bar>::try_new()?;
    WaylandSource::new(link, queue).insert(event_loop.handle())?;
    let (tx, rx) = channel::sync_channel(64);
    event_loop
        .handle()
        .insert_source(rx, |event, _, app| match event {
            channel::Event::Msg(update) => app.input.update_tray(update),
            channel::Event::Closed => app.input.clear_tray(),
        })
        .map_err(|e| e.error)?;
    let tx = tray::Events {
        updates: tx,
        chrome_icon: desktop::chrome_tray_icon,
        known_symbol: |name| render::symbol(name).is_some(),
    };
    let notifications = lock_common::notify::service::BarService::start(
        session.is_locked(),
        crate::wayland_popup::run_worker,
        mesh_bus::notifications::start,
    )
    .map_err(|err| lock_common::log_error!("lock-wayland: notification service: {err:#}"))
    .ok();
    let capture = mesh_bus::portal::Capture::default();
    capture.update(session.is_locked());
    // Read once on this thread; the mesh-bus worker never touches config.
    let portal_backend = config::Config::load()
        .map(|config| config.portal.backend)
        .unwrap_or_else(|err| {
            lock_common::log_error!("lock-wayland: portal config: {err:#}");
            "gpui".to_owned()
        });
    if let Some(broker) = mesh_bus::Broker::for_desktop().unwrap_or_else(|err| {
        lock_common::log_error!("lock-wayland: private buses unavailable: {err:#}");
        None
    }) {
        let events = tx.clone();
        let capture = capture.clone();
        let messages = notifications
            .as_ref()
            .map(|service| service.private_sender());
        std::thread::Builder::new()
            .name("mesh-bus".into())
            .spawn(move || {
                if let Err(err) = broker.run_with(async |uid, bus| {
                    let services =
                        private_bus::install(uid, bus, events.clone(), messages.clone()).await?;
                    let portal = mesh_bus::portal::install(
                        uid,
                        bus,
                        desktop::activation::start_chooser,
                        desktop::activation::start_documents,
                        capture.clone(),
                        Some(&portal_backend),
                    )
                    .await
                    .map_err(|_| {
                        lock_common::log_error!("mesh-bus: portal unavailable for UID {uid}")
                    })
                    .ok();
                    Ok((services, portal))
                }) {
                    lock_common::log_error!("lock-wayland: mesh-bus stopped: {err:#}");
                }
            })?;
    }
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
        || lock_common::runtime::path().is_ok_and(|p| p.join("bus").exists())
    {
        if let Err(e) = std::thread::Builder::new()
            .name("status-items".into())
            .spawn(move || tray::run(tx))
        {
            lock_common::log_error!("tray: {e}");
        }
    }
    event_loop
        .handle()
        .insert_source(results, |event, _, app| match event {
            channel::Event::Msg(actions::Event::Profile(id, name)) => {
                let choice = if name == id { "private" } else { &name };
                let _ = app.config.launch.set_default(&id, choice);
            }
            channel::Event::Msg(actions::Event::Child(child)) => app.children.push(child),
            channel::Event::Msg(actions::Event::Apps(id, entries, instances))
                if !app.locked && id == app.scan =>
            {
                for strip in &mut app.surfaces {
                    if let Some(Panel::Search(search)) = &mut strip.panel {
                        if search.loading {
                            search.add_instances(instances);
                            search.add_apps(
                                &app.config,
                                entries,
                                &app.windows.entries,
                                &app.windows.recent,
                            );
                            strip.hits.clear();
                            strip.dirty = true;
                            break;
                        }
                    }
                }
            }
            channel::Event::Msg(actions::Event::Handlers(open, mut handlers)) => {
                if app.locked {
                    open.reply.finish(4);
                } else if handlers.len() == 1 {
                    let entry = handlers.remove(0);
                    let identity = app.config.launch.identity(&entry.id, &entry.route);
                    let _ = app.actions.try_send(actions::Request::Desktop(
                        entry,
                        identity,
                        Some(open),
                    ));
                } else if app.surfaces.iter().any(|s| s.panel.is_some()) {
                    open.reply.finish(4);
                } else if let Some(strip) = app.preferred_strip() {
                    let surface = strip.layer.wl_surface().clone();
                    let config = Config::default();
                    let mut search = Search::new(ItemId::Apps, &config, &[], &app.windows.recent);
                    search.add_apps(&config, handlers, &[], &app.windows.recent);
                    search.open = Some(open);
                    search.page = app.search_page(&surface);
                    app.show_panel(&surface, Some(Panel::Search(search)));
                }
            }
            channel::Event::Msg(actions::Event::Failed(reason)) => app.show_failure(reason),
            _ => {}
        })
        .map_err(|err| err.error)?;
    // Watch the nested Wayland loops and local control listeners directly.
    let handle = event_loop.handle();
    if let Ok(fd) = power::subscribe() {
        handle
            .insert_source(
                Generic::new(fd, Interest::READ, Mode::Level),
                |_, fd, app| {
                    match power::drain(&fd.as_fd()) {
                        Ok(changed) => app.power_changed |= changed,
                        Err(_) => return Ok(PostAction::Remove),
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|err| err.error)?;
    }
    let wake_on = |fd| {
        handle
            .insert_source(Generic::new(fd, Interest::READ, Mode::Level), |_, _, _| {
                Ok(PostAction::Continue)
            })
            .map_err(|err| err.error)
    };
    for fd in session.wake_sources()? {
        wake_on(fd)?;
    }
    wake_on(app.input.listener.as_fd().try_clone_to_owned()?)?;
    let mut locker_source = None;

    if let Err(err) = broker::start() {
        lock_common::log_error!("lock-wayland: app broker disabled: {err:#}");
    }
    let mut notification_state = lock_common::notify::service::BarNotifications::default();
    let mut displayed_rows = std::collections::HashSet::new();
    let mut status = Status::default();
    let mut power_recheck = None;
    while !watch::stopping() {
        app.children
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        session.dispatch(Duration::ZERO)?;
        if session.take_lock_failure() {
            app.show_failure("Desktop did not lock. Check the session log.");
        }
        match (session.locker_source(), locker_source) {
            (Some(source), None) => {
                locker_source = Some(wake_on(source.as_fd().try_clone_to_owned()?)?)
            }
            (None, Some(token)) => {
                event_loop.handle().remove(token);
                locker_source = None;
            }
            _ => {}
        }
        app.locked = session.is_locked();
        let sharing = capture.update(app.locked);
        // AC and battery drivers may settle at different times after a plug event.
        let changed = std::mem::take(&mut app.power_changed);
        let settled = power_recheck.is_some_and(|at| Instant::now() >= at);
        if changed {
            power_recheck = Some(Instant::now() + Duration::from_secs(1));
        } else if settled {
            power_recheck = None;
        }
        let status_changed = status.refresh(changed || settled);
        if let Some((id, preview, key)) = app.selected_action.take() {
            if let Some(service) = notifications.as_ref().filter(|_| !app.locked) {
                service.select(id, preview, key);
            }
        }
        let windows_changed = app.windows.dispatch(app.locked, app.seats.seats().next());
        let mut next_notifications = notifications
            .as_ref()
            .map(|service| service.snapshot(app.locked))
            .unwrap_or_default();
        if let Some((_, reason)) = app
            .action_error
            .filter(|(until, _)| !app.locked && *until > Instant::now())
        {
            next_notifications.summary = Some(Preview::new("", "Action failed", reason).into());
        } else {
            app.action_error = None;
        }
        if !app.locked && app.surfaces.iter().any(|s| s.panel.is_none()) {
            if let Some(warning) = status.warning(Instant::now()) {
                next_notifications.summary = Some(warning);
            }
        }
        // Keep the open page stable. Later deliveries increment the bell,
        // and the next opening shows the remaining unseen items first.
        if !app.locked
            && app
                .surfaces
                .iter()
                .any(|s| matches!(s.panel, Some(Panel::Inbox { .. })))
        {
            next_notifications.recent = notification_state.recent.clone();
        } else {
            displayed_rows.clear();
        }
        let notifications_changed = next_notifications != notification_state;
        if notifications_changed {
            notification_state = next_notifications;
            app.recent = notification_state.recent.clone();
        }
        let show_badge = !app.locked && (notifications.is_some() || sharing.is_some());
        let badge_text = sharing.map_or_else(
            || match notification_state.unseen {
                0 => String::new(),
                n => n.to_string(),
            },
            |uid| format!("Screen sharing · UID {uid}"),
        );
        let badge_changed = notifications_changed
            || show_badge != app.notification_item.is_some()
            || app
                .notification_item
                .as_ref()
                .is_some_and(|i| i.label.text != badge_text);
        if badge_changed {
            app.notification_item = show_badge.then(|| {
                let choice = Choice {
                    action: None,
                    input: None,
                };
                Item {
                    label: Slot {
                        text: badge_text,
                        icon: Some('🔔'),
                    },
                    behavior: Behavior::Button(choice),
                }
            });
        }
        if app.locked {
            app.close_panels();
        }
        app.repeat_navigation();
        let update = app.input.poll();
        for (target, reply) in update.open {
            if app.locked {
                reply.finish(4);
            } else {
                let _ = app.actions.try_send(actions::Request::Open(target, reply));
            }
        }
        if let Some(item) = update.search {
            if let Some(surface) = app.preferred_strip().map(|s| s.layer.wl_surface().clone()) {
                app.search(&surface, item);
            }
        }
        let caption_changed = update.caption.is_some_and(|caption| {
            if caption == app.slot {
                return false;
            }
            app.slot = caption;
            true
        });
        let contents = Contents {
            status: &status,
            font: &font,
            search_font: &search_font,
            config: &app.config,
            input: &app.input,
            caption: &app.slot,
            notifications: &notification_state,
            notification_item: app.notification_item.as_ref(),
        };
        for surface in &mut app.surfaces {
            let preview = notification_state.summary.is_some() && surface.panel.is_none();
            if preview != surface.preview {
                surface.preview = preview;
                if surface.panel.is_none() {
                    surface
                        .layer
                        .set_size(0, HEIGHT + if preview { render::CARD_HEIGHT } else { 0 });
                    surface.layer.commit();
                    surface.dirty = true;
                }
            }
            if status_changed
                || update.publications_changed
                || caption_changed
                || badge_changed
                || windows_changed
            {
                surface.dirty = true;
                if let Some(Panel::Search(search)) = &mut surface.panel {
                    if windows_changed {
                        search.update_windows(&app.windows.entries, &app.windows.recent);
                        surface.hits.clear();
                    }
                } else if surface.panel.as_ref().is_some_and(|panel| {
                    panel.item() != ItemId::Apps && contents.find(panel.item()).is_none()
                }) {
                    surface.set_panel(None);
                }
            }
            if surface.dirty && !surface.frame_pending && surface.size.0 != 0 {
                // Keep the permanent pool small after the temporary overlay closes.
                let pool = if surface.size.1 > HEIGHT {
                    if app.overlay.is_none() {
                        match SlotPool::new(1, &app.shm) {
                            Ok(pool) => app.overlay = Some(pool),
                            Err(err) => {
                                lock_common::log_error!(
                                    "lock-wayland: cannot allocate overlay: {err:#}"
                                );
                                surface.set_panel(None);
                                surface.dirty = false;
                                continue;
                            }
                        }
                    }
                    app.overlay.as_mut().unwrap()
                } else {
                    &mut app.pool
                };
                if let Err(err) = surface.draw(&qh, pool, &app.compositor, &contents) {
                    lock_common::log_error!("lock-wayland: cannot draw bar: {err:#}");
                    surface.set_panel(None);
                    surface.dirty = false;
                    continue;
                }
                if let Some(service) = &notifications {
                    for (_, target) in &surface.hits {
                        if let Target::Option {
                            item: ItemId::Notifications,
                            index,
                        } = target
                        {
                            if let Some(row) = notification_state.recent.get(*index) {
                                if displayed_rows.insert(*index) {
                                    service.shown(std::slice::from_ref(row));
                                }
                            }
                        }
                    }
                }
            }
        }
        if app.overlay.is_some() && app.surfaces.iter().all(|s| s.size.1 <= HEIGHT) {
            app.overlay = None;
        }
        // Remaining snapshot sources (notifications, remote windows and
        // established publishers) still need a bounded fallback tick.
        let mut timeout = Duration::from_millis(if app.input.pending() { 30 } else { 250 });
        if let Some(repeat) = &app.repeat {
            timeout = timeout.min(repeat.next.saturating_duration_since(Instant::now()));
        }
        event_loop.dispatch(timeout, &mut app)?;
    }
    Ok(())
}

struct Bar {
    power_changed: bool,
    overlay: Option<SlotPool>,
    windows: windows::Windows,
    registry: RegistryState,
    outputs: OutputState,
    seats: SeatState,
    pointers: Vec<(wl_seat::WlSeat, wl_pointer::WlPointer)>,
    last_surface: Option<wl_surface::WlSurface>,
    children: Vec<std::process::Child>,
    keyboards: Vec<(wl_seat::WlSeat, wl_keyboard::WlKeyboard)>,
    repeat: Option<Repeat>,
    compositor: CompositorState,
    shell: LayerShell,
    empty_region: Region,
    shm: Shm,
    pool: SlotPool,
    surfaces: Vec<Strip>,
    slot: Slot,
    input: Input,
    config: Config,
    actions: SyncSender<actions::Request>,
    scan: u64,
    action_error: Option<(Instant, &'static str)>,
    locked: bool,
    notification_item: Option<Item>,
    recent: Arc<[BarMessage]>,
    selected_action: Option<(u32, Arc<Preview>, String)>,
}

type BarKeyboard = Mutex<(Keyboard, Option<wl_surface::WlSurface>, Option<(i32, i32)>)>;

struct Repeat {
    owner: wl_keyboard::WlKeyboard,
    surface: wl_surface::WlSurface,
    key: u32,
    symbol: Keysym,
    next: Instant,
    period: Duration,
}

fn navigation(key: Keysym) -> bool {
    matches!(
        key,
        syms::Up | syms::Down | syms::Page_Up | syms::Page_Down | syms::Tab | syms::ISO_Left_Tab
    )
}

struct Contents<'a> {
    status: &'a Status,
    font: &'a render::Typeface,
    search_font: &'a render::Typeface,
    config: &'a Config,
    input: &'a Input,
    caption: &'a Slot,
    notifications: &'a BarNotifications,
    notification_item: Option<&'a Item>,
}

impl Contents<'_> {
    fn find(&self, id: ItemId) -> Option<&Item> {
        find_item(self.config, self.input, self.notification_item, id)
    }
}

fn find_item<'a>(
    config: &'a Config,
    input: &'a Input,
    notification_item: Option<&'a Item>,
    id: ItemId,
) -> Option<&'a Item> {
    match id {
        ItemId::Local { region, index } => config.regions[region].get(index),
        ItemId::Remote { .. } => input
            .items()
            .find(|(entry, _)| *entry == id)
            .map(|(_, item)| item),
        ItemId::Notifications => notification_item,
        ItemId::Windows | ItemId::Apps => None,
    }
}

enum Panel {
    Menu {
        item: ItemId,
        menu: Menu,
        page: usize,
    },
    Inbox {
        lines: usize,
        first: usize,
    },
    Search(Search),
    Prompt(Prompt),
}

impl Panel {
    fn item(&self) -> ItemId {
        match self {
            Self::Inbox { .. } => ItemId::Notifications,
            Self::Search(search) => search.item,
            Self::Menu { item, .. } => *item,
            Self::Prompt(prompt) => prompt.item,
        }
    }
}

struct Prompt {
    item: ItemId,
    option: Option<usize>,
    input: TextInput,
    value: String,
}

struct Strip {
    output: wl_output::WlOutput,
    layer: LayerSurface,
    size: (u32, u32),
    scale: i32,
    output_height: u32,
    dirty: bool,
    frame_pending: bool,
    preview: bool,
    panel: Option<Panel>,
    hits: Vec<(Rect, Target)>,
}

impl Bar {
    fn action_failed(&mut self) {
        self.show_failure("Check the session log");
    }

    fn show_failure(&mut self, reason: &'static str) {
        self.action_error = Some((Instant::now() + Duration::from_secs(5), reason));
    }

    fn add_output(&mut self, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        if self.surfaces.iter().any(|strip| strip.output == output) {
            return;
        }
        let surface = self.compositor.create_surface(qh);
        surface.set_input_region(Some(self.empty_region.wl_region()));
        let layer = self.shell.create_layer_surface(
            qh,
            surface,
            Layer::Top,
            Some("remote-unlock-bar"),
            Some(&output),
        );
        layer.set_anchor(Anchor::TOP | Anchor::LEFT | Anchor::RIGHT);
        layer.set_size(0, HEIGHT);
        layer.set_exclusive_zone(HEIGHT as i32);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.commit();
        let info = self.outputs.info(&output);
        self.surfaces.push(Strip {
            output,
            layer,
            size: (0, HEIGHT),
            scale: info.as_ref().map_or(1, |i| i.scale_factor),
            output_height: info
                .and_then(|i| i.logical_size)
                .map_or(MAX_HEIGHT, |(_, h)| h.max(1) as u32),
            dirty: true,
            frame_pending: false,
            preview: false,
            panel: None,
            hits: Vec::new(),
        });
    }

    fn preferred_strip(&self) -> Option<&Strip> {
        self.surfaces
            .iter()
            .find(|s| s.panel.is_some())
            .or_else(|| {
                self.surfaces
                    .iter()
                    .find(|s| Some(s.layer.wl_surface()) == self.last_surface.as_ref())
            })
            .or_else(|| self.surfaces.first())
    }

    fn click(&mut self, surface: &wl_surface::WlSurface, point: (f64, f64), secondary: bool) {
        if self.locked {
            return;
        }
        let Some(strip) = self
            .surfaces
            .iter_mut()
            .find(|strip| strip.layer.wl_surface() == surface)
        else {
            return;
        };
        let Some((_, target)) = strip
            .hits
            .iter()
            .find(|(rect, _)| rect.contains(point))
            .copied()
        else {
            self.close_panels();
            return;
        };
        if secondary && !matches!(target, Target::Result(_) | Target::Pick(_)) {
            return;
        }
        match target {
            Target::Item(ItemId::Notifications) => self.search(surface, ItemId::Notifications),
            Target::Action(index) => self.invoke_menu(surface, index),
            Target::Option {
                item: ItemId::Notifications,
                index,
            } => self.inbox_card(surface, index),
            Target::Item(id @ (ItemId::Apps | ItemId::Windows)) => self.search(surface, id),
            Target::Pick(index) | Target::Result(index) => {
                if let Some(Panel::Search(search)) = &mut strip.panel {
                    if search.picker.is_some() {
                        return;
                    }
                    search.cursor = index;
                    if secondary || matches!(target, Target::Pick(_)) {
                        search.pick(&self.config.launch);
                        strip.relayout();
                    } else {
                        self.submit(surface);
                    }
                }
            }
            Target::Back => self.edit_prompt(surface, syms::Left, None),
            Target::Identity(index) => {
                if let Some(Panel::Search(Search {
                    picker: Some(picker),
                    ..
                })) = &mut strip.panel
                {
                    picker.cursor = index;
                    self.submit(surface);
                }
            }
            Target::Item(id) => {
                match find_item(
                    &self.config,
                    &self.input,
                    self.notification_item.as_ref(),
                    id,
                )
                .map(|item| &item.behavior)
                {
                    Some(Behavior::Menu { menu, .. }) => {
                        if strip.panel.as_ref().is_some_and(|p| p.item() == id) {
                            self.close_panels();
                        } else {
                            self.open_menu(surface, id, menu.clone());
                        }
                    }
                    Some(Behavior::Button(_)) => self.choose(surface, id, None),
                    None => {}
                }
            }
            Target::Submit => self.submit(surface),
            Target::Cancel => self.close_panels(),
            _ => {}
        }
    }

    fn inbox_card(&mut self, surface: &wl_surface::WlSurface, index: usize) {
        if let Some(m) = self
            .recent
            .get(index)
            .filter(|m| !m.preview.menu.is_empty())
        {
            self.open_menu(
                surface,
                ItemId::Notifications,
                Menu::new(MenuOrigin::Notification(m.id), m.preview.clone()),
            );
        } else {
            self.close_panels();
        }
    }

    fn open_menu(&mut self, surface: &wl_surface::WlSurface, item: ItemId, menu: Menu) {
        self.show_panel(
            surface,
            Some(Panel::Menu {
                item,
                menu,
                page: 1,
            }),
        );
    }

    fn invoke_menu(&mut self, surface: &wl_surface::WlSurface, index: usize) {
        let Some(Panel::Menu { item, menu, .. }) = self
            .surfaces
            .iter()
            .find(|s| s.layer.wl_surface() == surface)
            .and_then(|s| s.panel.as_ref())
        else {
            return;
        };
        match (*item, menu.select(index)) {
            (ItemId::Remote { publisher, .. }, Some(MenuSelection::Reply(key))) => {
                self.input.select_card(publisher, key)
            }
            (ItemId::Notifications, Some(MenuSelection::Notification(id, key))) => {
                self.selected_action = Some((id, menu.preview.clone(), key.to_owned()));
            }
            (ItemId::Apps, Some(MenuSelection::ConfirmStop(instance))) => {
                return self.open_menu(
                    surface,
                    ItemId::Apps,
                    Menu::instance(instance.clone(), true),
                )
            }
            (ItemId::Apps, Some(MenuSelection::Control(instance, action))) => {
                if self
                    .actions
                    .try_send(actions::Request::Control(instance.clone(), action))
                    .is_err()
                {
                    self.action_failed();
                }
            }
            (ItemId::Apps, Some(MenuSelection::Cancel)) => {}
            (id @ ItemId::Local { .. }, Some(MenuSelection::Config(i)))
            | (id @ ItemId::Remote { .. }, Some(MenuSelection::Publisher(i))) => {
                return self.choose(surface, id, Some(i))
            }
            _ => return,
        }
        self.close_panels();
    }

    fn close_panels(&mut self) {
        self.repeat = None;
        for strip in &mut self.surfaces {
            strip.set_panel(None);
        }
    }

    fn search(&mut self, surface: &wl_surface::WlSurface, item: ItemId) {
        if self.locked {
            return;
        }
        if item == ItemId::Notifications {
            if self.notification_item.is_some() {
                let open = self.surfaces.iter().any(|s| {
                    s.layer.wl_surface() == surface && matches!(s.panel, Some(Panel::Inbox { .. }))
                });
                let lines = self.search_page(surface) + 1;
                self.show_panel(surface, (!open).then_some(Panel::Inbox { lines, first: 0 }));
            }
            return;
        }
        let open = self.surfaces.iter().any(|s| {
            s.layer.wl_surface() == surface
                && matches!(&s.panel, Some(Panel::Search(search)) if search.item == item)
        });
        let panel = (!open).then(|| {
            let mut search = Search::new(
                item,
                &self.config,
                &self.windows.entries,
                &self.windows.recent,
            );
            search.page = self.search_page(surface);
            if search.loading {
                self.scan = self.scan.wrapping_add(1);
                if self
                    .actions
                    .try_send(actions::Request::Discover(self.scan, item == ItemId::Apps))
                    .is_err()
                {
                    search.loading = false;
                    self.action_failed();
                }
            }
            Panel::Search(search)
        });
        self.show_panel(surface, panel);
    }

    fn search_page(&self, surface: &wl_surface::WlSurface) -> usize {
        let Some(strip) = self
            .surfaces
            .iter()
            .find(|s| s.layer.wl_surface() == surface)
        else {
            return 1;
        };
        strip.page()
    }

    fn show_panel(&mut self, surface: &wl_surface::WlSurface, mut panel: Option<Panel>) {
        self.repeat = None;
        for strip in &mut self.surfaces {
            strip.set_panel(if strip.layer.wl_surface() == surface {
                panel.take()
            } else {
                None
            });
        }
    }

    fn choice(&self, item: ItemId, option: Option<usize>) -> Option<&Choice> {
        match (
            &find_item(
                &self.config,
                &self.input,
                self.notification_item.as_ref(),
                item,
            )?
            .behavior,
            option,
        ) {
            (Behavior::Button(choice), None) => Some(choice),
            (Behavior::Menu { choices, .. }, Some(index)) => choices.get(index),
            _ => None,
        }
    }

    fn choose(&mut self, surface: &wl_surface::WlSurface, item: ItemId, option: Option<usize>) {
        let Some(choice) = self.choice(item, option) else {
            return;
        };
        if matches!(item, ItemId::Local { .. } | ItemId::Notifications) && choice.action.is_none() {
            return;
        }
        if let Some(input) = choice.input.clone() {
            self.show_panel(
                surface,
                Some(Panel::Prompt(Prompt {
                    item,
                    option,
                    input,
                    value: String::new(),
                })),
            );
        } else {
            self.close_panels();
            self.dispatch_selection(item, option, None);
        }
    }

    fn submit(&mut self, surface: &wl_surface::WlSurface) {
        if self.locked {
            return;
        }
        let Some(strip) = self
            .surfaces
            .iter_mut()
            .find(|strip| strip.layer.wl_surface() == surface)
        else {
            return;
        };
        let panel = strip.panel.as_mut();
        if let Some(Panel::Search(search)) = panel {
            let Some(selection) = search.selected() else {
                return;
            };
            let identity = match (&selection, &mut search.picker) {
                (Selection::Desktop(_), Some(picker)) => {
                    let Some(id) = picker.submit(&mut self.config.launch) else {
                        strip.relayout();
                        return;
                    };
                    id
                }
                (Selection::Desktop(app), None) => self.config.launch.identity(&app.id, &app.route),
                _ => desktop::Identity::Session,
            };
            let open = search.open.take();
            self.windows.recent.record(selection.clone());
            self.close_panels();
            match selection {
                Selection::Instance(instance) => {
                    self.open_menu(surface, ItemId::Apps, Menu::instance(instance, false));
                }
                Selection::Desktop(entry) => {
                    let request = actions::Request::Desktop(entry, identity, open);
                    if self.actions.try_send(request).is_err() {
                        self.action_failed();
                    }
                }
                Selection::Window(target) => {
                    self.windows.select(&target, self.seats.seats().next())
                }
                Selection::App(index) => {
                    if let Some(app) = self.config.apps.get(index) {
                        if self
                            .actions
                            .try_send(actions::Request::Launch(app.clone()))
                            .is_err()
                        {
                            self.action_failed();
                        }
                    }
                }
            }
            return;
        }
        let Some(Panel::Prompt(prompt)) = panel else {
            return;
        };
        let (item, option, value) = (prompt.item, prompt.option, prompt.value.clone());
        self.close_panels();
        self.dispatch_selection(item, option, Some(value));
    }

    fn dispatch_selection(&mut self, item: ItemId, option: Option<usize>, text: Option<String>) {
        let Some(choice) = self.choice(item, option) else {
            return;
        };
        match item {
            ItemId::Notifications | ItemId::Windows | ItemId::Apps => {}
            ItemId::Remote { publisher, index } => {
                self.input.send_selection(publisher, index, option, text)
            }
            ItemId::Local { .. } => {
                let Some(mut action) = choice.action.clone() else {
                    return;
                };
                if let (Some(input), Some(text), JsonValue::Object(fields)) =
                    (&choice.input, text, &mut action.params)
                {
                    fields.retain(|(key, _)| key != &input.param);
                    fields.push((input.param.clone(), JsonValue::Str(text)));
                }
                if let Err(err) = self.actions.try_send(actions::Request::Action(action)) {
                    lock_common::log_error!("lock-wayland bar action unavailable: {err}");
                }
            }
        }
    }

    fn repeat_navigation(&mut self) {
        let Some(repeat) = &mut self.repeat else {
            return;
        };
        let now = Instant::now();
        if repeat.next > now {
            return;
        }
        repeat.next = now + repeat.period;
        let surface = repeat.surface.clone();
        let symbol = repeat.symbol;
        self.edit_prompt(&surface, symbol, None);
    }

    fn edit_prompt(&mut self, surface: &wl_surface::WlSurface, key: Keysym, ch: Option<char>) {
        if self.locked {
            return;
        }
        let Some(strip) = self
            .surfaces
            .iter_mut()
            .find(|strip| strip.layer.wl_surface() == surface)
        else {
            return;
        };
        if let Some(Panel::Menu { menu, .. }) = &mut strip.panel {
            match key {
                syms::Escape => strip.set_panel(None),
                syms::Return | syms::KP_Enter => {
                    let index = menu.cursor;
                    self.invoke_menu(surface, index);
                }
                syms::Up | syms::Down | syms::Tab | syms::ISO_Left_Tab => {
                    menu.step(matches!(key, syms::Up | syms::ISO_Left_Tab));
                    strip.hits.retain(|(_, t)| !matches!(t, Target::Action(_)));
                    strip.dirty = true;
                }
                _ => {}
            }
            return;
        }
        if let Some(Panel::Search(search)) = &mut strip.panel {
            if let Some(picker) = &mut search.picker {
                match key {
                    syms::Left | syms::Escape => search.back(),
                    syms::Return | syms::KP_Enter => return self.submit(surface),
                    _ if picker.confirm_system => return,
                    _ if picker.input.is_some() => {
                        let input = picker.input.as_mut().unwrap();
                        picker.error = None;
                        if key == syms::BackSpace {
                            input.pop();
                        } else if let Some(c) = ch.filter(|c| !c.is_control() && input.len() < 100)
                        {
                            input.push(c);
                        }
                    }
                    _ => {
                        let count = picker.count();
                        picker.cursor = match key {
                            syms::Down | syms::Tab => (picker.cursor + 1) % count,
                            syms::Up | syms::ISO_Left_Tab => (picker.cursor + count - 1) % count,
                            syms::Page_Up => picker.cursor.saturating_sub(search.page),
                            syms::Page_Down => (picker.cursor + search.page).min(count - 1),
                            _ => return,
                        };
                    }
                }
                strip.relayout();
                return;
            }
            if key == syms::Right {
                search.pick(&self.config.launch);
                strip.relayout();
                return;
            }
        }
        if key == syms::Escape {
            self.repeat = None;
            return strip.set_panel(None);
        }
        if let Some(Panel::Inbox { first, .. }) = &mut strip.panel {
            let visible = strip
                .hits
                .iter()
                .filter(|(_, t)| {
                    matches!(
                        t,
                        Target::Option {
                            item: ItemId::Notifications,
                            ..
                        }
                    )
                })
                .count();
            if visible == 0 {
                return;
            }
            let index = *first;
            match key {
                syms::Return | syms::KP_Enter => return self.inbox_card(surface, index),
                syms::Up => *first = index.saturating_sub(1),
                syms::Page_Up => *first = index.saturating_sub(visible),
                syms::Down | syms::Page_Down if index + visible < self.recent.len() => {
                    *first += if key == syms::Down { 1 } else { visible }
                }
                _ => return,
            }
            strip.hits.retain(|(_, t)| matches!(t, Target::Item(_)));
            strip.dirty = true;
            return;
        }
        if let Some(Panel::Search(search)) = &mut strip.panel {
            match key {
                syms::Return | syms::KP_Enter => return self.submit(surface),
                syms::Up | syms::ISO_Left_Tab => search.step(-1),
                syms::Down | syms::Tab => search.step(1),
                syms::Page_Up => search.page_by(-1),
                syms::Page_Down => search.page_by(1),
                syms::BackSpace => {
                    search.query.pop();
                    search.filter();
                }
                _ => {
                    let Some(c) = ch.filter(|c| !c.is_control()) else {
                        return;
                    };
                    if search.query.chars().count() >= 96 {
                        return;
                    }
                    search.query.push(c);
                    search.filter();
                }
            }
            strip
                .hits
                .retain(|(_, target)| matches!(target, Target::Item(_)));
            strip.dirty = true;
            return;
        }
        let Some(Panel::Prompt(prompt)) = &mut strip.panel else {
            return;
        };
        match key {
            syms::Return | syms::KP_Enter => self.submit(surface),
            syms::BackSpace => {
                prompt.value.pop();
                strip.dirty = true;
            }
            _ => {
                if let Some(ch) =
                    ch.filter(|ch| !ch.is_control() && (*ch == ' ' || !ch.is_whitespace()))
                {
                    if prompt.value.chars().count() < 96 {
                        prompt.value.push(ch);
                        strip.dirty = true;
                    }
                }
            }
        }
    }
}

impl Strip {
    fn available(&self) -> u32 {
        let width = self.size.0.max(1);
        let scale = buffer_scale(
            width,
            HEIGHT + render::CARD_HEIGHT + search::ROW_HEIGHT,
            self.scale,
        )
        .unwrap_or(1);
        let limit = MAX_PIXELS / u64::from(width) / u64::from(scale).pow(2);
        self.output_height
            .min(MAX_HEIGHT)
            .min(limit as u32)
            .saturating_sub(HEIGHT)
    }

    fn page(&self) -> usize {
        (self.available() / search::ROW_HEIGHT)
            .saturating_sub(1)
            .max(1) as usize
    }

    fn relayout(&mut self) {
        if let Some(panel) = self.panel.take() {
            self.set_panel(Some(panel));
        }
        self.dirty = true;
    }

    fn set_panel(&mut self, mut panel: Option<Panel>) {
        if self.panel.is_none() && panel.is_none() {
            return;
        }
        let available = self.available();
        match &mut panel {
            Some(Panel::Search(search)) => search.page = self.page(),
            Some(Panel::Inbox { lines, .. }) => *lines = self.page() + 1,
            Some(Panel::Menu { page, menu, .. }) => {
                let header = u32::from(menu.header()) * render::CARD_HEIGHT;
                *page = (available.saturating_sub(header) / search::ROW_HEIGHT).max(1) as usize;
            }
            _ => {}
        }
        let (extra, keyboard) = match &panel {
            Some(Panel::Menu { menu, page, .. }) => (
                u32::from(menu.header()) * render::CARD_HEIGHT
                    + search::ROW_HEIGHT * menu.preview.menu.len().min(*page) as u32,
                KeyboardInteractivity::Exclusive,
            ),
            Some(Panel::Inbox { lines, .. }) => (
                search::ROW_HEIGHT * *lines as u32,
                KeyboardInteractivity::Exclusive,
            ),
            Some(Panel::Search(search)) => (
                search::ROW_HEIGHT
                    * (search
                        .picker
                        .as_ref()
                        .map_or(search.page, |p| p.rows(search.page))
                        as u32
                        + 1),
                KeyboardInteractivity::Exclusive,
            ),
            Some(Panel::Prompt(_)) => (HEIGHT * 3, KeyboardInteractivity::Exclusive),
            None => (0, KeyboardInteractivity::None),
        };
        self.panel = panel;
        self.hits
            .retain(|(_, target)| matches!(target, Target::Item(_)));
        self.layer.set_size(0, HEIGHT + extra);
        self.layer.set_keyboard_interactivity(keyboard);
        self.layer.commit();
        self.dirty = true;
    }

    fn draw(
        &mut self,
        qh: &QueueHandle<Bar>,
        pool: &mut SlotPool,
        compositor: &CompositorState,
        contents: &Contents<'_>,
    ) -> Result<()> {
        let (width, height) = self.size;
        let scale = buffer_scale(width, height, self.scale).context("unsupported bar geometry")?;
        let width = width * scale;
        let height = height * scale;
        let (buffer, canvas) = pool.create_buffer(
            width as i32,
            height as i32,
            (width * 4) as i32,
            wl_shm::Format::Argb8888,
        )?;
        self.hits = render::paint(
            canvas,
            self.size,
            scale as usize,
            contents,
            self.panel.as_ref(),
        );
        let surface = self.layer.wl_surface();
        let region = Region::new(compositor)?;
        for (hit, _) in &self.hits {
            region.add(hit.x as i32, hit.y as i32, hit.w as i32, hit.h as i32);
        }
        surface.set_input_region(Some(region.wl_region()));
        if surface.version() >= 3 {
            surface.set_buffer_scale(scale as i32);
        }
        buffer.attach_to(surface)?;
        if surface.version() >= 4 {
            surface.damage_buffer(0, 0, width as i32, height as i32);
        } else {
            surface.damage(0, 0, self.size.0 as i32, self.size.1 as i32);
        }
        surface.frame(qh, surface.clone());
        surface.commit();
        self.frame_pending = true;
        self.dirty = false;
        Ok(())
    }
}

impl LayerShellHandler for Bar {
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        config: LayerSurfaceConfigure,
        _: u32,
    ) {
        if let Some(strip) = self.surfaces.iter_mut().find(|strip| strip.layer == *layer) {
            let old_width = strip.size.0;
            strip.size = (
                config.new_size.0,
                if config.new_size.1 == 0 {
                    HEIGHT
                } else {
                    config.new_size.1
                },
            );
            if strip.size.0 != old_width {
                strip.relayout();
            }
            strip.dirty = true;
        }
    }

    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        self.surfaces.retain(|strip| strip.layer != *layer);
    }
}

impl CompositorHandler for Bar {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        scale: i32,
    ) {
        if let Some(strip) = self
            .surfaces
            .iter_mut()
            .find(|strip| strip.layer.wl_surface() == surface)
        {
            strip.scale = scale;
            strip.relayout();
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        if let Some(strip) = self
            .surfaces
            .iter_mut()
            .find(|strip| strip.layer.wl_surface() == surface)
        {
            strip.frame_pending = false;
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for Bar {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        self.add_output(qh, output);
    }

    fn update_output(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if let Some(info) = self.outputs.info(&output) {
            if let Some(strip) = self.surfaces.iter_mut().find(|s| s.output == output) {
                strip.scale = info.scale_factor;
                strip.output_height = info
                    .logical_size
                    .map_or(MAX_HEIGHT, |(_, h)| h.max(1) as u32);
                strip.relayout();
            }
        }
    }

    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.surfaces.retain(|strip| strip.output != output);
    }
}

impl ShmHandler for Bar {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl SeatHandler for Bar {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Pointer && !self.pointers.iter().any(|(owner, _)| *owner == seat) {
            if let Ok(pointer) = self.seats.get_pointer(qh, &seat) {
                self.pointers.push((seat.clone(), pointer));
            }
        }
        if cap == Capability::Keyboard && !self.keyboards.iter().any(|(owner, _)| *owner == seat) {
            let keyboard = seat.get_keyboard(qh, BarKeyboard::default());
            self.keyboards.push((seat, keyboard));
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Pointer {
            self.remove_pointer(&seat);
        }
        if cap == Capability::Keyboard {
            self.remove_keyboard(&seat);
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.remove_pointer(&seat);
        self.remove_keyboard(&seat);
    }
}

impl Bar {
    fn remove_pointer(&mut self, seat: &wl_seat::WlSeat) {
        self.pointers.retain(|(owner, pointer)| {
            if owner != seat {
                return true;
            }
            if pointer.version() >= 3 {
                pointer.release();
            }
            false
        });
    }

    fn remove_keyboard(&mut self, seat: &wl_seat::WlSeat) {
        self.repeat = None;
        self.keyboards.retain(|(owner, keyboard)| {
            if owner != seat {
                return true;
            }
            if keyboard.version() >= 3 {
                keyboard.release();
            }
            false
        });
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, BarKeyboard> for Bar {
    fn event(
        bar: &mut Self,
        keyboard: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        data: &BarKeyboard,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_keyboard::{Event, KeyState, KeymapFormat};
        if !bar.keyboards.iter().any(|(_, active)| active == keyboard) {
            return;
        }
        let (layout, focus, timing) = &mut *data.lock().unwrap();
        if bar.repeat.as_ref().is_some_and(|r| {
            r.owner == *keyboard
                && match &event {
                    Event::Key { key, state, .. } => {
                        *key == r.key || *state == WEnum::Value(KeyState::Pressed)
                    }
                    Event::Keymap { .. }
                    | Event::Enter { .. }
                    | Event::Leave { .. }
                    | Event::RepeatInfo { .. } => true,
                    _ => false,
                }
        }) {
            bar.repeat = None;
        }
        match event {
            Event::RepeatInfo { rate, delay } => *timing = Some((rate, delay)),
            Event::Keymap { format, fd, size } => {
                layout.keymap = (format == WEnum::Value(KeymapFormat::XkbV1))
                    .then(|| keyboard::read_keymap(fd, size))
                    .flatten();
            }
            Event::Enter { surface, .. } => {
                *focus = Some(surface);
                layout.modifiers = None;
            }
            Event::Leave { surface, .. } => {
                *focus = None;
                layout.modifiers = None;
                if let Some(strip) = bar
                    .surfaces
                    .iter_mut()
                    .find(|strip| strip.layer.wl_surface() == &surface)
                {
                    strip.set_panel(None);
                }
            }
            Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                layout.modifiers = Some((
                    GroupIndex(group),
                    ModifierMask(mods_depressed | mods_latched | mods_locked),
                ));
            }
            Event::Key {
                key,
                state: WEnum::Value(state @ (KeyState::Pressed | KeyState::Repeated)),
                ..
            } => {
                if let (Some(surface), Some((symbol, ch))) = (focus.as_ref(), layout.lookup(key)) {
                    if layout.modifiers.is_some_and(|(_, m)| {
                        m.contains(ModifierMask::ALT)
                            || m.contains(ModifierMask::SUPER)
                            || m.contains(ModifierMask::CONTROL)
                    }) {
                        return;
                    }
                    let nav = bar.surfaces.iter().any(|strip| {
                        strip.layer.wl_surface() == surface
                            && match strip.panel {
                                Some(Panel::Search(_)) => {
                                    navigation(symbol) || symbol == syms::BackSpace
                                }
                                Some(Panel::Prompt(_)) => symbol == syms::BackSpace,
                                Some(Panel::Inbox { .. }) => navigation(symbol),
                                _ => false,
                            }
                    });
                    if state == KeyState::Repeated && !nav {
                        return;
                    }
                    let (rate, delay) = timing.unwrap_or((25, 400));
                    if nav && state == KeyState::Pressed && rate > 0 {
                        bar.repeat = Some(Repeat {
                            owner: keyboard.clone(),
                            surface: surface.clone(),
                            key,
                            symbol,
                            next: Instant::now() + Duration::from_millis(delay.max(0) as u64),
                            period: Duration::from_secs_f64(1. / rate.min(120) as f64),
                        });
                    }
                    bar.edit_prompt(surface, symbol, ch);
                }
            }
            _ => {}
        }
    }
}

impl PointerHandler for Bar {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            self.last_surface = Some(event.surface.clone());
            match event.kind {
                PointerEventKind::Press {
                    button: button @ (0x110 | 0x111),
                    ..
                } => self.click(&event.surface, event.position, button == 0x111),
                PointerEventKind::Leave { .. } => {
                    if let Some(strip) = self.surfaces.iter_mut().find(|s| {
                        s.layer.wl_surface() == &event.surface
                            && matches!(&s.panel, Some(Panel::Menu { menu, .. }) if !menu.header())
                    }) {
                        strip.set_panel(None);
                    }
                }
                PointerEventKind::Axis { vertical, .. }
                    if vertical.absolute != 0.0
                        && self.surfaces.iter().any(|s| {
                            s.layer.wl_surface() == &event.surface
                                && matches!(s.panel, Some(Panel::Inbox { .. }))
                        }) =>
                {
                    self.edit_prompt(
                        &event.surface,
                        if vertical.absolute > 0. {
                            syms::Down
                        } else {
                            syms::Up
                        },
                        None,
                    );
                }
                _ => {}
            }
        }
    }
}

impl ProvidesRegistryState for Bar {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }

    registry_handlers!(OutputState, SeatState);
}

delegate_compositor!(Bar);
delegate_output!(Bar);
delegate_layer!(Bar);
delegate_pointer!(Bar);
delegate_seat!(Bar);
delegate_shm!(Bar);
delegate_registry!(Bar);
