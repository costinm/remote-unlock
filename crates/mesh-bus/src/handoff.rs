//! Local listener handoff for per-UID Wayland and D-Bus endpoints.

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

pub const WAYLAND: u8 = b'W';
pub const BUS: u8 = b'B';
pub const READY: u8 = b'\n';

pub fn bind(path: &std::path::Path, uid: u32) -> Result<(std::fs::File, UnixListener)> {
    use std::{
        fs::{self, File, Permissions},
        os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    };
    let parent = path.parent().context("missing broker directory")?;
    let dir = File::open(parent)?;
    let meta = dir.metadata()?;
    let mode = meta.mode() & 0o7777;
    ensure!(
        meta.is_dir() && meta.uid() == uid && matches!(mode, 0o2750 | 0o2751),
        "expected a dedicated broker-owned mode 2750 or 2751 directory: {}",
        parent.display()
    );
    dir.try_lock().context("broker directory already in use")?;
    if let Ok(old) = fs::symlink_metadata(path) {
        ensure!(
            old.file_type().is_socket() && old.uid() == uid,
            "unexpected broker socket owner or type"
        );
        fs::remove_file(path)?;
    }
    let socket = UnixListener::bind(path)?;
    fs::set_permissions(
        path,
        Permissions::from_mode(if mode == 0o2751 { 0o662 } else { 0o660 }),
    )?;
    Ok((dir, socket))
}

/// The fixed shared-data account is opt-in. Never infer it from a client.
pub fn data_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    let uid = std::env::var("MESH_USER_UID").ok()?.parse::<u32>().ok()?;
    let home = std::fs::symlink_metadata("/home/user").ok()?;
    (uid != 0
        && uid != unsafe { libc::geteuid() }
        && !(10000..=19999).contains(&uid)
        && home.is_dir()
        && home.uid() == uid
        && home.gid() == uid
        && home.mode() & 0o077 == 0)
        .then_some(uid)
}

/// Mode 2751 selects numeric compartments and the optional data account.
pub fn broker_peer(dir: &std::fs::File, stream: &UnixStream) -> std::io::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    let uid = getsockopt(stream, sockopt::PeerCredentials)?.uid();
    if uid == 0
        || (dir.metadata()?.mode() & 1 != 0
            && !(10000..=19999).contains(&uid)
            && Some(uid) != data_uid())
    {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(uid)
}

pub fn control_socket(kind: u8) -> Result<std::path::PathBuf> {
    let (key, default) = match kind {
        WAYLAND => ("WAYLAND_BROKER_SOCKET", "/run/wayland-apps/broker.sock"),
        BUS => ("MESH_BUS_SOCKET", "/run/mesh-bus/broker.sock"),
        _ => anyhow::bail!("unknown listener type"),
    };
    let path = std::env::var_os(key)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(default));
    ensure!(path.is_absolute(), "{key} must be an absolute path");
    Ok(path)
}

pub fn send_listener(stream: &UnixStream, listener: &UnixListener, kind: u8) -> Result<()> {
    let fds = [listener.as_raw_fd()];
    let sent = sendmsg::<()>(
        stream.as_raw_fd(),
        &[IoSlice::new(&[kind])],
        &[ControlMessage::ScmRights(&fds)],
        MsgFlags::MSG_NOSIGNAL,
        None,
    )?;
    ensure!(sent == 1, "incomplete listener request");
    Ok(())
}

pub fn receive_listener(stream: &UnixStream, kind: u8) -> Result<OwnedFd> {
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
        count == 1
            && byte == [kind]
            && !flags.contains(MsgFlags::MSG_CTRUNC)
            && received.len() == 1,
        "wrong listener type or descriptor count"
    );
    let fd = received.pop().context("missing listener")?;
    let address: SockaddrStorage = getsockname(fd.as_raw_fd())?;
    ensure!(
        address.family() == Some(AddressFamily::Unix)
            && getsockopt(&fd, sockopt::SockType)? == SockType::Stream
            && getsockopt(&fd, sockopt::AcceptConn)?,
        "expected a listening Unix stream socket"
    );
    // Linux records the listener's credentials at listen(2). Do not let a
    // registrant relabel a listener inherited from a different principal.
    ensure!(
        getsockopt(&fd, sockopt::PeerCredentials)?.uid()
            == getsockopt(stream, sockopt::PeerCredentials)?.uid(),
        "listener and registration UIDs differ"
    );
    Ok(fd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_broker_checks_credentials_before_accepting_a_listener() -> Result<()> {
        use std::fs;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o2751))?;
        let uid = unsafe { libc::geteuid() };
        let path = dir.path().join("broker.sock");
        let (lock, listener) = bind(&path, uid)?;
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o662);
        let _client = UnixStream::connect(&path)?;
        let (stream, _) = listener.accept()?;
        assert_eq!(
            broker_peer(&lock, &stream).is_ok(),
            (10000..=19999).contains(&uid)
        );
        Ok(())
    }

    #[test]
    fn listener_survives_sender_closing_its_copy() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("display");
        let listener = UnixListener::bind(&path)?;
        let (client, broker) = UnixStream::pair()?;
        send_listener(&client, &listener, WAYLAND)?;
        drop(listener);

        let received = UnixListener::from(receive_listener(&broker, WAYLAND)?);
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
            assert!(receive_listener(&broker, WAYLAND).is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_wrong_protocol() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = UnixListener::bind(dir.path().join("bus"))?;
        let (client, broker) = UnixStream::pair()?;
        send_listener(&client, &listener, BUS)?;
        assert!(receive_listener(&broker, WAYLAND).is_err());
        Ok(())
    }
}
