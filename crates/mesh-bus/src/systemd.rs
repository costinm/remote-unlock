// SPDX-License-Identifier: Apache-2.0
//! Minimal systemd/mesh-init socket-activation and readiness helpers.

use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::Path;

/// Extract socket-activation file descriptors passed via `LISTEN_PID` / `LISTEN_FDS`.
///
/// Clears `LISTEN_PID`, `LISTEN_FDS`, and `LISTEN_FDNAMES` after reading.
pub fn take_listen_fds() -> Vec<(Option<String>, OwnedFd)> {
    let Ok(pid_str) = std::env::var("LISTEN_PID") else {
        return Vec::new();
    };
    let Ok(pid) = pid_str.parse::<u32>() else {
        return Vec::new();
    };
    if pid != std::process::id() {
        return Vec::new();
    }
    let count = std::env::var("LISTEN_FDS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let names: Vec<String> = std::env::var("LISTEN_FDNAMES")
        .unwrap_or_default()
        .split(':')
        .map(ToString::to_string)
        .collect();

    std::env::remove_var("LISTEN_PID");
    std::env::remove_var("LISTEN_FDS");
    std::env::remove_var("LISTEN_FDNAMES");

    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let raw_fd = (3 + idx) as RawFd;
        set_cloexec(raw_fd);
        // SAFETY: `LISTEN_FDS` contract guarantees FDs `3..3+count` are open and uniquely owned.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let name = names.get(idx).filter(|s| !s.is_empty()).cloned();
        out.push((name, fd));
    }
    out
}

/// Best-effort `READY=1` datagram notification to `NOTIFY_SOCKET`.
pub fn notify_ready() {
    let Ok(addr) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };
    if addr.is_empty() {
        return;
    }
    let Ok(sock) = UnixDatagram::unbound() else {
        return;
    };
    if let Some(name) = addr.strip_prefix('@') {
        if let Ok(sa) = SocketAddr::from_abstract_name(name.as_bytes()) {
            let _ = sock.send_to_addr(b"READY=1\n", &sa);
        }
    } else {
        let _ = sock.send_to(b"READY=1\n", Path::new(&addr));
    }
}

fn set_cloexec(fd: RawFd) {
    // SAFETY: `fd` is a valid file descriptor inherited across exec.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}
