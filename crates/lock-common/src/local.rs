//! Same-desktop-UID authorization. That UID is explicitly trusted.
use crate::ipc;
use anyhow::{bail, Context, Result};
use std::{
    fs::File,
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::{UnixDatagram, UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const DIR_NAME: &str = "seat-local";
pub const LOCK_SOCKET: &str = "lock.sock";
pub const LOCK_REQUEST_SOCKET: &str = "lock-request.sock";
const APPROVE: &[u8] = b"unlock\n";
const LOCK: &[u8] = b"lock\n";

pub struct Local {
    listener: UnixListener,
    _directory: File,
    path: PathBuf,
    identity: (u64, u64),
    clients: Vec<(UnixStream, Vec<u8>, Instant)>,
    active: bool,
}

/// Open the validated private state directory, optionally creating it.
pub fn directory(create: bool) -> Result<File> {
    runtime_directory(&crate::runtime::path()?, create)
}

fn approval_directory(create: bool) -> Result<File> {
    let runtime = crate::runtime::canonical();
    runtime_directory(&runtime, create).with_context(|| {
        format!(
            "open unlock runtime directory {}",
            runtime.join(DIR_NAME).display()
        )
    })
}

fn approval_directory_if_exists() -> Result<Option<File>> {
    let runtime = crate::runtime::canonical();
    open_runtime_directory(&runtime, false).with_context(|| {
        format!(
            "open unlock runtime directory {}",
            runtime.join(DIR_NAME).display()
        )
    })
}

fn runtime_directory(path: &Path, create: bool) -> Result<File> {
    open_runtime_directory(path, create)?
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound).into())
}

fn open_runtime_directory(path: &Path, create: bool) -> Result<Option<File>> {
    let dir = crate::runtime::open(path)?;
    // Anchor both creation and lookup to the validated runtime inode. Never
    // repair an existing entry or follow a symlink, including after mkdir races.
    let name = c"seat-local".as_ptr();
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let mut fd = unsafe { libc::openat(dir.as_raw_fd(), name, flags) };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error.into());
        }
        if !create {
            return Ok(None);
        }
        if unsafe { libc::mkdirat(dir.as_raw_fd(), name, 0o700) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
        }
        fd = unsafe { libc::openat(dir.as_raw_fd(), name, flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    let private = unsafe { File::from_raw_fd(fd) };
    let m = private.metadata()?;
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o7777 != 0o700 {
        bail!("{DIR_NAME} directory must be owned by desktop UID and mode 0700");
    }
    Ok(Some(private))
}
fn path(dir: &File, socket: &str) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}/{socket}", dir.as_raw_fd()))
}

/// Only for endpoints that listen immediately. The approval socket reserves
/// its name before confirmation, so ECONNREFUSED there does not mean stale.
pub fn bind_control(dir: &File, name: &str) -> Result<(UnixListener, PathBuf)> {
    use std::{fs, io::ErrorKind};
    anyhow::ensure!(
        matches!(name, LOCK_REQUEST_SOCKET | "bar.sock" | "notify.sock"),
        "unknown control socket"
    );
    let path = path(dir, name);
    dir.lock().context("lock runtime directory")?;
    let result = (|| -> Result<_> {
        let listener = match UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(e) if e.kind() == ErrorKind::AddrInUse => {
                let old = fs::symlink_metadata(&path)?;
                let uid = unsafe { libc::geteuid() };
                anyhow::ensure!(
                    old.file_type().is_socket() && old.uid() == uid,
                    "unexpected file at {name}"
                );
                let refused = ipc::connect(&path, uid).is_err_and(|e| {
                    e.downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == ErrorKind::ConnectionRefused)
                });
                anyhow::ensure!(refused, "{name} is in use");
                let current = fs::symlink_metadata(&path)?;
                anyhow::ensure!(
                    (old.dev(), old.ino()) == (current.dev(), current.ino()),
                    "{name} changed during startup"
                );
                fs::remove_file(&path)?;
                UnixListener::bind(&path)?
            }
            Err(e) => return Err(e.into()),
        };
        listener.set_nonblocking(true)?;
        Ok((listener, path))
    })();
    dir.unlock()?;
    result.with_context(|| format!("bind {name}"))
}

impl Local {
    pub fn endpoint_exists() -> Result<bool> {
        let Some(dir) = approval_directory_if_exists()? else {
            return Ok(false);
        };
        Self::endpoint_live(&path(&dir, LOCK_SOCKET))
    }

    // Linux checks socket type before listen state. A datagram probe cannot
    // queue an approval connection, even between bind and compositor Locked.
    fn endpoint_live(path: &Path) -> Result<bool> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        anyhow::ensure!(
            meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() },
            "unexpected approval socket entry"
        );
        let probe = UnixDatagram::unbound()?;
        probe.set_nonblocking(true)?;
        match probe.connect(path) {
            Err(e) if e.raw_os_error() == Some(libc::EPROTOTYPE) => Ok(true),
            Err(e) if matches!(e.raw_os_error(), Some(libc::ECONNREFUSED | libc::ENOENT)) => {
                Ok(false)
            }
            Err(e) => Err(e.into()),
            Ok(()) => bail!("unexpected datagram approval socket"),
        }
    }
    pub fn bind() -> Result<Self> {
        Self::bind_directory(approval_directory(true)?, LOCK_SOCKET)
    }
    fn bind_directory(dir: File, socket: &str) -> Result<Self> {
        let path = path(&dir, socket);
        // Serialize stale cleanup with other binders, never with approval I/O.
        // Control sockets briefly take the same lock during bar startup.
        let deadline = Instant::now() + Duration::from_millis(100);
        loop {
            match dir.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(err) => return Err(err).context("reserve approval socket"),
            }
        }
        let result = Self::reserve(&path);
        dir.unlock()?;
        let listener = result?;
        let m = std::fs::symlink_metadata(&path)?;
        Ok(Self {
            listener,
            _directory: dir,
            path,
            identity: (m.dev(), m.ino()),
            clients: Vec::new(),
            active: false,
        })
    }

    fn reserve(path: &Path) -> Result<UnixListener> {
        if let Ok(old) = std::fs::symlink_metadata(path) {
            anyhow::ensure!(!Self::endpoint_live(path)?, "approval socket in use");
            let current = std::fs::symlink_metadata(path)?;
            anyhow::ensure!(
                (old.dev(), old.ino()) == (current.dev(), current.ino()),
                "approval socket changed"
            );
            std::fs::remove_file(path)?;
        }
        let fd = ipc::socket()?;
        let (addr, len) = ipc::address(path)?;
        if unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_un).cast(),
                len,
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error()).context("bind shared approval socket");
        }
        // Deliberately NOT listening until compositor confirmation. Early
        // connections fail rather than becoming queued unlock requests.
        Ok(UnixListener::from(fd))
    }
    pub fn activate(&mut self) -> Result<()> {
        if unsafe { libc::listen(self.listener.as_raw_fd(), 16) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        self.active = true;
        Ok(())
    }
    pub fn poll(&mut self) -> bool {
        let mut approved = false;
        self.poll_commands(&[APPROVE, LOCK], |command| {
            approved |= command == APPROVE;
            true
        });
        approved
    }

    fn poll_commands(&mut self, allowed: &[&[u8]], mut accept: impl FnMut(&[u8]) -> bool) {
        if !self.active {
            return;
        }
        // Bounded work per event-loop tick, including under same-UID flooding.
        for _ in 0..16 {
            let Ok((stream, _)) = self.listener.accept() else {
                break;
            };
            if ipc::peer_uid(&stream).ok() != Some(unsafe { libc::geteuid() })
                || self.clients.len() >= 16
            {
                continue;
            }
            if stream.set_nonblocking(true).is_ok() {
                self.clients.push((stream, Vec::new(), Instant::now()));
            }
        }
        self.clients.retain_mut(|(stream, bytes, start)| {
            if start.elapsed() > Duration::from_secs(2) {
                return false;
            }
            let mut buf = [0; 16];
            // At most two reads: a complete frame and EOF. Extra bytes reject.
            for _ in 0..2 {
                match stream.read(&mut buf) {
                    Ok(0) => {
                        if allowed.contains(&bytes.as_slice()) && accept(bytes) {
                            // Nonblocking, tiny acknowledgement; failure cannot
                            // turn an invalid frame into authorization.
                            let _ = stream.write(b"OK\n");
                        }
                        return false;
                    }
                    Ok(n) => {
                        bytes.extend_from_slice(&buf[..n]);
                        if !allowed.iter().any(|command| command.starts_with(bytes)) {
                            return false;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
                    Err(_) => return false,
                }
            }
            true
        });
    }
}

/// Receives explicit lock requests for a running session. Never accepts unlock.
pub struct LockRequests(Local);

impl LockRequests {
    pub fn listener(&self) -> &UnixListener {
        &self.0.listener
    }

    pub fn bind() -> Result<Self> {
        Self::bind_in(approval_directory(true)?)
    }

    fn bind_in(dir: File) -> Result<Self> {
        let (listener, path) = bind_control(&dir, LOCK_REQUEST_SOCKET)?;
        let m = std::fs::symlink_metadata(&path)?;
        Ok(Self(Local {
            listener,
            path,
            _directory: dir,
            identity: (m.dev(), m.ino()),
            clients: Vec::new(),
            active: true,
        }))
    }

    /// Acknowledge only if the session accepted the request.
    pub fn poll(&mut self, mut accept: impl FnMut() -> bool) {
        self.0.poll_commands(&[LOCK], |_| accept());
    }
}

impl Drop for Local {
    fn drop(&mut self) {
        if let Ok(m) = std::fs::symlink_metadata(&self.path) {
            if (m.dev(), m.ino()) == self.identity {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}
pub(crate) fn unlock() -> Result<()> {
    request(&approval_directory(false)?)
}

pub(crate) fn lock() -> Result<()> {
    request_lock(&approval_directory(false).context("no lock endpoint")?)
}

fn request_lock(dir: &File) -> Result<()> {
    let uid = unsafe { libc::geteuid() };
    let stream = match ipc::connect(&path(dir, LOCK_REQUEST_SOCKET), uid) {
        Ok(stream) => stream,
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
        {
            ipc::connect(&path(dir, LOCK_SOCKET), uid)
                .context("no running lock controller or ready greeter")?
        }
        Err(err) => return Err(err).context("connect lock request socket"),
    };
    send(stream, LOCK).context("lock request rejected")
}

fn request(dir: &File) -> Result<()> {
    let stream = ipc::connect(&path(dir, LOCK_SOCKET), unsafe { libc::geteuid() })?;
    send(stream, APPROVE).context("unlock request rejected")
}

fn send(mut stream: UnixStream, command: &[u8]) -> Result<()> {
    stream.write_all(command)?;
    stream.shutdown(std::net::Shutdown::Write)?;
    if !ipc::exact_success(&mut stream)? {
        bail!("missing acknowledgement");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn both_frontends_share_one_exclusive_endpoint_and_can_hand_off() {
        let root = std::env::temp_dir().join(format!("lw-console-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let dir = File::open(&root).unwrap();
        // The Wayland frontend reserves before compositor confirmation;
        // the console frontend uses the same bind, then activates after drawing.
        let bind_approval = || Local::bind_directory(dir.try_clone().unwrap(), LOCK_SOCKET);
        let mut wayland = bind_approval().unwrap();
        assert!(Local::endpoint_live(&wayland.path).unwrap());
        assert!(bind_approval().is_err());
        assert!(request(&dir).is_err());
        assert!(request_lock(&dir).is_err());
        wayland.activate().unwrap();
        let approve = |locker: &mut Local| {
            assert!(bind_approval().is_err());
            std::thread::scope(|scope| {
                let client = scope.spawn(|| request(&dir));
                let deadline = Instant::now() + Duration::from_secs(2);
                while !locker.poll() {
                    assert!(Instant::now() < deadline, "unlock request not received");
                    std::thread::sleep(Duration::from_millis(1));
                }
                client.join().unwrap().unwrap();
            });
        };
        approve(&mut wayland);
        drop(wayland);
        assert!(!path(&dir, LOCK_SOCKET).exists());
        let mut console = bind_approval().unwrap();
        console.activate().unwrap();
        assert!(!console.poll()); // Nothing from the preceding owner carries over.
        std::thread::scope(|scope| {
            let client = scope.spawn(|| request_lock(&dir));
            let deadline = Instant::now() + Duration::from_secs(2);
            while !client.is_finished() {
                assert!(Instant::now() < deadline);
                assert!(!console.poll(), "lock request approved an unlock");
                std::thread::sleep(Duration::from_millis(1));
            }
            client.join().unwrap().unwrap();
        });
        approve(&mut console);
        drop(console);
        drop(UnixListener::bind(path(&dir, LOCK_REQUEST_SOCKET)).unwrap());
        let mut requests = LockRequests::bind_in(dir.try_clone().unwrap()).unwrap();
        assert!(LockRequests::bind_in(dir.try_clone().unwrap()).is_err());
        for accept in [false, true] {
            std::thread::scope(|scope| {
                let client = scope.spawn(|| request_lock(&dir));
                let deadline = Instant::now() + Duration::from_secs(2);
                while !client.is_finished() {
                    assert!(Instant::now() < deadline);
                    requests.poll(|| accept);
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(client.join().unwrap().is_ok(), accept);
            });
        }
        drop(requests);
        let approval_path = path(&dir, LOCK_SOCKET);
        assert!(!approval_path.exists());
        // A dead socket cannot authorize anything and no longer blocks locking.
        drop(UnixListener::bind(&approval_path).unwrap());
        assert!(request(&dir).is_err());
        assert!(!Local::endpoint_live(&approval_path).unwrap());
        let recovered = bind_approval().unwrap();
        assert!(Local::endpoint_live(&approval_path).unwrap());
        assert!(request(&dir).is_err());
        drop(recovered);
        std::fs::write(&approval_path, b"keep").unwrap();
        assert!(bind_approval().is_err());
        assert_eq!(std::fs::read(&approval_path).unwrap(), b"keep");
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn concurrent_private_directory_creation() {
        let root = std::env::temp_dir().join(format!("lw-race-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o750)).unwrap();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        let m = runtime_directory(&root, true).unwrap().metadata().unwrap();
                        assert_eq!(m.mode() & 0o7777, 0o700);
                        (m.dev(), m.ino())
                    })
                })
                .collect();
            let identities: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            assert!(identities.iter().all(|id| *id == identities[0]));
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shared_runtime_private_child_and_missing_lookup() {
        let root = std::env::temp_dir().join(format!("lw-shared-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(open_runtime_directory(&root, false).unwrap().is_none());
        assert!(runtime_directory(&root, false).is_err());
        assert!(!root.join("seat-local").exists());
        let dir = runtime_directory(&root, true).unwrap();
        assert!(open_runtime_directory(&root, false).unwrap().is_some());
        assert_eq!(dir.metadata().unwrap().mode() & 0o7777, 0o700);
        let mut local = Local::bind_directory(dir, LOCK_SOCKET).unwrap();
        let lookup = runtime_directory(&root, false).unwrap();
        assert!(request(&lookup).is_err());
        local.activate().unwrap();
        std::thread::scope(|scope| {
            let client = scope.spawn(|| request(&lookup));
            let deadline = Instant::now() + Duration::from_secs(2);
            while !local.poll() {
                assert!(Instant::now() < deadline, "unlock request not received");
                std::thread::sleep(Duration::from_millis(1));
            }
            client.join().unwrap().unwrap();
        });
        drop(local);
        assert!(request(&lookup).is_err());
        assert!(!root.join("seat-local/lock.sock").exists());
        assert_eq!(std::fs::metadata(&root).unwrap().mode() & 0o7777, 0o750);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unsafe_runtime_or_child_is_never_repaired() {
        let root = std::env::temp_dir().join(format!("lw-unsafe-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(runtime_directory(&root, true).is_err());
        assert!(!root.join("seat-local").exists());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o750)).unwrap();
        let child = root.join("seat-local");
        std::fs::create_dir(&child).unwrap();
        for mode in [0o750, 0o770, 0o777] {
            std::fs::set_permissions(&child, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(open_runtime_directory(&root, false).is_err());
            for create in [false, true] {
                assert!(runtime_directory(&root, create).is_err());
            }
            assert_eq!(std::fs::metadata(&child).unwrap().mode() & 0o7777, mode);
        }
        std::fs::remove_dir(&child).unwrap();
        std::os::unix::fs::symlink(&root, &child).unwrap();
        assert!(open_runtime_directory(&root, false).is_err());
        for create in [false, true] {
            assert!(runtime_directory(&root, create).is_err());
        }
        assert!(std::fs::symlink_metadata(&child)
            .unwrap()
            .file_type()
            .is_symlink());
        std::fs::remove_file(&child).unwrap();
        std::fs::write(&child, b"not a directory").unwrap();
        assert!(open_runtime_directory(&root, false).is_err());
        assert!(runtime_directory(&root, true).is_err());
        assert_eq!(std::fs::read(&child).unwrap(), b"not a directory");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn current_confirmed_lock_exact_frames_and_safe_cleanup() {
        let root = std::env::temp_dir().join(format!("lw-local-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut local = Local::bind_directory(File::open(&root).unwrap(), LOCK_SOCKET).unwrap();
        assert!(ipc::connect(&local.path, unsafe { libc::geteuid() }).is_err());
        assert!(!local.poll());
        assert!(Local::bind_directory(File::open(&root).unwrap(), LOCK_SOCKET).is_err());
        local.activate().unwrap();
        assert!(ipc::connect(&local.path, unsafe { libc::geteuid() } ^ 1).is_err());
        for message in [b"garbage".as_slice(), b"unlock\nextra", b"", b"unlock"] {
            let mut stream = ipc::connect(&local.path, unsafe { libc::geteuid() }).unwrap();
            stream.write_all(message).unwrap();
            stream.shutdown(std::net::Shutdown::Write).unwrap();
            assert!(!local.poll());
        }
        // Incomplete connections do not block other clients/the event loop.
        let _idle = ipc::connect(&local.path, unsafe { libc::geteuid() }).unwrap();
        let mut stream = ipc::connect(&local.path, unsafe { libc::geteuid() }).unwrap();
        stream.write_all(b"unlock\n").unwrap();
        assert!(!local.poll()); // EOF is required
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(local.poll());
        assert!(ipc::exact_success(&mut stream).unwrap());
        std::fs::remove_file(&local.path).unwrap();
        std::fs::write(&local.path, b"replacement must survive").unwrap();
        drop(local);
        assert_eq!(
            std::fs::read(root.join("lock.sock")).unwrap(),
            b"replacement must survive"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
