//! Modular speech-to-text worker: WAV writer, Wyoming ASR TCP client, and local/cloud command hook.

use crate::frame::SAMPLE_RATE;
use crate::wake::CompletedUtterance;
use crate::wyoming::{read_event, write_event};
use anyhow::{bail, Context, Result};
use lock_common::mic_status::now_unix_secs;
use serde::Serialize;
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum SttBackend {
    Wyoming {
        addr: String,
        language: Option<String>,
    },
    Command {
        cmd: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct TranscriptRecord {
    pub wake: String,
    pub source: Option<String>,
    pub text: String,
    pub duration_ms: u64,
    pub unix_secs: u64,
}

/// Encode 16 kHz mono signed 16-bit PCM samples into a standard 44-byte RIFF/WAVE container.
pub fn encode_wav_16k_mono(samples: &[i16]) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = SAMPLE_RATE * 2;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

pub fn write_wav_16k_mono(path: &Path, samples: &[i16]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let wav = encode_wav_16k_mono(samples);
    let mut f = File::create(path).with_context(|| format!("create WAV {}", path.display()))?;
    f.write_all(&wav)?;
    f.flush()?;
    Ok(())
}

pub fn transcribe_wyoming(
    addr: &str,
    language: Option<&str>,
    samples: &[i16],
) -> Result<String> {
    let mut stream =
        TcpStream::connect(addr).with_context(|| format!("connect Wyoming ASR at {addr}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);

    let transcribe_data = language.map(|lang| json!({ "language": lang }));
    write_event(&mut stream, "transcribe", transcribe_data.as_ref(), &[])?;
    write_event(
        &mut stream,
        "audio-start",
        Some(&json!({ "rate": SAMPLE_RATE, "width": 2, "channels": 1 })),
        &[],
    )?;

    let chunk_meta = json!({ "rate": SAMPLE_RATE, "width": 2, "channels": 1 });
    for chunk in samples.chunks(1024) {
        let mut bytes = Vec::with_capacity(chunk.len() * 2);
        for &s in chunk {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        write_event(&mut stream, "audio-chunk", Some(&chunk_meta), &bytes)?;
    }
    write_event(&mut stream, "audio-stop", None, &[])?;

    while let Some(ev) = read_event(&mut reader)? {
        if ev.event_type == "transcript" {
            let text = ev
                .data
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            return Ok(text);
        }
        if ev.event_type == "error" {
            let msg = ev
                .data
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("wyoming ASR error");
            bail!("{msg}");
        }
    }
    bail!("Wyoming ASR closed connection without transcript")
}

pub fn transcribe_command(cmd: &str, wav_path: &Path, utt: &CompletedUtterance) -> Result<String> {
    let wav_str = wav_path.to_string_lossy();
    let expanded = if cmd.contains("{wav}") {
        cmd.replace("{wav}", &wav_str)
    } else {
        cmd.to_string()
    };
    let output = Command::new("sh")
        .arg("-c")
        .arg(&expanded)
        .env("MESH_MIC_WAV", wav_path)
        .env("MESH_MIC_WAKE", &utt.wake_name)
        .env(
            "MESH_MIC_SOURCE",
            utt.source_id.as_deref().unwrap_or("unknown"),
        )
        .output()
        .with_context(|| format!("spawn STT command {expanded:?}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "STT command exited with {}: {}",
            output.status,
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub struct SttWorker {
    tx: SyncSender<CompletedUtterance>,
    last: Arc<Mutex<Option<TranscriptRecord>>>,
    handle: Option<JoinHandle<()>>,
}

impl SttWorker {
    pub fn spawn(
        backend: Option<SttBackend>,
        utterance_dir: Option<PathBuf>,
        transcript_out: Option<PathBuf>,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel::<CompletedUtterance>(8);
        let last = Arc::new(Mutex::new(None));
        let last_bg = Arc::clone(&last);

        let handle = std::thread::Builder::new()
            .name("mesh-mic-stt".into())
            .spawn(move || {
                let mut seq = 0u64;
                while let Ok(utt) = rx.recv() {
                    seq += 1;
                    let duration_ms = (utt.samples.len() as u64 * 1000) / u64::from(SAMPLE_RATE);

                    let saved_wav = utterance_dir.as_ref().map(|dir| {
                        dir.join(format!("utt-{}-{seq}.wav", now_unix_secs()))
                    });
                    if let Some(path) = &saved_wav {
                        if let Err(err) = write_wav_16k_mono(path, &utt.samples) {
                            eprintln!("mesh-mic: save WAV {}: {err:#}", path.display());
                        }
                    }

                    let result = match &backend {
                        Some(SttBackend::Wyoming { addr, language }) => {
                            Some(transcribe_wyoming(addr, language.as_deref(), &utt.samples))
                        }
                        Some(SttBackend::Command { cmd }) => {
                            let (wav_path, is_temp) = match &saved_wav {
                                Some(p) => (p.clone(), false),
                                None => {
                                    let p = std::env::temp_dir().join(format!(
                                        "mesh-mic-utt-{}-{seq}.wav",
                                        std::process::id()
                                    ));
                                    (p, true)
                                }
                            };
                            let res = if !is_temp {
                                transcribe_command(cmd, &wav_path, &utt)
                            } else if let Err(err) = write_wav_16k_mono(&wav_path, &utt.samples) {
                                Err(err)
                            } else {
                                let out = transcribe_command(cmd, &wav_path, &utt);
                                let _ = std::fs::remove_file(&wav_path);
                                out
                            };
                            Some(res)
                        }
                        None => None,
                    };

                    if let Some(res) = result {
                        match res {
                            Ok(text) if !text.is_empty() => {
                                let rec = TranscriptRecord {
                                    wake: utt.wake_name.clone(),
                                    source: utt.source_id.clone(),
                                    text: text.clone(),
                                    duration_ms,
                                    unix_secs: now_unix_secs(),
                                };
                                eprintln!(
                                    "mesh-mic transcript [{} / {}]: {}",
                                    rec.source.as_deref().unwrap_or("?"),
                                    rec.wake,
                                    rec.text
                                );
                                if let Some(path) = &transcript_out {
                                    if let Ok(line) = serde_json::to_string(&rec) {
                                        if let Ok(mut f) = OpenOptions::new()
                                            .create(true)
                                            .append(true)
                                            .open(path)
                                        {
                                            let _ = writeln!(f, "{line}");
                                        }
                                    }
                                }
                                *last_bg.lock().unwrap_or_else(|e| e.into_inner()) = Some(rec);
                            }
                            Ok(_) => {}
                            Err(err) => {
                                eprintln!("mesh-mic: STT failed: {err:#}");
                            }
                        }
                    }
                }
            })
            .ok();

        Self { tx, last, handle }
    }

    pub fn submit(&self, utt: CompletedUtterance) {
        let _ = self.tx.try_send(utt);
    }

    pub fn last_transcript(&self) -> Option<TranscriptRecord> {
        self.last.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn stop(mut self) {
        drop(self.tx);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn encodes_valid_16k_mono_wav_header() {
        let samples = [100i16, -200, 300, -400];
        let wav = encode_wav_16k_mono(&samples);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 8);
        assert_eq!(wav.len(), 44 + 8);
    }

    #[test]
    fn wyoming_asr_client_roundtrips_transcript() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut total_pcm_bytes = 0usize;
            while let Some(ev) = read_event(&mut reader).unwrap() {
                match ev.event_type.as_str() {
                    "audio-chunk" => total_pcm_bytes += ev.payload.len(),
                    "audio-stop" => break,
                    _ => {}
                }
            }
            assert_eq!(total_pcm_bytes, 640);
            write_event(
                &mut stream,
                "transcript",
                Some(&json!({ "text": "turn on office lights" })),
                &[],
            )
            .unwrap();
        });

        let samples = vec![123i16; 320];
        let text = transcribe_wyoming(&addr.to_string(), Some("en"), &samples).unwrap();
        assert_eq!(text, "turn on office lights");
        srv.join().unwrap();
    }
}
