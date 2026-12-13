//! Minimal RFC 3550 RTP packet parser.

/// Parsed view of an RTP datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpPacket<'a> {
    pub payload_type: u8,
    pub seq: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: &'a [u8],
}

/// Parse an RFC 3550 RTP header and return the audio payload slice.
pub fn parse_rtp(packet: &[u8]) -> Option<RtpPacket<'_>> {
    if packet.len() < 12 {
        return None;
    }
    let version = packet[0] >> 6;
    if version != 2 {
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
    Some(RtpPacket {
        payload_type: packet[1] & 0x7f,
        seq: u16::from_be_bytes([packet[2], packet[3]]),
        timestamp: u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
        ssrc: u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]),
        payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_rtp_packet() {
        let pkt = [
            0x80, 0x6f, 0x12, 0x34, 0, 0, 0x03, 0xc0, 0xaa, 0xbb, 0xcc, 0xdd, 1, 2, 3,
        ];
        let parsed = parse_rtp(&pkt).unwrap();
        assert_eq!(parsed.payload_type, 111);
        assert_eq!(parsed.seq, 0x1234);
        assert_eq!(parsed.timestamp, 960);
        assert_eq!(parsed.ssrc, 0xaabb_ccdd);
        assert_eq!(parsed.payload, &[1, 2, 3]);
    }

    #[test]
    fn parses_csrc_extension_and_padding() {
        let pkt = [
            0xb1, // V=2, P=1, X=1, CC=1
            96, 0, 5, 0, 0, 0, 1, 0, 0, 0, 2, // 1 CSRC:
            9, 9, 9, 9, // ext header (profile + 1 word):
            0xbe, 0xde, 0, 1, 0x11, 0x22, 0x33, 0x44, // payload + 2 bytes padding:
            0xaa, 0xbb, 0x00, 0x02,
        ];
        let parsed = parse_rtp(&pkt).unwrap();
        assert_eq!(parsed.payload_type, 96);
        assert_eq!(parsed.seq, 5);
        assert_eq!(parsed.payload, &[0xaa, 0xbb]);
    }

    #[test]
    fn rejects_short_or_wrong_version() {
        assert!(parse_rtp(&[0x80; 11]).is_none());
        let mut bad_ver = [0x40; 16];
        bad_ver[0] = 0x40; // V=1
        assert!(parse_rtp(&bad_ver).is_none());
    }
}
