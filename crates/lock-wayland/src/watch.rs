//! Per-seat compositor idle notifications, never a keyboard/input monitor.
use anyhow::{bail, Context, Result};
use smithay_client_toolkit::{
    reexports::{
        calloop::EventLoop,
        calloop_wayland_source::WaylandSource,
        protocols::ext::idle_notify::v1::client::{
            ext_idle_notification_v1::{self, ExtIdleNotificationV1},
            ext_idle_notifier_v1::ExtIdleNotifierV1,
        },
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{Capability, SeatHandler, SeatState},
};
use std::{
    fs::File,
    os::fd::{AsRawFd, FromRawFd},
    process::{Child, Command},
    time::Duration,
};
use wayland_client::{
    globals::registry_queue_init, protocol::wl_seat::WlSeat, Connection, Dispatch, QueueHandle,
};

struct Seat {
    seat: WlSeat,
    notification: ExtIdleNotificationV1,
    idle: bool,
}
struct Watch {
    registry: RegistryState,
    seats: SeatState,
    notifier: ExtIdleNotifierV1,
    timers: Vec<Seat>,
    generation: u64,
    timeout: u32,
    idle: bool,
    events: crate::events::Events,
}
impl Watch {
    fn add(&mut self, seat: WlSeat, qh: &QueueHandle<Self>) {
        if self.timers.iter().any(|s| s.seat == seat) {
            return;
        }
        let notification =
            self.notifier
                .get_idle_notification(self.timeout, &seat, qh, self.generation);
        self.timers.push(Seat {
            seat,
            notification,
            idle: false,
        });
        self.state();
    }
    fn state(&mut self) {
        let idle = !self.timers.is_empty() && self.timers.iter().all(|s| s.idle);
        if idle != self.idle {
            self.events.send(if idle { "idle" } else { "resumed" });
            self.idle = idle;
        }
    }
    fn rearm(&mut self, qh: &QueueHandle<Self>) {
        self.generation += 1;
        let seats: Vec<_> = self
            .timers
            .drain(..)
            .map(|s| {
                s.notification.destroy();
                s.seat
            })
            .collect();
        self.idle = false;
        for seat in seats {
            self.add(seat, qh);
        }
    }
}
/// A separate advisory flock serializes watchers, not manual lockers.
fn singleton() -> Result<File> {
    use std::os::unix::fs::MetadataExt;
    let directory = crate::local::directory(true)?;
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            c"watch.lock".as_ptr(),
            libc::O_CREAT | libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let m = file.metadata()?;
    if !m.is_file() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o7777 != 0o600 {
        bail!("unsafe watch.lock");
    }
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("another watcher is running");
    }
    Ok(file)
}
pub fn run(settings: crate::settings::Settings, options: Vec<String>) -> Result<()> {
    let Some(timeout) = settings.idle_ms else {
        println!("WATCH disabled: LOCK_WAYLAND_IDLE_SECONDS is unset or zero; no auto-lock");
        return Ok(());
    };
    // A Wayland stream cannot be shared by two independent client dispatchers.
    // Do not silently reconnect to a different named session.
    if std::env::var_os("WAYLAND_SOCKET").is_some() {
        bail!("watch requires a named WAYLAND_DISPLAY (or wayland-0), not WAYLAND_SOCKET; lock still supports inherited FDs");
    }
    let _singleton = singleton()?;
    let conn = crate::wayland::connect()?;
    let (globals, queue) = registry_queue_init(&conn)?;
    let qh = queue.handle();
    let notifier = globals
        .bind(&qh, 1..=1, ())
        .context("watch requires ext-idle-notify-v1")?;
    let mut app = Watch {
        registry: RegistryState::new(&globals),
        seats: SeatState::new(&globals, &qh),
        notifier,
        timers: Vec::new(),
        generation: 0,
        timeout,
        idle: false,
        events: crate::events::Events::new(settings.events),
    };
    // SCTK's new_seat callback covers globals added later, not the seats
    // already bound by SeatState::new.
    for seat in app.seats.seats() {
        app.add(seat, &qh);
    }
    let mut event_loop = EventLoop::<Watch>::try_new()?;
    WaylandSource::new(conn.clone(), queue).insert(event_loop.handle())?;
    let mut child: Option<Child> = None;
    let mut manual_active = false;
    println!(
        "WATCH armed: idle timeout {}s; compositor inhibitors honored",
        timeout / 1000
    );
    loop {
        event_loop.dispatch(Duration::from_millis(30), &mut app)?;
        if let Some(status) = child.as_mut().map(Child::try_wait).transpose()?.flatten() {
            child = None;
            if !status.success() {
                bail!("lock child failed ({status}); watcher stops, never requests unlock");
            }
            // Destroy old notifications and ignore any already queued old events.
            // Protocol timeout starts at object creation, not last desktop input.
            app.rearm(&qh);
        }
        if child.is_none() {
            let present = crate::local::Local::endpoint_exists()?;
            if manual_active && !present {
                app.rearm(&qh);
            }
            manual_active = present;
        }
        if app.idle && child.is_none() {
            // The shared local endpoint may be owned by a manual Wayland or
            // console locker. Do not disturb its owner or keep the old idle interval.
            if manual_active {
                conn.flush()?;
                continue;
            }
            child = Some(
                Command::new(std::env::current_exe()?)
                    .arg("lock")
                    .args(&options)
                    .env_remove("WAYLAND_SOCKET")
                    .spawn()
                    .context("start lock child")?,
            );
        }
        // Child is intentionally never killed, including on watcher errors or
        // termination. All our Wayland/guard FDs are close-on-exec.
        conn.flush()?;
    }
}
impl SeatHandler for Watch {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }
    fn new_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: WlSeat) {
        self.add(seat, qh);
    }
    fn new_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat, _: Capability) {}
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: WlSeat,
        _: Capability,
    ) {
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: WlSeat) {
        self.timers.retain(|s| {
            if s.seat == seat {
                s.notification.destroy();
                false
            } else {
                true
            }
        });
        self.state();
    }
}
impl Dispatch<ExtIdleNotificationV1, u64> for Watch {
    fn event(
        state: &mut Self,
        notification: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        generation: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if *generation != state.generation {
            return;
        }
        if let Some(seat) = state
            .timers
            .iter_mut()
            .find(|s| s.notification == *notification)
        {
            match event {
                ext_idle_notification_v1::Event::Idled => seat.idle = true,
                ext_idle_notification_v1::Event::Resumed => seat.idle = false,
                _ => return,
            }
            state.state();
        }
    }
}
impl ProvidesRegistryState for Watch {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![SeatState];
}
smithay_client_toolkit::delegate_seat!(Watch);
smithay_client_toolkit::delegate_registry!(Watch);
wayland_client::delegate_noop!(Watch: ignore ExtIdleNotifierV1);
