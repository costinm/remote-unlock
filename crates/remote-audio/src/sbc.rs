//! A2DP SBC capability negotiation and RTP/SBC packetization via `nanoaudio-sbc`.

use anyhow::{bail, Result};
use nanoaudio_core::codec::Encoder;
use nanoaudio_sbc::{SbcAllocation, SbcChannelMode, SbcEncoder, SbcParameters};
use std::time::Duration;

/// A2DP 1.3 SBC capability advertisement: 44.1/48 kHz, all channel modes,
/// blocks 4/8/12/16, subbands 4/8, SNR/Loudness, bitpool 2..=53.
pub const A2DP_SBC_CAPABILITIES: [u8; 4] = [0x3f, 0xff, 2, 53];

/// Negotiate the best mutually supported 4-byte A2DP SBC configuration.
pub fn select_sbc_config(peer_caps: &[u8]) -> Result<[u8; 4]> {
    if peer_caps.len() < 4 {
        bail!("invalid SBC capabilities length {}", peer_caps.len());
    }
    let freq = pick_one_bit(peer_caps[0] & 0xf0, &[0x10, 0x20, 0x40, 0x80])
        .ok_or_else(|| anyhow::anyhow!("no compatible SBC sampling frequency"))?;
    let ch_mode = pick_one_bit(peer_caps[0] & 0x0f, &[0x01, 0x02, 0x04, 0x08])
        .ok_or_else(|| anyhow::anyhow!("no compatible SBC channel mode"))?;
    let blocks = pick_one_bit(peer_caps[1] & 0xf0, &[0x10, 0x20, 0x40, 0x80])
        .ok_or_else(|| anyhow::anyhow!("no compatible SBC block count"))?;
    let subbands = pick_one_bit(peer_caps[1] & 0x0c, &[0x04, 0x08])
        .ok_or_else(|| anyhow::anyhow!("no compatible SBC subbands"))?;
    let alloc = pick_one_bit(peer_caps[1] & 0x03, &[0x01, 0x02])
        .ok_or_else(|| anyhow::anyhow!("no compatible SBC allocation method"))?;

    let min_bp = peer_caps[2].max(2);
    let max_bp = peer_caps[3].min(53);
    if min_bp > max_bp {
        bail!("incompatible SBC bitpool range {min_bp}..={max_bp}");
    }

    Ok([freq | ch_mode, blocks | subbands | alloc, min_bp, max_bp])
}

/// Decode a 4-byte BlueZ A2DP SBC configuration into validated [`SbcParameters`].
pub fn parse_sbc_config(cfg: &[u8]) -> Result<SbcParameters> {
    if cfg.len() < 4 {
        bail!("invalid SBC configuration length {}", cfg.len());
    }
    let sample_rate = match cfg[0] & 0xf0 {
        0x80 => 16_000,
        0x40 => 32_000,
        0x20 => 44_100,
        0x10 => 48_000,
        other => bail!("invalid SBC sample rate mask {other:#04x}"),
    };
    let channel_mode = match cfg[0] & 0x0f {
        0x08 => SbcChannelMode::Mono,
        0x04 => SbcChannelMode::DualChannel,
        0x02 => SbcChannelMode::Stereo,
        0x01 => SbcChannelMode::JointStereo,
        other => bail!("invalid SBC channel mode mask {other:#04x}"),
    };
    let blocks = match cfg[1] & 0xf0 {
        0x80 => 4,
        0x40 => 8,
        0x20 => 12,
        0x10 => 16,
        other => bail!("invalid SBC block mask {other:#04x}"),
    };
    let subbands = match cfg[1] & 0x0c {
        0x08 => 4,
        0x04 => 8,
        other => bail!("invalid SBC subband mask {other:#04x}"),
    };
    let allocation = match cfg[1] & 0x03 {
        0x02 => SbcAllocation::Snr,
        0x01 => SbcAllocation::Loudness,
        other => bail!("invalid SBC allocation mask {other:#04x}"),
    };

    let max_allowed = match channel_mode {
        SbcChannelMode::Mono | SbcChannelMode::DualChannel => 16usize * usize::from(subbands),
        SbcChannelMode::Stereo | SbcChannelMode::JointStereo => 32usize * usize::from(subbands),
    };
    let bitpool = cfg[3].clamp(cfg[2].max(2), max_allowed.min(53) as u8);

    let params = SbcParameters {
        sample_rate,
        channel_mode,
        allocation,
        blocks,
        subbands,
        bitpool,
    };
    params
        .validate()
        .map_err(|e| anyhow::anyhow!("invalid SBC parameters: {e:?}"))?;
    Ok(params)
}

fn pick_one_bit(mask: u8, preference: &[u8]) -> Option<u8> {
    preference.iter().copied().find(|bit| mask & bit != 0)
}

/// Encoded A2DP media payload ready for `send()` on an acquired BlueZ L2CAP FD.
#[derive(Debug, Clone)]
pub struct SbcMediaPacket {
    pub bytes: Vec<u8>,
    pub frame_count: usize,
    pub duration: Duration,
}

/// Stateful encoder + RTP/A2DP-SBC packetizer fed with 48 kHz interleaved stereo `i16` PCM.
pub struct SbcPacketizer {
    encoder: SbcEncoder,
    params: SbcParameters,
    max_frames_per_packet: usize,
    pcm_fifo: Vec<i16>,
    resample_phase: f64,
    last_lr: [i16; 2],
    seq: u16,
    timestamp: u32,
    ssrc: u32,
}

impl SbcPacketizer {
    pub fn new(params: SbcParameters, write_mtu: usize) -> Result<Self> {
        let encoder = SbcEncoder::new(params)
            .map_err(|e| anyhow::anyhow!("create SbcEncoder: {e:?}"))?;
        let frame_len = params.frame_length();
        // A2DP media packet = 12-byte RTP header + 1-byte SBC payload header + N frames.
        let usable = write_mtu.saturating_sub(13);
        let max_frames_per_packet = (usable / frame_len).clamp(1, 15);
        Ok(Self {
            encoder,
            params,
            max_frames_per_packet,
            pcm_fifo: Vec::with_capacity(params.frame_samples() * 8),
            resample_phase: 0.0,
            last_lr: [0, 0],
            seq: 1,
            timestamp: 0,
            ssrc: 0x5241_5544, // "RAUD"
        })
    }

    pub fn params(&self) -> SbcParameters {
        self.params
    }

    /// Feed interleaved 48 kHz stereo PCM and return complete RTP+SBC packets up to `write_mtu`.
    pub fn push_pcm_48k_stereo(&mut self, stereo_48k: &[i16]) -> Result<Vec<SbcMediaPacket>> {
        if stereo_48k.len() % 2 != 0 {
            bail!("stereo PCM length must be even");
        }
        self.append_converted(stereo_48k);

        let frame_samples = self.params.frame_samples();
        let frame_len = self.params.frame_length();
        let available_frames = self.pcm_fifo.len() / frame_samples;
        if available_frames == 0 {
            return Ok(Vec::new());
        }

        let mut encoded = vec![0u8; available_frames * frame_len];
        let consume_samples = available_frames * frame_samples;
        self.encoder
            .encode(&self.pcm_fifo[..consume_samples], &mut encoded)
            .map_err(|e| anyhow::anyhow!("SBC encode failed: {e:?}"))?;
        self.pcm_fifo.drain(..consume_samples);

        let mut out = Vec::new();
        for chunk in encoded.chunks(self.max_frames_per_packet * frame_len) {
            let count = chunk.len() / frame_len;
            let mut pkt = Vec::with_capacity(13 + chunk.len());
            pkt.extend_from_slice(&[
                0x80,
                96,
                (self.seq >> 8) as u8,
                self.seq as u8,
                (self.timestamp >> 24) as u8,
                (self.timestamp >> 16) as u8,
                (self.timestamp >> 8) as u8,
                self.timestamp as u8,
                (self.ssrc >> 24) as u8,
                (self.ssrc >> 16) as u8,
                (self.ssrc >> 8) as u8,
                self.ssrc as u8,
                (count as u8) & 0x0f,
            ]);
            pkt.extend_from_slice(chunk);

            let samples_per_ch = count * self.params.samples_per_channel();
            self.seq = self.seq.wrapping_add(1);
            self.timestamp = self.timestamp.wrapping_add(samples_per_ch as u32);
            let duration_ns =
                (samples_per_ch as u64) * 1_000_000_000 / u64::from(self.params.sample_rate);
            out.push(SbcMediaPacket {
                bytes: pkt,
                frame_count: count,
                duration: Duration::from_nanos(duration_ns),
            });
        }
        Ok(out)
    }

    fn append_converted(&mut self, stereo_48k: &[i16]) {
        if self.params.sample_rate == 48_000 && self.params.channels() == 2 {
            self.pcm_fifo.extend_from_slice(stereo_48k);
            return;
        }
        if stereo_48k.is_empty() {
            return;
        }
        let step = 48_000.0 / f64::from(self.params.sample_rate);
        let in_frames = stereo_48k.len() / 2;
        let mono = self.params.channels() == 1;

        while self.resample_phase < in_frames as f64 {
            let idx = self.resample_phase.floor() as isize;
            let frac = self.resample_phase - (idx as f64);
            let (l0, r0) = if idx < 0 {
                (self.last_lr[0], self.last_lr[1])
            } else {
                let i = (idx as usize).min(in_frames - 1);
                (stereo_48k[i * 2], stereo_48k[i * 2 + 1])
            };
            let i1 = ((idx + 1).max(0) as usize).min(in_frames - 1);
            let (l1, r1) = (stereo_48k[i1 * 2], stereo_48k[i1 * 2 + 1]);

            let l = (f64::from(l0) + (f64::from(l1) - f64::from(l0)) * frac).round() as i16;
            let r = (f64::from(r0) + (f64::from(r1) - f64::from(r0)) * frac).round() as i16;
            if mono {
                let m = ((i32::from(l) + i32::from(r)) / 2) as i16;
                self.pcm_fifo.push(m);
            } else {
                self.pcm_fifo.push(l);
                self.pcm_fifo.push(r);
            }
            self.resample_phase += step;
        }
        self.resample_phase -= in_frames as f64;
        self.last_lr = [
            stereo_48k[stereo_48k.len() - 2],
            stereo_48k[stereo_48k.len() - 1],
        ];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_preferred_48k_joint_stereo_and_falls_back_to_44k1() {
        let cfg = select_sbc_config(&A2DP_SBC_CAPABILITIES).unwrap();
        assert_eq!(cfg, [0x11, 0x15, 2, 53]);
        let params = parse_sbc_config(&cfg).unwrap();
        assert_eq!(params.sample_rate, 48_000);
        assert_eq!(params.channel_mode, SbcChannelMode::JointStereo);
        assert_eq!(params.blocks, 16);
        assert_eq!(params.subbands, 8);
        assert_eq!(params.bitpool, 53);

        // Headset offering only 44.1 kHz Stereo bitpool 2..=35:
        let cfg44 = select_sbc_config(&[0x22, 0x15, 2, 35]).unwrap();
        let params44 = parse_sbc_config(&cfg44).unwrap();
        assert_eq!(params44.sample_rate, 44_100);
        assert_eq!(params44.channel_mode, SbcChannelMode::Stereo);
        assert_eq!(params44.bitpool, 35);
    }

    #[test]
    fn packetizes_within_mtu_with_valid_sbc_sync_and_rtp_headers() {
        let params = parse_sbc_config(&[0x11, 0x15, 2, 53]).unwrap();
        let frame_len = params.frame_length();
        let mtu = 672;
        let mut pkt = SbcPacketizer::new(params, mtu).unwrap();
        // 20 ms at 48 kHz stereo = 960 frames = 1920 i16 samples -> 7.5 SBC frames (128/ch)
        let silence = vec![0i16; 960 * 2];
        let packets1 = pkt.push_pcm_48k_stereo(&silence).unwrap();
        let packets2 = pkt.push_pcm_48k_stereo(&silence).unwrap();

        let all: Vec<_> = packets1.into_iter().chain(packets2).collect();
        assert!(!all.is_empty());
        let total_frames: usize = all.iter().map(|p| p.frame_count).sum();
        assert_eq!(total_frames, 15);
        for p in &all {
            assert!(p.bytes.len() <= mtu);
            assert_eq!(p.bytes[0], 0x80);
            assert_eq!(p.bytes[1], 96);
            assert_eq!(p.bytes[12] as usize, p.frame_count);
            assert_eq!(p.bytes[13], 0x9c);
            assert_eq!(p.bytes.len(), 13 + p.frame_count * frame_len);
        }
    }

    #[test]
    fn resamples_48k_to_44k1_cleanly() {
        let params = parse_sbc_config(&[0x21, 0x15, 2, 53]).unwrap();
        let mut pkt = SbcPacketizer::new(params, 672).unwrap();
        // 1 second of 48 kHz stereo PCM -> ~44_100 samples/ch -> ~344 SBC frames
        let one_sec = vec![1000i16; 48_000 * 2];
        let out = pkt.push_pcm_48k_stereo(&one_sec).unwrap();
        let frames: usize = out.iter().map(|p| p.frame_count).sum();
        assert!((343..=345).contains(&frames), "frames={frames}");
    }
}
