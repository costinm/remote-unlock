//! `remote-audio`: Bluetooth A2DP Source + RTP/Opus receiver and master CLI.

use anyhow::{bail, Context, Result};
use remote_audio::audio_pump::AudioPump;
use remote_audio::bluez::BluezManager;
use remote_audio::control::{
    call_socket, format_device_line, serve_control, ControlRequest, DEFAULT_CONTROL_SOCKET,
};
use remote_audio::systemd::{notify_ready, take_listen_fds};
use std::io::{self, Write};
use std::net::UdpSocket;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixListener;

const DEFAULT_DBUS_ADDR: &str = "unix:path=/run/mesh/bt-bus.sock";
const DEFAULT_RTP_BIND: &str = "0.0.0.0:46000";
const REMOTE_BINARY_PATH: &str = "/opt/remote-unlock/bin/remote-audio";

fn main() -> Result<()> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.is_empty() || matches!(raw_args[0].as_str(), "-h" | "--help") {
        print_help();
        return Ok(());
    }

    let mut socket_path = std::env::var("REMOTE_AUDIO_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_CONTROL_SOCKET));
    let mut host: Option<String> = None;
    let mut idx = 0;

    while idx < raw_args.len() {
        match raw_args[idx].as_str() {
            "--socket" => {
                idx += 1;
                socket_path = PathBuf::from(raw_args.get(idx).context("missing --socket path")?);
                idx += 1;
            }
            "--host" => {
                idx += 1;
                host = Some(raw_args.get(idx).context("missing --host value")?.clone());
                idx += 1;
            }
            "-h" | "--help" => {
                print_help();
                return Ok(());
            }
            _ => break,
        }
    }

    let rest = &raw_args[idx..];
    if rest.is_empty() {
        print_help();
        return Ok(());
    }

    if let Some(target_host) = host {
        return run_remote_via_ssh(&target_host, &socket_path, rest);
    }

    match rest[0].as_str() {
        "serve" => run_serve(&socket_path, &rest[1..]),
        "status" => cmd_status(&socket_path),
        "scan" => cmd_scan(&socket_path, &rest[1..]),
        "devices" => cmd_devices(&socket_path),
        "pair" => cmd_pair(&socket_path, &rest[1..]),
        "confirm" => cmd_confirm(&socket_path, &rest[1..]),
        "connect" => cmd_connect(&socket_path, &rest[1..]),
        "disconnect" => cmd_disconnect(&socket_path, &rest[1..]),
        "trust" => cmd_trust(&socket_path, &rest[1..]),
        "remove" => cmd_remove(&socket_path, &rest[1..]),
        "volume" => cmd_volume(&socket_path, &rest[1..]),
        "test-tone" => cmd_test_tone(&socket_path, &rest[1..]),
        other => bail!("unknown subcommand {other:?}; run `remote-audio --help`"),
    }
}

fn print_help() {
    eprintln!(
        "Usage: remote-audio [--host <ssh-host>] [--socket <path>] <command>\n\
         \n\
         Commands:\n\
           serve [--control-socket <path>] [--rtp-bind <addr>] [--dbus <addr>] [--adapter <path>] [--jitter-ms <ms>]\n\
           pair [addr] [--timeout <secs>] [--pin <0000>] [--no-auto-confirm] [--no-trust]\n\
           scan on|off\n\
           devices\n\
           confirm <addr> yes|no\n\
           connect <addr>\n\
           disconnect [addr]\n\
           trust <addr> [true|false]\n\
           remove <addr>\n\
           volume <0..=127>\n\
           test-tone [--seconds <secs>] [--freq <hz>]\n\
           status"
    );
}

fn run_remote_via_ssh(host: &str, socket_path: &Path, rest: &[String]) -> Result<()> {
    let mut cmd = Command::new("ssh");
    let is_tty = unsafe { libc::isatty(0) == 1 };
    let is_interactive_pair = is_tty && rest.first().is_some_and(|s| s == "pair");
    if is_interactive_pair {
        cmd.arg("-t");
    } else {
        cmd.arg("-T");
    }
    cmd.arg(host).arg(REMOTE_BINARY_PATH);
    if socket_path != Path::new(DEFAULT_CONTROL_SOCKET) {
        cmd.arg("--socket").arg(socket_path);
    }
    for arg in rest {
        cmd.arg(arg);
    }
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let status = cmd
        .status()
        .with_context(|| format!("execute remote-audio over ssh {host}"))?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

fn run_serve(default_control_socket: &Path, args: &[String]) -> Result<()> {
    let mut control_socket = default_control_socket.to_path_buf();
    let mut rtp_bind = DEFAULT_RTP_BIND.to_string();
    let mut dbus_addr =
        std::env::var("DBUS_SYSTEM_BUS_ADDRESS").unwrap_or_else(|_| DEFAULT_DBUS_ADDR.to_string());
    let mut adapter: Option<String> = None;
    let mut jitter_ms: u32 = 60;

    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--control-socket" => {
                idx += 1;
                control_socket = PathBuf::from(args.get(idx).context("missing --control-socket")?);
            }
            "--rtp-bind" => {
                idx += 1;
                rtp_bind = args.get(idx).context("missing --rtp-bind")?.clone();
            }
            "--dbus" => {
                idx += 1;
                dbus_addr = args.get(idx).context("missing --dbus")?.clone();
            }
            "--adapter" => {
                idx += 1;
                adapter = Some(args.get(idx).context("missing --adapter")?.clone());
            }
            "--jitter-ms" => {
                idx += 1;
                jitter_ms = args
                    .get(idx)
                    .context("missing --jitter-ms")?
                    .parse()
                    .context("invalid --jitter-ms")?;
            }
            other => bail!("unknown serve flag {other:?}"),
        }
        idx += 1;
    }

    let mut control_fd: Option<OwnedFd> = None;
    let mut rtp_fd: Option<OwnedFd> = None;
    for (name, fd) in take_listen_fds() {
        match name.as_deref() {
            Some("rtp") => rtp_fd = Some(fd),
            Some("control") | None if control_fd.is_none() => control_fd = Some(fd),
            Some(_) if rtp_fd.is_none() => rtp_fd = Some(fd),
            _ => {}
        }
    }

    let udp_sock = match rtp_fd {
        Some(fd) => UdpSocket::from(fd),
        None => UdpSocket::bind(&rtp_bind)
            .with_context(|| format!("bind RTP UDP socket on {rtp_bind}"))?,
    };
    let std_listener = match control_fd {
        Some(fd) => StdUnixListener::from(fd),
        None => StdUnixListener::bind(&control_socket)
            .with_context(|| format!("bind control socket {}", control_socket.display()))?,
    };
    std_listener
        .set_nonblocking(true)
        .context("set control listener nonblocking")?;

    let pump = Arc::new(AudioPump::spawn(udp_sock, jitter_ms)?);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?;

    rt.block_on(async move {
        let listener = UnixListener::from_std(std_listener)?;
        let bluez = Arc::new(
            BluezManager::connect(&dbus_addr, adapter.as_deref(), Arc::clone(&pump)).await?,
        );
        notify_ready();
        eprintln!(
            "remote-audio: ready (adapter={} rtp={})",
            bluez
                .adapter_status()
                .await
                .map(|a| a.path)
                .unwrap_or_default(),
            rtp_bind
        );

        let ctrl = serve_control(listener, Arc::clone(&bluez), Arc::clone(&pump));
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            res = ctrl => res?,
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
        Ok(())
    })
}

fn cmd_status(socket: &Path) -> Result<()> {
    let val = call_socket(socket, &ControlRequest::Status)?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn cmd_scan(socket: &Path, args: &[String]) -> Result<()> {
    let enable = match args.first().map(String::as_str) {
        Some("on") => true,
        Some("off") => false,
        _ => bail!("usage: remote-audio scan on|off"),
    };
    let val = call_socket(socket, &ControlRequest::Scan { enable })?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn cmd_devices(socket: &Path) -> Result<()> {
    let val = call_socket(socket, &ControlRequest::Devices)?;
    let list = val.as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        println!("No discovered Bluetooth devices.");
        return Ok(());
    }
    for dev in &list {
        println!("{}", format_device_line(dev));
    }
    Ok(())
}

fn cmd_pair(socket: &Path, args: &[String]) -> Result<()> {
    let mut addr: Option<String> = None;
    let mut timeout_secs: u64 = 8;
    let mut pin = "0000".to_string();
    let mut auto_confirm = true;
    let mut trust = true;

    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--timeout" => {
                idx += 1;
                timeout_secs = args
                    .get(idx)
                    .context("missing --timeout value")?
                    .parse()
                    .context("invalid --timeout")?;
            }
            "--pin" => {
                idx += 1;
                pin = args.get(idx).context("missing --pin value")?.clone();
            }
            "--no-auto-confirm" => auto_confirm = false,
            "--no-trust" => trust = false,
            arg if !arg.starts_with('-') && addr.is_none() => {
                addr = Some(arg.to_string());
            }
            other => bail!("unknown pair argument {other:?}"),
        }
        idx += 1;
    }

    let target = match addr {
        Some(a) => a,
        None => discover_and_pick_audio(socket, timeout_secs)?,
    };

    eprintln!("Pairing and connecting A2DP on {target}...");
    let dev = call_socket(
        socket,
        &ControlRequest::Pair {
            addr: target,
            auto_confirm,
            pin,
            trust,
        },
    )?;
    println!("Paired: {}", format_device_line(&dev));
    Ok(())
}

fn discover_and_pick_audio(socket: &Path, timeout_secs: u64) -> Result<String> {
    eprintln!("Scanning for unpaired Bluetooth audio devices ({timeout_secs}s)...");
    call_socket(socket, &ControlRequest::Scan { enable: true })?;
    std::thread::sleep(Duration::from_secs(timeout_secs.max(1)));
    let val = call_socket(socket, &ControlRequest::Devices)?;
    let _ = call_socket(socket, &ControlRequest::Scan { enable: false });

    let all = val.as_array().cloned().unwrap_or_default();
    let audio: Vec<serde_json::Value> = all
        .iter()
        .filter(|d| {
            d.get("is_audio").and_then(|v| v.as_bool()) == Some(true)
                && d.get("paired").and_then(|v| v.as_bool()) != Some(true)
        })
        .cloned()
        .collect();

    match audio.len() {
        0 => {
            if !all.is_empty() {
                eprintln!("Discovered devices (none matched unpaired audio):");
                for d in &all {
                    eprintln!("  {}", format_device_line(d));
                }
            }
            bail!("no unpaired Bluetooth audio devices found; ensure headset is in pairing mode or pass explicit <addr>");
        }
        1 => {
            let picked = audio[0]
                .get("addr")
                .and_then(|v| v.as_str())
                .context("device missing addr")?
                .to_string();
            eprintln!("Selected {}", format_device_line(&audio[0]));
            Ok(picked)
        }
        _ => {
            println!("Multiple unpaired Bluetooth audio devices found:");
            for (i, d) in audio.iter().enumerate() {
                println!("  [{}] {}", i + 1, format_device_line(d));
            }
            if unsafe { libc::isatty(0) != 1 } {
                bail!("multiple audio devices found; re-run with `pair <addr>`");
            }
            print!("Select [1-{}]: ", audio.len());
            io::stdout().flush()?;
            let mut input = String::new();
            io::stdin().read_line(&mut input)?;
            let choice: usize = input.trim().parse().context("invalid selection")?;
            if !(1..=audio.len()).contains(&choice) {
                bail!("selection {choice} out of range");
            }
            Ok(audio[choice - 1]
                .get("addr")
                .and_then(|v| v.as_str())
                .context("device missing addr")?
                .to_string())
        }
    }
}

fn cmd_confirm(socket: &Path, args: &[String]) -> Result<()> {
    let addr = args
        .first()
        .context("usage: remote-audio confirm <addr> yes|no")?
        .clone();
    let accept = match args.get(1).map(String::as_str) {
        Some("yes" | "y" | "true") => true,
        Some("no" | "n" | "false") => false,
        _ => bail!("usage: remote-audio confirm <addr> yes|no"),
    };
    let val = call_socket(socket, &ControlRequest::Confirm { addr, accept })?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn cmd_connect(socket: &Path, args: &[String]) -> Result<()> {
    let addr = args
        .first()
        .context("usage: remote-audio connect <addr>")?
        .clone();
    let dev = call_socket(socket, &ControlRequest::Connect { addr })?;
    println!("{}", format_device_line(&dev));
    Ok(())
}

fn cmd_disconnect(socket: &Path, args: &[String]) -> Result<()> {
    let addr = args.first().cloned();
    let val = call_socket(socket, &ControlRequest::Disconnect { addr })?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn cmd_trust(socket: &Path, args: &[String]) -> Result<()> {
    let addr = args
        .first()
        .context("usage: remote-audio trust <addr> [true|false]")?
        .clone();
    let trusted = match args.get(1).map(String::as_str) {
        None | Some("true" | "on" | "yes") => true,
        Some("false" | "off" | "no") => false,
        Some(other) => bail!("invalid trust value {other:?}"),
    };
    let val = call_socket(socket, &ControlRequest::Trust { addr, trusted })?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn cmd_remove(socket: &Path, args: &[String]) -> Result<()> {
    let addr = args
        .first()
        .context("usage: remote-audio remove <addr>")?
        .clone();
    let val = call_socket(socket, &ControlRequest::Remove { addr })?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn cmd_volume(socket: &Path, args: &[String]) -> Result<()> {
    let level: u16 = args
        .first()
        .context("usage: remote-audio volume <0..=127>")?
        .parse()
        .context("invalid volume level")?;
    let val = call_socket(socket, &ControlRequest::Volume { level })?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}

fn cmd_test_tone(socket: &Path, args: &[String]) -> Result<()> {
    let mut seconds: f64 = 2.0;
    let mut freq_hz: f32 = 440.0;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--seconds" => {
                idx += 1;
                seconds = args
                    .get(idx)
                    .context("missing --seconds")?
                    .parse()
                    .context("invalid --seconds")?;
            }
            "--freq" => {
                idx += 1;
                freq_hz = args
                    .get(idx)
                    .context("missing --freq")?
                    .parse()
                    .context("invalid --freq")?;
            }
            other => bail!("unknown test-tone flag {other:?}"),
        }
        idx += 1;
    }
    let duration_ms = (seconds.clamp(0.1, 10.0) * 1000.0).round() as u64;
    let val = call_socket(
        socket,
        &ControlRequest::TestTone {
            freq_hz,
            duration_ms,
        },
    )?;
    println!("{}", serde_json::to_string_pretty(&val)?);
    Ok(())
}
