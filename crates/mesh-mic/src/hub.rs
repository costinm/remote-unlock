//! Modular mic hub: UDP RTP+hello ingest, optional Wyoming TCP ingest, 20 ms router loop,
//! optional Wyoming wake-word gate, local/cloud STT worker, Unix JSONL control, and locker state.

use crate::frame::{decode_rtp_pcm16, FRAME_MS, FRAME_SAMPLES};
use crate::outputs::{PcmSink, RtpOutput};
use crate::protocol::{ControlRequest, ControlResponse, FocusNotice, HelloPacket};
use crate::router::{FocusUpdate, MicRouter, RouterConfig};
use crate::stt::{SttBackend, SttWorker};
use crate::wake::{WakeClient, WakeConfig, WakeGate};
use crate::wyoming;
use anyhow::{Context, Result};
use lock_common::mic_status::{now_unix_secs, write_atomic, MicState, MicStatus};
use serde::Serialize;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct HubConfig {
    pub rtp_bind: String,
    pub wyoming_bind: Option<String>,
    pub control_socket: PathBuf,
    pub rtp_out: Option<String>,
    pub rtp_out_rate: u32,
    pub pcm_out: Option<String>,
    pub state_file: Option<PathBuf>,
    pub local_device: Option<String>,
    pub wake_wyoming: Option<String>,
    pub wake_model: Option<String>,
    pub wake_gate: WakeConfig,
    pub gate_rtp_on_wake: bool,
    pub stt_backend: Option<SttBackend>,
    pub utterance_dir: Option<PathBuf>,
    pub transcript_out: Option<PathBuf>,
    pub router: RouterConfig,
}

pub struct HubHandle {
    pub rtp_addr: SocketAddr,
    pub wyoming_addr: Option<SocketAddr>,
    pub control_socket: PathBuf,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl HubHandle {
    pub fn spawn(cfg: HubConfig) -> Result<Self> {
        let udp_sock = UdpSocket::bind(&cfg.rtp_bind)
            .with_context(|| format!("bind hub RTP UDP socket {}", cfg.rtp_bind))?;
        udp_sock
            .set_nonblocking(true)
            .context("set hub UDP socket nonblocking")?;
        let rtp_addr = udp_sock.local_addr()?;

        if let Some(parent) = cfg.control_socket.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create socket dir {}", parent.display()))?;
            }
        }
        let unix_listener = UnixListener::bind(&cfg.control_socket)
            .with_context(|| format!("bind control socket {}", cfg.control_socket.display()))?;
        unix_listener
            .set_nonblocking(true)
            .context("set control listener nonblocking")?;

        let wyoming_listener = match &cfg.wyoming_bind {
            Some(addr) => {
                let l = TcpListener::bind(addr)
                    .with_context(|| format!("bind wyoming TCP listener {addr}"))?;
                Some(l)
            }
            None => None,
        };
        let wyoming_addr = wyoming_listener
            .as_ref()
            .map(TcpListener::local_addr)
            .transpose()?;

        let rtp_out = match &cfg.rtp_out {
            Some(addr) => Some(RtpOutput::connect(addr, cfg.rtp_out_rate)?),
            None => None,
        };
        let pcm_out = match &cfg.pcm_out {
            Some(path) => Some(PcmSink::open(path)?),
            None => None,
        };

        let wake_client = cfg
            .wake_wyoming
            .clone()
            .map(|addr| WakeClient::spawn(addr, cfg.wake_model.clone()));
        let wake_gated = wake_client.is_some() || cfg.gate_rtp_on_wake;

        let stt_needed =
            wake_gated || cfg.stt_backend.is_some() || cfg.utterance_dir.is_some();
        let stt_worker = if stt_needed {
            Some(Arc::new(SttWorker::spawn(
                cfg.stt_backend.clone(),
                cfg.utterance_dir.clone(),
                cfg.transcript_out.clone(),
            )))
        } else {
            None
        };

        let (wake_tx, wake_rx) = mpsc::channel::<String>();
        let wake_listening = Arc::new(AtomicBool::new(false));
        let router = Arc::new(Mutex::new(MicRouter::new(cfg.router)));
        let stop = Arc::new(AtomicBool::new(false));
        let start = Instant::now();
        let mut threads = Vec::new();

        {
            let router = Arc::clone(&router);
            let stop = Arc::clone(&stop);
            let state_file = cfg.state_file.clone();
            let local_device = cfg.local_device.clone();
            let stt_ref = stt_worker.clone();
            let wake_flag = Arc::clone(&wake_listening);
            let wake_cfg = cfg.wake_gate;
            let gate_rtp = cfg.gate_rtp_on_wake;
            threads.push(
                std::thread::Builder::new()
                    .name("mesh-mic-tick".into())
                    .spawn(move || {
                        run_tick_loop(
                            udp_sock,
                            router,
                            rtp_out,
                            pcm_out,
                            state_file,
                            local_device,
                            wake_client,
                            wake_cfg,
                            wake_gated,
                            gate_rtp,
                            wake_rx,
                            wake_flag,
                            stt_ref,
                            start,
                            stop,
                        );
                    })?,
            );
        }

        {
            let router = Arc::clone(&router);
            let stop = Arc::clone(&stop);
            let stt_ref = stt_worker.clone();
            let wake_flag = Arc::clone(&wake_listening);
            threads.push(
                std::thread::Builder::new()
                    .name("mesh-mic-ctrl".into())
                    .spawn(move || {
                        run_control_loop(
                            unix_listener,
                            router,
                            wake_tx,
                            wake_flag,
                            stt_ref,
                            start,
                            stop,
                        );
                    })?,
            );
        }

        if let Some(listener) = wyoming_listener {
            let router = Arc::clone(&router);
            let stop = Arc::clone(&stop);
            threads.push(
                std::thread::Builder::new()
                    .name("mesh-mic-wyoming-srv".into())
                    .spawn(move || {
                        if let Err(err) = wyoming::serve_wyoming(listener, router, start, stop) {
                            eprintln!("mesh-mic: wyoming server error: {err:#}");
                        }
                    })?,
            );
        }

        Ok(Self {
            rtp_addr,
            wyoming_addr,
            control_socket: cfg.control_socket,
            stop,
            threads,
        })
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        for handle in self.threads {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.control_socket);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_tick_loop(
    udp_sock: UdpSocket,
    router: Arc<Mutex<MicRouter>>,
    mut rtp_out: Option<RtpOutput>,
    mut pcm_out: Option<PcmSink>,
    state_file: Option<PathBuf>,
    local_device: Option<String>,
    wake_client: Option<WakeClient>,
    wake_cfg: WakeConfig,
    wake_gated: bool,
    gate_rtp_on_wake: bool,
    wake_rx: Receiver<String>,
    wake_listening: Arc<AtomicBool>,
    stt_worker: Option<Arc<SttWorker>>,
    start: Instant,
    stop: Arc<AtomicBool>,
) {
    let mut rx_buf = [0u8; 4096];
    let tick_dur = Duration::from_millis(FRAME_MS);
    let mut next_tick = Instant::now() + tick_dur;
    let mut last_focus: HashMap<String, (bool, bool, Option<String>)> = HashMap::new();
    let mut last_focus_push = Instant::now();
    let mut last_state_status: Option<MicStatus> = None;
    let mut last_state_write = Instant::now()
        .checked_sub(Duration::from_secs(10))
        .unwrap_or_else(Instant::now);
    let mut wake_gate = WakeGate::new(wake_cfg);

    while !stop.load(Ordering::Relaxed) {
        loop {
            match udp_sock.recv_from(&mut rx_buf) {
                Ok((len, peer)) => {
                    let pkt = &rx_buf[..len];
                    let now_ms = start.elapsed().as_millis() as u64;
                    if pkt.first() == Some(&b'{') {
                        if let Ok(hello) = serde_json::from_slice::<HelloPacket>(pkt) {
                            if hello.hello {
                                let notify_addr = hello
                                    .notify_port
                                    .map(|p| SocketAddr::new(peer.ip(), p))
                                    .unwrap_or(peer);
                                let mut guard = router.lock().unwrap_or_else(|e| e.into_inner());
                                if !guard.has_ssrc(hello.ssrc) {
                                    let _ = guard.register(
                                        hello.id.clone(),
                                        hello.room,
                                        hello.kind,
                                        Some(hello.ssrc),
                                        Some(notify_addr),
                                    );
                                } else {
                                    guard.update_notify_addr(&hello.id, notify_addr);
                                }
                                guard.heartbeat(hello.ssrc, now_ms);
                            }
                        }
                    } else if let Some((hdr, frame)) = decode_rtp_pcm16(pkt) {
                        let mut guard = router.lock().unwrap_or_else(|e| e.into_inner());
                        guard.push_frame(hdr.ssrc, frame, now_ms);
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        let now = Instant::now();
        if now < next_tick {
            std::thread::sleep((next_tick - now).min(Duration::from_millis(5)));
            continue;
        }
        while next_tick <= now {
            next_tick += tick_dur;
        }

        let now_ms = start.elapsed().as_millis() as u64;
        let mut tick = {
            let mut guard = router.lock().unwrap_or_else(|e| e.into_inner());
            guard.tick(now_ms)
        };

        while let Ok(name) = wake_rx.try_recv() {
            wake_gate.trigger(name, tick.active_id.clone(), now_ms);
        }
        if let Some(client) = &wake_client {
            if tick.focus.iter().any(|f| f.armed) {
                client.send_frame(&tick.output);
            }
            if let Some(wake_name) = client.poll_detection() {
                eprintln!(
                    "mesh-mic: wake word detected ({wake_name}) on {:?}",
                    tick.active_id
                );
                wake_gate.trigger(wake_name, tick.active_id.clone(), now_ms);
            }
        }

        if let Some(utt) = wake_gate.step(&tick.output, tick.active_id.as_deref(), now_ms) {
            if let Some(worker) = &stt_worker {
                worker.submit(utt);
            }
        }
        let listening_now = wake_gate.is_listening();
        wake_listening.store(listening_now, Ordering::Relaxed);

        if wake_gated && !listening_now {
            for item in &mut tick.focus {
                item.in_use = false;
            }
        }

        let gated_frame = if gate_rtp_on_wake && !listening_now {
            [0i16; FRAME_SAMPLES]
        } else {
            tick.output
        };

        if let Some(out) = rtp_out.as_mut() {
            let _ = out.write_frame(&gated_frame);
        }
        if let Some(out) = pcm_out.as_mut() {
            let _ = out.write_frame(&gated_frame);
        }

        let periodic_push = last_focus_push.elapsed() >= Duration::from_secs(2);
        if periodic_push {
            last_focus_push = Instant::now();
        }
        let effective_active = if wake_gated && !listening_now {
            None
        } else {
            tick.active_id.clone()
        };
        for item in &tick.focus {
            let state_key = (item.armed, item.in_use, effective_active.clone());
            let changed = last_focus.get(&item.id) != Some(&state_key);
            if changed || periodic_push {
                last_focus.insert(item.id.clone(), state_key);
                if let Some(addr) = item.notify_addr {
                    let notice = FocusNotice {
                        device: item.id.clone(),
                        room: item.room.clone(),
                        armed: item.armed,
                        in_use: item.in_use,
                        active_device: effective_active.clone(),
                    };
                    if let Ok(bytes) = serde_json::to_vec(&notice) {
                        let _ = udp_sock.send_to(&bytes, addr);
                    }
                }
            }
        }

        if let Some(path) = state_file.as_deref() {
            let status = compute_mic_status(
                &tick.focus,
                local_device.as_deref(),
                wake_gated,
                listening_now,
            );
            if last_state_status.as_ref() != Some(&status)
                || last_state_write.elapsed() >= Duration::from_secs(2)
            {
                if let Err(err) = write_atomic(path, &status, now_unix_secs()) {
                    eprintln!("mesh-mic: write state file {}: {err:#}", path.display());
                } else {
                    last_state_status = Some(status);
                    last_state_write = Instant::now();
                }
            }
        }
    }

    if let Some(client) = wake_client {
        client.stop();
    }
    if let Some(path) = state_file.as_deref() {
        let _ = write_atomic(path, &MicStatus::off(), now_unix_secs());
    }
}

fn compute_mic_status(
    focus: &[FocusUpdate],
    local_device: Option<&str>,
    wake_gated: bool,
    wake_listening: bool,
) -> MicStatus {
    if let Some(dev) = local_device {
        return match focus.iter().find(|f| f.id == dev) {
            Some(f) if f.in_use => MicStatus {
                state: MicState::InUse,
                label: Some(f.room.clone()),
            },
            Some(f) if f.armed => MicStatus {
                state: MicState::Armed,
                label: Some(f.room.clone()),
            },
            _ => MicStatus::off(),
        };
    }

    if let Some(active) = focus.iter().find(|f| f.in_use) {
        return MicStatus {
            state: MicState::InUse,
            label: Some(active.id.clone()),
        };
    }
    if wake_gated && wake_listening {
        return MicStatus {
            state: MicState::InUse,
            label: Some("listening".into()),
        };
    }
    let armed_count = focus.iter().filter(|f| f.armed).count();
    if armed_count > 0 {
        let label = if armed_count == 1 {
            focus.iter().find(|f| f.armed).map(|f| f.id.clone())
        } else {
            Some(format!("{armed_count} armed"))
        };
        MicStatus {
            state: MicState::Armed,
            label,
        }
    } else {
        MicStatus::off()
    }
}

fn run_control_loop(
    listener: UnixListener,
    router: Arc<Mutex<MicRouter>>,
    wake_tx: Sender<String>,
    wake_listening: Arc<AtomicBool>,
    stt_worker: Option<Arc<SttWorker>>,
    start: Instant,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = handle_control_client(
                    stream,
                    &router,
                    &wake_tx,
                    &wake_listening,
                    stt_worker.as_deref(),
                    start,
                );
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => {
                eprintln!("mesh-mic: control accept error: {err:#}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn handle_control_client(
    stream: UnixStream,
    router: &Arc<Mutex<MicRouter>>,
    wake_tx: &Sender<String>,
    wake_listening: &Arc<AtomicBool>,
    stt_worker: Option<&SttWorker>,
    start: Instant,
) -> Result<()> {
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    while let Some(line) = reader.next_line_or_eof()? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<ControlRequest>(trimmed) {
            Ok(req) => dispatch_control(
                req,
                router,
                wake_tx,
                wake_listening,
                stt_worker,
                start.elapsed().as_millis() as u64,
            ),
            Err(err) => err_json(&format!("invalid request: {err}")),
        };
        writer.write_all(reply.as_bytes())?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }
    Ok(())
}

trait BufReadExt {
    fn next_line_or_eof(&mut self) -> std::io::Result<Option<String>>;
}

impl<T: BufRead> BufReadExt for T {
    fn next_line_or_eof(&mut self) -> std::io::Result<Option<String>> {
        let mut line = String::new();
        let n = self.read_line(&mut line)?;
        if n == 0 {
            Ok(None)
        } else {
            Ok(Some(line))
        }
    }
}

fn dispatch_control(
    req: ControlRequest,
    router: &Arc<Mutex<MicRouter>>,
    wake_tx: &Sender<String>,
    wake_listening: &Arc<AtomicBool>,
    stt_worker: Option<&SttWorker>,
    now_ms: u64,
) -> String {
    let mut guard = router.lock().unwrap_or_else(|e| e.into_inner());
    match req {
        ControlRequest::Register {
            id,
            room,
            kind,
            ssrc,
            notify_addr,
        } => {
            let parsed_addr = match notify_addr {
                Some(raw) => match raw.parse::<SocketAddr>() {
                    Ok(a) => Some(a),
                    Err(e) => return err_json(&format!("invalid notify_addr {raw:?}: {e}")),
                },
                None => None,
            };
            match guard.register(id.clone(), room, kind, ssrc, parsed_addr) {
                Ok(assigned) => {
                    ok_json(serde_json::json!({ "id": id, "ssrc": assigned, "armed": false }))
                }
                Err(e) => err_json(&format!("{e:#}")),
            }
        }
        ControlRequest::Unregister { id } => {
            let removed = guard.unregister(&id);
            ok_json(serde_json::json!({ "removed": removed }))
        }
        ControlRequest::Enable { targets } => {
            let changed = guard.set_armed(&targets, true);
            ok_json(serde_json::json!({ "enabled": changed }))
        }
        ControlRequest::Disable { targets } => {
            let changed = guard.set_armed(&targets, false);
            ok_json(serde_json::json!({ "disabled": changed }))
        }
        ControlRequest::Pin { id } => match guard.set_pin(id.as_deref()) {
            Ok(()) => ok_json(serde_json::json!({ "pinned": id })),
            Err(e) => err_json(&format!("{e:#}")),
        },
        ControlRequest::Mute { id, muted } => match guard.set_muted(&id, muted) {
            Ok(()) => ok_json(serde_json::json!({ "id": id, "muted": muted })),
            Err(e) => err_json(&format!("{e:#}")),
        },
        ControlRequest::TriggerWake { name } => {
            let wake_name = name.unwrap_or_else(|| "manual".to_string());
            let _ = wake_tx.send(wake_name.clone());
            ok_json(serde_json::json!({ "triggered": wake_name }))
        }
        ControlRequest::Status => {
            let snap = guard.snapshot(now_ms);
            ok_json(serde_json::json!({
                "active_id": snap.active_id,
                "pinned_id": snap.pinned_id,
                "wake_listening": wake_listening.load(Ordering::Relaxed),
                "last_transcript": stt_worker.and_then(SttWorker::last_transcript),
                "sources": snap.sources,
            }))
        }
    }
}

fn ok_json<T: Serialize>(value: T) -> String {
    serde_json::to_string(&ControlResponse {
        ok: true,
        result: Some(value),
        error: None,
    })
    .unwrap_or_else(|e| err_json(&format!("serialize error: {e}")))
}

fn err_json(msg: &str) -> String {
    serde_json::to_string(&ControlResponse::<serde_json::Value> {
        ok: false,
        result: None,
        error: Some(msg.to_string()),
    })
    .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"internal error\"}".to_string())
}
