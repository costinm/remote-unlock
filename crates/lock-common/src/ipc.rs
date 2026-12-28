//! Linux local sockets only. No commands or secrets are placed in argv.
use anyhow::{bail, Context, Result};
use std::{
    collections::VecDeque,
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::ffi::OsStrExt,
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

/// Ordered output for nonblocking stream clients. Disconnect on overflow;
/// never discard a suffix and continue with the next frame.
#[derive(Default)]
pub struct PendingWrites(VecDeque<u8>);

impl PendingWrites {
    const LIMIT: usize = 256 * 1024;

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn send(&mut self, stream: &mut impl io::Write, frame: &[u8]) -> io::Result<()> {
        if frame.len() > Self::LIMIT - self.0.len() {
            return Err(io::Error::other("client output queue full"));
        }
        self.0.extend(frame);
        self.flush(stream)
    }

    pub fn flush(&mut self, stream: &mut impl io::Write) -> io::Result<()> {
        while !self.0.is_empty() {
            match stream.write(self.0.as_slices().0) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.0.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

#[test]
fn backpressure_preserves_frame_boundaries() {
    let mut pending = PendingWrites::default();
    let mut out = Vec::new();
    struct Limited<'a>(&'a mut Vec<u8>, usize);
    impl io::Write for Limited<'_> {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.1 == 0 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let n = data.len().min(self.1);
            self.0.extend_from_slice(&data[..n]);
            self.1 -= n;
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    pending.send(&mut Limited(&mut out, 2), b"first\n").unwrap();
    pending
        .send(&mut Limited(&mut out, 1), b"second\n")
        .unwrap();
    assert_eq!(out, b"fir");
    assert!(pending
        .send(&mut out, &vec![0; PendingWrites::LIMIT])
        .is_err());
    pending.flush(&mut out).unwrap();
    assert_eq!(out, b"first\nsecond\n");
    assert!(pending.is_empty());
}

pub fn socket() -> Result<OwnedFd> {
    socket_type(libc::SOCK_STREAM)
}

fn socket_type(kind: libc::c_int) -> Result<OwnedFd> {
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            kind | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn address(path: &Path) -> Result<(libc::sockaddr_un, libc::socklen_t)> {
    let bytes = path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if !path.is_absolute() || bytes.contains(&0) || bytes.len() >= addr.sun_path.len() {
        bail!("socket path must be absolute and fit sockaddr_un");
    }
    addr.sun_family = libc::AF_UNIX as _;
    for (dst, src) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = *src as _;
    }
    let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as _;
    Ok((addr, len))
}

pub fn peer_uid(stream: &UnixStream) -> Result<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&cred) as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(cred.uid)
}

pub fn connect(path: &Path, uid: u32) -> Result<UnixStream> {
    let stream = connect_path(path)?;
    if peer_uid(&stream)? != uid {
        bail!("unexpected socket peer UID");
    }
    Ok(stream)
}

/// For explicitly configured gateways without a fixed peer UID. A full
/// listener backlog must not block the worker before its I/O timeout starts.
pub fn connect_path(path: &Path) -> Result<UnixStream> {
    connect_socket(path, socket()?)
}

/// Packet boundaries matter: use sendmsg/recvmsg, never stream I/O.
pub fn connect_seqpacket(path: &Path, uid: u32) -> Result<OwnedFd> {
    let socket = connect_socket(path, socket_type(libc::SOCK_SEQPACKET)?)?;
    if peer_uid(&socket)? != uid {
        bail!("unexpected socket peer UID");
    }
    Ok(socket.into())
}

fn connect_socket(path: &Path, fd: OwnedFd) -> Result<UnixStream> {
    let (addr, len) = address(path)?;
    if unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast(),
            len,
        )
    } != 0
    {
        // AF_UNIX EAGAIN means the backlog is full, not a pending connect.
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(e.into());
        }
        let mut poll = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        if unsafe { libc::poll(&mut poll, 1, 1000) } <= 0 {
            bail!("socket connect timeout");
        }
    }
    let stream = UnixStream::from(fd);
    if let Some(e) = stream.take_error()? {
        return Err(e.into());
    }
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    Ok(stream)
}

pub fn exact_success(stream: &mut UnixStream) -> Result<bool> {
    use std::io::Read;
    // One fixed-size reply plus EOF, in at most two bounded reads.
    let mut reply = [0; 3];
    stream.read_exact(&mut reply).context("unlock reply")?;
    let mut extra = [0];
    Ok(reply == *b"OK\n" && stream.read(&mut extra)? == 0)
}
