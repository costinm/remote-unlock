use anyhow::{ensure, Context, Result};
use mesh_bus::handoff::{control_socket, send_listener, BUS, READY, WAYLAND};
use nix::{
    errno::Errno,
    sys::socket::{connect, socket, AddressFamily, SockFlag, SockType, UnixAddr},
};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1).peekable();
    let (mut bus, mut display, mut web) = (false, true, false);
    let mut activation = false;
    let mut cwd = None;
    loop {
        match args.peek().and_then(|a| a.to_str()) {
            Some(mode @ ("--bus" | "--bus-only")) if !bus => {
                bus = true;
                display = mode == "--bus";
            }
            Some("--web-activation") if !web && !activation => web = true,
            Some("--activation") if !web && !activation => activation = true,
            Some("--cwd") if cwd.is_none() => {
                args.next();
                cwd = Some(args.next().context("missing --cwd path")?);
                continue;
            }
            Some("--") => {
                args.next();
                break;
            }
            Some(flag) if flag.starts_with('-') => anyhow::bail!("unexpected option: {flag}"),
            _ => break,
        }
        args.next();
    }
    let app = args.next().context(
        "usage: wayland-run [--bus | --bus-only] [--activation | --web-activation] [--cwd PATH] executable [args...]",
    )?;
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
    let mut command = Command::new(app);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command
        .args(args)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("DBUS_SESSION_BUS_PID")
        .env_remove("DBUS_STARTER_ADDRESS")
        .env_remove("DBUS_STARTER_BUS_TYPE");
    let mut diagnostics = None;
    let mut reply = if web || activation {
        // mesh-init start_terminal passes the connected socket on stdin after
        // authorization and dropping privileges. EOF alone is a plain start.
        let stream = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut frame = Vec::new();
        (&stream).take(65537).read_to_end(&mut frame)?;
        // stderr may also be the activation socket. Keep a CLOEXEC copy
        // for exec errors without leaking that socket to the browser.
        diagnostics = Some(fs::File::from(
            std::io::stderr().as_fd().try_clone_to_owned()?,
        ));
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if activation {
            ensure!(frame.is_empty(), "unexpected activation payload");
            Some(stream)
        } else if frame.is_empty() {
            command.arg("about:blank");
            Some(stream)
        } else {
            let target = lock_common::bar::decode_open(&frame)?;
            if Path::new(&target).is_absolute() {
                check_shared_file(Path::new(&target))?;
            } else {
                ensure!(lock_common::bar::web_url(&target), "expected HTTP(S) URL");
            }
            command.arg(target);
            Some(stream)
        }
    } else {
        None
    };
    if bus {
        // Keep this distinct from a pre-existing login/session bus.
        let path = runtime.join("mesh-bus");
        let address = bus_address(&path);
        ensure_listener(&runtime, &path, uid, BUS)?;
        command.env("DBUS_SESSION_BUS_ADDRESS", address);
    }
    if display {
        ensure_listener(&runtime, &runtime.join("wayland-0"), uid, WAYLAND)?;
    }
    // The duplicate is close-on-exec. The caller requires the success record
    // followed by EOF; an exec failure appends an error byte instead.
    if let Some(stream) = &mut reply {
        stream.write_all(&[0xf4, 3, 1, 6, 0, 0xff])?;
    }
    let err = command.exec();
    if let Some(mut stream) = reply {
        let _ = stream.write_all(&[1]);
    }
    if let Some(mut log) = diagnostics {
        let _ = writeln!(log, "wayland-run: exec {:?}: {err}", command.get_program());
    }
    Err(err.into())
}

// This runs with the service's credentials. No UI descriptor crosses UIDs.
fn check_shared_file(path: &Path) -> Result<()> {
    use nix::unistd::{getegid, getgroups, Gid};
    let meta = fs::symlink_metadata(path)?;
    let group = Gid::from_raw(meta.gid());
    ensure!(
        meta.is_file()
            && meta.mode() & 0o040 != 0
            && (group == getegid() || getgroups()?.contains(&group)),
        "expected a group-readable shared file"
    );
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_NOCTTY)
        .open(path)?;
    let opened = file.metadata()?;
    ensure!(
        (opened.dev(), opened.ino()) == (meta.dev(), meta.ino()),
        "shared file changed"
    );
    Ok(())
}

fn bus_address(path: &Path) -> String {
    use std::{fmt::Write, os::unix::ffi::OsStrExt};
    let mut address = String::from("unix:path=");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/_-.".contains(&byte) {
            address.push(byte as char);
        } else {
            write!(address, "%{byte:02x}").unwrap();
        }
    }
    address
}

fn ensure_listener(runtime: &Path, path: &Path, uid: u32, kind: u8) -> Result<()> {
    // Keep the lock file: all launchers must take the lock on the same inode.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(runtime.join(if kind == BUS {
            "mesh-bus.lock"
        } else {
            "wayland-app.lock"
        }))?;
    let meta = lock.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == uid,
        "invalid app listener lock"
    );
    lock.lock()?;

    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.file_type().is_socket() && meta.uid() == uid,
                "not an owned app socket: {}",
                path.display()
            );
            let probe = socket(
                AddressFamily::Unix,
                SockType::Stream,
                SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
                None,
            )?;
            match connect(probe.as_raw_fd(), &UnixAddr::new(path)?) {
                Ok(()) | Err(Errno::EAGAIN) => return Ok(()),
                Err(Errno::ECONNREFUSED) => fs::remove_file(path)?,
                Err(error) => return Err(error).context("check existing app socket"),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let listener = UnixListener::bind(path)?;
    let registered = register(&listener, kind);
    drop(listener);
    if registered.is_err() {
        fs::remove_file(path).context("remove unregistered app socket")?;
    }
    registered
}

fn register(listener: &UnixListener, kind: u8) -> Result<()> {
    let path = control_socket(kind)?;
    let mut broker =
        UnixStream::connect(&path).with_context(|| format!("connect to {}", path.display()))?;
    broker.set_read_timeout(Some(Duration::from_secs(5)))?;
    send_listener(&broker, listener, kind)?;
    let mut reply = [0];
    broker
        .read_exact(&mut reply)
        .context("broker did not register the listener")?;
    ensure!(reply == [READY], "unexpected broker reply");
    Ok(())
}
