//! An inherited socketpair endpoint is the capability. No socket is published.
use anyhow::{bail, Result};
use std::{
    io::Read,
    os::fd::{FromRawFd, RawFd},
    os::unix::net::UnixStream,
};

pub struct Capability {
    stream: UnixStream,
    used: bool,
    received: Vec<u8>,
}
impl Capability {
    /// Caller transfers ownership of a dedicated, inherited socket FD.
    pub fn inherited(fd: RawFd) -> Result<Self> {
        if fd < 3 {
            bail!("service FD must be >= 3");
        }
        let mut kind: libc::c_int = 0;
        let mut size = std::mem::size_of_val(&kind) as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&mut kind as *mut libc::c_int).cast(),
                &mut size,
            )
        } != 0
            || kind != libc::SOCK_STREAM
        {
            bail!("service FD must be a dedicated Unix stream socketpair endpoint");
        }
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        if !stream.local_addr()?.is_unnamed() || !stream.peer_addr()?.is_unnamed() {
            bail!("service socket must be an unnamed socketpair");
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            bail!("cannot set service FD close-on-exec");
        }
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            used: false,
            received: Vec::new(),
        })
    }
    pub fn poll(&mut self, active: bool) -> bool {
        if self.used {
            return false;
        }
        let mut bytes = [0; 64];
        loop {
            match self.stream.read(&mut bytes) {
                Ok(0) => {
                    self.used = true;
                    return false;
                }
                Ok(n) => {
                    if !active {
                        self.used = true;
                        return false;
                    }
                    self.received.extend_from_slice(&bytes[..n]);
                    if !b"unlock\n".starts_with(&self.received) {
                        self.used = true;
                        return false;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    self.used = true;
                    return false;
                }
            }
        }
        if self.received == b"unlock\n" {
            self.used = true;
            return true;
        }
        false
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::fd::IntoRawFd};
    #[test]
    fn capability_is_current_lock_only() {
        for (message, active, expected) in [
            ("unlock\n", true, true),
            ("unlock\n", false, false),
            ("garbage", true, false),
            ("unlock\nextra", true, false),
        ] {
            let (a, mut b) = UnixStream::pair().unwrap();
            let mut c = Capability::inherited(a.into_raw_fd()).unwrap();
            b.write_all(message.as_bytes()).unwrap();
            assert_eq!(c.poll(active), expected);
            assert!(!c.poll(true));
        }
        let (a, b) = UnixStream::pair().unwrap();
        let mut c = Capability::inherited(a.into_raw_fd()).unwrap();
        drop(b);
        assert!(!c.poll(true));
    }
}
