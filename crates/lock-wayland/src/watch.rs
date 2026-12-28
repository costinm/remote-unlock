//! Per-seat compositor idle notifications, DPMS output power control, and
//! coordinated idle API (`idle.sock` + optional coordinator client).
//! Never monitors raw keyboard/pointer events.

use crate::idle_rpc::{
    CoordReply, CoordinatorClient, IdleControlServer, IdleDecision, IdleSnapshot, IdleStage,
};
use crate::settings::{sanitize_single_line, Settings};
use crate::{LockOptions, Locker};
use anyhow::{bail, Context, Result};
use lock_common::bar::{DEFAULT_KEEP_SECS, MAX_KEEP_SECS};
use lock_common::{
    json::{self, JsonValue},
    local::LockRequests,
};
use smithay_client_toolkit::{
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::EventLoop,
        calloop_wayland_source::WaylandSource,
        protocols::ext::idle_notify::v1::client::{
            ext_idle_notification_v1::{self, ExtIdleNotificationV1},
            ext_idle_notifier_v1::ExtIdleNotifierV1,
        },
        protocols_wlr::output_power_management::v1::client::{
            zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1,
            zwlr_output_power_v1::{self, Mode as OutputPowerMode, ZwlrOutputPowerV1},
        },
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{Capability, SeatHandler, SeatState},
};
use std::{
    fs::File,
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    process::{Child, Command},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_output::WlOutput, wl_seat::WlSeat},
    Connection, Dispatch, QueueHandle, WEnum,
};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

pub(crate) fn install_signals() -> std::io::Result<()> {
    STOP.store(false, Ordering::Relaxed);
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handle_signal as *const () as usize;
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            if libc::sigaction(sig, &action, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

pub(crate) fn stopping() -> bool {
    STOP.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimerKind {
    Lock,
    Dpms,
    Wake,
    ActivityProbe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TimerTag {
    kind: TimerKind,
    generation: u64,
}

struct SeatTimer {
    seat: WlSeat,
    notification: ExtIdleNotificationV1,
    idle: bool,
}

struct TimerGroup {
    kind: TimerKind,
    generation: u64,
    timeout_ms: Option<u32>,
    timers: Vec<SeatTimer>,
    all_idle: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GroupEvent {
    became_all_idle: bool,
    left_all_idle: bool,
    resumed: bool,
}

impl TimerGroup {
    fn new(kind: TimerKind) -> Self {
        Self {
            kind,
            generation: 0,
            timeout_ms: None,
            timers: Vec::new(),
            all_idle: false,
        }
    }

    fn arm<'a>(
        &mut self,
        notifier: &ExtIdleNotifierV1,
        seats: impl Iterator<Item = WlSeat>,
        timeout_ms: Option<u32>,
        qh: &QueueHandle<Watch>,
    ) {
        self.generation = self.generation.wrapping_add(1);
        for old in self.timers.drain(..) {
            old.notification.destroy();
        }
        self.timeout_ms = timeout_ms;
        self.all_idle = false;
        if timeout_ms.is_some() {
            for seat in seats {
                self.add_seat(notifier, seat, qh);
            }
        }
    }

    fn add_seat(&mut self, notifier: &ExtIdleNotifierV1, seat: WlSeat, qh: &QueueHandle<Watch>) {
        let Some(timeout) = self.timeout_ms else {
            return;
        };
        if self.timers.iter().any(|s| s.seat == seat) {
            return;
        }
        let notification = notifier.get_idle_notification(
            timeout,
            &seat,
            qh,
            TimerTag {
                kind: self.kind,
                generation: self.generation,
            },
        );
        self.timers.push(SeatTimer {
            seat,
            notification,
            idle: false,
        });
        self.recompute_idle();
    }

    fn remove_seat(&mut self, seat: &WlSeat) -> GroupEvent {
        let was_all_idle = self.all_idle;
        self.timers.retain(|s| {
            if s.seat == *seat {
                s.notification.destroy();
                false
            } else {
                true
            }
        });
        self.recompute_idle();
        GroupEvent {
            became_all_idle: !was_all_idle && self.all_idle,
            left_all_idle: was_all_idle && !self.all_idle,
            resumed: false,
        }
    }

    fn recompute_idle(&mut self) {
        self.all_idle = !self.timers.is_empty() && self.timers.iter().all(|s| s.idle);
    }

    fn on_event(
        &mut self,
        notification: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        generation: u64,
    ) -> Option<GroupEvent> {
        if generation != self.generation {
            return None;
        }
        let timer = self
            .timers
            .iter_mut()
            .find(|s| s.notification == *notification)?;
        let was_all_idle = self.all_idle;
        let mut resumed = false;
        match event {
            ext_idle_notification_v1::Event::Idled => {
                timer.idle = true;
            }
            ext_idle_notification_v1::Event::Resumed => {
                timer.idle = false;
                resumed = true;
            }
            _ => return None,
        }
        self.recompute_idle();
        Some(GroupEvent {
            became_all_idle: !was_all_idle && self.all_idle,
            left_all_idle: was_all_idle && !self.all_idle,
            resumed,
        })
    }
}

struct OutputPower {
    id: u64,
    output: WlOutput,
    power: ZwlrOutputPowerV1,
    mode: Option<OutputPowerMode>,
}

struct PendingCheck {
    seq: u64,
    stage: IdleStage,
    deadline: Instant,
}

struct Watch {
    registry: RegistryState,
    outputs: OutputState,
    seats: SeatState,
    notifier: ExtIdleNotifierV1,
    power_manager: Option<ZwlrOutputPowerManagerV1>,
    output_powers: Vec<OutputPower>,
    next_output_id: u64,
    dpms_supported: bool,
    dpms_off: bool,
    lock_group: TimerGroup,
    dpms_group: TimerGroup,
    wake_group: TimerGroup,
    probe_group: TimerGroup,
    probe_timeout_ms: Option<u32>,
    events: crate::events::Events,
    settings: Settings,
    seat_id: String,
    passive_display: bool,
    locker: LockRunner,
    manual_active: bool,
    lock_waiters: Vec<(u64, JsonValue, LockReply)>,
    lock_failed: bool,
    keep_until: Option<Instant>,
    keep_reason: Option<String>,
    pending_check: Option<PendingCheck>,
    next_check_seq: u64,
    need_lock_check: bool,
    need_dpms_check: bool,
    last_active_report: Option<Instant>,
    coordinator: Option<CoordinatorClient>,
    coord_rx: Option<mpsc::Receiver<CoordReply>>,
    idle_server: IdleControlServer,
    state_dirty: bool,
}

#[derive(Clone, Copy)]
enum LockReply {
    Lock,
    Away,
}

enum LockRunner {
    // Compatibility mode for standalone `watch`: its lock outlives the watcher.
    Child {
        options: Vec<String>,
        child: Option<Child>,
    },
    Inline {
        options: LockOptions,
        show_locked_notifications: bool,
        away: bool,
        locker: Option<Box<Locker>>,
    },
}

impl LockRunner {
    fn inline(&mut self) -> Option<&mut Locker> {
        match self {
            Self::Inline { locker, .. } => locker.as_deref_mut(),
            _ => None,
        }
    }

    fn confirmed(&self) -> bool {
        matches!(self, Self::Inline { locker: Some(active), .. } if active.app.confirmed)
    }

    fn active(&self) -> bool {
        match self {
            Self::Child { child, .. } => child.is_some(),
            Self::Inline { locker, .. } => locker.is_some(),
        }
    }

    fn start(&mut self, settings: &Settings) -> Result<()> {
        match self {
            Self::Child { options, child } => {
                *child = Some(
                    Command::new(std::env::current_exe()?)
                        .arg("lock")
                        .args(options)
                        .env_remove("WAYLAND_SOCKET")
                        .spawn()
                        .context("start lock child")?,
                );
            }
            Self::Inline {
                options,
                show_locked_notifications,
                away,
                locker,
            } => {
                let mut active = Locker::start(settings, options.clone(), false)?;
                active.set_locked_notifications(*show_locked_notifications);
                active.set_away(*away);
                *locker = Some(Box::new(active));
            }
        }
        Ok(())
    }

    fn set_away(&mut self, next: bool) {
        if let Self::Inline { away, locker, .. } = self {
            *away = next;
            if let Some(active) = locker {
                active.set_away(next);
            }
        }
    }

    /// Returns true only after the managed lock has completed.
    fn poll(&mut self) -> Result<bool> {
        match self {
            Self::Child { child, .. } => {
                let Some(status) = child.as_mut().map(Child::try_wait).transpose()?.flatten()
                else {
                    return Ok(false);
                };
                *child = None;
                if !status.success() {
                    bail!("lock child failed ({status}); watcher stops, never requests unlock");
                }
            }
            Self::Inline { locker, .. } => {
                let Some(active) = locker else {
                    return Ok(false);
                };
                if !active.dispatch(Duration::ZERO)? {
                    return Ok(false);
                }
                *locker = None;
            }
        }
        Ok(true)
    }
}

pub fn target_dpms_timeout_ms(
    settings: &Settings,
    locked: bool,
    passive_display: bool,
) -> Option<u32> {
    if locked && passive_display {
        return None;
    }
    if locked {
        settings.locked_dpms_ms.or(settings.dpms_ms)
    } else {
        settings.dpms_ms
    }
}

pub fn compute_probe_timeout_ms(settings: &Settings) -> Option<u32> {
    if settings.idle_service_socket.is_none() {
        return None;
    }
    let hb_ms = settings.activity_heartbeat.as_millis() as u64;
    let min_stage_ms = [settings.idle_ms, settings.dpms_ms, settings.locked_dpms_ms]
        .into_iter()
        .flatten()
        .min()
        .map(u64::from);
    let ms = match min_stage_ms {
        Some(stage) => hb_ms.min(stage / 2).clamp(1000, hb_ms.max(1000)),
        None => hb_ms.max(1000),
    };
    u32::try_from(ms).ok()
}

pub fn keep_remaining_ms(keep_until: Option<Instant>, now: Instant) -> Option<u32> {
    let until = keep_until?;
    let rem = until.saturating_duration_since(now);
    if rem.is_zero() {
        return None;
    }
    Some(rem.as_millis().clamp(1, u128::from(u32::MAX)) as u32)
}

pub fn keep_remaining_secs(keep_until: Option<Instant>, now: Instant) -> u32 {
    let Some(until) = keep_until else {
        return 0;
    };
    let rem = until.saturating_duration_since(now);
    rem.as_nanos()
        .div_ceil(1_000_000_000)
        .min(u128::from(u32::MAX)) as u32
}

fn default_seat_id(explicit: Option<&str>) -> String {
    if let Some(id) = explicit {
        let clean = sanitize_single_line(id, 64);
        if !clean.is_empty() {
            return clean;
        }
    }
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    let host = if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        sanitize_single_line(&String::from_utf8_lossy(&buf[..end]), 40)
    } else {
        String::new()
    };
    let host = if host.is_empty() {
        "local".to_string()
    } else {
        host
    };
    if let Ok(display) = std::env::var("WAYLAND_DISPLAY") {
        let clean_disp = sanitize_single_line(&display, 20);
        if !clean_disp.is_empty() {
            return sanitize_single_line(&format!("{host}:{clean_disp}"), 64);
        }
    }
    host
}

impl Watch {
    fn is_locked(&self) -> bool {
        self.locker.active() || self.manual_active
    }

    fn all_seats(&self) -> Vec<WlSeat> {
        self.seats.seats().collect()
    }

    fn add_output(&mut self, output: WlOutput, qh: &QueueHandle<Self>) {
        if self.output_powers.iter().any(|o| o.output == output) {
            return;
        }
        let Some(pm) = &self.power_manager else {
            return;
        };
        let id = self.next_output_id;
        self.next_output_id = self.next_output_id.wrapping_add(1);
        let power = pm.get_output_power(&output, qh, id);
        self.dpms_supported = true;
        if self.dpms_off {
            power.set_mode(OutputPowerMode::Off);
        }
        self.output_powers.push(OutputPower {
            id,
            output,
            power,
            mode: None,
        });
    }

    fn set_outputs_power(&mut self, mode: OutputPowerMode, qh: &QueueHandle<Self>) {
        let target_off = mode == OutputPowerMode::Off;
        if target_off && self.passive_display && self.is_locked() {
            return;
        }
        if self.dpms_supported && !self.output_powers.is_empty() {
            for entry in &self.output_powers {
                entry.power.set_mode(mode);
            }
        }
        self.power_changed(target_off && self.dpms_supported, qh);
    }

    fn power_changed(&mut self, next_off: bool, qh: &QueueHandle<Self>) {
        if next_off != self.dpms_off {
            self.dpms_off = next_off;
            // A manual off may precede every Idled event. A separate
            // zero-timeout notification guarantees a Resumed on each seat.
            let seats = self.all_seats();
            self.wake_group
                .arm(&self.notifier, seats.into_iter(), next_off.then_some(0), qh);
            if next_off {
                if let Some(locker) = self.locker.inline() {
                    locker.sleeping();
                }
            }
            self.state_dirty = true;
            status_line!("DPMS {}", if self.dpms_off { "off" } else { "on" });
        }
    }

    fn wake_outputs(&mut self, qh: &QueueHandle<Self>) {
        if self.dpms_off {
            self.set_outputs_power(OutputPowerMode::On, qh);
        }
        if let Some(locker) = self.locker.inline() {
            locker.wake();
        }
        self.need_dpms_check = false;
        if self
            .pending_check
            .as_ref()
            .is_some_and(|p| p.stage == IdleStage::DpmsOff)
        {
            self.pending_check = None;
            self.next_check_seq = self.next_check_seq.wrapping_add(1);
        }
        self.rearm_dpms_group(qh);
    }

    fn rearm_lock_group(&mut self, qh: &QueueHandle<Self>) {
        self.need_lock_check = false;
        let seats = self.all_seats();
        self.lock_group
            .arm(&self.notifier, seats.into_iter(), self.settings.idle_ms, qh);
    }

    fn rearm_dpms_group(&mut self, qh: &QueueHandle<Self>) {
        self.need_dpms_check = false;
        let timeout_ms =
            target_dpms_timeout_ms(&self.settings, self.is_locked(), self.passive_display);
        let seats = self.all_seats();
        self.dpms_group
            .arm(&self.notifier, seats.into_iter(), timeout_ms, qh);
    }

    fn add_seat_all(&mut self, seat: WlSeat, qh: &QueueHandle<Self>) {
        self.lock_group.add_seat(&self.notifier, seat.clone(), qh);
        self.dpms_group.add_seat(&self.notifier, seat.clone(), qh);
        self.wake_group.add_seat(&self.notifier, seat.clone(), qh);
        self.probe_group.add_seat(&self.notifier, seat, qh);
        self.state_dirty = true;
    }

    fn remove_seat_all(&mut self, seat: &WlSeat) {
        let lock_ev = self.lock_group.remove_seat(seat);
        if lock_ev.left_all_idle {
            self.events.send("resumed");
        }
        let _ = self.dpms_group.remove_seat(seat);
        let _ = self.wake_group.remove_seat(seat);
        let _ = self.probe_group.remove_seat(seat);
        self.state_dirty = true;
    }

    fn snapshot(&self, now: Instant) -> IdleSnapshot {
        let rem_secs = keep_remaining_secs(self.keep_until, now);
        let keep_reason = if rem_secs > 0 {
            self.keep_reason.clone()
        } else {
            None
        };
        IdleSnapshot {
            seat_group: self.settings.seat_group.clone(),
            seat_id: self.seat_id.clone(),
            locked: self.locker.confirmed(),
            locking: self.is_locked() && !self.locker.confirmed(),
            dpms_off: self.dpms_off,
            dpms_supported: self.dpms_supported,
            outputs: self.output_powers.len() as u32,
            seats: self.all_seats().len() as u32,
            idle: self.lock_group.all_idle || self.dpms_group.all_idle,
            keep_remaining_secs: rem_secs,
            keep_reason,
            lock_timeout_secs: self.settings.idle_ms.map_or(0, |ms| ms / 1000),
            dpms_timeout_secs: self.settings.dpms_ms.map_or(0, |ms| ms / 1000),
            locked_dpms_timeout_secs: self.settings.locked_dpms_ms.map_or(0, |ms| ms / 1000),
            service_configured: self.coordinator.is_some(),
            show_locked_notifications: matches!(
                self.locker,
                LockRunner::Inline {
                    show_locked_notifications: true,
                    ..
                }
            ),
            away: matches!(self.locker, LockRunner::Inline { away: true, .. }),
        }
    }

    fn request_lock(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        if self.is_locked() {
            return Ok(());
        }
        if let Err(err) = self.locker.start(&self.settings) {
            self.lock_failure(qh);
            return Err(err);
        }
        self.state_dirty = true;
        if self.dpms_off {
            if let Some(locker) = self.locker.inline() {
                locker.sleeping();
            }
        } else if self.settings.locked_dpms_ms.is_some() || self.passive_display {
            self.rearm_dpms_group(qh);
        }
        Ok(())
    }

    fn lock_failure(&mut self, qh: &QueueHandle<Self>) {
        self.lock_failed = true;
        self.events.send("lock-failed");
        self.on_unlocked(qh);
    }

    fn apply_keep(
        &mut self,
        now: Instant,
        seconds: u32,
        wake: bool,
        reason: Option<String>,
        qh: &QueueHandle<Self>,
    ) {
        let secs = seconds.clamp(1, MAX_KEEP_SECS);
        let until = now + Duration::from_secs(u64::from(secs));
        self.keep_until = Some(self.keep_until.map_or(until, |prev| prev.max(until)));
        self.keep_reason = reason;
        if wake && self.dpms_off {
            self.wake_outputs(qh);
        }
        // Keep the original Idled notifications alive so input still
        // produces Resumed. A late coordinator reply cannot override keep.
        self.pending_check = None;
        self.need_lock_check = self.lock_group.all_idle && !self.is_locked();
        self.need_dpms_check = self.dpms_group.all_idle && !self.dpms_off;
        self.state_dirty = true;
    }

    fn execute_stage(
        &mut self,
        stage: IdleStage,
        _now: Instant,
        qh: &QueueHandle<Self>,
    ) -> Result<()> {
        match stage {
            IdleStage::Lock => {
                self.events.send("idle");
                if let Err(err) = self.request_lock(qh) {
                    lock_common::log_error!(
                        "lock-wayland: automatic lock failed, session is unlocked: {err:#}"
                    );
                }
            }
            IdleStage::DpmsOff => {
                if !self.dpms_off && !(self.passive_display && self.is_locked()) {
                    // Sleep preserves the lock presentation selected by idle.set_mode.
                    self.set_outputs_power(OutputPowerMode::Off, qh);
                }
            }
        }
        Ok(())
    }

    fn on_any_resumed(&mut self, now: Instant, qh: &QueueHandle<Self>) {
        let was_dpms_off = self.dpms_off;
        self.need_lock_check = false;
        self.need_dpms_check = false;
        if self.pending_check.take().is_some() {
            self.next_check_seq = self.next_check_seq.wrapping_add(1);
        }
        if self.dpms_off {
            self.set_outputs_power(OutputPowerMode::On, qh);
            self.rearm_dpms_group(qh);
        }
        if let Some(coord) = &self.coordinator {
            let should_send = was_dpms_off
                || self
                    .last_active_report
                    .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1));
            if should_send {
                coord.report_active(self.is_locked(), self.dpms_off);
                self.last_active_report = Some(now);
            }
        }
    }

    fn handle_idle_timer_event(
        &mut self,
        kind: TimerKind,
        ev: GroupEvent,
        now: Instant,
        qh: &QueueHandle<Self>,
    ) {
        if ev.resumed {
            self.on_any_resumed(now, qh);
        }
        match kind {
            TimerKind::Lock => {
                if ev.left_all_idle {
                    self.events.send("resumed");
                    self.state_dirty = true;
                }
                if ev.became_all_idle {
                    if self.is_locked() {
                        // Even when locked manually, legacy behavior emits `idle` on lock_group timeout
                        // when no coordinator defer is active.
                        if keep_remaining_ms(self.keep_until, now).is_none() {
                            self.events.send("idle");
                        }
                    } else {
                        self.need_lock_check = true;
                    }
                    self.state_dirty = true;
                }
            }
            TimerKind::Dpms => {
                if ev.became_all_idle
                    && !self.dpms_off
                    && !(self.passive_display && self.is_locked())
                {
                    self.need_dpms_check = true;
                    self.state_dirty = true;
                }
            }
            TimerKind::ActivityProbe | TimerKind::Wake => {}
        }
    }

    fn process_stage_triggers(&mut self, now: Instant, qh: &QueueHandle<Self>) -> Result<()> {
        if self.pending_check.is_some() || self.keep_until.is_some_and(|until| now < until) {
            return Ok(());
        }
        if self.need_lock_check {
            self.need_lock_check = false;
            if self.lock_group.all_idle && !self.is_locked() {
                if let Some(coord) = &self.coordinator {
                    let seq = self.next_check_seq;
                    self.next_check_seq = self.next_check_seq.wrapping_add(1);
                    let idle_secs = self.lock_group.timeout_ms.unwrap_or(0) / 1000;
                    if coord.report_idle(
                        seq,
                        IdleStage::Lock,
                        idle_secs,
                        self.is_locked(),
                        self.dpms_off,
                    ) {
                        self.pending_check = Some(PendingCheck {
                            seq,
                            stage: IdleStage::Lock,
                            deadline: now
                                + self.settings.idle_service_timeout
                                + Duration::from_millis(500),
                        });
                    } else {
                        self.execute_stage(IdleStage::Lock, now, qh)?;
                    }
                } else {
                    self.execute_stage(IdleStage::Lock, now, qh)?;
                }
            }
        } else if self.need_dpms_check {
            self.need_dpms_check = false;
            if self.dpms_group.all_idle
                && !self.dpms_off
                && !(self.passive_display && self.is_locked())
            {
                if let Some(coord) = &self.coordinator {
                    let seq = self.next_check_seq;
                    self.next_check_seq = self.next_check_seq.wrapping_add(1);
                    let idle_secs = self.dpms_group.timeout_ms.unwrap_or(0) / 1000;
                    if coord.report_idle(
                        seq,
                        IdleStage::DpmsOff,
                        idle_secs,
                        self.is_locked(),
                        self.dpms_off,
                    ) {
                        self.pending_check = Some(PendingCheck {
                            seq,
                            stage: IdleStage::DpmsOff,
                            deadline: now
                                + self.settings.idle_service_timeout
                                + Duration::from_millis(500),
                        });
                    } else {
                        self.execute_stage(IdleStage::DpmsOff, now, qh)?;
                    }
                } else {
                    self.execute_stage(IdleStage::DpmsOff, now, qh)?;
                }
            }
        }
        Ok(())
    }

    fn poll_coordinator_replies(&mut self, now: Instant, qh: &QueueHandle<Self>) -> Result<()> {
        let mut replies = Vec::new();
        if let Some(rx) = &self.coord_rx {
            while let Ok(r) = rx.try_recv() {
                replies.push(r);
            }
        }
        for reply in replies {
            let Some(pending) = &self.pending_check else {
                continue;
            };
            if pending.seq != reply.seq {
                continue;
            }
            let stage = pending.stage;
            self.pending_check = None;
            match reply.decision {
                IdleDecision::Keep { seconds, reason } => {
                    self.apply_keep(now, seconds, false, reason, qh);
                }
                IdleDecision::Proceed => {
                    self.execute_stage(stage, now, qh)?;
                }
            }
        }
        if let Some(pending) = &self.pending_check {
            if now >= pending.deadline {
                let stage = pending.stage;
                self.pending_check = None;
                self.next_check_seq = self.next_check_seq.wrapping_add(1);
                self.execute_stage(stage, now, qh)?;
            }
        }
        Ok(())
    }

    fn handle_control_rpcs(&mut self, now: Instant, qh: &QueueHandle<Self>) {
        if !self.lock_waiters.is_empty() && !self.locker.inline().is_some_and(|l| !l.app.confirmed)
        {
            for (client, id, reply) in std::mem::take(&mut self.lock_waiters) {
                let snap = self.snapshot(now);
                if !snap.locked || (matches!(reply, LockReply::Away) && !snap.away) {
                    self.idle_server.reply_error(
                        client,
                        Some(&id),
                        -32000,
                        "lock or requested mode not confirmed",
                    );
                    continue;
                }
                let value = match reply {
                    LockReply::Lock => json::obj(vec![("ok", JsonValue::Bool(true))]),
                    LockReply::Away => snap.to_status_json(),
                };
                self.idle_server.reply_result(client, &id, &value);
            }
        }
        let rpcs = self.idle_server.poll_requests();
        for rpc in rpcs {
            let short = rpc
                .method
                .strip_prefix("idle.")
                .unwrap_or(rpc.method.as_str());
            let outcome: std::result::Result<JsonValue, (i32, String)> = match short {
                "status" => Ok(self.snapshot(now).to_status_json()),
                "set_policy" => self.set_policy(&rpc.params, qh),
                "set_mode" => self.set_mode(&rpc.params, now, qh),
                "keep" => {
                    let seconds = rpc
                        .params
                        .get("seconds")
                        .and_then(JsonValue::as_u64)
                        .map(|n| n.clamp(1, u64::from(MAX_KEEP_SECS)) as u32)
                        .unwrap_or(DEFAULT_KEEP_SECS);
                    let wake = rpc
                        .params
                        .get("wake")
                        .and_then(JsonValue::as_bool)
                        .unwrap_or(false);
                    let reason = rpc
                        .params
                        .get("reason")
                        .and_then(JsonValue::as_str)
                        .map(|s| sanitize_single_line(s, 64))
                        .filter(|s| !s.is_empty());
                    self.apply_keep(now, seconds, wake, reason, qh);
                    Ok(json::obj(vec![
                        ("ok", JsonValue::Bool(true)),
                        (
                            "keep_remaining_secs",
                            JsonValue::Int(i64::from(keep_remaining_secs(self.keep_until, now))),
                        ),
                    ]))
                }
                "wake" => {
                    self.wake_outputs(qh);
                    Ok(json::obj(vec![
                        ("ok", JsonValue::Bool(true)),
                        ("dpms_off", JsonValue::Bool(self.dpms_off)),
                    ]))
                }
                "dpms" => {
                    let mode_off = match rpc.params.get("mode").and_then(JsonValue::as_str) {
                        Some(m) if m.eq_ignore_ascii_case("off") => Some(true),
                        Some(m) if m.eq_ignore_ascii_case("on") => Some(false),
                        Some(_) => None,
                        None => rpc.params.get("off").and_then(JsonValue::as_bool),
                    };
                    match mode_off {
                        None => Err((
                            -32602,
                            "dpms requires mode ('on'|'off') or off boolean".into(),
                        )),
                        Some(true) => {
                            if !self.dpms_supported {
                                Err((-32000, "wlr-output-power-management unsupported".into()))
                            } else if self.passive_display && self.is_locked() {
                                Err((
                                    -32000,
                                    "dpms off suppressed while passive display is locked".into(),
                                ))
                            } else {
                                self.set_outputs_power(OutputPowerMode::Off, qh);
                                Ok(json::obj(vec![
                                    ("ok", JsonValue::Bool(true)),
                                    ("dpms_off", JsonValue::Bool(self.dpms_off)),
                                ]))
                            }
                        }
                        Some(false) => {
                            self.wake_outputs(qh);
                            Ok(json::obj(vec![
                                ("ok", JsonValue::Bool(true)),
                                ("dpms_off", JsonValue::Bool(self.dpms_off)),
                            ]))
                        }
                    }
                }
                // Callers may suspend immediately after a successful reply.
                "lock" => match self.request_lock(qh) {
                    Err(err) => Err((-32000, format!("failed to start lock: {err:#}"))),
                    Ok(())
                        if !matches!(
                            self.locker,
                            LockRunner::Inline {
                                locker: Some(_),
                                ..
                            }
                        ) =>
                    {
                        Err((-32000, "cannot confirm external lock".into()))
                    }
                    Ok(()) => Ok(json::obj(vec![("ok", JsonValue::Bool(true))])),
                },
                "subscribe" => {
                    let topics: Vec<String> = rpc
                        .params
                        .get("topics")
                        .and_then(JsonValue::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(JsonValue::as_str)
                                .map(|s| sanitize_single_line(s, 64))
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .unwrap_or_default();
                    self.idle_server.mark_subscribed(rpc.client_id, topics);
                    let snap = self.snapshot(now);
                    Ok(json::obj(vec![
                        ("subscribed", JsonValue::Bool(true)),
                        ("locked", JsonValue::Bool(snap.locked)),
                        ("locking", JsonValue::Bool(snap.locking)),
                        ("dpms_off", JsonValue::Bool(snap.dpms_off)),
                        ("idle", JsonValue::Bool(snap.idle)),
                    ]))
                }
                other => Err((-32601, format!("unknown method '{other}'"))),
            };

            if let Some(id) = &rpc.id {
                // Neither a successful bind nor an away-mode change confirms a lock.
                let wait = match short {
                    "lock" => Some(LockReply::Lock),
                    "set_mode"
                        if rpc.params.get("mode").and_then(JsonValue::as_str) == Some("away") =>
                    {
                        Some(LockReply::Away)
                    }
                    _ => None,
                };
                if let Some(reply) = wait.filter(|_| outcome.is_ok() && !self.locker.confirmed()) {
                    if self.lock_waiters.len() >= 32 {
                        self.idle_server.reply_error(
                            rpc.client_id,
                            Some(id),
                            -32000,
                            "too many pending lock requests",
                        );
                    } else {
                        self.lock_waiters.push((rpc.client_id, id.clone(), reply));
                    }
                    continue;
                }
                match outcome {
                    Ok(val) => self.idle_server.reply_result(rpc.client_id, id, &val),
                    Err((code, msg)) => {
                        self.idle_server
                            .reply_error(rpc.client_id, Some(id), code, &msg)
                    }
                }
            }
        }
    }

    fn set_mode(
        &mut self,
        params: &JsonValue,
        now: Instant,
        qh: &QueueHandle<Self>,
    ) -> std::result::Result<JsonValue, (i32, String)> {
        if !matches!(self.locker, LockRunner::Inline { .. }) {
            return Err((-32000, "mode requires lock-wayland bar".into()));
        }
        match params.get("mode").and_then(JsonValue::as_str) {
            Some("active") => {
                self.locker.set_away(false);
                self.wake_outputs(qh);
            }
            Some("away") => {
                if self.manual_active {
                    return Err((-32000, "bar does not own the current lock".into()));
                }
                self.request_lock(qh)
                    .map_err(|err| (-32000, format!("failed to start lock: {err:#}")))?;
                self.locker.set_away(true);
            }
            _ => return Err((-32602, "mode must be active or away".into())),
        }
        self.state_dirty = true;
        Ok(self.snapshot(now).to_status_json())
    }

    fn set_policy(
        &mut self,
        params: &JsonValue,
        qh: &QueueHandle<Self>,
    ) -> std::result::Result<JsonValue, (i32, String)> {
        let LockRunner::Inline {
            show_locked_notifications,
            locker,
            ..
        } = &mut self.locker
        else {
            return Err((-32000, "policy requires lock-wayland bar".into()));
        };
        let invalid = || {
            (
                -32602,
                "expected show_locked_notifications (boolean) or lock_timeout_secs (0..=4294967)"
                    .into(),
            )
        };
        let show = params
            .get("show_locked_notifications")
            .map(|value| value.as_bool().ok_or_else(invalid))
            .transpose()?;
        let timeout_ms = params
            .get("lock_timeout_secs")
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|seconds| seconds.checked_mul(1000))
                    .and_then(|ms| u32::try_from(ms).ok())
                    .ok_or_else(invalid)
            })
            .transpose()?;
        if show.is_none() && timeout_ms.is_none() {
            return Err(invalid());
        }
        if let Some(show) = show {
            *show_locked_notifications = show;
            if let Some(active) = locker {
                active.set_locked_notifications(show);
            }
        }
        if let Some(ms) = timeout_ms {
            self.settings.idle_ms = (ms != 0).then_some(ms);
            self.need_lock_check = false;
            if self
                .pending_check
                .as_ref()
                .is_some_and(|pending| pending.stage == IdleStage::Lock)
            {
                self.pending_check = None;
                self.next_check_seq = self.next_check_seq.wrapping_add(1);
            }
            self.rearm_lock_group(qh);
        }
        self.state_dirty = true;
        Ok(self.snapshot(Instant::now()).to_status_json())
    }

    fn on_unlocked(&mut self, qh: &QueueHandle<Self>) {
        self.locker.set_away(false);
        // Destroy old notifications and ignore any already queued old events.
        // Protocol timeout starts at object creation, not last desktop input.
        self.rearm_lock_group(qh);
        self.wake_outputs(qh);
        self.state_dirty = true;
    }

    fn on_manual_locked(&mut self, _now: Instant, qh: &QueueHandle<Self>) {
        self.need_lock_check = false;
        if self
            .pending_check
            .as_ref()
            .is_some_and(|p| p.stage == IdleStage::Lock)
        {
            self.pending_check = None;
            self.next_check_seq = self.next_check_seq.wrapping_add(1);
        }
        if self.passive_display || (self.settings.locked_dpms_ms.is_some() && !self.dpms_off) {
            self.rearm_dpms_group(qh);
        }
        self.state_dirty = true;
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

pub fn run(settings: Settings, options: Vec<String>) -> Result<()> {
    if !settings.watch_enabled() {
        status_line!("WATCH disabled: LOCK_WAYLAND_IDLE_SECONDS is unset or zero; no auto-lock");
        return Ok(());
    }
    if std::env::var_os("WAYLAND_SOCKET").is_some() {
        bail!("watch requires a named WAYLAND_DISPLAY (or wayland-0), not WAYLAND_SOCKET; lock still supports inherited FDs");
    }
    install_signals()?;
    let passive_display = options.iter().any(|arg| arg == "--passive-display");
    let mut session = Session::start(
        settings,
        LockRunner::Child {
            options,
            child: None,
        },
        passive_display,
    )?;
    while !stopping() {
        session.dispatch(Duration::from_millis(30))?;
    }
    Ok(())
}

pub(crate) struct Session {
    // Keep the singleton held until the idle socket and Wayland connections are dropped.
    app: Watch,
    lock_requests: LockRequests,
    conn: Connection,
    qh: QueueHandle<Watch>,
    event_loop: EventLoop<'static, Watch>,
    _singleton: File,
}

impl Session {
    pub(crate) fn take_lock_failure(&mut self) -> bool {
        std::mem::take(&mut self.app.lock_failed)
    }

    pub(crate) fn wake_sources(&self) -> Result<[OwnedFd; 3]> {
        Ok([
            self.event_loop.as_fd().try_clone_to_owned()?,
            self.lock_requests.listener().as_fd().try_clone_to_owned()?,
            self.app.idle_server.listener.as_fd().try_clone_to_owned()?,
        ])
    }

    pub(crate) fn locker_source(&self) -> Option<&impl AsFd> {
        match &self.app.locker {
            LockRunner::Inline {
                locker: Some(active),
                ..
            } => Some(&active.event_loop),
            _ => None,
        }
    }

    pub(crate) fn is_locked(&self) -> bool {
        self.app.is_locked()
    }

    pub(crate) fn in_bar(settings: Settings, options: LockOptions) -> Result<Self> {
        let passive = options.passive_display;
        Self::start(
            settings,
            LockRunner::Inline {
                options,
                show_locked_notifications: false,
                away: false,
                locker: None,
            },
            passive,
        )
    }

    fn start(settings: Settings, locker: LockRunner, passive_display: bool) -> Result<Self> {
        let _singleton = singleton()?;
        let lock_requests = LockRequests::bind()?;
        let idle_server = IdleControlServer::bind(settings.idle_control_socket.as_deref())?;
        let conn = crate::wayland::connect()?;
        let (globals, queue) = registry_queue_init(&conn)?;
        let qh = queue.handle();
        let notifier: ExtIdleNotifierV1 = globals
            .bind(&qh, 1..=1, ())
            .context("watch requires ext-idle-notify-v1")?;
        let power_manager: Option<ZwlrOutputPowerManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
        if power_manager.is_none()
            && (settings.dpms_ms.is_some() || settings.locked_dpms_ms.is_some())
        {
            lock_common::log_error!(
                "lock-wayland: compositor lacks zwlr_output_power_manager_v1; DPMS off disabled"
            );
        }

        let seat_id = default_seat_id(settings.seat_id.as_deref());
        let probe_timeout_ms = compute_probe_timeout_ms(&settings);

        let (coordinator, coord_rx) = if let Some(sock) = settings.idle_service_socket.clone() {
            let (client, rx) = CoordinatorClient::spawn(
                sock,
                settings.idle_service_to.clone(),
                settings.idle_service_encoding,
                settings.idle_service_timeout,
                settings.seat_group.clone(),
                seat_id.clone(),
            );
            (Some(client), Some(rx))
        } else {
            (None, None)
        };

        let events = crate::events::Events::new(settings.events.clone());

        let mut app = Watch {
            registry: RegistryState::new(&globals),
            outputs: OutputState::new(&globals, &qh),
            seats: SeatState::new(&globals, &qh),
            notifier,
            power_manager,
            output_powers: Vec::new(),
            next_output_id: 1,
            dpms_supported: false,
            dpms_off: false,
            lock_group: TimerGroup::new(TimerKind::Lock),
            dpms_group: TimerGroup::new(TimerKind::Dpms),
            wake_group: TimerGroup::new(TimerKind::Wake),
            probe_group: TimerGroup::new(TimerKind::ActivityProbe),
            probe_timeout_ms,
            events,
            settings,
            seat_id,
            passive_display,
            locker,
            manual_active: false,
            lock_waiters: Vec::new(),
            lock_failed: false,
            keep_until: None,
            keep_reason: None,
            pending_check: None,
            next_check_seq: 1,
            need_lock_check: false,
            need_dpms_check: false,
            last_active_report: None,
            coordinator,
            coord_rx,
            idle_server,
            state_dirty: false,
        };

        for output in app.outputs.outputs() {
            app.add_output(output, &qh);
        }
        let seats = app.all_seats();
        app.lock_group.arm(
            &app.notifier,
            seats.iter().cloned(),
            app.settings.idle_ms,
            &qh,
        );
        let dpms_timeout = target_dpms_timeout_ms(&app.settings, false, app.passive_display);
        app.dpms_group
            .arm(&app.notifier, seats.iter().cloned(), dpms_timeout, &qh);
        app.probe_group
            .arm(&app.notifier, seats.into_iter(), app.probe_timeout_ms, &qh);

        let event_loop = EventLoop::<Watch>::try_new()?;
        WaylandSource::new(conn.clone(), queue).insert(event_loop.handle())?;

        status_line!(
            "WATCH armed: lock={}s dpms={}s locked_dpms={}s outputs={} dpms_supported={}",
            app.settings.idle_ms.map_or(0, |ms| ms / 1000),
            app.settings.dpms_ms.map_or(0, |ms| ms / 1000),
            app.settings.locked_dpms_ms.map_or(0, |ms| ms / 1000),
            app.output_powers.len(),
            app.dpms_supported
        );

        Ok(Self {
            app,
            lock_requests,
            conn,
            qh,
            event_loop,
            _singleton,
        })
    }

    pub(crate) fn dispatch(&mut self, timeout: Duration) -> Result<()> {
        let Self {
            app,
            lock_requests,
            conn,
            qh,
            event_loop,
            ..
        } = self;
        event_loop.dispatch(timeout, app)?;
        let now = Instant::now();

        let was_confirmed = app.locker.confirmed();
        match app.locker.poll() {
            Ok(true) => app.on_unlocked(qh),
            Ok(false) => {}
            Err(err) => {
                // Only an explicit compositor denial before Locked is
                // recoverable. Never abandon or unlock a granted lock.
                let LockRunner::Inline { locker, .. } = &mut app.locker else {
                    return Err(err);
                };
                if !locker
                    .as_ref()
                    .is_some_and(|l| l.app.finished && !l.app.confirmed)
                {
                    return Err(err);
                }
                *locker = None;
                app.lock_failure(qh);
                lock_common::log_error!("lock-wayland: compositor denied lock: {err:#}");
            }
        }

        app.state_dirty |= was_confirmed != app.locker.confirmed();
        if !app.locker.active() {
            let present = crate::local::Local::endpoint_exists()?;
            if app.manual_active && !present {
                app.manual_active = false;
                app.on_unlocked(qh);
            } else if !app.manual_active && present {
                app.manual_active = true;
                app.on_manual_locked(now, qh);
            }
        }

        if app.keep_until.is_some() && keep_remaining_ms(app.keep_until, now).is_none() {
            app.keep_until = None;
            app.keep_reason = None;
            app.state_dirty = true;
        }

        lock_requests.poll(|| match app.request_lock(qh) {
            Ok(()) => true,
            Err(err) => {
                lock_common::log_error!("lock-wayland: failed to start lock: {err:#}");
                false
            }
        });
        app.handle_control_rpcs(now, qh);
        app.poll_coordinator_replies(now, qh)?;
        app.process_stage_triggers(now, qh)?;

        if let Some(coord) = &app.coordinator {
            if !app.probe_group.all_idle
                && !app.probe_group.timers.is_empty()
                && app
                    .last_active_report
                    .is_none_or(|t| now.duration_since(t) >= app.settings.activity_heartbeat)
            {
                coord.report_active(app.is_locked(), app.dpms_off);
                app.last_active_report = Some(now);
            }
        }

        if app.state_dirty {
            let snap = app.snapshot(now);
            app.idle_server.broadcast_state(&snap);
            app.state_dirty = false;
        }

        conn.flush()?;
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.app.dpms_off {
            self.app.set_outputs_power(OutputPowerMode::On, &self.qh);
            let _ = self.conn.flush();
        }
    }
}

impl OutputHandler for Watch {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, output: WlOutput) {
        self.add_output(output, qh);
        self.state_dirty = true;
    }

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}

    fn output_destroyed(&mut self, _: &Connection, qh: &QueueHandle<Self>, output: WlOutput) {
        self.output_powers.retain(|entry| {
            if entry.output == output {
                entry.power.destroy();
                false
            } else {
                true
            }
        });
        if self.output_powers.is_empty() {
            self.dpms_supported = false;
            self.power_changed(false, qh);
            self.rearm_dpms_group(qh);
        }
        self.state_dirty = true;
    }
}

impl Dispatch<ZwlrOutputPowerV1, u64> for Watch {
    fn event(
        state: &mut Self,
        power: &ZwlrOutputPowerV1,
        event: zwlr_output_power_v1::Event,
        id: &u64,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_power_v1::Event::Mode {
                mode: WEnum::Value(mode),
            } => {
                let mut external_wake = false;
                if let Some(entry) = state.output_powers.iter_mut().find(|o| o.id == *id) {
                    let prev = entry.mode.replace(mode);
                    if prev == Some(OutputPowerMode::Off)
                        && mode == OutputPowerMode::On
                        && state.dpms_off
                    {
                        external_wake = true;
                    }
                }
                if external_wake
                    && state
                        .output_powers
                        .iter()
                        .all(|o| o.mode == Some(OutputPowerMode::On))
                {
                    state.power_changed(false, qh);
                    state.rearm_dpms_group(qh);
                }
            }
            zwlr_output_power_v1::Event::Mode { .. } => {}
            zwlr_output_power_v1::Event::Failed => {
                state.output_powers.retain(|entry| {
                    if entry.id == *id || entry.power == *power {
                        entry.power.destroy();
                        false
                    } else {
                        true
                    }
                });
                if state.output_powers.is_empty() && state.dpms_supported {
                    lock_common::log_error!(
                        "lock-wayland: output power management failed; DPMS off unavailable"
                    );
                    state.dpms_supported = false;
                    state.power_changed(false, qh);
                    state.rearm_dpms_group(qh);
                }
                state.state_dirty = true;
            }
            _ => {}
        }
    }
}

impl SeatHandler for Watch {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }
    fn new_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: WlSeat) {
        self.add_seat_all(seat, qh);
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
        self.remove_seat_all(&seat);
    }
}

impl Dispatch<ExtIdleNotificationV1, TimerTag> for Watch {
    fn event(
        state: &mut Self,
        notification: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        tag: &TimerTag,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let now = Instant::now();
        let ev = match tag.kind {
            TimerKind::Lock => state
                .lock_group
                .on_event(notification, event, tag.generation),
            TimerKind::Dpms => state
                .dpms_group
                .on_event(notification, event, tag.generation),
            TimerKind::Wake => state
                .wake_group
                .on_event(notification, event, tag.generation),
            TimerKind::ActivityProbe => {
                state
                    .probe_group
                    .on_event(notification, event, tag.generation)
            }
        };
        if let Some(ev) = ev {
            state.handle_idle_timer_event(tag.kind, ev, now, qh);
        }
    }
}

impl ProvidesRegistryState for Watch {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

smithay_client_toolkit::delegate_output!(Watch);
smithay_client_toolkit::delegate_seat!(Watch);
smithay_client_toolkit::delegate_registry!(Watch);
wayland_client::delegate_noop!(Watch: ignore ExtIdleNotifierV1);
wayland_client::delegate_noop!(Watch: ignore ZwlrOutputPowerManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpms_timeout_selection_respects_lock_and_passive_display() {
        let mut s = Settings::default();
        s.dpms_ms = Some(600_000);
        s.locked_dpms_ms = Some(60_000);
        assert_eq!(target_dpms_timeout_ms(&s, false, false), Some(600_000));
        assert_eq!(target_dpms_timeout_ms(&s, true, false), Some(60_000));
        assert_eq!(target_dpms_timeout_ms(&s, true, true), None);
        assert_eq!(target_dpms_timeout_ms(&s, false, true), Some(600_000));

        s.locked_dpms_ms = None;
        assert_eq!(target_dpms_timeout_ms(&s, true, false), Some(600_000));

        s.dpms_ms = None;
        s.locked_dpms_ms = Some(45_000);
        assert_eq!(target_dpms_timeout_ms(&s, false, false), None);
        assert_eq!(target_dpms_timeout_ms(&s, true, false), Some(45_000));
    }

    #[test]
    fn probe_timeout_and_keep_remaining_bounds() {
        let mut s = Settings::default();
        assert_eq!(compute_probe_timeout_ms(&s), None);

        s.idle_service_socket = Some("/run/mesh/ssh-mesh.sock".into());
        assert_eq!(compute_probe_timeout_ms(&s), Some(15_000));

        s.dpms_ms = Some(2_000);
        assert_eq!(compute_probe_timeout_ms(&s), Some(1_000));

        s.dpms_ms = Some(100_000);
        assert_eq!(compute_probe_timeout_ms(&s), Some(15_000));

        let now = Instant::now();
        assert_eq!(keep_remaining_ms(None, now), None);
        assert_eq!(
            keep_remaining_ms(Some(now + Duration::from_millis(40)), now),
            Some(40)
        );
        assert_eq!(
            keep_remaining_secs(Some(now + Duration::from_millis(40)), now),
            1
        );
        assert_eq!(
            keep_remaining_ms(Some(now + Duration::from_millis(1200)), now),
            Some(1200)
        );
        assert_eq!(
            keep_remaining_secs(Some(now + Duration::from_millis(1200)), now),
            2
        );
    }

    #[test]
    fn seat_id_derivation_honors_explicit_and_sanitizes() {
        assert_eq!(default_seat_id(Some("  desk\x07-1 ")), "desk-1");
        assert!(!default_seat_id(None).is_empty());
    }
}
