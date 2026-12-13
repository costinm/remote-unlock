//! Wyoming wake-word client and utterance endpointing gate.

use crate::dsp::{AnalyzerConfig, SignalAnalyzer};
use crate::frame::{PcmFrame, FRAME_SAMPLES, SAMPLE_RATE};
use crate::wyoming::{read_event, write_event};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufReader, ErrorKind};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub struct WakeConfig {
    pub silence_ms: u64,
    pub no_speech_timeout_ms: u64,
    pub max_utterance_ms: u64,
    pub preroll_frames: usize,
}

impl Default for WakeConfig {
    fn default() -> Self {
        Self {
            silence_ms: 1200,
            no_speech_timeout_ms: 4000,
            max_utterance_ms: 15_000,
            preroll_frames: 25, // 500 ms
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompletedUtterance {
    pub wake_name: String,
    pub source_id: Option<String>,
    pub samples: Vec<i16>,
}

enum GateState {
    Idle,
    Listening {
        wake_name: String,
        source_id: Option<String>,
        started_ms: u64,
        last_speech_ms: u64,
        speech_seen: bool,
        samples: Vec<i16>,
    },
}

/// Pure, deterministic hotword-to-utterance endpointing state machine.
pub struct WakeGate {
    cfg: WakeConfig,
    analyzer: SignalAnalyzer,
    preroll: VecDeque<PcmFrame>,
    state: GateState,
}

impl WakeGate {
    pub fn new(cfg: WakeConfig) -> Self {
        Self {
            cfg,
            analyzer: SignalAnalyzer::new(AnalyzerConfig::default()),
            preroll: VecDeque::with_capacity(cfg.preroll_frames),
            state: GateState::Idle,
        }
    }

    pub fn is_listening(&self) -> bool {
        matches!(self.state, GateState::Listening { .. })
    }

    pub fn reset(&mut self) {
        self.preroll.clear();
        self.state = GateState::Idle;
        self.analyzer.reset();
    }

    /// Trigger utterance capture (from hotword detection or manual `wake` command).
    pub fn trigger(&mut self, wake_name: String, source_id: Option<String>, now_ms: u64) -> bool {
        if self.is_listening() {
            return false;
        }
        let mut samples = Vec::with_capacity(
            (self.preroll.len() + 50) * FRAME_SAMPLES,
        );
        for frame in self.preroll.drain(..) {
            samples.extend_from_slice(&frame);
        }
        self.state = GateState::Listening {
            wake_name,
            source_id,
            started_ms: now_ms,
            last_speech_ms: now_ms,
            speech_seen: false,
            samples,
        };
        true
    }

    /// Feed one 20 ms 16 kHz mono frame. Returns a completed utterance when speech finishes.
    pub fn step(
        &mut self,
        frame: &PcmFrame,
        source_id: Option<&str>,
        now_ms: u64,
    ) -> Option<CompletedUtterance> {
        let metrics = self.analyzer.analyze(frame);

        match &mut self.state {
            GateState::Idle => {
                if self.cfg.preroll_frames > 0 {
                    while self.preroll.len() >= self.cfg.preroll_frames {
                        self.preroll.pop_front();
                    }
                    self.preroll.push_back(*frame);
                }
                None
            }
            GateState::Listening {
                wake_name,
                source_id: src,
                started_ms,
                last_speech_ms,
                speech_seen,
                samples,
            } => {
                samples.extend_from_slice(frame);
                if src.is_none() {
                    if let Some(id) = source_id {
                        *src = Some(id.to_string());
                    }
                }
                if metrics.is_speech {
                    *speech_seen = true;
                    *last_speech_ms = now_ms;
                }

                let elapsed = now_ms.saturating_sub(*started_ms);
                let silence = now_ms.saturating_sub(*last_speech_ms);
                let done = elapsed >= self.cfg.max_utterance_ms
                    || (*speech_seen && silence >= self.cfg.silence_ms)
                    || (!*speech_seen && elapsed >= self.cfg.no_speech_timeout_ms);

                if done {
                    let completed = CompletedUtterance {
                        wake_name: wake_name.clone(),
                        source_id: src.clone(),
                        samples: std::mem::take(samples),
                    };
                    self.state = GateState::Idle;
                    Some(completed)
                } else {
                    None
                }
            }
        }
    }
}

/// Non-blocking handle to a background Wyoming wake-word TCP client (e.g. `wyoming-openwakeword`).
pub struct WakeClient {
    frame_tx: SyncSender<PcmFrame>,
    detect_rx: Receiver<String>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WakeClient {
    pub fn spawn(addr: String, model: Option<String>) -> Self {
        let (frame_tx, frame_rx) = mpsc::sync_channel::<PcmFrame>(32);
        let (detect_tx, detect_rx) = mpsc::channel::<String>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = std::thread::Builder::new()
            .name("mesh-mic-wake".into())
            .spawn(move || {
                run_wake_client(&addr, model.as_deref(), frame_rx, detect_tx, stop_bg);
            })
            .ok();

        Self {
            frame_tx,
            detect_rx,
            stop,
            handle,
        }
    }

    pub fn send_frame(&self, frame: &PcmFrame) {
        let _ = self.frame_tx.try_send(*frame);
    }

    pub fn poll_detection(&self) -> Option<String> {
        self.detect_rx.try_recv().ok()
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_wake_client(
    addr: &str,
    model: Option<&str>,
    frame_rx: Receiver<PcmFrame>,
    detect_tx: mpsc::Sender<String>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        let stream = match TcpStream::connect(addr) {
            Ok(s) => s,
            Err(_) => {
                // Drain stale queued frames while reconnecting.
                while frame_rx.try_recv().is_ok() {}
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let Ok(reader_stream) = stream.try_clone() else {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        let mut writer = stream;

        let detect_data = model.map(|name| json!({ "names": [name] }));
        if write_event(&mut writer, "detect", detect_data.as_ref(), &[]).is_err()
            || write_event(
                &mut writer,
                "audio-start",
                Some(&json!({ "rate": SAMPLE_RATE, "width": 2, "channels": 1 })),
                &[],
            )
            .is_err()
        {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }

        let conn_closed = Arc::new(AtomicBool::new(false));
        let conn_closed_rx = Arc::clone(&conn_closed);
        let stop_rx = Arc::clone(&stop);
        let detect_tx_rx = detect_tx.clone();

        let rx_thread = std::thread::spawn(move || {
            let _ = reader_stream.set_read_timeout(Some(Duration::from_millis(250)));
            let mut reader = BufReader::new(reader_stream);
            while !stop_rx.load(Ordering::Relaxed) && !conn_closed_rx.load(Ordering::Relaxed) {
                match read_event(&mut reader) {
                    Ok(Some(ev)) if ev.event_type == "detection" => {
                        let name = ev
                            .data
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("wake")
                            .to_string();
                        let _ = detect_tx_rx.send(name);
                    }
                    Ok(Some(_)) => {}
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
                        break;
                    }
                }
            }
            conn_closed_rx.store(true, Ordering::Relaxed);
        });

        let mut payload = [0u8; FRAME_SAMPLES * 2];
        let chunk_meta = json!({ "rate": SAMPLE_RATE, "width": 2, "channels": 1 });
        while !stop.load(Ordering::Relaxed) && !conn_closed.load(Ordering::Relaxed) {
            match frame_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(frame) => {
                    for (dst, &s) in payload.chunks_exact_mut(2).zip(frame.iter()) {
                        dst.copy_from_slice(&s.to_le_bytes());
                    }
                    if write_event(&mut writer, "audio-chunk", Some(&chunk_meta), &payload).is_err()
                    {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        conn_closed.store(true, Ordering::Relaxed);
        let _ = rx_thread.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::generate_sine_frame;

    #[test]
    fn captures_preroll_and_ends_after_speech_silence() {
        let mut gate = WakeGate::new(WakeConfig {
            silence_ms: 200,
            no_speech_timeout_ms: 500,
            max_utterance_ms: 2000,
            preroll_frames: 3,
        });
        let silence = [0i16; FRAME_SAMPLES];
        let mut phase = 0.0;
        let speech = generate_sine_frame(600.0, -14.0, &mut phase);

        // Prime 3 pre-roll frames.
        for t in [0u64, 20, 40] {
            assert!(gate.step(&silence, Some("office"), t).is_none());
        }
        assert!(!gate.is_listening());
        assert!(gate.trigger("hey_jarvis".into(), Some("office".into()), 60));
        assert!(gate.is_listening());

        // 4 speech frames, then silence until > 200 ms elapsed since last speech.
        let mut now = 60u64;
        for _ in 0..4 {
            assert!(gate.step(&speech, Some("office"), now).is_none());
            now += 20;
        }
        let mut done = None;
        for _ in 0..20 {
            if let Some(u) = gate.step(&silence, Some("office"), now) {
                done = Some(u);
                break;
            }
            now += 20;
        }
        let utt = done.expect("utterance should complete after silence hangover");
        assert!(!gate.is_listening());
        assert_eq!(utt.wake_name, "hey_jarvis");
        assert_eq!(utt.source_id.as_deref(), Some("office"));
        // 3 pre-roll frames + 4 speech frames + silence frames.
        assert!(utt.samples.len() >= (3 + 4 + 10) * FRAME_SAMPLES);
    }

    #[test]
    fn times_out_when_no_speech_follows_wake_word() {
        let mut gate = WakeGate::new(WakeConfig {
            silence_ms: 200,
            no_speech_timeout_ms: 100,
            max_utterance_ms: 2000,
            preroll_frames: 1,
        });
        let silence = [0i16; FRAME_SAMPLES];
        gate.trigger("wake".into(), None, 1000);
        assert!(gate.step(&silence, None, 1020).is_none());
        let utt = gate
            .step(&silence, None, 1120)
            .expect("should end on no-speech timeout");
        assert_eq!(utt.wake_name, "wake");
        assert!(!gate.is_listening());
    }
}
