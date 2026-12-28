//! Framed raw-VT stream protocol (`DATA` + `RESIZE`) for locked consoles.

use std::io::{self, Read, Write};

pub const SOCKET: &str = "console-term.sock";
pub const PREVIEW_SOCKET: &str = "console-term-preview.sock";
pub const MAX_FRAME: usize = 65536;

const TAG_DATA: u8 = 0x01;
const TAG_RESIZE: u8 = 0x02;

#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    Data(Vec<u8>),
    Resize { rows: u16, cols: u16 },
}

pub fn write_data(out: &mut impl Write, data: &[u8]) -> io::Result<()> {
    for chunk in data.chunks(MAX_FRAME) {
        let mut header = [0u8; 5];
        header[0] = TAG_DATA;
        header[1..5].copy_from_slice(&(chunk.len() as u32).to_be_bytes());
        out.write_all(&header)?;
        out.write_all(chunk)?;
    }
    Ok(())
}

pub fn write_resize(out: &mut impl Write, rows: u16, cols: u16) -> io::Result<()> {
    let mut frame = [0u8; 9];
    frame[0] = TAG_RESIZE;
    frame[1..5].copy_from_slice(&4u32.to_be_bytes());
    frame[5..7].copy_from_slice(&rows.to_be_bytes());
    frame[7..9].copy_from_slice(&cols.to_be_bytes());
    out.write_all(&frame)
}

/// Nonblocking incremental frame decoder.
#[derive(Default)]
pub struct FrameDecoder {
    header: [u8; 5],
    header_used: usize,
    tag: u8,
    body: Vec<u8>,
    used: usize,
}

impl FrameDecoder {
    /// Attempt to read one complete frame from a nonblocking reader.
    /// Returns `Ok(None)` on `WouldBlock`, `Err(UnexpectedEof)` on EOF,
    /// and `Err(InvalidData)` on unknown tags or oversized/malformed frames.
    pub fn read(&mut self, reader: &mut impl Read) -> io::Result<Option<Frame>> {
        if self.header_used < 5 {
            self.header_used += read_some(reader, &mut self.header[self.header_used..])?;
            if self.header_used < 5 {
                return Ok(None);
            }
            let tag = self.header[0];
            let len = u32::from_be_bytes([
                self.header[1],
                self.header[2],
                self.header[3],
                self.header[4],
            ]) as usize;
            match tag {
                TAG_DATA if len <= MAX_FRAME => {}
                TAG_RESIZE if len == 4 => {}
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
            self.tag = tag;
            self.body.resize(len, 0);
            self.used = 0;
        }
        if self.used < self.body.len() {
            self.used += read_some(reader, &mut self.body[self.used..])?;
            if self.used < self.body.len() {
                return Ok(None);
            }
        }
        let payload = std::mem::take(&mut self.body);
        let tag = self.tag;
        self.header_used = 0;
        self.used = 0;
        match tag {
            TAG_DATA => Ok(Some(Frame::Data(payload))),
            TAG_RESIZE => Ok(Some(Frame::Resize {
                rows: u16::from_be_bytes([payload[0], payload[1]]),
                cols: u16::from_be_bytes([payload[2], payload[3]]),
            })),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

fn read_some(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    match reader.read(buf) {
        Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(0)
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn roundtrips_data_resize_and_partial_reads() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut decoder = FrameDecoder::default();

        // Partial header does not emit a frame.
        writer.write_all(&[TAG_RESIZE, 0, 0]).unwrap();
        assert_eq!(decoder.read(&mut reader).unwrap(), None);
        writer.write_all(&[0, 4, 0, 24, 0, 80]).unwrap();
        assert_eq!(
            decoder.read(&mut reader).unwrap(),
            Some(Frame::Resize { rows: 24, cols: 80 })
        );

        let payload = b"\x1b[32mhello\x1b[0m\r\n";
        write_data(&mut writer, payload).unwrap();
        assert_eq!(
            decoder.read(&mut reader).unwrap(),
            Some(Frame::Data(payload.to_vec()))
        );

        drop(writer);
        assert_eq!(
            decoder.read(&mut reader).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn rejects_invalid_tag_and_oversized_frame() {
        let mut decoder = FrameDecoder::default();
        assert_eq!(
            decoder
                .read(&mut &[0x99, 0, 0, 0, 1, 0][..])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let mut bad_len = [0u8; 5];
        bad_len[0] = TAG_DATA;
        bad_len[1..5].copy_from_slice(&((MAX_FRAME + 1) as u32).to_be_bytes());
        assert_eq!(
            decoder.read(&mut &bad_len[..]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(decoder.body.capacity(), 0);
    }
}
