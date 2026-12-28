//! Bounded, one-way text snapshots over a same-UID Unix stream.
use crate::{ipc, local, runtime};
use anyhow::{ensure, Context, Result};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::{
            fs::MetadataExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::PathBuf,
    time::{Duration, Instant},
};

pub const SOCKET: &str = "display.sock";
pub const NOTIFICATION_SOCKET: &str = "lock-notifications.sock";
pub const PREVIEW_SOCKET: &str = "display-preview.sock";

pub enum Mode {
    Lock,
    Preview,
    Passive,
    PassivePreview,
    Notifications,
}

impl Mode {
    pub fn socket(&self) -> &'static str {
        match self {
            Self::Lock | Self::Passive => SOCKET,
            Self::Preview | Self::PassivePreview => PREVIEW_SOCKET,
            Self::Notifications => NOTIFICATION_SOCKET,
        }
    }

    pub fn passive(&self) -> bool {
        matches!(
            self,
            Self::Passive | Self::PassivePreview | Self::Notifications
        )
    }
}
const MAX_FRAME: usize = 4096;
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const WAIT: Duration = Duration::from_secs(30);

pub enum Update {
    Unchanged,
    Redraw,
    Close,
}

pub struct Display {
    path: PathBuf,
    _dir: File,
    identity: (u64, u64),
    listener: Option<UnixListener>,
    peer: Option<UnixStream>,
    opened: Instant,
    next_poll: Instant,
    passive: bool,
    uid: u32,
    decoder: Decoder,
    pub url: String,
    pub text: String,
}

impl Display {
    pub fn bind(mode: Mode) -> Result<Self> {
        let uid = unsafe { libc::getuid() };
        ensure!(
            uid != 0 && uid == unsafe { libc::geteuid() },
            "requires an unprivileged desktop UID"
        );
        let socket = mode.socket();
        let advertised = runtime::path()?.join(local::DIR_NAME).join(socket);
        ipc::address(&advertised)?;
        let advertised = advertised.to_str().context("non-UTF-8 runtime path")?;
        // No URI or shell metacharacters in the advertised forwarding path.
        ensure!(
            advertised
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/-._~".contains(&b)),
            "unsupported character in runtime path"
        );
        let dir = local::directory(true)?;
        let path = PathBuf::from(format!("/proc/self/fd/{}/{socket}", dir.as_raw_fd()));
        let listener = UnixListener::bind(&path).context("bind remote display socket")?;
        let m = fs::symlink_metadata(&path)?;
        let now = Instant::now();
        let display = Self {
            path,
            _dir: dir,
            identity: (m.dev(), m.ino()),
            listener: Some(listener),
            peer: None,
            opened: now,
            next_poll: now,
            passive: mode.passive(),
            uid,
            decoder: Decoder::default(),
            url: format!("unix://{advertised}"),
            text: String::new(),
        };
        if let Some(listener) = &display.listener {
            listener.set_nonblocking(true)?;
        }
        Ok(display)
    }

    pub fn connected(&self) -> bool {
        self.peer.is_some()
    }

    pub fn passive(&self) -> bool {
        self.passive
    }

    pub fn poll(&mut self, now: Instant) -> Update {
        if now < self.next_poll {
            return Update::Unchanged;
        }
        self.next_poll = now + POLL_INTERVAL;
        if let Some(peer) = &mut self.peer {
            return match self.decoder.read(peer) {
                Ok(Some(frame)) => {
                    if self.text == frame {
                        return Update::Unchanged;
                    }
                    self.text = frame;
                    Update::Redraw
                }
                Ok(None) => Update::Unchanged,
                Err(_) if self.passive => {
                    self.peer = None;
                    self.decoder = Decoder::default();
                    self.text.clear();
                    Update::Redraw
                }
                Err(_) => Update::Close,
            };
        }
        if !self.passive && now.duration_since(self.opened) >= WAIT {
            return Update::Close;
        }
        let Some(listener) = &self.listener else {
            return Update::Close;
        };
        match listener.accept() {
            Ok((peer, _)) => {
                if ipc::peer_uid(&peer).ok() == Some(self.uid) && peer.set_nonblocking(true).is_ok()
                {
                    self.peer = Some(peer);
                    if !self.passive {
                        self.listener = None;
                    }
                    Update::Redraw
                } else {
                    Update::Unchanged
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Update::Unchanged,
            Err(_) => Update::Close,
        }
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        if let Ok(m) = fs::symlink_metadata(&self.path) {
            if (m.dev(), m.ino()) == self.identity {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

#[derive(Default)]
struct Decoder {
    header: [u8; 4],
    header_used: usize,
    body: Vec<u8>,
    used: usize,
}

impl Decoder {
    fn read(&mut self, reader: &mut impl Read) -> io::Result<Option<String>> {
        if self.header_used < 4 {
            self.header_used += read_some(reader, &mut self.header[self.header_used..])?;
            if self.header_used < 4 {
                return Ok(None);
            }
            let len = u32::from_be_bytes(self.header);
            if len > MAX_FRAME as u32 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.body.resize(len as usize, 0);
        }
        if self.used < self.body.len() {
            self.used += read_some(reader, &mut self.body[self.used..])?;
            if self.used < self.body.len() {
                return Ok(None);
            }
        }
        let frame = self
            .body
            .iter()
            .map(|&b| match b {
                b'\n' | b' '..=b'~' => char::from(b),
                _ => '?',
            })
            .collect();
        self.header_used = 0;
        self.used = 0;
        Ok(Some(frame))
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
    use std::io::Write;

    #[test]
    fn partial_frames_are_not_published_and_bytes_are_only_text() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut decoder = Decoder::default();
        writer.write_all(&[0, 0]).unwrap();
        assert_eq!(decoder.read(&mut reader).unwrap(), None);
        writer.write_all(b"\0\x05A\x1b").unwrap();
        assert_eq!(decoder.read(&mut reader).unwrap(), None);
        writer.write_all(b"\n\xffB\0\0\0\0").unwrap();
        assert_eq!(
            decoder.read(&mut reader).unwrap().as_deref(),
            Some("A?\n?B")
        );
        assert_eq!(decoder.read(&mut reader).unwrap().as_deref(), Some(""));
        drop(writer);
        assert_eq!(
            decoder.read(&mut reader).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn rejects_oversized_header_before_allocating() {
        let mut decoder = Decoder::default();
        let header = ((MAX_FRAME + 1) as u32).to_be_bytes();
        assert_eq!(
            decoder.read(&mut &header[..]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(decoder.body.capacity(), 0);
    }

    #[test]
    fn unified_display_socket_names_and_passive_flags() {
        assert_eq!(Mode::Lock.socket(), SOCKET);
        assert!(!Mode::Lock.passive());
        assert_eq!(Mode::Preview.socket(), PREVIEW_SOCKET);
        assert!(!Mode::Preview.passive());
        assert_eq!(Mode::Passive.socket(), SOCKET);
        assert!(Mode::Passive.passive());
        assert_eq!(Mode::PassivePreview.socket(), PREVIEW_SOCKET);
        assert!(Mode::PassivePreview.passive());
    }
}
