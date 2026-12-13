//! Mako-style Wayland-only layer-shell popup fallback (`zwlr_layer_shell_v1`).

use crate::{config::PopupPosition, sanitize_single_line, wrap_lines, Urgency};
use anyhow::{bail, Result};
use lock_common::runtime;
use font8x8::UnicodeFonts;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_layer, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    reexports::calloop::EventLoop,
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
    shm::{raw::RawPool, Shm, ShmHandler},
};
use std::{
    env,
    ffi::OsStr,
    os::fd::AsRawFd,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_buffer, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, QueueHandle,
};

const MARGIN: u32 = 12;
const CARD_GAP: u32 = 8;
const ACCENT_W: u32 = 6;
const PAD_X: u32 = 12;
const PAD_Y: u32 = 10;

/// Single toast card shown by the Wayland popup surface.
#[derive(Clone, Debug)]
pub struct PopupCard {
    pub id: u32,
    pub app_name: String,
    pub summary: String,
    pub body: String,
    pub urgency: Urgency,
    pub unread_count: usize,
    pub action_label: Option<String>,
    pub timeout_ms: u32,
    pub expires_at: Option<Instant>,
}

/// Commands from the daemon coordinator to the Wayland popup thread.
pub enum PopupCmd {
    Show(PopupCard),
    Close(u32),
    ClearAll,
    Shutdown,
}

/// Events emitted from the Wayland popup thread back to the daemon coordinator.
#[derive(Clone, Debug)]
pub enum PopupEvent {
    Clicked { id: u32, button: u32 },
    Expired { id: u32 },
    StatusChanged { connected: bool },
}

#[derive(Clone, Debug)]
pub struct PopupConfig {
    pub position: PopupPosition,
    pub width: u32,
    pub scale: u32,
    pub max_popups: usize,
}

pub struct WaylandPopupHandle {
    tx: mpsc::Sender<PopupCmd>,
    join: Option<JoinHandle<()>>,
}

impl WaylandPopupHandle {
    pub fn show(&self, card: PopupCard) {
        let _ = self.tx.send(PopupCmd::Show(card));
    }

    pub fn close(&self, id: u32) {
        let _ = self.tx.send(PopupCmd::Close(id));
    }

    pub fn clear_all(&self) {
        let _ = self.tx.send(PopupCmd::ClearAll);
    }

    pub fn shutdown(&mut self) {
        let _ = self.tx.send(PopupCmd::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for WaylandPopupHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HitRect {
    pub y_start: u32,
    pub y_end: u32,
    pub id: u32,
}

/// Spawns the resilient Wayland popup worker thread. Never fails startup if no
/// Wayland compositor is reachable yet.
pub fn spawn(
    cfg: PopupConfig,
    events_tx: mpsc::Sender<PopupEvent>,
) -> WaylandPopupHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let join = thread::spawn(move || {
        run_worker(cfg, cmd_rx, events_tx);
    });
    WaylandPopupHandle {
        tx: cmd_tx,
        join: Some(join),
    }
}

fn run_worker(
    cfg: PopupConfig,
    cmd_rx: mpsc::Receiver<PopupCmd>,
    events_tx: mpsc::Sender<PopupEvent>,
) {
    let mut cards: Vec<PopupCard> = Vec::new();
    let mut last_probe = Instant::now() - Duration::from_secs(10);
    let mut connected_reported = false;

    loop {
        let now = Instant::now();
        expire_cards(&mut cards, now, &events_tx);

        // Try connecting eagerly once at startup when WAYLAND_DISPLAY/SOCKET is set,
        // or whenever there are cards to render.
        let env_present =
            env::var_os("WAYLAND_SOCKET").is_some() || env::var_os("WAYLAND_DISPLAY").is_some();
        let should_try = !cards.is_empty()
            || (env_present && now.duration_since(last_probe) >= Duration::from_secs(5));

        if should_try {
            last_probe = now;
            if let Ok(()) = run_connected(&cfg, &mut cards, &cmd_rx, &events_tx, &mut connected_reported) {
                return;
            }
            if connected_reported {
                connected_reported = false;
                let _ = events_tx.send(PopupEvent::StatusChanged { connected: false });
            }
        }

        match cmd_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(PopupCmd::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Ok(cmd) => apply_cmd(&mut cards, cmd, &cfg),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn connect_wayland() -> Result<Connection> {
    if env::var_os("WAYLAND_SOCKET").is_some() {
        return Ok(Connection::connect_to_env()?);
    }
    let display = PathBuf::from(
        env::var_os("WAYLAND_DISPLAY")
            .as_deref()
            .unwrap_or_else(|| OsStr::new("wayland-0")),
    );
    let stream = if display.is_absolute() {
        UnixStream::connect(&display)?
    } else {
        let rt = runtime::open(&runtime::path()?)?;
        let path = PathBuf::from(format!("/proc/self/fd/{}", rt.as_raw_fd())).join(display);
        UnixStream::connect(path)?
    };
    Ok(Connection::from_socket(stream)?)
}

fn run_connected(
    cfg: &PopupConfig,
    cards: &mut Vec<PopupCard>,
    cmd_rx: &mpsc::Receiver<PopupCmd>,
    events_tx: &mpsc::Sender<PopupEvent>,
    connected_reported: &mut bool,
) -> Result<()> {
    let conn = connect_wayland()?;
    let (globals, event_queue) = registry_queue_init(&conn)?;
    let qh = event_queue.handle();
    let compositor = CompositorState::bind(&globals, &qh)?;
    let layer_shell = LayerShell::bind(&globals, &qh)?;
    let shm = Shm::bind(&globals, &qh)?;
    let mut event_loop = EventLoop::<PopupApp>::try_new()?;
    WaylandSource::new(conn.clone(), event_queue).insert(event_loop.handle())?;

    if !*connected_reported {
        *connected_reported = true;
        let _ = events_tx.send(PopupEvent::StatusChanged { connected: true });
    }

    let mut app = PopupApp {
        compositor,
        outputs: OutputState::new(&globals, &qh),
        registry: RegistryState::new(&globals),
        seats: SeatState::new(&globals, &qh),
        layer_shell,
        shm,
        pointers: Vec::new(),
        layer: None,
        pool: None,
        configured_size: None,
        desired_size: (cfg.width, 1),
        cards: std::mem::take(cards),
        hits: Vec::new(),
        cfg: cfg.clone(),
        events_tx: events_tx.clone(),
        dirty: false,
        closed_by_compositor: false,
    };

    if !app.cards.is_empty() {
        app.sync_surface(&qh);
    }

    let result: Result<()> = loop {
        if let Err(e) = event_loop.dispatch(Duration::from_millis(50), &mut app) {
            *cards = std::mem::take(&mut app.cards);
            break Err(e.into());
        }
        if app.closed_by_compositor {
            app.layer = None;
            app.pool = None;
            app.configured_size = None;
            app.closed_by_compositor = false;
        }

        let mut shutdown = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                PopupCmd::Shutdown => {
                    shutdown = true;
                    break;
                }
                other => {
                    apply_cmd(&mut app.cards, other, &app.cfg);
                    app.dirty = true;
                }
            }
        }
        if shutdown {
            break Ok(());
        }

        let before = app.cards.len();
        expire_cards(&mut app.cards, Instant::now(), &app.events_tx);
        if app.cards.len() != before {
            app.dirty = true;
        }

        if app.dirty {
            app.sync_surface(&qh);
            if app.layer.is_some() && app.configured_size.is_some() {
                if let Err(e) = app.draw(&qh) {
                    *cards = std::mem::take(&mut app.cards);
                    break Err(e);
                }
                app.dirty = false;
            } else if app.layer.is_none() {
                app.dirty = false;
            }
        }

        if let Err(e) = conn.flush() {
            *cards = std::mem::take(&mut app.cards);
            break Err(e.into());
        }
    };

    result
}

fn expire_cards(
    cards: &mut Vec<PopupCard>,
    now: Instant,
    events_tx: &mpsc::Sender<PopupEvent>,
) {
    cards.retain(|c| {
        if c.expires_at.is_some_and(|t| now >= t) {
            let _ = events_tx.send(PopupEvent::Expired { id: c.id });
            false
        } else {
            true
        }
    });
}

fn apply_cmd(cards: &mut Vec<PopupCard>, cmd: PopupCmd, cfg: &PopupConfig) {
    match cmd {
        PopupCmd::Show(mut card) => {
            if card.expires_at.is_none() && card.timeout_ms > 0 {
                card.expires_at = Some(Instant::now() + Duration::from_millis(u64::from(card.timeout_ms)));
            }
            if let Some(pos) = cards.iter().position(|c| c.id == card.id) {
                cards[pos] = card;
            } else {
                cards.insert(0, card);
                while cards.len() > cfg.max_popups {
                    if let Some(idx) = cards.iter().rposition(|c| c.urgency != Urgency::Critical) {
                        cards.remove(idx);
                    } else {
                        cards.pop();
                    }
                }
            }
        }
        PopupCmd::Close(id) => cards.retain(|c| c.id != id),
        PopupCmd::ClearAll => cards.clear(),
        PopupCmd::Shutdown => {}
    }
}

struct PopupApp {
    compositor: CompositorState,
    outputs: OutputState,
    registry: RegistryState,
    seats: SeatState,
    layer_shell: LayerShell,
    shm: Shm,
    pointers: Vec<(wl_seat::WlSeat, wl_pointer::WlPointer)>,
    layer: Option<LayerSurface>,
    pool: Option<RawPool>,
    configured_size: Option<(u32, u32)>,
    desired_size: (u32, u32),
    cards: Vec<PopupCard>,
    hits: Vec<HitRect>,
    cfg: PopupConfig,
    events_tx: mpsc::Sender<PopupEvent>,
    dirty: bool,
    closed_by_compositor: bool,
}

impl PopupApp {
    fn sync_surface(&mut self, qh: &QueueHandle<Self>) {
        if self.cards.is_empty() {
            self.layer = None;
            self.pool = None;
            self.configured_size = None;
            self.hits.clear();
            return;
        }
        let (w, h) = measure_stack(&self.cards, &self.cfg);
        self.desired_size = (w, h);
        if let Some(layer) = &self.layer {
            if self.configured_size != Some((w, h)) {
                layer.set_size(w, h);
                layer.wl_surface().commit();
            }
            return;
        }
        let surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some("remote-notify"),
            None,
        );
        let anchor = match self.cfg.position {
            PopupPosition::TopRight => Anchor::TOP | Anchor::RIGHT,
            PopupPosition::TopLeft => Anchor::TOP | Anchor::LEFT,
            PopupPosition::BottomRight => Anchor::BOTTOM | Anchor::RIGHT,
            PopupPosition::BottomLeft => Anchor::BOTTOM | Anchor::LEFT,
        };
        layer.set_anchor(anchor);
        layer.set_margin(MARGIN as i32, MARGIN as i32, MARGIN as i32, MARGIN as i32);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_exclusive_zone(-1);
        layer.set_size(w, h);
        layer.commit();
        self.layer = Some(layer);
        self.configured_size = None;
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        let Some(layer) = &self.layer else {
            return Ok(());
        };
        let (w, h) = self.desired_size;
        if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 16 * 1024 * 1024 {
            bail!("invalid popup dimensions {w}x{h}");
        }
        let (pixels, hits) = render_cards(&self.cards, w, h, &self.cfg);
        self.hits = hits;
        let mut pool = RawPool::new(pixels.len(), &self.shm)?;
        pool.mmap().copy_from_slice(&pixels);
        let buffer = pool.create_buffer(
            0,
            w as i32,
            h as i32,
            w as i32 * 4,
            wl_shm::Format::Argb8888,
            (),
            qh,
        );
        let surf = layer.wl_surface();
        surf.attach(Some(&buffer), 0, 0);
        surf.damage_buffer(0, 0, w as i32, h as i32);
        surf.commit();
        buffer.destroy();
        self.pool = Some(pool);
        Ok(())
    }
}

pub fn hit_test(hits: &[HitRect], y: f64) -> Option<u32> {
    if y < 0.0 {
        return None;
    }
    let yi = y as u32;
    hits.iter()
        .find(|r| yi >= r.y_start && yi < r.y_end)
        .map(|r| r.id)
}

fn card_lines(card: &PopupCard, max_cols: usize) -> (String, String, Vec<String>, Option<String>) {
    let header = sanitize_single_line(if card.app_name.is_empty() {
        "notify"
    } else {
        &card.app_name
    });
    let summary = sanitize_single_line(&card.summary);
    let body = wrap_lines(&crate::sanitize_terminal_text(&card.body), max_cols, 4);
    let action_hint = card
        .action_label
        .as_deref()
        .map(|lbl| format!("Click: {} | R-Click: dismiss", sanitize_single_line(lbl)));
    (header, summary, body, action_hint)
}

fn measure_card_height(card: &PopupCard, cfg: &PopupConfig) -> u32 {
    let scale = cfg.scale.clamp(1, 2);
    let glyph_px = 8 * scale;
    let line_h = glyph_px + 4;
    let text_w = cfg.width.saturating_sub(ACCENT_W + PAD_X * 2);
    let max_cols = (text_w / glyph_px).max(12) as usize;
    let (_, summary, body, action_hint) = card_lines(card, max_cols);

    let mut lines = 1u32; // app header
    if !summary.is_empty() {
        lines += 1;
    }
    lines += body.len() as u32;
    if action_hint.is_some() {
        lines += 1;
    }
    PAD_Y * 2 + lines * line_h
}

pub fn measure_stack(cards: &[PopupCard], cfg: &PopupConfig) -> (u32, u32) {
    if cards.is_empty() {
        return (cfg.width, 1);
    }
    let total_h: u32 = cards
        .iter()
        .enumerate()
        .map(|(i, c)| measure_card_height(c, cfg) + if i > 0 { CARD_GAP } else { 0 })
        .sum();
    (cfg.width, total_h.max(1))
}

/// Renders stacked Mako-style ARGB8888 popup cards and returns `(argb_bytes, hit_rects)`.
pub fn render_cards(
    cards: &[PopupCard],
    w: u32,
    h: u32,
    cfg: &PopupConfig,
) -> (Vec<u8>, Vec<HitRect>) {
    let mut canvas = vec![0u8; (w as usize) * (h as usize) * 4]; // transparent gaps
    let mut hits = Vec::new();
    let scale = cfg.scale.clamp(1, 2);
    let glyph_px = 8 * scale;
    let line_h = glyph_px + 4;
    let text_x = ACCENT_W + PAD_X;
    let max_cols = (w.saturating_sub(ACCENT_W + PAD_X * 2) / glyph_px).max(12) as usize;

    let mut y_cursor = 0u32;
    for (idx, card) in cards.iter().enumerate() {
        if idx > 0 {
            y_cursor += CARD_GAP;
        }
        let ch = measure_card_height(card, cfg);
        if y_cursor >= h {
            break;
        }
        let y_end = (y_cursor + ch).min(h);
        let accent = match card.urgency {
            Urgency::Low => 0xff607890u32,
            Urgency::Normal => 0xff4ea1f3u32,
            Urgency::Critical => 0xffe04f5fu32,
        };
        fill_rect(&mut canvas, w, h, 0, y_cursor, w, y_end, 0xff1a222c);
        stroke_rect(&mut canvas, w, h, 0, y_cursor, w, y_end, 0xff384c60);
        fill_rect(&mut canvas, w, h, 0, y_cursor, ACCENT_W, y_end, accent);

        let (header, summary, body, action_hint) = card_lines(card, max_cols);
        let mut ty = y_cursor + PAD_Y;
        let badge = format!("[{}]", card.unread_count);
        let hdr_cols = max_cols.saturating_sub(badge.len() + 1).max(4);
        let hdr_text = crate::truncate_chars(&header, hdr_cols);
        draw_text(&mut canvas, w, h, text_x, ty, scale, accent, &hdr_text);
        let badge_x = w.saturating_sub(PAD_X + badge.len() as u32 * glyph_px);
        draw_text(&mut canvas, w, h, badge_x, ty, scale, 0xff9fb2c4, &badge);
        ty += line_h;

        if !summary.is_empty() {
            let sum_text = crate::truncate_chars(&summary, max_cols);
            draw_text(&mut canvas, w, h, text_x, ty, scale, 0xfff0f4f8, &sum_text);
            ty += line_h;
        }
        for line in body {
            let clipped = crate::truncate_chars(&line, max_cols);
            draw_text(&mut canvas, w, h, text_x, ty, scale, 0xffc0ccd8, &clipped);
            ty += line_h;
        }
        if let Some(hint) = action_hint {
            let clipped = crate::truncate_chars(&hint, max_cols);
            draw_text(&mut canvas, w, h, text_x, ty, scale, 0xff8ea4b8, &clipped);
        }

        hits.push(HitRect {
            y_start: y_cursor,
            y_end,
            id: card.id,
        });
        y_cursor = y_end;
    }
    (canvas, hits)
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(canvas: &mut [u8], w: u32, h: u32, x0: u32, y0: u32, x1: u32, y1: u32, color: u32) {
    let bytes = color.to_ne_bytes();
    for y in y0.min(h)..y1.min(h) {
        let row_off = (y * w) as usize * 4;
        for x in x0.min(w)..x1.min(w) {
            let off = row_off + x as usize * 4;
            canvas[off..off + 4].copy_from_slice(&bytes);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_rect(canvas: &mut [u8], w: u32, h: u32, x0: u32, y0: u32, x1: u32, y1: u32, color: u32) {
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    fill_rect(canvas, w, h, x0, y0, x1, y0 + 1, color);
    fill_rect(canvas, w, h, x0, y1 - 1, x1, y1, color);
    fill_rect(canvas, w, h, x0, y0, x0 + 1, y1, color);
    fill_rect(canvas, w, h, x1 - 1, y0, x1, y1, color);
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    canvas: &mut [u8],
    w: u32,
    h: u32,
    x: u32,
    y: u32,
    scale: u32,
    color: u32,
    text: &str,
) {
    let bytes = color.to_ne_bytes();
    let step = 8 * scale;
    for (i, ch) in text.chars().enumerate() {
        let glyph = font8x8::BASIC_FONTS
            .get(ch)
            .or_else(|| font8x8::BASIC_FONTS.get('?'))
            .unwrap_or([0; 8]);
        for (gy, row) in glyph.iter().enumerate() {
            for gx in 0..8 {
                if row & (1 << gx) == 0 {
                    continue;
                }
                for dy in 0..scale {
                    for dx in 0..scale {
                        let px = x + i as u32 * step + gx * scale + dx;
                        let py = y + gy as u32 * scale + dy;
                        if px < w && py < h {
                            let off = ((py * w + px) * 4) as usize;
                            canvas[off..off + 4].copy_from_slice(&bytes);
                        }
                    }
                }
            }
        }
    }
}

impl CompositorHandler for PopupApp {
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

impl OutputHandler for PopupApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for PopupApp {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.closed_by_compositor = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        let w = if configure.new_size.0 > 0 {
            configure.new_size.0
        } else {
            self.desired_size.0
        };
        let h = if configure.new_size.1 > 0 {
            configure.new_size.1
        } else {
            self.desired_size.1
        };
        self.configured_size = Some((w, h));
        self.dirty = true;
    }
}

impl SeatHandler for PopupApp {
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
        if cap == Capability::Pointer && !self.pointers.iter().any(|(s, _)| *s == seat) {
            if let Ok(pointer) = self.seats.get_pointer(qh, &seat) {
                self.pointers.push((seat, pointer));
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
        if cap == Capability::Pointer {
            self.pointers.retain(|(s, p)| {
                if *s == seat {
                    p.release();
                    false
                } else {
                    true
                }
            });
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.pointers.retain(|(s, p)| {
            if *s == seat {
                p.release();
                false
            } else {
                true
            }
        });
    }
}

impl PointerHandler for PopupApp {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for ev in events {
            if let PointerEventKind::Press { button, .. } = ev.kind {
                if let Some(id) = hit_test(&self.hits, ev.position.1) {
                    let _ = self.events_tx.send(PopupEvent::Clicked { id, button });
                }
            }
        }
    }
}

impl ShmHandler for PopupApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for PopupApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(PopupApp);
delegate_output!(PopupApp);
delegate_layer!(PopupApp);
delegate_seat!(PopupApp);
delegate_pointer!(PopupApp);
delegate_shm!(PopupApp);
delegate_registry!(PopupApp);
wayland_client::delegate_noop!(PopupApp: ignore wl_buffer::WlBuffer);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_stacked_cards_with_hit_rects_and_transparent_gap() {
        let cfg = PopupConfig {
            position: PopupPosition::TopRight,
            width: 420,
            scale: 2,
            max_popups: 5,
        };
        let cards = vec![
            PopupCard {
                id: 10,
                app_name: "build".into(),
                summary: "Cargo failed".into(),
                body: "See stderr output".into(),
                urgency: Urgency::Critical,
                unread_count: 3,
                action_label: Some("Open".into()),
                timeout_ms: 0,
                expires_at: None,
            },
            PopupCard {
                id: 11,
                app_name: "mail".into(),
                summary: "New message".into(),
                body: String::new(),
                urgency: Urgency::Normal,
                unread_count: 2,
                action_label: None,
                timeout_ms: 5000,
                expires_at: None,
            },
        ];

        let (w, h) = measure_stack(&cards, &cfg);
        let (pixels, hits) = render_cards(&cards, w, h, &cfg);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].id, 10);
        assert_eq!(hits[1].id, 11);
        assert_eq!(hit_test(&hits, (hits[0].y_start + 5) as f64), Some(10));
        assert_eq!(hit_test(&hits, (hits[1].y_start + 5) as f64), Some(11));

        // Gap between card 0 and card 1 is transparent (all zeroes).
        let gap_y = hits[0].y_end + 1;
        assert!(gap_y < hits[1].y_start);
        assert_eq!(hit_test(&hits, gap_y as f64), None);
        let gap_off = (gap_y * w) as usize * 4;
        assert_eq!(&pixels[gap_off..gap_off + 4], &[0, 0, 0, 0]);

        // Critical accent bar color is present at (x=2, y=y_start+5).
        let acc_off = ((hits[0].y_start + 5) * w + 2) as usize * 4;
        assert_eq!(&pixels[acc_off..acc_off + 4], &0xffe04f5fu32.to_ne_bytes());
    }
}
