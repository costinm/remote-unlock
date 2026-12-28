use anyhow::{ensure, Result};
use font8x8::{UnicodeFonts, BASIC_FONTS};

const BAR: usize = 92;
const CELL: usize = 16;

#[allow(clippy::too_many_arguments)]
pub fn draw(
    bytes: &mut [u8],
    width: usize,
    height: usize,
    pitch: usize,
    url: &str,
    connected: bool,
    content: &str,
    challenge: Option<&str>,
    prompt: Option<&str>,
    ssh_hint: &str,
    ip_lines: &[String],
) -> Result<()> {
    ensure!(
        width >= 320
            && height >= 200
            && width <= 7680
            && height <= 4320
            && pitch >= width * 4
            && height <= bytes.len() / pitch,
        "invalid scanout buffer geometry"
    );
    for (y, line) in bytes.chunks_exact_mut(pitch).take(height).enumerate() {
        let color = if y < BAR {
            0x00243c50u32
        } else {
            0x000a1118u32
        };
        for pixel in line[..width * 4].chunks_exact_mut(4) {
            pixel.copy_from_slice(&color.to_le_bytes());
        }
    }
    row(
        bytes,
        pitch,
        width,
        8,
        if connected {
            "LOCKED | REMOTE DISPLAY (VIEW ONLY) | CONNECTED"
        } else {
            "LOCKED | REMOTE DISPLAY | WAITING"
        },
    );
    row(bytes, pitch, width, 28, url);
    if let Some(challenge) = challenge {
        row(bytes, pitch, width, 48, challenge);
    }
    row(
        bytes,
        pitch,
        width,
        68,
        prompt.unwrap_or("Waiting for remote approval"),
    );
    if !content.is_empty() {
        for (index, line) in content.lines().take((height - BAR - 8) / CELL).enumerate() {
            row(bytes, pitch, width, BAR + 8 + index * CELL, line);
        }
    } else if !connected {
        let mut lines = Vec::with_capacity(2 + ip_lines.len());
        lines.push(format!("Unlock over SSH: {ssh_hint}"));
        lines.push("IP addresses:".to_string());
        if ip_lines.is_empty() {
            lines.push("  unavailable".to_string());
        } else {
            for ip in ip_lines {
                lines.push(format!("  {ip}"));
            }
        }
        for (index, line) in lines.iter().take((height - BAR - 8) / CELL).enumerate() {
            row(bytes, pitch, width, BAR + 8 + index * CELL, line);
        }
    }
    Ok(())
}

fn row(bytes: &mut [u8], pitch: usize, width: usize, y: usize, text: &str) {
    let glyphs = (width - 16) / CELL;
    for (i, ch) in text.chars().take(glyphs).enumerate() {
        let Some(glyph) = BASIC_FONTS.get(ch) else {
            continue;
        };
        for (gy, bits) in glyph.iter().enumerate() {
            for gx in 0..8 {
                if bits & (1 << gx) == 0 {
                    continue;
                }
                for dy in 0..2 {
                    for dx in 0..2 {
                        let offset = (y + gy * 2 + dy) * pitch + (8 + i * CELL + gx * 2 + dx) * 4;
                        bytes[offset..offset + 4].copy_from_slice(&[0xf0, 0xe8, 0xe0, 0]);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_content_is_clipped_below_header_and_inside_stride() {
        let pitch = 320 * 4 + 16;
        let mut idle = vec![0xff; pitch * 200];
        let mut active = idle.clone();
        draw(
            &mut idle,
            320,
            200,
            pitch,
            "unix:///test",
            true,
            "",
            None,
            None,
            "ssh system@host6 unlock",
            &[],
        )
        .unwrap();
        let text = format!("{}\n", "X".repeat(512)).repeat(64);
        draw(
            &mut active,
            320,
            200,
            pitch,
            "unix:///test",
            true,
            &text,
            None,
            None,
            "ssh system@host6 unlock",
            &[],
        )
        .unwrap();
        assert_eq!(idle[..BAR * pitch], active[..BAR * pitch]);
        assert_ne!(idle[BAR * pitch..], active[BAR * pitch..]);
        assert!(active
            .chunks_exact(pitch)
            .all(|row| row[320 * 4..] == [0xff; 16]));
    }

    #[test]
    fn disconnected_body_shows_ssh_hint_and_ips_below_header() {
        let pitch = 400 * 4 + 16;
        let mut no_body = vec![0xff; pitch * 220];
        let mut disconnected_buf = no_body.clone();
        draw(
            &mut no_body,
            400,
            220,
            pitch,
            "unix:///test",
            false,
            " ",
            None,
            None,
            "ssh system@host6 unlock",
            &["br-lan: fe80::1".into()],
        )
        .unwrap();
        draw(
            &mut disconnected_buf,
            400,
            220,
            pitch,
            "unix:///test",
            false,
            "",
            None,
            None,
            "ssh system@host6 unlock",
            &["br-lan: fe80::1".into()],
        )
        .unwrap();
        assert_eq!(no_body[..BAR * pitch], disconnected_buf[..BAR * pitch]);
        assert_ne!(no_body[BAR * pitch..], disconnected_buf[BAR * pitch..]);
        assert!(disconnected_buf
            .chunks_exact(pitch)
            .all(|row| row[400 * 4..] == [0xff; 16]));
    }

    #[test]
    fn rejects_truncated_or_invalid_scanout_maps() {
        assert!(draw(
            &mut [0; 8],
            320,
            200,
            1280,
            "",
            false,
            "",
            None,
            None,
            "",
            &[]
        )
        .is_err());
        assert!(draw(&mut [0; 8], 320, 200, 0, "", false, "", None, None, "", &[]).is_err());
    }
}
