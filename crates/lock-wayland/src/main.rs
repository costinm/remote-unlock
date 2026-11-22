mod activity;
mod auth;
mod events;
mod ipc;
mod local;
mod runtime;
mod service;
mod settings;
mod status;
mod watch;
mod wayland;

use anyhow::{bail, Context, Result};
use font8x8::UnicodeFonts;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    output::{OutputHandler, OutputState},
    reexports::{calloop::EventLoop, calloop_wayland_source::WaylandSource},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        touch::TouchHandler,
        Capability, SeatHandler, SeatState,
    },
    session_lock::{
        SessionLock, SessionLockHandler, SessionLockState, SessionLockSurface,
        SessionLockSurfaceConfigure,
    },
    shm::{raw::RawPool, Shm, ShmHandler},
};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{
        wl_buffer, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface, wl_touch,
    },
    Connection, QueueHandle,
};
use zeroize::{Zeroize, Zeroizing};

struct Screen {
    output: wl_output::WlOutput,
    lock: SessionLockSurface,
    size: Option<(u32, u32)>,
}
struct Verifier {
    attempts: mpsc::SyncSender<Zeroizing<String>>,
    verdicts: mpsc::Receiver<bool>,
}

const USAGE: &str = "usage: lock-wayland init | unlock | lock | watch [--password] [--local-unlock] [--service-fd N] [--ssh-host-public-key PATH]
watch: opt-in compositor idle locking; accepts lock options except --service-fd.
LOCK_WAYLAND_IDLE_SECONDS: watch only; unset/0 disables auto-lock.
LOCK_WAYLAND_BLANK_SECONDS: lock surface inactivity; unset/0 disables black blank.
LOCK_WAYLAND_EVENT_SOCKET: optional absolute UNIX datagram sink (best effort).
Default: same-UID local socket plus desktop.age passphrase if enrolled with init.
Use `lock-wayland unlock` from an authorized session; no Wayland environment needed.
Runtime: XDG_RUNTIME_DIR or /run/user/<effective UID>; display defaults to wayland-0.
--password: require the enrolled desktop.age passphrase alternative (enroll with init).
--service-fd N: private inherited capability only, unless --local-unlock also selects the socket.
Service mode reads no credential unless --password is selected; never uses disk recovery.";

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
    wake_keys: Vec<(wl_keyboard::WlKeyboard, u32)>,
    activity: activity::Activity,
    events: events::Events,
    shm: Shm,
    lock: Option<SessionLock>,
    screens: Vec<Screen>,
    confirmed: bool,
    keyboard_focused: bool,
    finished: bool,
    authorized: bool,
    password: Zeroizing<String>,
    verifier: Option<Verifier>,
    pending: bool,
    retry_at: Instant,
    message: &'static str,
    dirty: bool,
    capability: Option<service::Capability>,
    local: Option<local::Local>,
    host_key: String,
    ssh_hint: Vec<String>,
    status_at: Instant,
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_else(|| "lock".into());
    let mut service_fd = None;
    let mut public_key = None;
    let mut local_unlock = false;
    let mut password_mode = false;
    if command == "--help" || command == "-h" {
        println!("{USAGE}");
        return Ok(());
    }
    while let Some(arg) = args.next() {
        if arg == "--help" || arg == "-h" {
            println!("{USAGE}");
            return Ok(());
        }
        if arg == "--password" && !password_mode {
            password_mode = true;
            continue;
        }
        if arg == "--local-unlock" && !local_unlock {
            local_unlock = true;
            continue;
        }
        if arg == "--ssh-host-public-key" && public_key.is_none() {
            public_key = Some(std::path::PathBuf::from(
                args.next().context("missing public key path")?,
            ));
            continue;
        }
        if arg != "--service-fd" || service_fd.is_some() {
            bail!("{USAGE}");
        }
        service_fd = Some(args.next().context("missing service FD")?.parse::<i32>()?);
    }
    if command == "unlock" {
        if service_fd.is_some() || public_key.is_some() || local_unlock || password_mode {
            bail!("unlock does not accept options");
        }
        return local::unlock();
    }
    if command == "init" {
        if service_fd.is_some() || public_key.is_some() || local_unlock || password_mode {
            bail!("init does not accept lock options");
        }
        return auth::initialize(&auth::credential_path()?);
    }
    if command == "watch" {
        if service_fd.is_some() {
            bail!("watch does not accept --service-fd; private capabilities are one-lock only");
        }
        return watch::run(
            settings::Settings::load()?,
            std::env::args().skip(2).collect(),
        );
    }
    if command != "lock" {
        bail!("{USAGE}");
    }
    let settings = settings::Settings::load()?;
    // Validate all local prerequisites before requesting the session lock.
    let credential = if password_mode || service_fd.is_none() {
        auth::selected(&auth::credential_path()?, password_mode)?
    } else {
        None
    };
    let local = if use_local_socket(service_fd, local_unlock) {
        Some(local::Local::bind()?)
    } else {
        None
    };
    let capability = service_fd.map(service::Capability::inherited).transpose()?;
    let password_enabled = credential.is_some();
    let verifier = if let Some(credential) = credential {
        let (attempts, requests) = mpsc::sync_channel(1);
        let (responses, verdicts) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("desktop-age-verifier".into())
            .spawn(move || {
                while let Ok(password) = requests.recv() {
                    if responses.send(auth::verify(&credential, password)).is_err() {
                        break;
                    }
                }
            })?;
        Some(Verifier { attempts, verdicts })
    } else {
        None
    };
    let mut methods = Vec::new();
    if local.is_some() {
        methods.push("same-UID local command");
    }
    if capability.is_some() {
        methods.push("inherited service FD");
    }
    if verifier.is_some() {
        methods.push("desktop passphrase");
    }
    let unlock_methods = format!("Unlock: {}", methods.join(" + "));
    println!("{unlock_methods}");
    let conn = wayland::connect()?;
    let (globals, event_queue) = registry_queue_init(&conn)?;
    let qh = event_queue.handle();
    let mut event_loop = EventLoop::<App>::try_new()?;
    let mut app = App {
        compositor: CompositorState::bind(&globals, &qh)?,
        outputs: OutputState::new(&globals, &qh),
        registry: RegistryState::new(&globals),
        seats: SeatState::new(&globals, &qh),
        keyboards: Vec::new(),
        pointers: Vec::new(),
        touches: Vec::new(),
        wake_keys: Vec::new(),
        activity: activity::Activity::new(settings.blank),
        events: events::Events::new(settings.events),
        shm: Shm::bind(&globals, &qh)?,
        lock: None,
        screens: Vec::new(),
        confirmed: false,
        keyboard_focused: false,
        finished: false,
        authorized: false,
        password: Zeroizing::new(String::with_capacity(1024)),
        verifier,
        pending: false,
        retry_at: Instant::now(),
        message: if password_enabled {
            "Press Enter to unlock"
        } else {
            "Waiting for unlock"
        },
        dirty: false,
        capability,
        local,
        host_key: status::fingerprint(public_key.as_deref()),
        ssh_hint: status::ssh_hint(),
        status_at: Instant::now(),
    };
    let lock_state = SessionLockState::new(&globals, &qh);
    app.lock = Some(
        lock_state
            .lock(&qh)
            .context("ext-session-lock-v1 is required; no overlay fallback")?,
    );
    for output in app.outputs.outputs() {
        app.add_output(output, &qh);
    }
    WaylandSource::new(conn.clone(), event_queue).insert(event_loop.handle())?;
    loop {
        // Any dispatch/render/connection error exits WITHOUT an unlock request.
        // A compliant compositor keeps the session locked after client failure.
        event_loop.dispatch(Duration::from_millis(30), &mut app)?;
        if app.finished {
            bail!("compositor denied or terminated this lock");
        }
        match app.verifier.as_ref().map(|v| v.verdicts.try_recv()) {
            Some(Ok(accepted)) => {
                println!("{}", if accepted { "ACCEPTED" } else { "REJECTED" });
                app.pending = false;
                if accepted && app.confirmed {
                    app.authorized = true;
                }
                app.message = if accepted {
                    "Accepted"
                } else {
                    "Not accepted; try again"
                };
                app.retry_at = Instant::now() + Duration::from_secs(1);
                app.dirty = true;
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                app.pending = true;
                app.message = "Verifier unavailable; session remains locked";
                app.dirty = true;
            }
            Some(Err(mpsc::TryRecvError::Empty)) | None => {}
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
            app.status_at = Instant::now();
            app.dirty = true;
        }
        if app.confirmed && app.authorized {
            app.password.zeroize();
            app.lock.as_ref().context("missing active lock")?.unlock();
            conn.flush()?;
            conn.roundtrip()?;
            println!("UNLOCKED");
            app.events.send("unlocked");
            return Ok(());
        }
        if app.activity.tick(Instant::now()) {
            app.password.zeroize();
            app.dirty = true;
            println!("BLANKED black lock surfaces");
        }
        if app.dirty {
            app.draw(&qh)?;
            app.dirty = false;
        }
        conn.flush()?;
    }
}

impl App {
    fn input(&mut self) -> bool {
        let (wake, first) = self.activity.input(Instant::now());
        if first {
            self.events.send("unlock-interaction");
        }
        if wake {
            self.dirty = true;
            println!("WOKE still locked");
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
    fn key(&mut self, mut event: KeyEvent) {
        if !self.confirmed || self.pending || self.verifier.is_none() {
            if let Some(s) = &mut event.utf8 {
                s.zeroize();
            }
            return;
        }
        match event.keysym {
            Keysym::Return | Keysym::KP_Enter => {
                if !self.password.is_empty() && Instant::now() >= self.retry_at {
                    let password = std::mem::replace(
                        &mut self.password,
                        Zeroizing::new(String::with_capacity(1024)),
                    );
                    if self
                        .verifier
                        .as_ref()
                        .is_some_and(|v| v.attempts.try_send(password).is_ok())
                    {
                        self.pending = true;
                        self.message = "Checking...";
                    } else {
                        self.message = "Verifier unavailable";
                    }
                }
            }
            Keysym::Escape => self.password.zeroize(),
            Keysym::BackSpace => {
                if let Some((index, _)) = self.password.char_indices().next_back() {
                    let shorter = Zeroizing::new(self.password[..index].to_owned());
                    self.password = shorter; // old allocation is zeroized on drop
                }
            }
            _ => {
                if let Some(text) = &event.utf8 {
                    if !text.chars().any(char::is_control)
                        && self.password.len() + text.len() <= 1024
                    {
                        self.password.push_str(text);
                    }
                }
            }
        }
        if let Some(s) = &mut event.utf8 {
            s.zeroize();
        }
        self.dirty = true;
    }
    fn draw(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        for screen in &self.screens {
            let Some((w, h)) = screen.size else { continue };
            let bytes = u64::from(w) * u64::from(h) * 4;
            if w == 0
                || h == 0
                || w > i32::MAX as u32 / 4
                || h > i32::MAX as u32
                || bytes > 256 * 1024 * 1024
            {
                bail!("unusable lock surface dimensions");
            }
            let mut pool = RawPool::new(bytes as usize, &self.shm)?;
            let canvas = pool.mmap();
            for pixel in canvas.chunks_exact_mut(4) {
                let color = if self.activity.blanked {
                    0xff000000u32
                } else {
                    0xff14202au32
                };
                pixel.copy_from_slice(&color.to_ne_bytes());
            }
            if !self.activity.blanked {
                let title = if self.confirmed {
                    "DESKTOP LOCKED"
                } else {
                    "LOCKING..."
                };
                text(canvas, w, h, 32, 40, title);
                text(canvas, w, h, 32, 80, self.message);
                if self.verifier.is_some() {
                    text(canvas, w, h, 32, 120, "Password");
                    // Blank until input; fixed indicator never reveals its length.
                    text(
                        canvas,
                        w,
                        h,
                        192,
                        120,
                        status::password_indicator(self.password.is_empty()),
                    );
                }
                if self.local.is_some() {
                    text(canvas, w, h, 32, 176, "Unlock over SSH:");
                    for (index, line) in self.ssh_hint.iter().enumerate() {
                        text(canvas, w, h, 32, 208 + index as u32 * 24, line);
                    }
                } else if self.capability.is_some() {
                    text(canvas, w, h, 32, 176, "Unlock through your session service");
                }
                text(canvas, w, h, 32, 288, &self.host_key);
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
            let surface = screen.lock.wl_surface();
            surface.attach(Some(&buffer), 0, 0);
            surface.damage_buffer(0, 0, w as i32, h as i32);
            surface.commit();
            buffer.destroy();
        }
        Ok(())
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
        self.confirmed = true;
        self.activity.confirmed(Instant::now());
        self.events.send("locked");
        self.dirty = true;
        println!("LOCKED outputs={}", self.screens.len());
        if self.keyboard_focused {
            println!("INPUT_READY");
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
            match self.seats.get_keyboard(qh, &seat, None) {
                Ok(k) => self.keyboards.push((seat.clone(), k)),
                Err(_) => {
                    self.message = "Keyboard unavailable";
                    self.dirty = true;
                }
            }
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
        self.keyboard_focused = false;
        self.keyboards.retain(|(s, k)| {
            if s == seat {
                self.wake_keys.retain(|(keyboard, _)| keyboard != k);
                k.release();
                false
            } else {
                true
            }
        });
        self.password.zeroize();
        self.dirty = true;
    }
}
impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.keyboard_focused = true;
        // Lock confirmation alone does not mean the seat has delivered focus.
        // This status is readiness only, never an authorization decision.
        if self.confirmed {
            println!("INPUT_READY");
        }
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        self.keyboard_focused = false;
        self.password.zeroize();
        self.dirty = true;
    }
    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        _: u32,
        mut event: KeyEvent,
    ) {
        if self.input() {
            self.wake_keys.push((keyboard.clone(), event.raw_code));
            if let Some(s) = &mut event.utf8 {
                s.zeroize();
            }
            return;
        }
        self.key(event);
    }
    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        _: u32,
        mut event: KeyEvent,
    ) {
        if self
            .wake_keys
            .iter()
            .any(|(k, code)| k == keyboard && *code == event.raw_code)
        {
            if let Some(s) = &mut event.utf8 {
                s.zeroize();
            }
            return;
        }
        if self.input() {
            self.wake_keys.push((keyboard.clone(), event.raw_code));
            if let Some(s) = &mut event.utf8 {
                s.zeroize();
            }
            return;
        }
        self.key(event);
    }
    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        _: u32,
        mut event: KeyEvent,
    ) {
        self.input();
        self.wake_keys
            .retain(|(k, code)| k != keyboard || *code != event.raw_code);
        if let Some(s) = &mut event.utf8 {
            s.zeroize();
        }
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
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
            self.input();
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
        _: wl_surface::WlSurface,
        _: i32,
        _: (f64, f64),
    ) {
        self.input();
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
smithay_client_toolkit::delegate_seat!(App);
smithay_client_toolkit::delegate_keyboard!(App);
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
}
