//! Dedicated real-time audio decode/encode/pacing thread (`RTP+Opus -> SBC -> L2CAP FD`).

use crate::jitter::{JitterBuffer, JitterFrame};
use crate::rtp::parse_rtp;
use crate::sbc::SbcPacketizer;
use anyhow::{Context, Result};
use nanoaudio_sbc::SbcParameters;
use opus_decoder::OpusDecoder;
use std::f32::consts::TAU;
use std::io::ErrorKind;
use std::net::UdpSocket;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const FRAME_SAMPLES_48K: usize = 960; // 20 ms at 48 kHz
const OPUS_TICK: Duration = Duration::from_millis(20);

/// Runtime counters for status diagnostics.
#[derive(Debug, Default)]
pub struct PumpStats {
    pub rtp_packets: AtomicU64,
    pub opus_decoded: AtomicU64,
    pub plc_frames: AtomicU64,
    pub sbc_packets_sent: AtomicU64,
    pub write_errors: AtomicU64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PumpSnapshot {
    pub active_transport: Option<String>,
    pub rtp_packets: u64,
    pub opus_decoded: u64,
    pub plc_frames: u64,
    pub sbc_packets_sent: u64,
    pub write_errors: u64,
    pub software_volume: u16,
}

pub enum PumpCommand {
    SetTransport {
        fd: OwnedFd,
        params: SbcParameters,
        write_mtu: usize,
        label: String,
    },
    ClearTransport,
    SetSoftwareVolume(u16),
    PlayTestTone {
        freq_hz: f32,
        duration: Duration,
    },
    Shutdown,
}

pub struct AudioPump {
    tx: Sender<PumpCommand>,
    stats: Arc<PumpStats>,
    active_label: Arc<Mutex<Option<String>>>,
    volume: Arc<AtomicU64>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl AudioPump {
    pub fn spawn(udp_sock: UdpSocket, jitter_ms: u32) -> Result<Self> {
        udp_sock
            .set_nonblocking(true)
            .context("set RTP UDP socket nonblocking")?;
        let (tx, rx) = mpsc::channel();
        let stats = Arc::new(PumpStats::default());
        let active_label = Arc::new(Mutex::new(None));
        let volume = Arc::new(AtomicU64::new(127));

        let target_frames = (jitter_ms / 20).max(2) as usize;
        let max_frames = (target_frames * 3).max(10);

        let thread_stats = Arc::clone(&stats);
        let thread_label = Arc::clone(&active_label);
        let handle = std::thread::Builder::new()
            .name("remote-audio-pump".into())
            .spawn(move || {
                run_pump(
                    udp_sock,
                    rx,
                    thread_stats,
                    thread_label,
                    target_frames,
                    max_frames,
                )
            })
            .context("spawn audio pump thread")?;

        Ok(Self {
            tx,
            stats,
            active_label,
            volume,
            handle: Mutex::new(Some(handle)),
        })
    }

    pub fn send(&self, cmd: PumpCommand) -> Result<()> {
        if let PumpCommand::SetSoftwareVolume(v) = cmd {
            self.volume.store(u64::from(v.min(127)), Ordering::Relaxed);
        }
        self.tx
            .send(cmd)
            .map_err(|_| anyhow::anyhow!("audio pump thread exited"))
    }

    pub fn snapshot(&self) -> PumpSnapshot {
        let label = self
            .active_label
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        PumpSnapshot {
            active_transport: label,
            rtp_packets: self.stats.rtp_packets.load(Ordering::Relaxed),
            opus_decoded: self.stats.opus_decoded.load(Ordering::Relaxed),
            plc_frames: self.stats.plc_frames.load(Ordering::Relaxed),
            sbc_packets_sent: self.stats.sbc_packets_sent.load(Ordering::Relaxed),
            write_errors: self.stats.write_errors.load(Ordering::Relaxed),
            software_volume: self.volume.load(Ordering::Relaxed) as u16,
        }
    }
}

impl Drop for AudioPump {
    fn drop(&mut self) {
        let _ = self.tx.send(PumpCommand::Shutdown);
        if let Some(handle) = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

struct ActiveOutput {
    fd: OwnedFd,
    packetizer: SbcPacketizer,
    next_send_at: Option<Instant>,
}

struct ToneGenerator {
    freq_hz: f32,
    phase: f32,
    frames_remaining: usize,
}

impl ToneGenerator {
    fn new(freq_hz: f32, duration: Duration) -> Self {
        let total_frames =
            ((duration.as_secs_f64() * 48_000.0).round() as usize).max(FRAME_SAMPLES_48K);
        Self {
            freq_hz,
            phase: 0.0,
            frames_remaining: total_frames,
        }
    }

    fn next_20ms(&mut self, pcm: &mut [i16]) -> bool {
        if self.frames_remaining == 0 {
            return false;
        }
        let step = TAU * self.freq_hz / 48_000.0;
        let frames = FRAME_SAMPLES_48K.min(self.frames_remaining);
        for i in 0..FRAME_SAMPLES_48K {
            let sample = if i < frames {
                ((self.phase.sin() * 0.22) * f32::from(i16::MAX)) as i16
            } else {
                0
            };
            pcm[i * 2] = sample;
            pcm[i * 2 + 1] = sample;
            self.phase = (self.phase + step) % TAU;
        }
        self.frames_remaining = self.frames_remaining.saturating_sub(frames);
        true
    }
}

fn run_pump(
    udp_sock: UdpSocket,
    rx: Receiver<PumpCommand>,
    stats: Arc<PumpStats>,
    active_label: Arc<Mutex<Option<String>>>,
    target_frames: usize,
    max_frames: usize,
) {
    let mut decoder = match OpusDecoder::new(48_000, 2) {
        Ok(dec) => dec,
        Err(err) => {
            eprintln!("remote-audio: failed to init OpusDecoder: {err:?}");
            return;
        }
    };
    let mut jitter = JitterBuffer::new(target_frames, max_frames);
    let mut output: Option<ActiveOutput> = None;
    let mut tone: Option<ToneGenerator> = None;
    let mut sw_volume: f32 = 1.0;

    let mut udp_buf = [0u8; 4096];
    let mut pcm_buf = vec![0i16; OpusDecoder::MAX_FRAME_SIZE_48K * 2];
    let mut next_tick = Instant::now() + OPUS_TICK;

    loop {
        if !drain_commands(
            &rx,
            &mut output,
            &mut tone,
            &mut sw_volume,
            &mut jitter,
            &mut decoder,
            &active_label,
        ) {
            break;
        }

        drain_udp(
            &udp_sock,
            &mut udp_buf,
            output.is_some(),
            &mut jitter,
            &stats,
        );

        let Some(out) = output.as_mut() else {
            // No active A2DP transport: park briefly to avoid idle spinning.
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(cmd) => {
                    if !apply_command(
                        cmd,
                        &mut output,
                        &mut tone,
                        &mut sw_volume,
                        &mut jitter,
                        &mut decoder,
                        &active_label,
                    ) {
                        break;
                    }
                    next_tick = Instant::now() + OPUS_TICK;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            continue;
        };

        let now = Instant::now();
        if now >= next_tick {
            if now.duration_since(next_tick) > Duration::from_millis(100) {
                next_tick = now + OPUS_TICK;
            } else {
                next_tick += OPUS_TICK;
            }

            let mut produced_pcm: Option<usize> = None;
            if let Some(t) = tone.as_mut() {
                if t.next_20ms(&mut pcm_buf[..FRAME_SAMPLES_48K * 2]) {
                    produced_pcm = Some(FRAME_SAMPLES_48K * 2);
                } else {
                    tone = None;
                }
            } else {
                match jitter.pop() {
                    JitterFrame::Packet(pkt) => match decoder.decode(&pkt, &mut pcm_buf, false) {
                        Ok(samples_per_ch) => {
                            stats.opus_decoded.fetch_add(1, Ordering::Relaxed);
                            produced_pcm = Some(samples_per_ch * 2);
                        }
                        Err(_) => {
                            if let Ok(samples_per_ch) = decoder.decode(&[], &mut pcm_buf, false) {
                                stats.plc_frames.fetch_add(1, Ordering::Relaxed);
                                produced_pcm = Some(samples_per_ch * 2);
                            }
                        }
                    },
                    JitterFrame::Missing => {
                        if let Ok(samples_per_ch) = decoder.decode(&[], &mut pcm_buf, false) {
                            stats.plc_frames.fetch_add(1, Ordering::Relaxed);
                            produced_pcm = Some(samples_per_ch * 2);
                        }
                    }
                    JitterFrame::Waiting => {
                        out.next_send_at = None;
                    }
                }
            }

            if let Some(sample_len) = produced_pcm {
                if sw_volume < 0.999 {
                    for s in &mut pcm_buf[..sample_len] {
                        *s = (f32::from(*s) * sw_volume).round() as i16;
                    }
                }
                if let Err(err) = send_sbc_pcm(out, &pcm_buf[..sample_len], &stats) {
                    eprintln!("remote-audio: transport write failed: {err:#}");
                    output = None;
                    *active_label.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    continue;
                }
            }
        }

        let wait = next_tick
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(4));
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }
}

fn drain_commands(
    rx: &Receiver<PumpCommand>,
    output: &mut Option<ActiveOutput>,
    tone: &mut Option<ToneGenerator>,
    sw_volume: &mut f32,
    jitter: &mut JitterBuffer,
    decoder: &mut OpusDecoder,
    active_label: &Arc<Mutex<Option<String>>>,
) -> bool {
    while let Ok(cmd) = rx.try_recv() {
        if !apply_command(cmd, output, tone, sw_volume, jitter, decoder, active_label) {
            return false;
        }
    }
    true
}

fn apply_command(
    cmd: PumpCommand,
    output: &mut Option<ActiveOutput>,
    tone: &mut Option<ToneGenerator>,
    sw_volume: &mut f32,
    jitter: &mut JitterBuffer,
    decoder: &mut OpusDecoder,
    active_label: &Arc<Mutex<Option<String>>>,
) -> bool {
    match cmd {
        PumpCommand::SetTransport {
            fd,
            params,
            write_mtu,
            label,
        } => match SbcPacketizer::new(params, write_mtu) {
            Ok(packetizer) => {
                *output = Some(ActiveOutput {
                    fd,
                    packetizer,
                    next_send_at: None,
                });
                *active_label.lock().unwrap_or_else(|e| e.into_inner()) = Some(label);
                jitter.clear();
                decoder.reset();
            }
            Err(err) => {
                eprintln!("remote-audio: SbcPacketizer init failed: {err:#}");
            }
        },
        PumpCommand::ClearTransport => {
            *output = None;
            *tone = None;
            *active_label.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        PumpCommand::SetSoftwareVolume(vol) => {
            *sw_volume = (f32::from(vol.min(127)) / 127.0).clamp(0.0, 1.0);
        }
        PumpCommand::PlayTestTone { freq_hz, duration } => {
            *tone = Some(ToneGenerator::new(freq_hz, duration));
        }
        PumpCommand::Shutdown => return false,
    }
    true
}

fn drain_udp(
    udp_sock: &UdpSocket,
    buf: &mut [u8],
    active: bool,
    jitter: &mut JitterBuffer,
    stats: &PumpStats,
) {
    for _ in 0..64 {
        match udp_sock.recv_from(buf) {
            Ok((len, _)) => {
                if !active {
                    continue;
                }
                if let Some(pkt) = parse_rtp(&buf[..len]) {
                    if (96..=127).contains(&pkt.payload_type) && !pkt.payload.is_empty() {
                        stats.rtp_packets.fetch_add(1, Ordering::Relaxed);
                        jitter.push(pkt.seq, pkt.payload.to_vec());
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
}

fn send_sbc_pcm(out: &mut ActiveOutput, pcm: &[i16], stats: &PumpStats) -> Result<()> {
    let packets = out.packetizer.push_pcm_48k_stereo(pcm)?;
    for pkt in packets {
        let now = Instant::now();
        let target = match out.next_send_at {
            Some(prev) if prev > now => {
                let wait = prev - now;
                if wait <= Duration::from_millis(60) {
                    std::thread::sleep(wait);
                }
                prev
            }
            _ => now,
        };
        let sent = unsafe {
            libc::send(
                out.fd.as_raw_fd(),
                pkt.bytes.as_ptr().cast(),
                pkt.bytes.len(),
                libc::MSG_NOSIGNAL,
            )
        };
        if sent < 0 {
            let err = std::io::Error::last_os_error();
            stats.write_errors.fetch_add(1, Ordering::Relaxed);
            if err.kind() == ErrorKind::WouldBlock {
                out.next_send_at = Some(target + pkt.duration);
                continue;
            }
            return Err(err).context("send SBC packet on Bluetooth L2CAP FD");
        }
        stats.sbc_packets_sent.fetch_add(1, Ordering::Relaxed);
        out.next_send_at = Some(target + pkt.duration);
    }
    Ok(())
}
