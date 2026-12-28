//! JSONL control protocol over `/run/mesh/remote-audio.sock`.

use crate::audio_pump::{AudioPump, PumpCommand, PumpSnapshot};
use crate::bluez::{AdapterStatus, BluezManager, DeviceInfo, PendingConfirmation};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

pub const DEFAULT_CONTROL_SOCKET: &str = "/run/mesh/remote-audio.sock";

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlRequest {
    Status,
    Scan {
        enable: bool,
    },
    Devices,
    Pair {
        addr: String,
        #[serde(default = "default_true")]
        auto_confirm: bool,
        #[serde(default = "default_pin")]
        pin: String,
        #[serde(default = "default_true")]
        trust: bool,
    },
    Confirm {
        addr: String,
        accept: bool,
    },
    Connect {
        addr: String,
    },
    Disconnect {
        addr: Option<String>,
    },
    Trust {
        addr: String,
        trusted: bool,
    },
    Remove {
        addr: String,
    },
    Volume {
        level: u16,
    },
    TestTone {
        #[serde(default = "default_freq")]
        freq_hz: f32,
        #[serde(default = "default_ms")]
        duration_ms: u64,
    },
}

fn default_true() -> bool {
    true
}
fn default_pin() -> String {
    "0000".to_string()
}
fn default_freq() -> f32 {
    440.0
}
fn default_ms() -> u64 {
    2000
}

#[derive(Debug, Serialize)]
pub struct StatusPayload {
    pub adapter: AdapterStatus,
    pub pump: PumpSnapshot,
    pub transport_volume: Option<u16>,
    pub pending_confirmation: Option<PendingConfirmation>,
}

#[derive(Debug, Serialize)]
pub struct ControlResponse<T: Serialize> {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Accept and serve JSONL requests on `listener`.
pub async fn serve_control(
    listener: UnixListener,
    bluez: Arc<BluezManager>,
    pump: Arc<AudioPump>,
) -> Result<()> {
    loop {
        let (stream, _) = listener.accept().await.context("accept control client")?;
        let bluez = Arc::clone(&bluez);
        let pump = Arc::clone(&pump);
        tokio::spawn(async move {
            if let Err(err) = handle_client(stream, bluez, pump).await {
                eprintln!("remote-audio: control client error: {err:#}");
            }
        });
    }
}

async fn handle_client(
    stream: UnixStream,
    bluez: Arc<BluezManager>,
    pump: Arc<AudioPump>,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let reply_json = match serde_json::from_str::<ControlRequest>(trimmed) {
            Ok(req) => dispatch_request(req, &bluez, &pump).await,
            Err(err) => err_json(&format!("invalid request: {err}")),
        };
        write_half.write_all(reply_json.as_bytes()).await?;
        write_half.write_all(b"\n").await?;
    }
    Ok(())
}

async fn dispatch_request(req: ControlRequest, bluez: &BluezManager, pump: &AudioPump) -> String {
    match req {
        ControlRequest::Status => match bluez.adapter_status().await {
            Ok(adapter) => ok_json(StatusPayload {
                adapter,
                pump: pump.snapshot(),
                transport_volume: bluez.active_transport_volume(),
                pending_confirmation: bluez.pending_confirmation(),
            }),
            Err(err) => err_json(&format!("{err:#}")),
        },
        ControlRequest::Scan { enable } => match bluez.set_discovery(enable).await {
            Ok(()) => ok_json(serde_json::json!({ "scanning": enable })),
            Err(err) => err_json(&format!("{err:#}")),
        },
        ControlRequest::Devices => match bluez.list_devices().await {
            Ok(devices) => ok_json(devices),
            Err(err) => err_json(&format!("{err:#}")),
        },
        ControlRequest::Pair {
            addr,
            auto_confirm,
            pin,
            trust,
        } => match bluez.pair_device(&addr, auto_confirm, &pin, trust).await {
            Ok(dev) => ok_json(dev),
            Err(err) => err_json(&format!("{err:#}")),
        },
        ControlRequest::Confirm { addr, accept } => match bluez.confirm_pair(&addr, accept) {
            Ok(()) => ok_json(serde_json::json!({ "confirmed": accept })),
            Err(err) => err_json(&format!("{err:#}")),
        },
        ControlRequest::Connect { addr } => match bluez.connect_a2dp(&addr).await {
            Ok(dev) => ok_json(dev),
            Err(err) => err_json(&format!("{err:#}")),
        },
        ControlRequest::Disconnect { addr } => match bluez.disconnect(addr.as_deref()).await {
            Ok(()) => ok_json(serde_json::json!({ "disconnected": true })),
            Err(err) => err_json(&format!("{err:#}")),
        },
        ControlRequest::Trust { addr, trusted } => match bluez.set_trusted(&addr, trusted).await {
            Ok(()) => ok_json(serde_json::json!({ "trusted": trusted })),
            Err(err) => err_json(&format!("{err:#}")),
        },
        ControlRequest::Remove { addr } => match bluez.remove_device(&addr).await {
            Ok(()) => ok_json(serde_json::json!({ "removed": addr })),
            Err(err) => err_json(&format!("{err:#}")),
        },
        ControlRequest::Volume { level } => match bluez.set_volume(level).await {
            Ok(mode) => ok_json(serde_json::json!({ "volume": level.min(127), "mode": mode })),
            Err(err) => err_json(&format!("{err:#}")),
        },
        ControlRequest::TestTone {
            freq_hz,
            duration_ms,
        } => {
            if pump.snapshot().active_transport.is_none() {
                return err_json("no active Bluetooth A2DP transport (pair/connect headset first)");
            }
            match pump.send(PumpCommand::PlayTestTone {
                freq_hz,
                duration: Duration::from_millis(duration_ms.clamp(100, 10_000)),
            }) {
                Ok(()) => ok_json(
                    serde_json::json!({ "playing": true, "freq_hz": freq_hz, "duration_ms": duration_ms }),
                ),
                Err(err) => err_json(&format!("{err:#}")),
            }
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

/// Client-side JSONL RPC helper for `remote-audio` CLI commands.
pub fn call_socket(socket_path: &Path, req: &ControlRequest) -> Result<serde_json::Value> {
    use std::io::{BufRead, BufReader as StdBufReader, Write};
    use std::os::unix::net::UnixStream as StdUnixStream;

    let mut stream = StdUnixStream::connect(socket_path)
        .with_context(|| format!("connect control socket {}", socket_path.display()))?;
    let line = serde_json::to_string(req)?;
    stream.write_all(line.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let mut reader = StdBufReader::new(stream);
    let mut reply = String::new();
    reader.read_line(&mut reply)?;
    let val: serde_json::Value =
        serde_json::from_str(reply.trim()).context("parse control reply JSON")?;
    if val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let msg = val
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        anyhow::bail!("{msg}");
    }
    Ok(val
        .get("result")
        .cloned()
        .unwrap_or(serde_json::Value::Null))
}

/// Helper to make `DeviceInfo` easily printable from raw JSON on CLI.
pub fn format_device_line(dev: &serde_json::Value) -> String {
    let addr = dev.get("addr").and_then(|v| v.as_str()).unwrap_or("?");
    let name = dev
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| dev.get("alias").and_then(|v| v.as_str()))
        .unwrap_or("<unnamed>");
    let audio = if dev
        .get("is_audio")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        "audio"
    } else {
        "other"
    };
    let paired = if dev.get("paired").and_then(|v| v.as_bool()).unwrap_or(false) {
        " paired"
    } else {
        ""
    };
    let connected = if dev
        .get("connected")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        " connected"
    } else {
        ""
    };
    let rssi = dev
        .get("rssi")
        .and_then(|v| v.as_i64())
        .map(|r| format!(" rssi={r}"))
        .unwrap_or_default();
    format!("{addr}  {name}  [{audio}{paired}{connected}{rssi}]")
}

// Keep unused-import-free check clean when DeviceInfo is only serialized.
#[allow(dead_code)]
fn _use_device_info(_: &DeviceInfo) {}
