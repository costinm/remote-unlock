//! `mesh-mic`: modular remote microphone router, sender bridge, and CLI.

use anyhow::{bail, Context, Result};
use lock_common::mic_status::{now_unix_secs, write_atomic, MicState, MicStatus};
use mesh_mic::dsp::generate_sine_frame;
use mesh_mic::frame::{
    encode_rtp_pcm16, ssrc_for_id, PcmFrame, RtpHeader, FRAME_MS, FRAME_SAMPLES, PT_L16_16K_BE,
    PT_PCM16_16K_LE,
};
use mesh_mic::hub::{HubConfig, HubHandle};
use mesh_mic::protocol::{
    call_socket, ControlRequest, FocusNotice, HelloPacket, DEFAULT_CONTROL_SOCKET,
};
use mesh_mic::router::{RouterConfig, SourceKind};
use mesh_mic::stt::SttBackend;
use mesh_mic::wake::WakeConfig;
use std::io::{self, ErrorKind, Read};
use std::net::{ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        print_help();
        return Ok(());
    }

    match args[0].as_str() {
        "hub" => cmd_hub(&args[1..]),
        "send" => cmd_send(&args[1..]),
        "register" => cmd_register(&args[1..]),
        "enable" => cmd_arm(&args[1..], true),
        "disable" => cmd_arm(&args[1..], false),
        "pin" => cmd_pin(&args[1..]),
        "mute" => cmd_mute(&args[1..]),
        "wake" => cmd_wake(&args[1..]),
        "status" => cmd_status(&args[1..]),
        other => bail!("unknown subcommand {other:?}; run `mesh-mic --help`"),
    }
}

fn print_help() {
    eprintln!(
        "Usage: mesh-mic <command> [options]\n\
         \n\
         Commands:\n\
           hub [--rtp-bind 0.0.0.0:46100] [--wyoming-bind <addr>] [--control-socket <path>]\n\
               [--rtp-out <host:port>] [--rtp-out-rate 16000|48000] [--pcm-out <path|->]\n\
               [--state-file <path>] [--local-device <id>]\n\
               [--wake-wyoming <host:port>] [--wake-model <name>] [--gate-rtp-on-wake]\n\
               [--asr-wyoming <host:port>] [--asr-lang <lang>] [--stt-cmd <cmd>]\n\
               [--utterance-dir <dir>] [--transcript-out <jsonl>]\n\
           send --hub <host:port> --id <id> [--room <room>] [--kind headset|array|phone|host]\n\
                [--ssrc <u32>] [--notify-bind <addr>] [--state-file <path>] [--gate-on-armed]\n\
                [--big-endian] [--test-tone <hz>] [--gain-db <db>]\n\
           register [--socket <path>] --id <id> [--room <room>] [--kind ...] [--ssrc <u32>] [--notify-addr <addr>]\n\
           enable [--socket <path>] <id|room|all>...\n\
           disable [--socket <path>] <id|room|all>...\n\
           pin [--socket <path>] <id|none>\n\
           mute [--socket <path>] <id> <on|off>\n\
           wake [--socket <path>] [name]\n\
           status [--socket <path>]"
    );
}

fn cmd_hub(args: &[String]) -> Result<()> {
    let mut asr_wyoming: Option<String> = None;
    let mut asr_lang: Option<String> = None;
    let mut stt_cmd: Option<String> = None;
    let mut cfg = HubConfig {
        rtp_bind: "0.0.0.0:46100".into(),
        wyoming_bind: None,
        control_socket: PathBuf::from(DEFAULT_CONTROL_SOCKET),
        rtp_out: None,
        rtp_out_rate: 16_000,
        pcm_out: None,
        state_file: None,
        local_device: None,
        wake_wyoming: None,
        wake_model: None,
        wake_gate: WakeConfig::default(),
        gate_rtp_on_wake: false,
        stt_backend: None,
        utterance_dir: None,
        transcript_out: None,
        router: RouterConfig::default(),
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--rtp-bind" => {
                i += 1;
                cfg.rtp_bind = args.get(i).context("missing --rtp-bind")?.clone();
            }
            "--wyoming-bind" => {
                i += 1;
                cfg.wyoming_bind = Some(args.get(i).context("missing --wyoming-bind")?.clone());
            }
            "--control-socket" => {
                i += 1;
                cfg.control_socket =
                    PathBuf::from(args.get(i).context("missing --control-socket")?);
            }
            "--rtp-out" => {
                i += 1;
                cfg.rtp_out = Some(args.get(i).context("missing --rtp-out")?.clone());
            }
            "--rtp-out-rate" => {
                i += 1;
                cfg.rtp_out_rate = args
                    .get(i)
                    .context("missing --rtp-out-rate")?
                    .parse()
                    .context("invalid --rtp-out-rate")?;
            }
            "--pcm-out" => {
                i += 1;
                cfg.pcm_out = Some(args.get(i).context("missing --pcm-out")?.clone());
            }
            "--state-file" => {
                i += 1;
                cfg.state_file = Some(PathBuf::from(args.get(i).context("missing --state-file")?));
            }
            "--local-device" => {
                i += 1;
                cfg.local_device = Some(args.get(i).context("missing --local-device")?.clone());
            }
            "--wake-wyoming" => {
                i += 1;
                cfg.wake_wyoming = Some(args.get(i).context("missing --wake-wyoming")?.clone());
            }
            "--wake-model" => {
                i += 1;
                cfg.wake_model = Some(args.get(i).context("missing --wake-model")?.clone());
            }
            "--gate-rtp-on-wake" => {
                cfg.gate_rtp_on_wake = true;
            }
            "--asr-wyoming" => {
                i += 1;
                asr_wyoming = Some(args.get(i).context("missing --asr-wyoming")?.clone());
            }
            "--asr-lang" => {
                i += 1;
                asr_lang = Some(args.get(i).context("missing --asr-lang")?.clone());
            }
            "--stt-cmd" => {
                i += 1;
                stt_cmd = Some(args.get(i).context("missing --stt-cmd")?.clone());
            }
            "--utterance-dir" => {
                i += 1;
                cfg.utterance_dir = Some(PathBuf::from(
                    args.get(i).context("missing --utterance-dir")?,
                ));
            }
            "--transcript-out" => {
                i += 1;
                cfg.transcript_out = Some(PathBuf::from(
                    args.get(i).context("missing --transcript-out")?,
                ));
            }
            other => bail!("unknown hub flag {other:?}"),
        }
        i += 1;
    }

    if asr_wyoming.is_some() && stt_cmd.is_some() {
        bail!("choose either --asr-wyoming or --stt-cmd");
    }
    cfg.stt_backend = if let Some(addr) = asr_wyoming {
        Some(SttBackend::Wyoming {
            addr,
            language: asr_lang,
        })
    } else {
        stt_cmd.map(|cmd| SttBackend::Command { cmd })
    };

    let handle = HubHandle::spawn(cfg)?;
    eprintln!(
        "mesh-mic hub ready: rtp={} control={}{}",
        handle.rtp_addr,
        handle.control_socket.display(),
        handle
            .wyoming_addr
            .map(|a| format!(" wyoming={a}"))
            .unwrap_or_default()
    );

    let stop = Arc::new(AtomicBool::new(false));
    install_sigint_handler(&stop);
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
    }
    handle.stop();
    Ok(())
}

fn cmd_send(args: &[String]) -> Result<()> {
    let mut hub: Option<String> = None;
    let mut id: Option<String> = None;
    let mut room = "default".to_string();
    let mut kind = SourceKind::Array;
    let mut ssrc: Option<u32> = None;
    let mut notify_bind = "0.0.0.0:0".to_string();
    let mut state_file: Option<PathBuf> = None;
    let mut gate_on_armed = false;
    let mut big_endian = false;
    let mut test_tone_hz: Option<f32> = None;
    let mut gain_db: f32 = -18.0;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--hub" => {
                i += 1;
                hub = Some(args.get(i).context("missing --hub")?.clone());
            }
            "--id" => {
                i += 1;
                id = Some(args.get(i).context("missing --id")?.clone());
            }
            "--room" => {
                i += 1;
                room = args.get(i).context("missing --room")?.clone();
            }
            "--kind" => {
                i += 1;
                let raw = args.get(i).context("missing --kind")?;
                kind = SourceKind::parse(raw).with_context(|| {
                    format!("invalid --kind {raw:?} (expected headset|array|phone|host)")
                })?;
            }
            "--ssrc" => {
                i += 1;
                ssrc = Some(args.get(i).context("missing --ssrc")?.parse()?);
            }
            "--notify-bind" => {
                i += 1;
                notify_bind = args.get(i).context("missing --notify-bind")?.clone();
            }
            "--state-file" => {
                i += 1;
                state_file = Some(PathBuf::from(args.get(i).context("missing --state-file")?));
            }
            "--gate-on-armed" => gate_on_armed = true,
            "--big-endian" => big_endian = true,
            "--test-tone" => {
                i += 1;
                test_tone_hz = Some(args.get(i).context("missing --test-tone")?.parse()?);
            }
            "--gain-db" => {
                i += 1;
                gain_db = args.get(i).context("missing --gain-db")?.parse()?;
            }
            other => bail!("unknown send flag {other:?}"),
        }
        i += 1;
    }

    let hub_str = hub.context("--hub <host:port> is required")?;
    let id_str = id.context("--id <id> is required")?;
    let hub_addr = hub_str
        .to_socket_addrs()
        .with_context(|| format!("resolve --hub {hub_str}"))?
        .next()
        .with_context(|| format!("no address for {hub_str}"))?;
    let ssrc = ssrc.unwrap_or_else(|| ssrc_for_id(&id_str));

    let sock = UdpSocket::bind(&notify_bind)
        .with_context(|| format!("bind sender UDP socket {notify_bind}"))?;
    sock.set_nonblocking(true)?;
    let notify_port = sock.local_addr()?.port();

    let hello_bytes = serde_json::to_vec(&HelloPacket {
        hello: true,
        id: id_str.clone(),
        room: room.clone(),
        kind,
        ssrc,
        notify_port: Some(notify_port),
    })?;

    let stop = Arc::new(AtomicBool::new(false));
    install_sigint_handler(&stop);

    let mut stdin = io::stdin().lock();
    let mut pcm_bytes = [0u8; FRAME_SAMPLES * 2];
    let mut frame: PcmFrame = [0i16; FRAME_SAMPLES];
    let mut rtp_buf = Vec::with_capacity(12 + FRAME_SAMPLES * 2);
    let mut rx_buf = [0u8; 1024];

    let mut seq = 1u16;
    let mut timestamp = 0u32;
    let mut phase = 0.0f32;
    let mut armed = false;
    let mut in_use = false;
    let mut last_hello = Instant::now()
        .checked_sub(Duration::from_secs(5))
        .unwrap_or_else(Instant::now);
    let mut last_state_write = Instant::now()
        .checked_sub(Duration::from_secs(5))
        .unwrap_or_else(Instant::now);

    let tick_dur = Duration::from_millis(FRAME_MS);
    let mut next_tick = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        while let Ok((len, _)) = sock.recv_from(&mut rx_buf) {
            if let Ok(notice) = serde_json::from_slice::<FocusNotice>(&rx_buf[..len]) {
                if notice.device == id_str {
                    let changed = armed != notice.armed || in_use != notice.in_use;
                    armed = notice.armed;
                    in_use = notice.in_use;
                    if changed {
                        eprintln!(
                            "mesh-mic [{id_str}]: armed={armed} in_use={in_use} active={}",
                            notice.active_device.as_deref().unwrap_or("none")
                        );
                        if let Some(path) = state_file.as_deref() {
                            let _ = write_sender_state(path, &room, armed, in_use);
                            last_state_write = Instant::now();
                        }
                    }
                }
            }
        }

        if last_hello.elapsed() >= Duration::from_millis(500) {
            let _ = sock.send_to(&hello_bytes, hub_addr);
            last_hello = Instant::now();
        }
        if let Some(path) = state_file.as_deref() {
            if last_state_write.elapsed() >= Duration::from_secs(2) {
                let _ = write_sender_state(path, &room, armed, in_use);
                last_state_write = Instant::now();
            }
        }

        if let Some(freq) = test_tone_hz {
            let now = Instant::now();
            if now < next_tick {
                std::thread::sleep((next_tick - now).min(Duration::from_millis(5)));
                continue;
            }
            next_tick += tick_dur;
            frame = generate_sine_frame(freq, gain_db, &mut phase);
        } else {
            match stdin.read_exact(&mut pcm_bytes) {
                Ok(()) => {
                    for (dst, pair) in frame.iter_mut().zip(pcm_bytes.chunks_exact(2)) {
                        *dst = i16::from_le_bytes([pair[0], pair[1]]);
                    }
                }
                Err(err) if err.kind() == ErrorKind::UnexpectedEof => break,
                Err(err) => return Err(err).context("read s16le PCM from stdin"),
            }
        }

        if gate_on_armed && !armed {
            continue;
        }

        let pt = if big_endian {
            PT_L16_16K_BE
        } else {
            PT_PCM16_16K_LE
        };
        encode_rtp_pcm16(
            RtpHeader {
                pt,
                seq,
                timestamp,
                ssrc,
            },
            &frame,
            big_endian,
            &mut rtp_buf,
        );
        let _ = sock.send_to(&rtp_buf, hub_addr);
        seq = seq.wrapping_add(1);
        timestamp = timestamp.wrapping_add(FRAME_SAMPLES as u32);
    }

    if let Some(path) = state_file.as_deref() {
        let _ = write_atomic(path, &MicStatus::off(), now_unix_secs());
    }
    Ok(())
}

fn write_sender_state(path: &Path, room: &str, armed: bool, in_use: bool) -> Result<()> {
    let status = if in_use {
        MicStatus {
            state: MicState::InUse,
            label: Some(room.to_string()),
        }
    } else if armed {
        MicStatus {
            state: MicState::Armed,
            label: Some(room.to_string()),
        }
    } else {
        MicStatus::off()
    };
    write_atomic(path, &status, now_unix_secs())
}

fn parse_socket_flag(args: &[String]) -> Result<(PathBuf, Vec<String>)> {
    let mut socket = PathBuf::from(DEFAULT_CONTROL_SOCKET);
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--socket" {
            i += 1;
            socket = PathBuf::from(args.get(i).context("missing --socket")?);
        } else {
            rest.push(args[i].clone());
        }
        i += 1;
    }
    Ok((socket, rest))
}

fn cmd_register(args: &[String]) -> Result<()> {
    let (socket, rest) = parse_socket_flag(args)?;
    let mut id: Option<String> = None;
    let mut room = "default".to_string();
    let mut kind = SourceKind::Array;
    let mut ssrc: Option<u32> = None;
    let mut notify_addr: Option<String> = None;

    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--id" => {
                i += 1;
                id = Some(rest.get(i).context("missing --id")?.clone());
            }
            "--room" => {
                i += 1;
                room = rest.get(i).context("missing --room")?.clone();
            }
            "--kind" => {
                i += 1;
                let raw = rest.get(i).context("missing --kind")?;
                kind = SourceKind::parse(raw).context("invalid --kind")?;
            }
            "--ssrc" => {
                i += 1;
                ssrc = Some(rest.get(i).context("missing --ssrc")?.parse()?);
            }
            "--notify-addr" => {
                i += 1;
                notify_addr = Some(rest.get(i).context("missing --notify-addr")?.clone());
            }
            other => bail!("unknown register flag {other:?}"),
        }
        i += 1;
    }

    let id = id.context("--id is required")?;
    let val = call_socket(
        &socket,
        &ControlRequest::Register {
            id,
            room,
            kind,
            ssrc,
            notify_addr,
        },
    )?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn cmd_arm(args: &[String], enable: bool) -> Result<()> {
    let (socket, targets) = parse_socket_flag(args)?;
    if targets.is_empty() {
        bail!(
            "usage: mesh-mic {} [--socket <path>] <id|room|all>...",
            if enable { "enable" } else { "disable" }
        );
    }
    let req = if enable {
        ControlRequest::Enable { targets }
    } else {
        ControlRequest::Disable { targets }
    };
    let val = call_socket(&socket, &req)?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn cmd_pin(args: &[String]) -> Result<()> {
    let (socket, rest) = parse_socket_flag(args)?;
    let target = rest.first().context("usage: mesh-mic pin <id|none>")?;
    let id = if target == "none" {
        None
    } else {
        Some(target.clone())
    };
    let val = call_socket(&socket, &ControlRequest::Pin { id })?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn cmd_mute(args: &[String]) -> Result<()> {
    let (socket, rest) = parse_socket_flag(args)?;
    if rest.len() != 2 {
        bail!("usage: mesh-mic mute [--socket <path>] <id> <on|off>");
    }
    let muted = match rest[1].as_str() {
        "on" => true,
        "off" => false,
        other => bail!("expected on|off, got {other:?}"),
    };
    let val = call_socket(
        &socket,
        &ControlRequest::Mute {
            id: rest[0].clone(),
            muted,
        },
    )?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn cmd_wake(args: &[String]) -> Result<()> {
    let (socket, rest) = parse_socket_flag(args)?;
    let name = rest.first().cloned();
    let val = call_socket(&socket, &ControlRequest::TriggerWake { name })?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn cmd_status(args: &[String]) -> Result<()> {
    let (socket, rest) = parse_socket_flag(args)?;
    if !rest.is_empty() {
        bail!("unexpected arguments to status");
    }
    let val = call_socket(&socket, &ControlRequest::Status)?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

static STOP_FLAG: std::sync::OnceLock<Arc<AtomicBool>> = std::sync::OnceLock::new();

extern "C" fn on_signal(_: libc::c_int) {
    if let Some(flag) = STOP_FLAG.get() {
        flag.store(true, Ordering::Relaxed);
    }
}

fn install_sigint_handler(stop: &Arc<AtomicBool>) {
    let _ = STOP_FLAG.set(Arc::clone(stop));
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
    }
}
