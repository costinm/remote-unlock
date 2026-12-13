//! Read-only local microphone state shared between `remote-audio` / `mesh-mic` and lockers.

use anyhow::{Context, Result};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_STATE_PATH: &str = "/run/mesh/remote-audio-mic.state";
pub const DEFAULT_TTL_SECS: u64 = 10;
const MAX_STATE_BYTES: u64 = 512;
const MAX_LABEL_LEN: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicState {
    Off,
    Armed,
    InUse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicStatus {
    pub state: MicState,
    pub label: Option<String>,
}

impl MicStatus {
    pub fn off() -> Self {
        Self {
            state: MicState::Off,
            label: None,
        }
    }

    pub fn badge_text(&self) -> Option<String> {
        let prefix = match self.state {
            MicState::Off => return None,
            MicState::Armed => "MIC ARMED",
            MicState::InUse => "MIC IN USE",
        };
        match self.label.as_deref().map(sanitize_label) {
            Some(label) if !label.is_empty() => Some(format!("{prefix}: {label}")),
            _ => Some(prefix.to_string()),
        }
    }

    pub fn compact_badge_text(&self) -> Option<&'static str> {
        match self.state {
            MicState::Off => None,
            MicState::Armed => Some("MIC ARMED"),
            MicState::InUse => Some("MIC IN USE"),
        }
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn sanitize_label(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c.is_ascii() && (0x20..=0x7e).contains(&(c as u8)))
        .take(MAX_LABEL_LEN)
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn read(path: Option<&Path>) -> MicStatus {
    let target = path.unwrap_or_else(|| Path::new(DEFAULT_STATE_PATH));
    read_at(target, now_unix_secs(), DEFAULT_TTL_SECS)
}

pub fn read_at(path: &Path, now_unix: u64, ttl_secs: u64) -> MicStatus {
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return MicStatus::off();
    };
    let Ok(meta) = file.metadata() else {
        return MicStatus::off();
    };
    if !meta.is_file() || meta.len() > MAX_STATE_BYTES {
        return MicStatus::off();
    }

    let mut text = String::new();
    if (&mut file)
        .take(MAX_STATE_BYTES + 1)
        .read_to_string(&mut text)
        .is_err()
    {
        return MicStatus::off();
    }
    if text.len() as u64 > MAX_STATE_BYTES {
        return MicStatus::off();
    }

    let mut state: Option<MicState> = None;
    let mut label: Option<String> = None;
    let mut updated_unix: Option<u64> = None;

    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim() {
            "state" => {
                state = match v.trim() {
                    "off" => Some(MicState::Off),
                    "armed" => Some(MicState::Armed),
                    "in_use" => Some(MicState::InUse),
                    _ => return MicStatus::off(),
                };
            }
            "label" => {
                let clean = sanitize_label(v);
                if !clean.is_empty() {
                    label = Some(clean);
                }
            }
            "updated_unix" => {
                updated_unix = v.trim().parse::<u64>().ok();
            }
            _ => {}
        }
    }

    let state = state.unwrap_or(MicState::Off);
    if state == MicState::Off {
        return MicStatus::off();
    }
    let Some(updated) = updated_unix else {
        return MicStatus::off();
    };
    if now_unix.saturating_sub(updated) > ttl_secs {
        return MicStatus::off();
    }

    MicStatus { state, label }
}

pub fn write_atomic(path: &Path, status: &MicStatus, now_unix: u64) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create parent dir {}", parent.display()))?;
        }
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid state file name")?;
    let tmp_path = path.with_file_name(format!("{file_name}.tmp.{}", std::process::id()));

    let state_str = match status.state {
        MicState::Off => "off",
        MicState::Armed => "armed",
        MicState::InUse => "in_use",
    };
    let clean_label = status
        .label
        .as_deref()
        .map(sanitize_label)
        .unwrap_or_default();

    let payload = if clean_label.is_empty() {
        format!("state={state_str}\nupdated_unix={now_unix}\n")
    } else {
        format!("state={state_str}\nlabel={clean_label}\nupdated_unix={now_unix}\n")
    };

    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .open(&tmp_path)
        .with_context(|| format!("open temp state file {}", tmp_path.display()))?;
    file.write_all(payload.as_bytes())?;
    file.flush()?;
    drop(file);
    std::fs::rename(&tmp_path, path)
        .with_context(|| format!("rename {} to {}", tmp_path.display(), path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lock-common-mic-{tag}-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn roundtrips_states_and_sanitizes_labels() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("mic.state");

        assert_eq!(read_at(&path, 100, DEFAULT_TTL_SECS), MicStatus::off());

        let armed = MicStatus {
            state: MicState::Armed,
            label: Some("office\n\x07-esp32-array-extra-long".into()),
        };
        write_atomic(&path, &armed, 100).unwrap();
        let got = read_at(&path, 105, DEFAULT_TTL_SECS);
        assert_eq!(got.state, MicState::Armed);
        assert_eq!(got.label.as_deref(), Some("office-esp32-array-e"));
        assert_eq!(
            got.badge_text().as_deref(),
            Some("MIC ARMED: office-esp32-array-e")
        );

        let in_use = MicStatus {
            state: MicState::InUse,
            label: Some("headset".into()),
        };
        write_atomic(&path, &in_use, 110).unwrap();
        let got = read_at(&path, 110, DEFAULT_TTL_SECS);
        assert_eq!(got, in_use);
        assert_eq!(got.badge_text().as_deref(), Some("MIC IN USE: headset"));

        write_atomic(&path, &MicStatus::off(), 111).unwrap();
        let got = read_at(&path, 111, DEFAULT_TTL_SECS);
        assert_eq!(got, MicStatus::off());
        assert_eq!(got.badge_text(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expires_stale_state_and_rejects_symlinks_or_oversized() {
        let dir = temp_dir("safety");
        let path = dir.join("mic.state");

        let in_use = MicStatus {
            state: MicState::InUse,
            label: Some("kitchen".into()),
        };
        write_atomic(&path, &in_use, 100).unwrap();
        assert_eq!(read_at(&path, 110, 10).state, MicState::InUse);
        assert_eq!(read_at(&path, 111, 10), MicStatus::off());

        let link = dir.join("link.state");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(read_at(&link, 105, 10), MicStatus::off());

        let big = dir.join("big.state");
        std::fs::write(&big, "x".repeat(600)).unwrap();
        assert_eq!(read_at(&big, 105, 10), MicStatus::off());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
