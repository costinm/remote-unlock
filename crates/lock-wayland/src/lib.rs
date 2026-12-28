// A session launcher or test harness can close its log pipe at any time.
// Reporting state must never unwind through a held session lock.
macro_rules! status_line {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

mod activity;
mod bar;
pub use bar::{activate_desktop, launch_desktop, rebuild_desktop_cache};
use lock_common::{auth, display, mic_status};
mod events;
mod idle_rpc;
mod keyboard;
mod service;
mod settings;
mod status;
mod watch;
mod wayland;
pub mod wayland_popup;
pub use lock_common::{local, request_console_unlock, request_unlock, runtime};

use anyhow::{bail, Context, Result};
use font8x8::UnicodeFonts;
use kbvm::{syms, GroupIndex, Keysym, ModifierMask};
use keyboard::KeyboardData;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    output::{OutputHandler, OutputState},
    reexports::{calloop::EventLoop, calloop_wayland_source::WaylandSource},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        touch::TouchHandler,
        Capability, SeatHandler, SeatState,
    },
    session_lock::{
        SessionLock, SessionLockHandler, SessionLockState, SessionLockSurface,
        SessionLockSurfaceConfigure,
    },
    shell::{
        xdg::{
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
            XdgShell,
        },
        WaylandSurface,
    },
    shm::{raw::RawPool, Shm, ShmHandler},
};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{
        wl_buffer, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface, wl_touch,
    },
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use zeroize::{Zeroize, Zeroizing};

struct Screen {
    output: wl_output::WlOutput,
    lock: SessionLockSurface,
    size: Option<(u32, u32)>,
}
struct Preview {
    window: Window,
    size: Option<(u32, u32)>,
    closed: bool,
}

fn use_local_socket(service_fd: Option<i32>, local_unlock: bool) -> bool {
    service_fd.is_none() || local_unlock
}

struct App {
    compositor: CompositorState,
    outputs: OutputState,
    registry: RegistryState,
    seats: SeatState,
    keyboards: Vec<(wl_seat::WlSeat, wl_keyboard::WlKeyboard)>,
    pointers: Vec<(wl_seat::WlSeat, wl_pointer::WlPointer)>,
    touches: Vec<(wl_seat::WlSeat, wl_touch::WlTouch)>,
    activity: activity::Activity,
    events: events::Events,
    shm: Shm,
    lock: Option<SessionLock>,
    screens: Vec<Screen>,
    preview: Option<Preview>,
    confirmed: bool,
    finished: bool,
    authorized: bool,
    password: Zeroizing<String>,
    compose_rejected: bool,
    verifier: Option<auth::Verifier>,
    message: &'static str,
    dirty: bool,
    capability: Option<service::Capability>,
    local: Option<local::Local>,
    host_key: String,
    ssh_hint: String,
    ip_lines: Vec<String>,
    status_at: Instant,
    display_enabled: bool,
    passive_display: bool,
    display: Option<display::Display>,
    notifications: Option<display::Display>,
    show_locked_notifications: bool,
    away: bool,
    wake_only: bool,
    display_error: bool,
    mic_state_path: Option<std::path::PathBuf>,
    mic_status: mic_status::MicStatus,
    mic_status_at: Instant,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct LockOptions {
    pub service_fd: Option<i32>,
    pub public_key: Option<PathBuf>,
    pub mic_state_path: Option<PathBuf>,
    pub local_unlock: bool,
    pub password_mode: bool,
    pub display_enabled: bool,
    pub passive_display: bool,
}

pub use bar::run;

/// One-shot locker and preview for the standalone test harness.
pub fn standalone(options: LockOptions, preview_mode: bool) -> Result<()> {
    if preview_mode
        && (options.service_fd.is_some()
            || options.public_key.is_some()
            || options.local_unlock
            || options.password_mode)
    {
        bail!("preview accepts only display options");
    }
    let settings = if preview_mode {
        settings::Settings::default()
    } else {
        settings::Settings::load()?
    };
    let mut locker = Locker::start(&settings, options, preview_mode)?;
    while !locker.dispatch(Duration::from_millis(30))? {}
    Ok(())
}

pub fn standalone_watch(args: Vec<String>) -> Result<()> {
    watch::run(settings::Settings::load()?, args)
}

struct Locker {
    conn: Connection,
    qh: QueueHandle<App>,
    event_loop: EventLoop<'static, App>,
    app: App,
}

impl Locker {
    fn set_away(&mut self, away: bool) {
        self.app.away = away;
        if away {
            self.app.clear_input();
            self.app.close_display();
        } else {
            self.wake();
        }
        self.app.dirty = true;
    }

    fn sleeping(&mut self) {
        self.app.wake_only = true;
        self.app.clear_input();
        self.app.dirty = true;
    }

    fn wake(&mut self) {
        self.app.wake_only = false;
        self.app.activity.blanked = false;
        if self.app.confirmed {
            self.app.activity.confirmed(Instant::now());
        }
        self.app.dirty = true;
    }

    fn set_locked_notifications(&mut self, show: bool) {
        if self.app.show_locked_notifications != show {
            self.app.show_locked_notifications = show;
            self.app.update_notification_receiver();
        }
    }

    fn start(
        settings: &settings::Settings,
        options: LockOptions,
        preview_mode: bool,
    ) -> Result<Self> {
        let LockOptions {
            service_fd,
            public_key,
            mic_state_path,
            local_unlock,
            password_mode,
            display_enabled,
            passive_display,
        } = options;
        // Validate all local prerequisites before requesting the session lock.
        let credentials = if !preview_mode && (password_mode || service_fd.is_none()) {
            auth::load_selected(password_mode)?
        } else {
            None
        };
        let local = if !preview_mode && use_local_socket(service_fd, local_unlock) {
            Some(local::Local::bind()?)
        } else {
            None
        };
        let capability = service_fd.map(service::Capability::inherited).transpose()?;
        let password_enabled = credentials.is_some();
        let verifier = credentials.map(auth::Verifier::new).transpose()?;
        let mut methods = Vec::new();
        if local.is_some() {
            methods.push("same-UID local command");
        }
        if capability.is_some() {
            methods.push("inherited service FD");
        }
        if let Some(v) = &verifier {
            methods.push(v.method_summary());
        }
        if !preview_mode {
            status_line!("Unlock: {}", methods.join(" + "));
        }
        let conn = wayland::connect()?;
        let (globals, event_queue) = registry_queue_init(&conn)?;
        let qh = event_queue.handle();
        let event_loop = EventLoop::<App>::try_new()?;
        let mut app = App {
            compositor: CompositorState::bind(&globals, &qh)?,
            outputs: OutputState::new(&globals, &qh),
            registry: RegistryState::new(&globals),
            seats: SeatState::new(&globals, &qh),
            keyboards: Vec::new(),
            pointers: Vec::new(),
            touches: Vec::new(),
            activity: activity::Activity::new(settings.blank),
            events: events::Events::new(settings.events.clone()),
            shm: Shm::bind(&globals, &qh)?,
            lock: None,
            screens: Vec::new(),
            preview: None,
            confirmed: false,
            finished: false,
            authorized: false,
            password: Zeroizing::new(String::with_capacity(1024)),
            compose_rejected: false,
            verifier,
            message: if password_enabled {
                "Press Enter to unlock"
            } else {
                "Waiting for unlock"
            },
            dirty: false,
            capability,
            local,
            host_key: if preview_mode {
                String::new()
            } else {
                status::fingerprint(public_key.as_deref())
            },
            ssh_hint: if preview_mode {
                String::new()
            } else {
                status::ssh_hint()
            },
            ip_lines: if preview_mode {
                Vec::new()
            } else {
                status::ip_lines()
            },
            status_at: Instant::now(),
            display_enabled: display_enabled || passive_display || preview_mode,
            notifications: None,
            show_locked_notifications: false,
            away: false,
            wake_only: false,
            passive_display,
            display: None,
            display_error: false,
            mic_status: mic_status::read(mic_state_path.as_deref()),
            mic_state_path,
            mic_status_at: Instant::now(),
        };
        if preview_mode {
            let shell = XdgShell::bind(&globals, &qh)?;
            let window = shell.create_window(
                app.compositor.create_surface(&qh),
                WindowDecorations::RequestServer,
                &qh,
            );
            window.set_title("Remote Display preview (no session lock)");
            window.set_app_id("lock-wayland-preview");
            window.set_min_size(Some((400, 240)));
            window.commit();
            app.preview = Some(Preview {
                window,
                size: None,
                closed: false,
            });
            if passive_display {
                app.open_display();
            }
        } else {
            let lock_state = SessionLockState::new(&globals, &qh);
            app.lock = Some(
                lock_state
                    .lock(&qh)
                    .context("ext-session-lock-v1 is required; no overlay fallback")?,
            );
            for output in app.outputs.outputs() {
                app.add_output(output, &qh);
            }
        }
        WaylandSource::new(conn.clone(), event_queue).insert(event_loop.handle())?;
        conn.flush().context("flush initial lock request")?;
        Ok(Self {
            conn,
            qh,
            event_loop,
            app,
        })
    }

    /// Returns true after an authorized unlock or after closing a preview.
    fn dispatch(&mut self, timeout: Duration) -> Result<bool> {
        let Self {
            conn,
            qh,
            event_loop,
            app,
        } = self;
        // Any dispatch/render/connection error exits WITHOUT an unlock request.
        // A compliant compositor keeps the session locked after client failure.
        event_loop.dispatch(timeout, app)?;
        if let Some(preview) = &app.preview {
            if preview.closed {
                return Ok(true);
            }
            app.refresh_mic_status();
            app.update_display(qh)?;
            conn.flush()?;
            return Ok(false);
        }
        if app.finished {
            bail!("compositor denied or terminated this lock");
        }
        if let Some(verifier) = &mut app.verifier {
            match verifier.tick(Instant::now()) {
                auth::Verdict::Accepted => {
                    status_line!("ACCEPTED");
                    if app.confirmed {
                        app.authorized = true;
                    }
                    app.message = "Accepted";
                    app.dirty = true;
                }
                auth::Verdict::Rejected => {
                    status_line!("REJECTED");
                    app.message = "Not accepted; try again";
                    app.dirty = true;
                }
                auth::Verdict::Redraw => {
                    app.dirty = true;
                }
                auth::Verdict::Unavailable => {
                    app.message = "Verifier unavailable; session remains locked";
                    app.dirty = true;
                }
                auth::Verdict::Idle | auth::Verdict::Pending => {}
            }
        }
        if let Some(cap) = &mut app.capability {
            if cap.poll(app.confirmed) {
                app.authorized = true;
            }
        }
        if let Some(local) = &mut app.local {
            if local.poll() {
                app.authorized = true;
            }
        }
        if app.status_at.elapsed() >= Duration::from_secs(5) {
            app.ssh_hint = status::ssh_hint();
            app.ip_lines = status::ip_lines();
            app.status_at = Instant::now();
            app.dirty = true;
        }
        if app.confirmed && app.authorized {
            app.password.zeroize();
            if let Some(verifier) = &mut app.verifier {
                verifier.reset_throttle();
            }
            app.lock.as_ref().context("missing active lock")?.unlock();
            conn.flush()?;
            conn.roundtrip()?;
            status_line!("UNLOCKED");
            app.events.send("unlocked");
            return Ok(true);
        }
        if !app.display.as_ref().is_some_and(display::Display::passive)
            && app.activity.tick(Instant::now())
        {
            app.clear_input();
            app.close_display();
            app.dirty = true;
            status_line!("BLANKED black lock surfaces");
        }
        app.refresh_mic_status();
        app.update_display(qh)?;
        conn.flush()?;
        Ok(false)
    }
}

impl App {
    fn update_notification_receiver(&mut self) {
        if self.confirmed && self.show_locked_notifications {
            match display::Display::bind(display::Mode::Notifications) {
                Ok(receiver) => self.notifications = Some(receiver),
                Err(err) => {
                    lock_common::log_error!("Lock-screen notifications unavailable: {err:#}")
                }
            }
        } else {
            self.notifications = None;
        }
        self.dirty = true;
    }

    fn refresh_mic_status(&mut self) {
        if self.mic_status_at.elapsed() < Duration::from_millis(250) {
            return;
        }
        self.mic_status_at = Instant::now();
        let next = mic_status::read(self.mic_state_path.as_deref());
        if next != self.mic_status {
            self.mic_status = next;
            self.dirty = true;
        }
    }

    fn update_display(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        if let Some(receiver) = &mut self.notifications {
            self.dirty |= matches!(receiver.poll(Instant::now()), display::Update::Redraw);
        }
        match self.display.as_mut().map(|d| d.poll(Instant::now())) {
            Some(display::Update::Close) => self.close_display(),
            Some(display::Update::Redraw) => self.dirty = true,
            Some(display::Update::Unchanged) | None => {}
        }
        if self.dirty {
            self.draw(qh)?;
            self.dirty = false;
        }
        Ok(())
    }

    fn owns_surface(&self, surface: &wl_surface::WlSurface) -> bool {
        self.screens.iter().any(|s| s.lock.wl_surface() == surface)
            || self
                .preview
                .as_ref()
                .is_some_and(|p| p.window.wl_surface() == surface)
    }

    fn input(&mut self) -> bool {
        if self.away {
            return true;
        }
        let (wake, first) = self.activity.input(Instant::now());
        let wake = std::mem::take(&mut self.wake_only) || wake;
        if first {
            self.events.send("unlock-interaction");
        }
        if wake {
            self.dirty = true;
            status_line!("WOKE still locked");
        }
        wake
    }
    fn add_output(&mut self, output: wl_output::WlOutput, qh: &QueueHandle<Self>) {
        if self.screens.iter().any(|s| s.output == output) {
            return;
        }
        if let Some(lock) = &self.lock {
            let surface = self.compositor.create_surface(qh);
            let surface = lock.create_lock_surface(surface, &output, qh);
            self.screens.push(Screen {
                output,
                lock: surface,
                size: None,
            });
        }
    }
    fn auth_busy(&self) -> bool {
        self.verifier
            .as_ref()
            .is_some_and(|v| v.is_pending() || v.is_unavailable())
    }
    fn key(&mut self, symbol: Keysym, character: Option<char>) {
        if !self.confirmed && self.preview.is_none() {
            return;
        }
        if symbol == syms::Escape
            && (self.display.is_some() || (self.preview.is_some() && self.display_error))
        {
            self.close_display();
            return;
        }
        if symbol == syms::F2 && self.display_enabled {
            self.open_display();
            return;
        }
        if self.preview.is_some()
            || self.display.is_some()
            || self.auth_busy()
            || self.verifier.is_none()
        {
            return;
        }
        if symbol == syms::Escape {
            self.clear_input();
            self.dirty = true;
            return;
        }
        if self.compose_rejected {
            return;
        }
        if keyboard::requires_compose(symbol) {
            self.password.zeroize();
            self.compose_rejected = true;
            self.message = "Compose unsupported; press Escape to retry";
            self.dirty = true;
            return;
        }
        match symbol {
            syms::Return | syms::KP_Enter => {
                if !self.password.is_empty() {
                    let now = Instant::now();
                    if let Some(verifier) = &mut self.verifier {
                        if !verifier.can_submit(now) {
                            self.message = "Wait before retrying";
                            self.dirty = true;
                            return;
                        }
                        let password = std::mem::replace(
                            &mut self.password,
                            Zeroizing::new(String::with_capacity(1024)),
                        );
                        match verifier.submit(password, now) {
                            auth::SubmitOutcome::Accepted => {
                                status_line!("ACCEPTED");
                                if self.confirmed {
                                    self.authorized = true;
                                }
                                self.message = "Accepted";
                            }
                            auth::SubmitOutcome::Pending => {
                                self.message = "Checking...";
                            }
                            auth::SubmitOutcome::Rejected => {
                                status_line!("REJECTED");
                                self.message = "Not accepted; try again";
                            }
                            auth::SubmitOutcome::Blocked => {
                                self.message = "Wait before retrying";
                            }
                            auth::SubmitOutcome::Unavailable => {
                                self.message = "Verifier unavailable; session remains locked";
                            }
                        }
                    }
                }
            }
            syms::BackSpace => {
                if let Some((index, _)) = self.password.char_indices().next_back() {
                    self.password[index..].zeroize();
                    self.password.truncate(index);
                }
            }
            _ => {
                if let Some(character) = character {
                    if !character.is_control() && self.password.len() + character.len_utf8() <= 1024
                    {
                        self.password.push(character);
                    }
                }
            }
        }
        self.dirty = true;
    }
    fn open_display(&mut self) {
        if self.away
            || (!self.confirmed && self.preview.is_none())
            || !self.display_enabled
            || self.display.is_some()
            || self.auth_busy()
        {
            return;
        }
        self.clear_input();
        self.display_error = false;
        let mode = match (self.passive_display, self.preview.is_some()) {
            (true, true) => display::Mode::PassivePreview,
            (true, false) => display::Mode::Passive,
            (false, true) => display::Mode::Preview,
            (false, false) => display::Mode::Lock,
        };
        match display::Display::bind(mode) {
            Ok(display) => self.display = Some(display),
            Err(err) => {
                lock_common::log_error!("Remote Display unavailable: {err:#}");
                self.display_error = true;
            }
        }
        self.dirty = true;
    }
    fn close_display(&mut self) {
        self.display = None;
        self.display_error = false;
        self.dirty = true;
    }
    fn select_tab(&mut self, surface: &wl_surface::WlSurface, (x, y): (f64, f64)) {
        if !self.owns_surface(surface) || !(0.0..40.0).contains(&y) {
            return;
        }
        if (0.0..144.0).contains(&x) && (self.display.is_some() || self.display_error) {
            self.close_display();
        } else if (144.0..480.0).contains(&x) {
            self.open_display();
        }
    }
    fn clear_input(&mut self) {
        self.password.zeroize();
        if std::mem::take(&mut self.compose_rejected) {
            self.message = "Press Enter to unlock";
        }
    }
    fn draw(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        if let Some(preview) = &self.preview {
            if let Some((w, h)) = preview.size {
                self.draw_surface(qh, preview.window.wl_surface(), w, h, true)?;
            }
            return Ok(());
        }
        for screen in &self.screens {
            let Some((w, h)) = screen.size else { continue };
            self.draw_surface(qh, screen.lock.wl_surface(), w, h, false)?;
        }
        Ok(())
    }

    fn draw_surface(
        &self,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        w: u32,
        h: u32,
        preview: bool,
    ) -> Result<()> {
        if w == 0
            || h == 0
            || w > i32::MAX as u32 / 4
            || h > i32::MAX as u32
            || u64::from(w) * u64::from(h) > 64 * 1024 * 1024
        {
            bail!("unusable surface dimensions");
        }
        let bytes = u64::from(w) * u64::from(h) * 4;
        let mut pool = RawPool::new(bytes as usize, &self.shm)?;
        let canvas = pool.mmap();
        let blanked = self.activity.blanked || self.away;
        for pixel in canvas.chunks_exact_mut(4) {
            let color = if blanked {
                0xff000000u32
            } else {
                0xff14202au32
            };
            pixel.copy_from_slice(&color.to_ne_bytes());
        }
        if !blanked {
            fill_rows(canvas, w, h, 0, 40, 0xff243c50);
            text(
                canvas,
                w,
                h,
                16,
                12,
                if preview { "Back" } else { "Unlock" },
            );
            if self.display_enabled {
                text(canvas, w, h, 144, 12, "F2 Remote Display");
            }
            draw_mic_badge(canvas, w, h, &self.mic_status);
        }
        if preview {
            if let Some(display) = &self.display {
                draw_display(canvas, w, h, display, "PREVIEW (NO SESSION LOCK)");
            } else {
                text(canvas, w, h, 16, 56, "PREVIEW (NO SESSION LOCK)");
                text(
                    canvas,
                    w,
                    h,
                    32,
                    80,
                    if self.display_error {
                        "Receiver unavailable"
                    } else {
                        "F2 to open receiver"
                    },
                );
            }
        } else if !blanked && self.display.is_none() {
            let title = if self.confirmed {
                "DESKTOP LOCKED"
            } else {
                "LOCKING..."
            };
            text(canvas, w, h, 32, 56, title);
            text(
                canvas,
                w,
                h,
                32,
                80,
                if self.display_error {
                    "Remote Display unavailable; still locked"
                } else {
                    self.message
                },
            );
            if let Some(verifier) = &self.verifier {
                if let Some(challenge) = verifier.challenge() {
                    text(canvas, w, h, 32, 104, &format!("OCRA: {challenge}"));
                }
                text(canvas, w, h, 32, 128, verifier.prompt_label());
                // Blank until input; fixed indicator never reveals its length.
                text(
                    canvas,
                    w,
                    h,
                    240,
                    128,
                    status::password_indicator(self.password.is_empty()),
                );
            }
            if self.local.is_some() {
                text(canvas, w, h, 32, 176, "Unlock over SSH:");
                text(canvas, w, h, 32, 200, &self.ssh_hint);
                text(canvas, w, h, 32, 228, &self.host_key);
                text(canvas, w, h, 32, 260, "IP addresses:");
                draw_ip_lines(canvas, w, h, 48, 284, &self.ip_lines);
            } else if self.capability.is_some() {
                text(canvas, w, h, 32, 176, "Unlock through your session service");
                text(canvas, w, h, 32, 216, &self.host_key);
                text(canvas, w, h, 32, 248, "IP addresses:");
                draw_ip_lines(canvas, w, h, 48, 272, &self.ip_lines);
            } else {
                text(canvas, w, h, 32, 216, &self.host_key);
            }
            if let Some(receiver) = &self.notifications {
                if !receiver.text.is_empty() {
                    let y = 320 + self.ip_lines.len().min(64) as u32 * 20;
                    text(canvas, w, h, 32, y, "Notifications");
                    for (index, line) in receiver.text.lines().take(32).enumerate() {
                        let y = y + 24 + index as u32 * 16;
                        if y >= h {
                            break;
                        }
                        text(canvas, w, h, 32, y, line);
                    }
                }
            }
        } else if !blanked {
            if let Some(display) = &self.display {
                draw_display(canvas, w, h, display, "LOCKED | Esc: back");
            }
        }
        let buffer = pool.create_buffer(
            0,
            w as i32,
            h as i32,
            w as i32 * 4,
            wl_shm::Format::Argb8888,
            (),
            qh,
        );
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, w as i32, h as i32);
        surface.commit();
        buffer.destroy();
        Ok(())
    }
}

fn draw_ip_lines(canvas: &mut [u8], w: u32, h: u32, x: u32, start_y: u32, lines: &[String]) {
    if lines.is_empty() {
        if start_y + 18 <= h {
            text(canvas, w, h, x, start_y, "unavailable");
        }
        return;
    }
    for (index, line) in lines.iter().enumerate() {
        let y = start_y + index as u32 * 20;
        if y + 18 > h {
            break;
        }
        text(canvas, w, h, x, y, line);
    }
}

fn fill_rows(canvas: &mut [u8], w: u32, h: u32, start: u32, end: u32, color: u32) {
    let row = w as usize * 4;
    for pixel in canvas[start.min(h) as usize * row..end.min(h) as usize * row].chunks_exact_mut(4)
    {
        pixel.copy_from_slice(&color.to_ne_bytes());
    }
}

fn fill_rect(canvas: &mut [u8], w: u32, h: u32, x0: u32, y0: u32, x1: u32, y1: u32, color: u32) {
    let x0 = x0.min(w);
    let x1 = x1.min(w);
    for y in y0.min(h)..y1.min(h) {
        let row_start = (y as usize * w as usize + x0 as usize) * 4;
        let row_end = (y as usize * w as usize + x1 as usize) * 4;
        for pixel in canvas[row_start..row_end].chunks_exact_mut(4) {
            pixel.copy_from_slice(&color.to_ne_bytes());
        }
    }
}

fn draw_mic_badge(canvas: &mut [u8], w: u32, h: u32, status: &mic_status::MicStatus) {
    let bg = match status.state {
        mic_status::MicState::Off => return,
        mic_status::MicState::Armed => 0xff8a5a10u32,
        mic_status::MicState::InUse => 0xffb82424u32,
    };
    let Some(full) = status.badge_text() else {
        return;
    };
    let Some(compact) = status.compact_badge_text() else {
        return;
    };
    let full_w = full.len() as u32 * 16 + 24;
    let compact_w = compact.len() as u32 * 16 + 24;
    let (label, badge_w) = if w >= 420 + full_w + 16 {
        (full.as_str(), full_w)
    } else if w >= badge_min_width(compact_w) {
        (compact, compact_w)
    } else {
        return;
    };
    let x = w.saturating_sub(badge_w + 8);
    fill_rect(canvas, w, h, x, 4, x + badge_w, 36, bg);
    text(canvas, w, h, x + 12, 12, label);
}

fn badge_min_width(badge_w: u32) -> u32 {
    badge_w + 16
}

const CONTENT_Y: u32 = 176;

fn draw_display(canvas: &mut [u8], w: u32, h: u32, display: &display::Display, title: &str) {
    text(canvas, w, h, 16, 48, title);
    text(
        canvas,
        w,
        h,
        16,
        72,
        if display.connected() {
            "Connected | view only"
        } else if display.passive() {
            "Waiting for SSH sender | view only"
        } else {
            "Waiting for SSH sender (30s)"
        },
    );
    let url_width = ((w.saturating_sub(32) / 16) as usize).clamp(1, 120);
    for (i, part) in display.url.as_bytes().chunks(url_width).take(3).enumerate() {
        // bind() permits ASCII only; splitting does not break code points.
        if let Ok(part) = std::str::from_utf8(part) {
            text(canvas, w, h, 16, 96 + i as u32 * 16, part);
        }
    }
    text(canvas, w, h, 16, 150, "UNTRUSTED REMOTE TEXT");
    draw_display_content(canvas, w, h, &display.text);
}

fn draw_display_content(canvas: &mut [u8], w: u32, h: u32, content: &str) {
    if h <= CONTENT_Y {
        return;
    }
    fill_rows(canvas, w, h, CONTENT_Y, h, 0xff0a1118);
    let body = &mut canvas[CONTENT_Y as usize * w as usize * 4..];
    let height = h - CONTENT_Y;
    let rows = (height.saturating_sub(8) / 16).min(32) as usize;
    let cols = (w.saturating_sub(32) / 16).min(120) as usize;
    for (i, line) in content.split('\n').take(rows).enumerate() {
        // Decoder output is ASCII; clip at a byte/character boundary.
        text(
            body,
            w,
            height,
            16,
            8 + i as u32 * 16,
            line.get(..line.len().min(cols)).unwrap_or_default(),
        );
    }
}
fn text(canvas: &mut [u8], w: u32, h: u32, x: u32, y: u32, value: &str) {
    for (i, ch) in value.chars().take(120).enumerate() {
        let glyph = font8x8::BASIC_FONTS.get(ch).unwrap_or([0; 8]);
        for (gy, row) in glyph.iter().enumerate() {
            for gx in 0..8 {
                if row & (1 << gx) == 0 {
                    continue;
                }
                for dy in 0..2 {
                    for dx in 0..2 {
                        let px = x + i as u32 * 16 + gx * 2 + dx;
                        let py = y + gy as u32 * 2 + dy;
                        if px < w && py < h {
                            let offset = ((py * w + px) * 4) as usize;
                            canvas[offset..offset + 4]
                                .copy_from_slice(&0xffe0e8f0u32.to_ne_bytes());
                        }
                    }
                }
            }
        }
    }
}

impl SessionLockHandler for App {
    fn locked(&mut self, _: &Connection, _: &QueueHandle<Self>, _: SessionLock) {
        // From here on an error must never be treated as a denied request.
        self.confirmed = true;
        // Reject capability traffic queued before the compositor confirmed locking.
        if let Some(cap) = &mut self.capability {
            cap.poll(false);
        }
        if let Some(local) = &mut self.local {
            if local.activate().is_err() {
                self.finished = true;
                return;
            }
        }
        self.activity.confirmed(Instant::now());
        self.update_notification_receiver();
        if self.passive_display {
            self.open_display();
        }
        self.events.send("locked");
        self.dirty = true;
        status_line!("LOCKED outputs={}", self.screens.len());
        if self.keyboards.iter().any(|(_, keyboard)| {
            keyboard
                .data::<KeyboardData>()
                .is_some_and(|data| data.lock().unwrap().focused)
        }) {
            status_line!("INPUT_READY");
        }
    }
    fn finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: SessionLock) {
        self.finished = true;
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: SessionLockSurface,
        config: SessionLockSurfaceConfigure,
        _: u32,
    ) {
        if let Some(s) = self
            .screens
            .iter_mut()
            .find(|s| s.lock.wl_surface() == surface.wl_surface())
        {
            s.size = Some(config.new_size);
            self.dirty = true;
        }
    }
}
impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        if let Some(preview) = &mut self.preview {
            preview.closed = true;
            self.close_display();
        }
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &Window,
        config: WindowConfigure,
        _: u32,
    ) {
        if let Some(preview) = &mut self.preview {
            let (w, h) = preview.size.unwrap_or((800, 480));
            preview.size = Some((
                config.new_size.0.map_or(w, |size| size.get()),
                config.new_size.1.map_or(h, |size| size.get()),
            ));
            self.dirty = true;
        }
    }
}
impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        self.add_output(output, qh);
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.screens.retain(|s| s.output != output);
    }
}
impl SeatHandler for App {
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
        if cap == Capability::Keyboard && !self.keyboards.iter().any(|(s, _)| *s == seat) {
            let keyboard = seat.get_keyboard(qh, KeyboardData::default());
            self.keyboards.push((seat.clone(), keyboard));
        }
        if cap == Capability::Pointer && !self.pointers.iter().any(|(s, _)| *s == seat) {
            if let Ok(pointer) = self.seats.get_pointer(qh, &seat) {
                self.pointers.push((seat.clone(), pointer));
            }
        }
        if cap == Capability::Touch && !self.touches.iter().any(|(s, _)| *s == seat) {
            if let Ok(touch) = self.seats.get_touch(qh, &seat) {
                self.touches.push((seat, touch));
            }
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard {
            self.remove_keyboard(&seat);
        }
        if cap == Capability::Pointer {
            self.remove_pointer(&seat);
        }
        if cap == Capability::Touch {
            self.remove_touch(&seat);
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.remove_keyboard(&seat);
        self.remove_pointer(&seat);
        self.remove_touch(&seat);
    }
}
impl App {
    fn remove_pointer(&mut self, seat: &wl_seat::WlSeat) {
        self.pointers.retain(|(s, p)| {
            if s == seat {
                p.release();
                false
            } else {
                true
            }
        });
    }
    fn remove_touch(&mut self, seat: &wl_seat::WlSeat) {
        self.touches.retain(|(s, t)| {
            if s == seat {
                t.release();
                false
            } else {
                true
            }
        });
    }
    fn remove_keyboard(&mut self, seat: &wl_seat::WlSeat) {
        self.keyboards.retain(|(s, k)| {
            if s == seat {
                if k.version() >= 3 {
                    k.release();
                }
                false
            } else {
                true
            }
        });
        self.clear_input();
        self.dirty = true;
    }
}
impl Dispatch<wl_keyboard::WlKeyboard, KeyboardData> for App {
    fn event(
        app: &mut Self,
        keyboard: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        data: &KeyboardData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_keyboard::{Event, KeyState, KeymapFormat};

        // Ignore queued events from a removed seat/keyboard.
        if !app.keyboards.iter().any(|(_, k)| k == keyboard) {
            return;
        }
        let mut data = data.lock().unwrap();
        match event {
            Event::Keymap { format, fd, size } => {
                data.keymap = if (app.verifier.is_some() || app.display_enabled)
                    && format == WEnum::Value(KeymapFormat::XkbV1)
                {
                    keyboard::read_keymap(fd, size)
                } else {
                    None
                };
                if app.verifier.is_some() {
                    if data.keymap.is_none() {
                        app.clear_input();
                        app.message = "Keyboard layout unavailable; use another unlock method";
                    } else if app.password.is_empty() && !app.auth_busy() && !app.compose_rejected {
                        app.message = "Press Enter to unlock";
                    }
                    app.dirty = true;
                }
            }
            Event::Enter { surface, .. } => {
                data.focused = app.owns_surface(&surface);
                data.modifiers = None;
                if app.confirmed && data.focused {
                    status_line!("INPUT_READY");
                } else if app.preview.is_some() && data.focused {
                    status_line!("PREVIEW_INPUT_READY");
                }
            }
            Event::Leave { .. } => {
                data.focused = false;
                data.modifiers = None;
                app.clear_input();
                app.dirty = true;
            }
            Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                data.modifiers = Some((
                    GroupIndex(group),
                    ModifierMask(mods_depressed | mods_latched | mods_locked),
                ));
            }
            Event::Key {
                key,
                state: WEnum::Value(KeyState::Pressed),
                ..
            } if data.focused => {
                // The first press wakes only. No repeat is generated, and
                // compositor-generated repeat states are ignored.
                if !app.input() {
                    if let Some((symbol, character)) = data.lookup(key) {
                        app.key(symbol, character);
                    }
                }
            }
            Event::Key {
                state: WEnum::Value(KeyState::Released),
                ..
            } if data.focused => {
                app.input();
            }
            _ => {}
        }
    }
}
impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        if events.iter().any(|e| {
            !matches!(
                e.kind,
                PointerEventKind::Enter { .. } | PointerEventKind::Leave { .. }
            )
        }) {
            let woke = self.input();
            if !woke {
                for event in events {
                    if matches!(event.kind, PointerEventKind::Press { button: 0x110, .. }) {
                        self.select_tab(&event.surface, event.position);
                    }
                }
            }
        }
    }
}
impl TouchHandler for App {
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        _: u32,
        surface: wl_surface::WlSurface,
        _: i32,
        position: (f64, f64),
    ) {
        if !self.input() {
            self.select_tab(&surface, position);
        }
    }
    fn up(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        _: u32,
        _: i32,
    ) {
        self.input();
    }
    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        _: i32,
        _: (f64, f64),
    ) {
        self.input();
    }
    fn shape(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: i32,
        _: f64,
        _: f64,
    ) {
    }
    fn orientation(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: i32,
        _: f64,
    ) {
    }
    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch) {}
}
impl CompositorHandler for App {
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
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
}
impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}
impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}
smithay_client_toolkit::delegate_compositor!(App);
smithay_client_toolkit::delegate_output!(App);
smithay_client_toolkit::delegate_session_lock!(App);
smithay_client_toolkit::delegate_xdg_shell!(App);
smithay_client_toolkit::delegate_xdg_window!(App);
smithay_client_toolkit::delegate_seat!(App);
smithay_client_toolkit::delegate_pointer!(App);
smithay_client_toolkit::delegate_touch!(App);
smithay_client_toolkit::delegate_shm!(App);
smithay_client_toolkit::delegate_registry!(App);
wayland_client::delegate_noop!(App: ignore wl_buffer::WlBuffer);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_is_private_unless_local_explicitly_selected() {
        assert!(use_local_socket(None, false));
        assert!(use_local_socket(None, true));
        assert!(!use_local_socket(Some(3), false));
        assert!(use_local_socket(Some(3), true));
    }

    #[test]
    fn remote_content_cannot_write_into_local_chrome() {
        let w = 96;
        let h = CONTENT_Y + 40;
        let mut canvas = vec![0x55; (w * h * 4) as usize];
        let content = "REMOTE".repeat(100) + &"\nMORE".repeat(40);
        let boundary = (w * CONTENT_Y * 4) as usize;
        draw_display_content(&mut canvas, w, h, &content);
        assert!(canvas[..boundary].iter().all(|&b| b == 0x55));
        assert!(canvas[boundary..]
            .chunks_exact(4)
            .any(|pixel| pixel == 0xffe0e8f0u32.to_ne_bytes()));
        let mut small_canvas = vec![0x55; boundary];
        draw_display_content(&mut small_canvas, w, CONTENT_Y, &content);
        assert!(small_canvas.iter().all(|&b| b == 0x55));
    }

    #[test]
    fn mic_badge_renders_only_inside_top_chrome() {
        let w = 960;
        let h = 80;
        let base = vec![0x11; (w * h * 4) as usize];

        let mut off_canvas = base.clone();
        draw_mic_badge(&mut off_canvas, w, h, &mic_status::MicStatus::off());
        assert_eq!(off_canvas, base);

        let mut armed_canvas = base.clone();
        draw_mic_badge(
            &mut armed_canvas,
            w,
            h,
            &mic_status::MicStatus {
                state: mic_status::MicState::Armed,
                label: Some("kitchen".into()),
            },
        );
        let top_boundary = (w * 40 * 4) as usize;
        assert!(armed_canvas[..top_boundary]
            .chunks_exact(4)
            .any(|px| px == 0xff8a5a10u32.to_ne_bytes()));
        assert!(armed_canvas[top_boundary..].iter().all(|&b| b == 0x11));

        let mut active_canvas = base;
        draw_mic_badge(
            &mut active_canvas,
            w,
            h,
            &mic_status::MicStatus {
                state: mic_status::MicState::InUse,
                label: Some("headset".into()),
            },
        );
        assert!(active_canvas[..top_boundary]
            .chunks_exact(4)
            .any(|px| px == 0xffb82424u32.to_ne_bytes()));
        assert!(active_canvas[top_boundary..].iter().all(|&b| b == 0x11));
    }
}
