//! Canonical 16 kHz mono 20 ms PCM frame and minimal RFC 3550 RTP framing.

pub const SAMPLE_RATE: u32 = 16_000;
pub const FRAME_MS: u64 = 20;
pub const FRAME_SAMPLES: usize = 320;
pub const PT_L16_16K_BE: u8 = 96;
pub const PT_PCM16_16K_LE: u8 = 97;

pub type PcmFrame = [i16; FRAME_SAMPLES];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    pub pt: u8,
    pub seq: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

/// Deterministic non-zero 32-bit SSRC derived from a source ID.
pub fn ssrc_for_id(id: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &b in id.as_bytes() {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    if hash == 0 {
        1
    } else {
        hash
    }
}

/// Encode a 320-sample PCM16 frame into an RFC 3550 RTP datagram.
pub fn encode_rtp_pcm16(
    header: RtpHeader,
    samples: &[i16],
    big_endian: bool,
    out: &mut Vec<u8>,
) {
    out.clear();
    out.reserve(12 + samples.len() * 2);
    out.push(0x80);
    out.push(header.pt & 0x7f);
    out.extend_from_slice(&header.seq.to_be_bytes());
    out.extend_from_slice(&header.timestamp.to_be_bytes());
    out.extend_from_slice(&header.ssrc.to_be_bytes());
    for &s in samples {
        if big_endian {
            out.extend_from_slice(&s.to_be_bytes());
        } else {
            out.extend_from_slice(&s.to_le_bytes());
        }
    }
}

/// Parse an RFC 3550 RTP datagram containing one 20 ms 16 kHz mono PCM16 frame.
pub fn decode_rtp_pcm16(packet: &[u8]) -> Option<(RtpHeader, PcmFrame)> {
    if packet.len() < 12 {
        return None;
    }
    if (packet[0] >> 6) != 2 {
        return None;
    }
    let has_padding = (packet[0] & 0x20) != 0;
    let has_extension = (packet[0] & 0x10) != 0;
    let csrc_count = usize::from(packet[0] & 0x0f);

    let mut offset = 12 + csrc_count * 4;
    if offset > packet.len() {
        return None;
    }
    if has_extension {
        if offset + 4 > packet.len() {
            return None;
        }
        let ext_words = usize::from(u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]));
        offset = offset.checked_add(4 + ext_words * 4)?;
        if offset > packet.len() {
            return None;
        }
    }

    let mut end = packet.len();
    if has_padding {
        let pad_len = usize::from(*packet.last()?);
        if pad_len == 0 || end - offset < pad_len {
            return None;
        }
        end -= pad_len;
    }

    let payload = packet.get(offset..end)?;
    if payload.len() != FRAME_SAMPLES * 2 {
        return None;
    }

    let pt = packet[1] & 0x7f;
    let big_endian = match pt {
        PT_PCM16_16K_LE => false,
        // Default / RFC 3551 dynamic L16 uses network (big-endian) order.
        _ => true,
    };

    let mut frame = [0i16; FRAME_SAMPLES];
    for (dst, chunk) in frame.iter_mut().zip(payload.chunks_exact(2)) {
        *dst = if big_endian {
            i16::from_be_bytes([chunk[0], chunk[1]])
        } else {
            i16::from_le_bytes([chunk[0], chunk[1]])
        };
    }

    let header = RtpHeader {
        pt,
        seq: u16::from_be_bytes([packet[2], packet[3]]),
        timestamp: u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
        ssrc: u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]),
    };
    Some((header, frame))
}

/// Linear 3x upsampler from 16 kHz (320 samples) to 48 kHz (960 samples).
pub fn upsample_16k_to_48k(input: &PcmFrame, prev_last: &mut i16) -> [i16; FRAME_SAMPLES * 3] {
    let mut out = [0i16; FRAME_SAMPLES * 3];
    let mut prev = i32::from(*prev_last);
    for (i, &cur_sample) in input.iter().enumerate() {
        let cur = i32::from(cur_sample);
        let base = i * 3;
        out[base] = ((prev * 2 + cur) / 3) as i16;
        out[base + 1] = ((prev + cur * 2) / 3) as i16;
        out[base + 2] = cur_sample;
        prev = cur;
    }
    *prev_last = *input.last().unwrap_or(&0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_be_and_le_rtp_packets() {
        let mut frame = [0i16; FRAME_SAMPLES];
        for (i, s) in frame.iter_mut().enumerate() {
            *s = ((i as i32 - 160) * 100) as i16;
        }
        let mut pkt = Vec::new();
        let hdr_be = RtpHeader {
            pt: PT_L16_16K_BE,
            seq: 42,
            timestamp: 9600,
            ssrc: 0x1234_5678,
        };
        encode_rtp_pcm16(hdr_be, &frame, true, &mut pkt);
        let (dec_hdr, dec_frame) = decode_rtp_pcm16(&pkt).unwrap();
        assert_eq!(dec_hdr, hdr_be);
        assert_eq!(dec_frame, frame);

        let hdr_le = RtpHeader {
            pt: PT_PCM16_16K_LE,
            seq: 43,
            timestamp: 9920,
            ssrc: 0xdead_beef,
        };
        encode_rtp_pcm16(hdr_le, &frame, false, &mut pkt);
        let (dec_hdr_le, dec_frame_le) = decode_rtp_pcm16(&pkt).unwrap();
        assert_eq!(dec_hdr_le, hdr_le);
        assert_eq!(dec_frame_le, frame);
    }

    #[test]
    fn ssrc_is_deterministic_and_nonzero_and_rejects_bad_packets() {
        let s1 = ssrc_for_id("office-esp32");
        let s2 = ssrc_for_id("office-esp32");
        let s3 = ssrc_for_id("kitchen-esp32");
        assert_ne!(s1, 0);
        assert_eq!(s1, s2);
        assert_ne!(s1, s3);

        assert!(decode_rtp_pcm16(&[]).is_none());
        assert!(decode_rtp_pcm16(&[0x40; 652]).is_none()); // wrong RTP version
        assert!(decode_rtp_pcm16(&[0x80; 20]).is_none()); // wrong payload size
    }

    #[test]
    fn upsample_preserves_dc_and_length() {
        let input = [1234i16; FRAME_SAMPLES];
        let mut prev = 1234i16;
        let out = upsample_16k_to_48k(&input, &mut prev);
        assert_eq!(out.len(), FRAME_SAMPLES * 3);
        assert!(out.iter().all(|&s| s == 1234));
    }
}
