//! Same-desktop-UID authorization. That UID is explicitly trusted.
use crate::ipc;
use anyhow::{bail, Context, Result};
use std::{
    fs::File,
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::{
        fs::MetadataExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const DIR_NAME: &str = "seat-local";
pub const LOCK_SOCKET: &str = "lock.sock";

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
    runtime_directory(&runtime, create)
        .with_context(|| format!("open unlock runtime directory {}", runtime.join(DIR_NAME).display()))
}

fn approval_directory_if_exists() -> Result<Option<File>> {
    let runtime = crate::runtime::canonical();
    open_runtime_directory(&runtime, false)
        .with_context(|| format!("open unlock runtime directory {}", runtime.join(DIR_NAME).display()))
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
fn path(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}/{LOCK_SOCKET}", dir.as_raw_fd()))
}
impl Local {
    pub fn endpoint_exists() -> Result<bool> {
        let Some(dir) = approval_directory_if_exists()? else {
            return Ok(false);
        };
        match std::fs::symlink_metadata(path(&dir)) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
    pub fn bind() -> Result<Self> {
        Self::bind_directory(approval_directory(true)?)
    }
    fn bind_directory(dir: File) -> Result<Self> {
        let path = path(&dir);
        let fd = ipc::socket()?;
        let (addr, len) = ipc::address(&path)?;
        if unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_un).cast(),
                len,
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error()).context("bind shared lock.sock");
        }
        // Deliberately NOT listening until compositor confirmation. Early
        // connections fail rather than becoming queued unlock requests.
        let listener = UnixListener::from(fd);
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
    pub fn activate(&mut self) -> Result<()> {
        if unsafe { libc::listen(self.listener.as_raw_fd(), 16) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        self.active = true;
        Ok(())
    }
    pub fn poll(&mut self) -> bool {
        if !self.active {
            return false;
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
        let mut accepted = false;
        self.clients.retain_mut(|(stream, bytes, start)| {
            if start.elapsed() > Duration::from_secs(2) {
                return false;
            }
            let mut buf = [0; 16];
            // At most two reads: a complete frame and EOF. Extra bytes reject.
            for _ in 0..2 {
                match stream.read(&mut buf) {
                    Ok(0) => {
                        if bytes == b"unlock\n" {
                            accepted = true;
                            // Nonblocking, tiny acknowledgement; failure cannot
                            // turn an invalid frame into authorization.
                            let _ = stream.write(b"OK\n");
                        }
                        return false;
                    }
                    Ok(n) => {
                        bytes.extend_from_slice(&buf[..n]);
                        if !b"unlock\n".starts_with(bytes) {
                            return false;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
                    Err(_) => return false,
                }
            }
            true
        });
        accepted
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

fn request(dir: &File) -> Result<()> {
    let mut stream = ipc::connect(&path(dir), unsafe { libc::geteuid() })?;
    stream.write_all(b"unlock\n")?;
    stream.shutdown(std::net::Shutdown::Write)?;
    if !ipc::exact_success(&mut stream)? {
        bail!("unlock request rejected");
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
        let mut wayland = Local::bind_directory(dir.try_clone().unwrap()).unwrap();
        assert!(Local::bind_directory(dir.try_clone().unwrap()).is_err());
        assert!(request(&dir).is_err());
        wayland.activate().unwrap();
        let approve = |locker: &mut Local| {
            assert!(Local::bind_directory(dir.try_clone().unwrap()).is_err());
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
        assert!(!path(&dir).exists());
        let mut console = Local::bind_directory(dir.try_clone().unwrap()).unwrap();
        console.activate().unwrap();
        assert!(!console.poll()); // Nothing from the preceding owner carries over.
        approve(&mut console);
        drop(console);
        assert!(!path(&dir).exists());
        // An abandoned socket is never mistaken for permission to unlink.
        drop(UnixListener::bind(path(&dir)).unwrap());
        assert!(request(&dir).is_err());
        assert!(Local::bind_directory(dir.try_clone().unwrap()).is_err());
        assert!(path(&dir).exists());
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
        let mut local = Local::bind_directory(dir).unwrap();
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
        let mut local = Local::bind_directory(File::open(&root).unwrap()).unwrap();
        assert!(ipc::connect(&local.path, unsafe { libc::geteuid() }).is_err());
        assert!(!local.poll());
        assert!(Local::bind_directory(File::open(&root).unwrap()).is_err());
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
