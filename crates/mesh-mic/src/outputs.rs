//! Output sinks for the selected mono speech stream (RTP UDP and raw s16le PCM).

use crate::frame::{
    encode_rtp_pcm16, upsample_16k_to_48k, PcmFrame, RtpHeader, FRAME_SAMPLES, PT_L16_16K_BE,
};
use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::{self, Write};
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::Path;

pub struct RtpOutput {
    sock: UdpSocket,
    dest: SocketAddr,
    rate: u32,
    seq: u16,
    timestamp: u32,
    ssrc: u32,
    prev_sample: i16,
    buf: Vec<u8>,
}

impl RtpOutput {
    pub fn connect(addr: &str, rate: u32) -> Result<Self> {
        if rate != 16_000 && rate != 48_000 {
            bail!("--rtp-out-rate must be 16000 or 48000 (got {rate})");
        }
        let dest = addr
            .to_socket_addrs()
            .with_context(|| format!("resolve --rtp-out {addr}"))?
            .next()
            .with_context(|| format!("no address resolved for {addr}"))?;
        let bind_addr = if dest.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let sock = UdpSocket::bind(bind_addr).context("bind RTP output UDP socket")?;
        Ok(Self {
            sock,
            dest,
            rate,
            seq: 1,
            timestamp: 0,
            ssrc: 0x4d45_5348, // "MESH"
            prev_sample: 0,
            buf: Vec::with_capacity(12 + FRAME_SAMPLES * 6),
        })
    }

    pub fn write_frame(&mut self, frame: &PcmFrame) -> Result<()> {
        let hdr = RtpHeader {
            pt: PT_L16_16K_BE,
            seq: self.seq,
            timestamp: self.timestamp,
            ssrc: self.ssrc,
        };
        if self.rate == 48_000 {
            let up = upsample_16k_to_48k(frame, &mut self.prev_sample);
            encode_rtp_pcm16(hdr, &up, true, &mut self.buf);
            self.timestamp = self.timestamp.wrapping_add((FRAME_SAMPLES * 3) as u32);
        } else {
            encode_rtp_pcm16(hdr, frame, true, &mut self.buf);
            self.timestamp = self.timestamp.wrapping_add(FRAME_SAMPLES as u32);
        }
        self.seq = self.seq.wrapping_add(1);
        let _ = self.sock.send_to(&self.buf, self.dest);
        Ok(())
    }
}

pub enum PcmSink {
    Stdout(io::Stdout),
    File(File),
}

impl PcmSink {
    pub fn open(path: &str) -> Result<Self> {
        if path == "-" {
            Ok(Self::Stdout(io::stdout()))
        } else {
            let file = File::create(Path::new(path))
                .with_context(|| format!("create --pcm-out {path}"))?;
            Ok(Self::File(file))
        }
    }

    pub fn write_frame(&mut self, frame: &PcmFrame) -> Result<()> {
        let mut bytes = [0u8; FRAME_SAMPLES * 2];
        for (dst, &s) in bytes.chunks_exact_mut(2).zip(frame.iter()) {
            dst.copy_from_slice(&s.to_le_bytes());
        }
        match self {
            Self::Stdout(out) => {
                out.write_all(&bytes)?;
                out.flush()?;
            }
            Self::File(file) => {
                file.write_all(&bytes)?;
            }
        }
        Ok(())
    }
}
