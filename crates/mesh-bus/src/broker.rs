//! Private, independent D-Bus namespaces. No compositor or session bus required.

use crate::handoff::{bind, broker_peer, control_socket, receive_listener, BUS, READY};
use anyhow::{ensure, Result};
pub use busd::bus::Bus;
use busd::policy::Policy;
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Write},
    os::unix::net::UnixListener,
    sync::Arc,
    time::Duration,
};
use zruntime::SharedRuntime;

pub struct Broker {
    _lock: File,
    listener: UnixListener,
}

impl Broker {
    /// A dedicated broker account owns its directory even before it starts.
    pub fn for_desktop() -> Result<Option<Self>> {
        use std::os::unix::fs::MetadataExt;
        let path = control_socket(BUS)?;
        let Some(parent) = path.parent() else {
            anyhow::bail!("missing broker directory")
        };
        match std::fs::symlink_metadata(parent) {
            Ok(dir) if dir.is_dir() && dir.uid() == unsafe { libc::geteuid() } => {
                Self::bind().map(Some)
            }
            Ok(_) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn bind() -> Result<Self> {
        let uid = unsafe { libc::geteuid() };
        ensure!(
            uid != 0 && uid == unsafe { libc::getuid() },
            "run mesh-bus as an unprivileged user"
        );
        let (lock, listener) = bind(&control_socket(BUS)?, uid)?;
        Ok(Self {
            _lock: lock,
            listener,
        })
    }

    pub fn run(self) -> Result<()> {
        self.run_with(async |_, _| Ok(()))
    }

    /// Install desktop services before admitting any external client. The
    /// returned guard lives exactly as long as this UID's listener lease.
    pub fn run_with<T: Send + 'static>(
        self,
        install: impl AsyncFn(u32, &Bus) -> Result<T>,
    ) -> Result<()> {
        zruntime::block_on(async move {
            let _lock = self._lock;
            let rt = SharedRuntime::current()?;
            let listener = zruntime::net::unix::UnixListener::from_std(&rt, self.listener)?;
            let mut leases: HashMap<u32, zruntime::Task<(), zruntime::Shared>> = HashMap::new();
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(peer) => peer,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        crate::log_error!("mesh-bus: accept: {e}");
                        rt.sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                leases.retain(|_, task| !task.is_finished());
                // Bound incomplete registrations. Serving existing buses continues
                // while this peer is sending its listener.
                let request = stream.read_with(|socket| {
                    let uid = broker_peer(&_lock, socket)?;
                    let fd = receive_listener(socket, BUS).map_err(|e| {
                        if e.downcast_ref::<nix::errno::Errno>() == Some(&nix::errno::Errno::EAGAIN)
                        {
                            io::Error::from(io::ErrorKind::WouldBlock)
                        } else {
                            io::Error::other(e)
                        }
                    })?;
                    Ok((uid, fd))
                });
                let Ok(Ok((uid, fd))) = rt.timeout(Duration::from_secs(1), request).await else {
                    continue;
                };
                if !leases.contains_key(&uid) && leases.len() >= 256 {
                    continue;
                }
                let mut bus = match Bus::for_listener(fd).await {
                    Ok(bus) => bus,
                    Err(err) => {
                        crate::log_error!("mesh-bus: listener for UID {uid}: {err:#}");
                        continue;
                    }
                };
                // Policy::open admits only the supplied UID. Each Bus has its
                // own names, peers, signal matches and pending replies.
                bus.set_max_objects_per_user(256);
                bus.set_policy(Arc::new(Policy::open(uid))).await;
                let guard = match install(uid, &bus).await {
                    Ok(guard) => guard,
                    Err(err) => {
                        crate::log_error!("mesh-bus: services for UID {uid}: {err:#}");
                        continue;
                    }
                };
                let ready = stream.write_with(|mut s| s.write(&[READY]));
                if !matches!(rt.timeout(Duration::from_secs(1), ready).await, Ok(Ok(1))) {
                    continue;
                }
                // Dropping the previous task retires its listener. busd must
                // never unlink an app-supplied pathname.
                leases.insert(
                    uid,
                    zruntime::spawn(async move {
                        let _guard = guard;
                        if let Err(err) = bus.run().await {
                            crate::log_error!("mesh-bus: UID {uid}: {err:#}");
                        }
                    }),
                );
            }
        })
    }
}
