// Security context registration adapted from way-secure, copyright
// 2023-2025 Hugo Osvaldo Barrera. SPDX-License-Identifier: ISC

use anyhow::{ensure, Context, Result};
use mesh_bus::handoff::{bind, broker_peer, control_socket, receive_listener, READY, WAYLAND};
use smithay_client_toolkit::reexports::protocols::wp::security_context::v1::client::{
    wp_security_context_manager_v1::WpSecurityContextManagerV1 as Manager,
    wp_security_context_v1::WpSecurityContextV1 as SecurityContext,
};
use std::{
    collections::HashMap,
    io::{self, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
    time::Duration,
};
use wayland_client::{
    delegate_noop, globals, protocol::wl_registry, Connection, Dispatch, QueueHandle,
};

struct Registry;
delegate_noop!(Registry: ignore Manager);
delegate_noop!(Registry: ignore SecurityContext);
impl Dispatch<wl_registry::WlRegistry, globals::GlobalListContents> for Registry {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &globals::GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

pub(super) fn start() -> Result<()> {
    let path = control_socket(WAYLAND)?;
    if std::env::var_os("WAYLAND_BROKER_SOCKET").is_none()
        && !path.parent().unwrap().try_exists()?
    {
        return Ok(());
    }
    let uid = unsafe { libc::geteuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::getuid() },
        "run as compositor user"
    );
    let engine = match std::env::var_os("WAYLAND_SANDBOX_ENGINE") {
        Some(s) => s
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid sandbox engine"))?,
        None => "wayland-launch".into(),
    };
    ensure!(
        !engine.is_empty() && engine.bytes().all(|b| b.is_ascii_graphic() || b == b' '),
        "WAYLAND_SANDBOX_ENGINE must be printable ASCII and non-empty"
    );
    let (dir, socket) = bind(&path, uid)?;
    // Blocking accept and compositor roundtrips stay off the lock and bar event loops.
    std::thread::Builder::new()
        .name("app-broker".into())
        .spawn(move || {
            let _lock = dir;
            let mut leases: HashMap<u32, io::PipeWriter> = HashMap::new();
            for stream in socket.incoming() {
                let stream = match stream {
                    Ok(s) => s,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        lock_common::log_error!("lock-wayland: app accept: {e}");
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                };
                let Ok(peer) = broker_peer(&_lock, &stream) else {
                    continue;
                };
                leases.retain(|_, lease| lease_live(lease));
                if leases.len() >= 256 && !leases.contains_key(&peer) {
                    continue;
                }
                if let Err(err) = register(stream, peer, &engine, &mut leases) {
                    lock_common::log_error!("lock-wayland: app registration: {err:#}");
                }
            }
        })?;
    Ok(())
}

fn lease_live(lease: &io::PipeWriter) -> bool {
    let mut fd = libc::pollfd {
        fd: lease.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    // POLLERR on a pipe writer means the compositor closed its last reader.
    unsafe { libc::poll(&mut fd, 1, 0) };
    fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) == 0
}

fn register(
    mut stream: UnixStream,
    uid: u32,
    engine: &str,
    leases: &mut HashMap<u32, io::PipeWriter>,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let listener = receive_listener(&stream, WAYLAND)?;
    let (close, lease) = io::pipe()?;
    // A protocol error on an app-supplied FD must never kill the bar connection.
    let conn = crate::wayland::connect()?;
    let (globals, mut queue) = globals::registry_queue_init::<Registry>(&conn)?;
    let qh = queue.handle();
    let manager: Manager = globals
        .bind(&qh, 1..=1, ())
        .context("bind wp_security_context_manager_v1")?;
    let context = manager.create_listener(listener.as_fd(), close.as_fd(), &qh, ());
    context.set_sandbox_engine(engine.into());
    context.set_app_id(format!("uid-{uid}"));
    context.commit();
    context.destroy();
    manager.destroy();
    queue.roundtrip(&mut Registry)?;
    // The protocol keeps the listener alive after disconnect until close_fd hangs up.
    stream.write_all(&[READY])?;
    leases.insert(uid, lease);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, Permissions},
        os::unix::fs::{MetadataExt, PermissionsExt},
    };

    #[test]
    fn retired_compositor_lease_can_be_pruned() {
        let (reader, writer) = io::pipe().unwrap();
        assert!(lease_live(&writer));
        drop(reader);
        assert!(!lease_live(&writer));
    }

    #[test]
    fn broker_requires_protected_directory_and_recovers_stale_socket() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("broker.sock");
        let uid = unsafe { libc::geteuid() };
        assert!(bind(&path, uid).is_err());
        fs::set_permissions(dir.path(), Permissions::from_mode(0o2750))?;
        let active = bind(&path, uid)?;
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o660);
        assert!(bind(&path, uid).is_err());
        drop(active);
        drop(bind(&path, uid)?);
        fs::remove_file(&path)?;
        fs::write(&path, "keep")?;
        assert!(bind(&path, uid).is_err());
        assert_eq!(fs::read_to_string(path)?, "keep");
        Ok(())
    }
}
