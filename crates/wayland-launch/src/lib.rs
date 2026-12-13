//! Local socket activation protocol for a compositor security context.

pub mod context;

use anyhow::{ensure, Context, Result};
use nix::sys::socket::{
    getsockname, getsockopt, recvmsg, sendmsg, sockopt, AddressFamily, ControlMessage,
    ControlMessageOwned, MsgFlags, SockType, SockaddrLike, SockaddrStorage,
};
use std::{
    io::{IoSlice, IoSliceMut},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
};

pub const CONTROL_SOCKET: &str = "/run/mesh/wayland-broker.sock";
pub const READY: u8 = b'\n';

pub fn control_socket() -> Result<std::path::PathBuf> {
    control_socket_from(std::env::var_os("WAYLAND_BROKER_SOCKET"))
}

fn control_socket_from(explicit: Option<std::ffi::OsString>) -> Result<std::path::PathBuf> {
    let path = explicit
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(CONTROL_SOCKET));
    ensure!(
        path.is_absolute(),
        "WAYLAND_BROKER_SOCKET must be an absolute path"
    );
    Ok(path)
}

pub fn send_listener(stream: &UnixStream, listener: &UnixListener) -> Result<()> {
    let fds = [listener.as_raw_fd()];
    let sent = sendmsg::<()>(
        stream.as_raw_fd(),
        &[IoSlice::new(b"W")],
        &[ControlMessage::ScmRights(&fds)],
        MsgFlags::MSG_NOSIGNAL,
        None,
    )?;
    ensure!(sent == 1, "incomplete Wayland listener request");
    Ok(())
}

pub fn receive_listener(stream: &UnixStream) -> Result<OwnedFd> {
    let mut byte = [0];
    // Linux allows at most 253 FDs in one SCM_RIGHTS message. Read all of
    // them so even a rejected request cannot leak installed descriptors.
    let mut ancillary = nix::cmsg_space!([libc::c_int; 253], libc::ucred);
    let mut iov = [IoSliceMut::new(&mut byte)];
    let message = recvmsg::<()>(
        stream.as_raw_fd(),
        &mut iov,
        Some(&mut ancillary),
        MsgFlags::MSG_CMSG_CLOEXEC,
    )?;
    let count = message.bytes;
    let flags = message.flags;
    let mut received = Vec::new();
    for control in message.cmsgs()? {
        if let ControlMessageOwned::ScmRights(fds) = control {
            // SCM_RIGHTS gave us new, owned descriptors, even for a bad request.
            received.extend(
                fds.into_iter()
                    .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
            );
        }
    }
    ensure!(
        count == 1 && byte == *b"W" && !flags.contains(MsgFlags::MSG_CTRUNC) && received.len() == 1,
        "expected exactly one Wayland listener descriptor"
    );
    let fd = received.pop().context("missing listener")?;
    let address: SockaddrStorage = getsockname(fd.as_raw_fd())?;
    ensure!(
        address.family() == Some(AddressFamily::Unix)
            && getsockopt(&fd, sockopt::SockType)? == SockType::Stream
            && getsockopt(&fd, sockopt::AcceptConn)?,
        "expected a listening Unix stream socket"
    );
    Ok(fd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listener_survives_sender_closing_its_copy() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("display");
        let listener = UnixListener::bind(&path)?;
        let (client, broker) = UnixStream::pair()?;
        send_listener(&client, &listener)?;
        drop(listener);

        let received = UnixListener::from(receive_listener(&broker)?);
        let _connection = UnixStream::connect(path)?;
        received.accept()?;
        Ok(())
    }

    #[test]
    fn rejects_non_listener_and_multiple_descriptors() -> Result<()> {
        let (client, broker) = UnixStream::pair()?;
        for count in [1, 16] {
            sendmsg::<()>(
                client.as_raw_fd(),
                &[IoSlice::new(b"W")],
                &[ControlMessage::ScmRights(&vec![client.as_raw_fd(); count])],
                MsgFlags::MSG_NOSIGNAL,
                None,
            )?;
            assert!(receive_listener(&broker).is_err());
        }
        Ok(())
    }

    #[test]
    fn broker_socket_selection_requires_absolute_path() -> Result<()> {
        assert_eq!(
            control_socket_from(None)?,
            std::path::Path::new(CONTROL_SOCKET)
        );
        assert_eq!(
            control_socket_from(Some("/private/wayland-broker.sock".into()))?,
            std::path::Path::new("/private/wayland-broker.sock")
        );
        for invalid in ["", "relative.sock"] {
            assert!(control_socket_from(Some(invalid.into())).is_err());
        }
        Ok(())
    }
}
