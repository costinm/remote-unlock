//! Linux local sockets only. No commands or secrets are placed in argv.
use anyhow::{bail, Context, Result};
use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::ffi::OsStrExt,
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

pub fn socket() -> Result<OwnedFd> {
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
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
    let fd = socket()?;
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
    if peer_uid(&stream)? != uid {
        bail!("unexpected socket peer UID");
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
