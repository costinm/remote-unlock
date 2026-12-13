use anyhow::{ensure, Context, Result};
use nix::{
    errno::Errno,
    sys::socket::{connect, socket, AddressFamily, SockFlag, SockType, UnixAddr},
};
use std::{
    fs::{self, OpenOptions},
    io::Read,
    os::{
        fd::AsRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use wayland_launch::{control_socket, send_listener, READY};

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let app = args
        .next()
        .context("usage: wayland-run executable [args...]")?;
    let uid = unsafe { libc::geteuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::getuid() },
        "run as the app user"
    );
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
    ensure!(runtime.is_absolute(), "XDG_RUNTIME_DIR must be absolute");
    let meta = fs::symlink_metadata(&runtime).context("missing app runtime directory")?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o7777 == 0o700,
        "runtime directory must be owned by the app UID and have mode 0700"
    );
    let display = runtime.join("wayland-0");
    ensure_display(&runtime, &display, uid)?;
    Err(Command::new(app)
        .args(args)
        .env("XDG_RUNTIME_DIR", runtime)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .exec()
        .into())
}

fn ensure_display(runtime: &Path, display: &Path, uid: u32) -> Result<()> {
    // Keep the lock file: all launchers must take the lock on the same inode.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(runtime.join("wayland-app.lock"))?;
    let meta = lock.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == uid,
        "invalid Wayland app lock"
    );
    lock.lock()?;

    match fs::symlink_metadata(display) {
        Ok(meta) => {
            ensure!(
                meta.file_type().is_socket() && meta.uid() == uid,
                "not an owned Wayland app socket: {}",
                display.display()
            );
            let probe = socket(
                AddressFamily::Unix,
                SockType::Stream,
                SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
                None,
            )?;
            match connect(probe.as_raw_fd(), &UnixAddr::new(display)?) {
                Ok(()) | Err(Errno::EAGAIN) => return Ok(()),
                Err(Errno::ECONNREFUSED) => fs::remove_file(display)?,
                Err(error) => return Err(error).context("check existing Wayland app socket"),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let listener = UnixListener::bind(display)?;
    let registered = register(&listener);
    drop(listener);
    if registered.is_err() {
        fs::remove_file(display).context("remove unregistered Wayland app socket")?;
    }
    registered
}

fn register(listener: &UnixListener) -> Result<()> {
    let mut broker = UnixStream::connect(control_socket()?).context("connect to Wayland broker")?;
    broker.set_read_timeout(Some(Duration::from_secs(5)))?;
    send_listener(&broker, listener)?;
    let mut reply = [0];
    broker
        .read_exact(&mut reply)
        .context("Wayland broker did not register the listener")?;
    ensure!(reply == [READY], "unexpected Wayland broker reply");
    Ok(())
}
