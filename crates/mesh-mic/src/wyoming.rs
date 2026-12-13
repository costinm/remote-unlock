//! Wyoming TCP protocol framing and audio-stream ingest into [`MicRouter`].

use crate::frame::{PcmFrame, FRAME_SAMPLES, SAMPLE_RATE};
use crate::router::{MicRouter, SourceKind};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_HEADER_LINE: usize = 16 * 1024;
const MAX_DATA_BYTES: usize = 64 * 1024;
const MAX_PAYLOAD_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct WyomingEvent {
    pub event_type: String,
    pub data: Map<String, Value>,
    pub payload: Vec<u8>,
}

#[derive(Debug, Deserialize)]
struct RawHeader {
    #[serde(rename = "type")]
    event_type: String,
    #[serde(default)]
    data: Option<Map<String, Value>>,
    #[serde(default)]
    data_length: usize,
    #[serde(default)]
    payload_length: usize,
}

#[derive(Debug, Serialize)]
struct WireHeader<'a> {
    #[serde(rename = "type")]
    event_type: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_length: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload_length: Option<usize>,
}

/// Read one Wyoming event (`JSON header\n` + optional JSON `data` + optional binary `payload`).
/// Returns `Ok(None)` on clean EOF.
pub fn read_event<R: BufRead>(reader: &mut R) -> Result<Option<WyomingEvent>> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        if line.len() > MAX_HEADER_LINE {
            bail!("wyoming header line too large ({} bytes)", line.len());
        }
        if !line.trim().is_empty() {
            break;
        }
    }

    let hdr: RawHeader = serde_json::from_str(line.trim_end_matches(['\r', '\n']))
        .context("parse wyoming JSON header")?;
    if hdr.data_length > MAX_DATA_BYTES {
        bail!("wyoming data_length {} exceeds limit", hdr.data_length);
    }
    if hdr.payload_length > MAX_PAYLOAD_BYTES {
        bail!("wyoming payload_length {} exceeds limit", hdr.payload_length);
    }

    let mut data = hdr.data.unwrap_or_default();
    if hdr.data_length > 0 {
        let mut buf = vec![0u8; hdr.data_length];
        reader.read_exact(&mut buf)?;
        let extra: Map<String, Value> =
            serde_json::from_slice(&buf).context("parse wyoming trailing data JSON")?;
        data.extend(extra);
    }

    let mut payload = Vec::new();
    if hdr.payload_length > 0 {
        payload.resize(hdr.payload_length, 0);
        reader.read_exact(&mut payload)?;
    }

    Ok(Some(WyomingEvent {
        event_type: hdr.event_type,
        data,
        payload,
    }))
}

/// Write one Wyoming event using standard `data_length` / `payload_length` framing.
pub fn write_event<W: Write>(
    writer: &mut W,
    event_type: &str,
    data: Option<&Value>,
    payload: &[u8],
) -> Result<()> {
    let data_bytes = match data {
        Some(v) => serde_json::to_vec(v)?,
        None => Vec::new(),
    };
    let wire = WireHeader {
        event_type,
        data_length: (!data_bytes.is_empty()).then_some(data_bytes.len()),
        payload_length: (!payload.is_empty()).then_some(payload.len()),
    };
    let mut hdr_line = serde_json::to_string(&wire)?;
    hdr_line.push('\n');
    writer.write_all(hdr_line.as_bytes())?;
    if !data_bytes.is_empty() {
        writer.write_all(&data_bytes)?;
    }
    if !payload.is_empty() {
        writer.write_all(payload)?;
    }
    writer.flush()?;
    Ok(())
}

pub fn serve_wyoming(
    listener: TcpListener,
    router: Arc<Mutex<MicRouter>>,
    start: Instant,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    listener
        .set_nonblocking(true)
        .context("set wyoming TCP listener nonblocking")?;
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, peer)) => {
                let router = Arc::clone(&router);
                let stop = Arc::clone(&stop);
                std::thread::Builder::new()
                    .name("mesh-mic-wyoming".into())
                    .spawn(move || {
                        let fallback_id = format!("wyoming-{}", peer.port());
                        if let Err(err) = handle_client(stream, fallback_id, router, start, stop) {
                            eprintln!("mesh-mic: wyoming client {peer} ended: {err:#}");
                        }
                    })?;
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => return Err(err).context("accept wyoming TCP client"),
        }
    }
    Ok(())
}

fn handle_client(
    stream: TcpStream,
    fallback_id: String,
    router: Arc<Mutex<MicRouter>>,
    start: Instant,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_millis(250)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);

    let mut active_ssrc: Option<u32> = None;
    let mut stream_rate = SAMPLE_RATE;
    let mut stream_width = 2u32;
    let mut stream_channels = 1u32;
    let mut pcm_accum: Vec<u8> = Vec::with_capacity(FRAME_SAMPLES * 4);

    while !stop.load(Ordering::Relaxed) {
        let ev = match read_event(&mut reader) {
            Ok(Some(ev)) => ev,
            Ok(None) => break,
            Err(err) => {
                if let Some(io_err) = err.downcast_ref::<std::io::Error>() {
                    if matches!(
                        io_err.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut
                    ) {
                        continue;
                    }
                }
                return Err(err);
            }
        };

        let now_ms = start.elapsed().as_millis() as u64;
        match ev.event_type.as_str() {
            "ping" => {
                let data = (!ev.data.is_empty()).then(|| Value::Object(ev.data.clone()));
                write_event(&mut writer, "pong", data.as_ref(), &[])?;
            }
            "describe" => {
                let info = json!({
                    "asr": [],
                    "tts": [],
                    "handle": [],
                    "intent": [],
                    "wake": []
                });
                write_event(&mut writer, "info", Some(&info), &[])?;
            }
            "audio-start" => {
                stream_rate = ev
                    .data
                    .get("rate")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::from(SAMPLE_RATE)) as u32;
                stream_width = ev
                    .data
                    .get("width")
                    .and_then(Value::as_u64)
                    .unwrap_or(2) as u32;
                stream_channels = ev
                    .data
                    .get("channels")
                    .and_then(Value::as_u64)
                    .unwrap_or(1) as u32;

                let id = ev
                    .data
                    .get("name")
                    .or_else(|| ev.data.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or(&fallback_id)
                    .to_string();
                let room = ev
                    .data
                    .get("room")
                    .and_then(Value::as_str)
                    .unwrap_or("wyoming")
                    .to_string();
                let kind = ev
                    .data
                    .get("kind")
                    .and_then(Value::as_str)
                    .and_then(SourceKind::parse)
                    .unwrap_or(SourceKind::Array);

                let mut guard = router.lock().unwrap_or_else(|e| e.into_inner());
                let ssrc = guard.register(id, room, kind, None, None)?;
                guard.heartbeat(ssrc, now_ms);
                active_ssrc = Some(ssrc);
                pcm_accum.clear();
            }
            "audio-chunk" => {
                let rate = ev
                    .data
                    .get("rate")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32)
                    .unwrap_or(stream_rate);
                let width = ev
                    .data
                    .get("width")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32)
                    .unwrap_or(stream_width);
                let channels = ev
                    .data
                    .get("channels")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32)
                    .unwrap_or(stream_channels);

                if rate != SAMPLE_RATE || width != 2 || channels != 1 {
                    bail!(
                        "unsupported wyoming audio format rate={rate} width={width} channels={channels} (expected 16000 Hz, 16-bit, mono)"
                    );
                }

                let ssrc = match active_ssrc {
                    Some(s) => s,
                    None => {
                        let mut guard = router.lock().unwrap_or_else(|e| e.into_inner());
                        let s = guard.register(
                            fallback_id.clone(),
                            "wyoming".into(),
                            SourceKind::Array,
                            None,
                            None,
                        )?;
                        guard.heartbeat(s, now_ms);
                        active_ssrc = Some(s);
                        s
                    }
                };

                pcm_accum.extend_from_slice(&ev.payload);
                let frame_bytes = FRAME_SAMPLES * 2;
                let mut offset = 0usize;
                if pcm_accum.len() >= frame_bytes {
                    let mut guard = router.lock().unwrap_or_else(|e| e.into_inner());
                    while offset + frame_bytes <= pcm_accum.len() {
                        let mut frame: PcmFrame = [0i16; FRAME_SAMPLES];
                        for (dst, pair) in frame
                            .iter_mut()
                            .zip(pcm_accum[offset..offset + frame_bytes].chunks_exact(2))
                        {
                            *dst = i16::from_le_bytes([pair[0], pair[1]]);
                        }
                        guard.push_frame(ssrc, frame, now_ms);
                        offset += frame_bytes;
                    }
                    pcm_accum.drain(..offset);
                }
            }
            "audio-stop" => {
                pcm_accum.clear();
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parses_inline_and_trailing_data_plus_binary_payload() {
        let mut wire = Vec::new();
        let data = json!({"rate": 16000, "width": 2, "channels": 1, "name": "sat1"});
        let payload = vec![1u8, 2, 3, 4, 5, 6];
        write_event(&mut wire, "audio-chunk", Some(&data), &payload).unwrap();

        let mut cur = Cursor::new(wire);
        let ev = read_event(&mut cur).unwrap().unwrap();
        assert_eq!(ev.event_type, "audio-chunk");
        assert_eq!(ev.data.get("rate").and_then(Value::as_u64), Some(16000));
        assert_eq!(ev.data.get("name").and_then(Value::as_str), Some("sat1"));
        assert_eq!(ev.payload, payload);
        assert!(read_event(&mut cur).unwrap().is_none());

        // Also test inline `data` object (used by some Wyoming clients).
        let inline = b"{\"type\":\"ping\",\"data\":{\"text\":\"hi\"}}\n";
        let mut cur2 = Cursor::new(&inline[..]);
        let ev2 = read_event(&mut cur2).unwrap().unwrap();
        assert_eq!(ev2.event_type, "ping");
        assert_eq!(ev2.data.get("text").and_then(Value::as_str), Some("hi"));
    }

    #[test]
    fn rechunks_arbitrary_wyoming_payloads_into_320_sample_frames() {
        use crate::router::{MicRouter, RouterConfig};

        let router = Arc::new(Mutex::new(MicRouter::new(RouterConfig::default())));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let start = Instant::now();

        let r_srv = Arc::clone(&router);
        let s_srv = Arc::clone(&stop);
        let srv = std::thread::spawn(move || serve_wyoming(listener, r_srv, start, s_srv).unwrap());

        let mut client = TcpStream::connect(addr).unwrap();
        write_event(&mut client, "ping", None, &[]).unwrap();
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let pong = read_event(&mut reader).unwrap().unwrap();
        assert_eq!(pong.event_type, "pong");

        // Send 1024-byte chunks (512 samples) + 256-byte chunk (128 samples) = 640 samples = 2 exact 320-sample frames.
        write_event(
            &mut client,
            "audio-start",
            Some(&json!({"rate": 16000, "width": 2, "channels": 1, "name": "esp-wyoming", "room": "study"})),
            &[],
        )
        .unwrap();

        // Poll briefly until audio-start registers the source, then arm it.
        for _ in 0..20 {
            if router
                .lock()
                .unwrap()
                .snapshot(start.elapsed().as_millis() as u64)
                .sources
                .iter()
                .any(|s| s.id == "esp-wyoming")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        router.lock().unwrap().set_armed(&["esp-wyoming".into()], true);

        let mut samples = Vec::new();
        for i in 0..640 {
            let v = if i % 2 == 0 { 4000i16 } else { -4000i16 };
            samples.extend_from_slice(&v.to_le_bytes());
        }
        write_event(
            &mut client,
            "audio-chunk",
            Some(&json!({"rate": 16000, "width": 2, "channels": 1})),
            &samples[..1024],
        )
        .unwrap();
        write_event(
            &mut client,
            "audio-chunk",
            Some(&json!({"rate": 16000, "width": 2, "channels": 1})),
            &samples[1024..],
        )
        .unwrap();

        let mut active_seen = false;
        for _ in 0..25 {
            let tick = router
                .lock()
                .unwrap()
                .tick(start.elapsed().as_millis() as u64);
            if tick.active_id.as_deref() == Some("esp-wyoming") {
                active_seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(active_seen);

        drop(client);
        stop.store(true, Ordering::Relaxed);
        srv.join().unwrap();
    }
}
