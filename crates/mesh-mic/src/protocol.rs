//! Control JSONL RPC and UDP hello/focus wire packets.

use crate::router::SourceKind;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

pub const DEFAULT_CONTROL_SOCKET: &str = "/run/mesh/mesh-mic.sock";

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlRequest {
    Register {
        id: String,
        room: String,
        kind: SourceKind,
        ssrc: Option<u32>,
        notify_addr: Option<String>,
    },
    Unregister {
        id: String,
    },
    Enable {
        targets: Vec<String>,
    },
    Disable {
        targets: Vec<String>,
    },
    Pin {
        id: Option<String>,
    },
    Mute {
        id: String,
        muted: bool,
    },
    TriggerWake {
        name: Option<String>,
    },
    Status,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ControlResponse<T> {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// UDP JSON hello/heartbeat sent by a sender node to the hub RTP port.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloPacket {
    pub hello: bool,
    pub id: String,
    pub room: String,
    pub kind: SourceKind,
    pub ssrc: u32,
    #[serde(default)]
    pub notify_port: Option<u16>,
}

/// UDP JSON status pushed by the hub back to armed/registered nodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusNotice {
    pub device: String,
    pub room: String,
    pub armed: bool,
    pub in_use: bool,
    pub active_device: Option<String>,
}

pub fn call_socket(socket_path: &Path, req: &ControlRequest) -> Result<serde_json::Value> {
    let mut stream = UnixStream::connect(socket_path)
        .with_context(|| format!("connect control socket {}", socket_path.display()))?;
    let line = serde_json::to_string(req)?;
    stream.write_all(line.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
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
