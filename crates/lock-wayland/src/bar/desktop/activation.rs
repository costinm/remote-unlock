//! One-shot desktop activation. Only the desktop UID reads and executes Exec.
use super::{cache, open::Target, read_entry, route, Route};
use anyhow::{ensure, Context, Result};
use fval::flat::{Builder, Flat, Val};
use lock_common::launcher::{Instance, Lifecycle};
use lock_common::{fval_rpc as wire, ipc, json::JsonValue};
use nix::sys::socket::{recv, sendmsg, ControlMessage, MsgFlags};
use std::{
    io::{IoSlice, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const SOCKET: &str = "/run/mesh/mesh-init/mesh.sock.fval";
const SUCCESS: [u8; 6] = [0xf4, 3, 1, 6, 0, 0xff];

pub(super) fn endpoint() -> Result<Option<PathBuf>> {
    static SEEN: AtomicBool = AtomicBool::new(false);
    if let Some(path) = std::env::var_os("MESH_DESKTOP_SOCKET") {
        return Ok(Some(path.into()));
    }
    // A host may run mesh-init for unrelated services. Only the desktop
    // template opts this login into supervision. Remember that decision.
    if !SEEN.load(Ordering::Relaxed) {
        let Some(home) = std::env::var_os("HOME") else {
            return Ok(None);
        };
        match Path::new(&home)
            .join("etc/mesh-init/desktop-launch.toml")
            .symlink_metadata()
        {
            Ok(_) => SEEN.store(true, Ordering::Relaxed),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(SOCKET.into()))
}

#[derive(Debug)]
pub(crate) struct Refused(pub &'static str);
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Refused {}

/// mesh-init.start_terminal, numeric FVal4 tags from mesh-init/API.md.
/// No caller-provided credentials or environment in either desktop mode.
fn start_terminal(path: &Path, name: &str, argv: Option<&[String]>) -> Result<UnixStream> {
    let (client, child) = UnixStream::pair()?;
    let mut b = Builder::new_vec();
    b.begin_tagged()?;
    const MESH_INIT: u64 = 3;
    const START_TERMINAL: u64 = 16;
    for (tag, value) in [(1, MESH_INIT), (2, START_TERMINAL), (3, 1)] {
        b.u64(tag)?;
        b.u64(value)?;
    }
    b.u64(5)?; // request fields
    b.begin_tagged()?;
    if argv.is_none() {
        b.u64(1)?; // fixed template
        b.bytes(name.as_bytes())?;
    }
    b.u64(9)?; // fd_count
    b.u64(1)?;
    if let Some(argv) = argv {
        lock_common::launcher::validate_compartment(name)?;
        b.u64(10)?;
        b.bytes(name.as_bytes())?;
        b.u64(11)?;
        b.begin_list()?;
        for arg in argv {
            b.bytes(arg.as_bytes())?;
        }
        b.end()?;
    }
    b.end()?;
    b.end()?;
    let packet = b.finish_vec()?;
    let reply = exchange(path, &packet, Some(child))?;
    ensure!(
        result(&reply)?
            .get_bytes(b"data")?
            .context("missing instance")?
            .get_bytes(b"instance")?
            .is_some(),
        "expected a managed instance"
    );
    Ok(client)
}

fn exchange(path: &Path, packet: &[u8], child: Option<UnixStream>) -> Result<Vec<u8>> {
    let owner = if path == Path::new(SOCKET) {
        0
    } else {
        unsafe { libc::geteuid() }
    };
    let control = ipc::connect_seqpacket(path, owner)
        .with_context(|| format!("connect to {}", path.display()))?;
    let fd = child.as_ref().map(AsRawFd::as_raw_fd);
    let rights = fd
        .as_ref()
        .map(|fd| ControlMessage::ScmRights(std::slice::from_ref(fd)));
    let sent = sendmsg::<()>(
        control.as_raw_fd(),
        &[IoSlice::new(packet)],
        rights.as_slice(),
        MsgFlags::MSG_NOSIGNAL,
        None,
    )?;
    drop(child);
    ensure!(sent == packet.len(), "short mesh-init request");
    let mut reply = vec![0; 256 * 1024];
    let len = recv(control.as_raw_fd(), &mut reply, MsgFlags::MSG_TRUNC)?;
    ensure!(len > 0 && len <= reply.len(), "invalid mesh-init reply");
    reply.truncate(len);
    Ok(reply)
}

fn result(reply: &[u8]) -> Result<Val<'_>> {
    let record = Flat::from_bytes(reply)?.root();
    ensure!(
        record.tag(3)?.context("missing RPC id")?.as_u64()? == 1,
        "wrong RPC id"
    );
    let result = record.tag(6)?.context("mesh-init failed")?;
    let data = result.get_bytes(b"data")?;
    if !result
        .get_bytes(b"success")?
        .context("missing status")?
        .as_bool()?
    {
        let reason = data.map(|d| d.get_bytes(b"reason")).transpose()?.flatten();
        match reason.map(|r| r.as_bytes()).transpose()? {
            Some(b"memory_pressure") => {
                return Err(
                    Refused("Memory pressure is too high. Close an app and try again.").into(),
                )
            }
            Some(b"instance_limit") => {
                return Err(
                    Refused("Application limit reached. Close an app and try again.").into(),
                )
            }
            _ => {
                let error = result.get_bytes(b"error")?.context("mesh-init denied")?;
                anyhow::bail!("mesh-init: {}", String::from_utf8_lossy(error.as_bytes()?));
            }
        }
    }
    Ok(result)
}

fn control(method: u64, name: Option<&str>) -> Result<Vec<u8>> {
    let mut b = Builder::new_vec();
    b.begin_tagged()?;
    for (tag, value) in [(1, 3), (2, method), (3, 1)] {
        b.u64(tag)?;
        b.u64(value)?;
    }
    if let Some(name) = name {
        b.u64(5)?;
        b.begin_tagged()?;
        b.u64(1)?;
        b.bytes(name.as_bytes())?;
        b.end()?;
    }
    b.end()?;
    exchange(Path::new(SOCKET), &b.finish_vec()?, None)
}

fn instance(row: Val<'_>) -> Option<Instance> {
    let text = |key: &[u8]| std::str::from_utf8(row.get_bytes(key).ok()??.as_bytes().ok()?).ok();
    let number = |key: &[u8]| row.get_bytes(key).ok()??.as_u64().ok();
    Instance::from_status(
        text(b"name")?,
        number(b"pid")?.try_into().ok()?,
        text(b"state")?,
        number(b"memory_bytes"),
    )
}

pub(crate) fn instances() -> Result<Vec<Instance>> {
    let reply = control(1, None)?;
    let rows = result(&reply)?
        .get_bytes(b"data")?
        .context("missing status")?;
    Ok((0..rows.len()?)
        .filter_map(|i| instance(rows.at(i).ok()?))
        .collect())
}

#[test]
fn rejects_invalid_private_ids_before_contacting_mesh_init() {
    for name in [
        "system",
        "private",
        ".hidden",
        "../app",
        "bad name",
        &"x".repeat(101),
    ] {
        let err = start_terminal(Path::new("/nonexistent/mesh-init"), name, Some(&[])).unwrap_err();
        assert!(
            err.to_string().contains("invalid compartment name"),
            "{err}"
        );
    }
}

#[test]
#[ignore = "requires the root mesh-init control socket"]
fn live_instance_snapshot() {
    let rows = instances().unwrap();
    for expected in rows {
        let reply = control(1, Some(expected.name())).unwrap();
        let row = result(&reply).unwrap().get_bytes(b"data").unwrap().unwrap();
        assert!(expected.same_run(&instance(row).unwrap()));
    }
}

pub(crate) fn apply(target: &Instance, action: Lifecycle) -> Result<()> {
    let name = Some(target.name());
    let reply = control(1, name)?;
    let live = result(&reply)?
        .get_bytes(b"data")?
        .and_then(instance)
        .context("instance ended")?;
    ensure!(target.same_run(&live), "instance changed");
    let method = match action {
        Lifecycle::Stop => 3,
        Lifecycle::Freeze => 4,
        Lifecycle::Resume => 5,
    };
    result(&control(method, name)?)?;
    Ok(())
}

pub(super) fn isolated(name: &str, frame: Option<&[u8]>) -> Result<()> {
    // An isolated launch must always use the root supervisor.
    request(Path::new(SOCKET), name, frame)
}

pub(crate) fn start_documents() -> Result<UnixStream> {
    mesh_bus::handoff::data_uid().context("shared data account disabled")?;
    match super::super::config::Config::load()?.portal.documents {
        super::super::config::PortalIdentity::User => {
            start_terminal(Path::new(SOCKET), "user-portal", None)
        }
        super::super::config::PortalIdentity::System => {
            // Same activation path as the user template, run directly with
            // the desktop's authority. The socket pairs with the portal stdin.
            let (client, child) = UnixStream::pair()?;
            let stdin = child
                .as_fd()
                .try_clone_to_owned()
                .map(Stdio::from)
                .context("duplicate portal stdin")?;
            let runner = super::resolve("wayland-run").context("missing wayland-run")?;
            let portal = super::resolve("user-portal").context("missing user-portal")?;
            Command::new(runner)
                .arg("--bus")
                .arg(portal)
                .stdin(stdin)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("start user-portal")?;
            drop(child);
            Ok(client)
        }
        super::super::config::PortalIdentity::App => {
            anyhow::bail!("documents portal cannot run per app")
        }
    }
}

/// The configured identity runs the shared-account chooser. Per-app choosers
/// inside a numeric compartment are always per-app; only mesh-init's
/// committed, root-owned mapping may select a launch profile. Its parent is
/// searchable but deliberately not listable by the bar.
pub(crate) fn start_chooser(uid: u32, program: &str) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    if Some(uid) == mesh_bus::handoff::data_uid() {
        match super::super::config::Config::load()?.portal.chooser {
            super::super::config::PortalIdentity::App => {
                anyhow::bail!("shared chooser cannot run per app; set portal.chooser")
            }
            super::super::config::PortalIdentity::User => {
                // Fixed mesh-init template `user-<backend>`, e.g. user-gpui.
                let short = program
                    .strip_prefix("xdg-desktop-portal-")
                    .or_else(|| program.strip_prefix("mesh-portal-"))
                    .unwrap_or(program);
                return isolated(&format!("user-{short}"), Some(&[]));
            }
            super::super::config::PortalIdentity::System => {
                // Run directly with the desktop's authority; the chooser
                // registers on the desktop UID's private bus itself.
                let (client, child) = UnixStream::pair()?;
                let stdin = child
                    .as_fd()
                    .try_clone_to_owned()
                    .map(Stdio::from)
                    .context("duplicate chooser stdin")?;
                let runner = super::resolve("wayland-run").context("missing wayland-run")?;
                let binary = super::resolve(program)
                    .with_context(|| format!("missing portal executable {program}"))?;
                Command::new(runner)
                    .args(["--bus", "--activation"])
                    .arg(binary)
                    .stdin(stdin)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .context("start chooser")?;
                drop(child);
                return confirm(client, &[]);
            }
        }
    }
    ensure!((10000..=19999).contains(&uid), "expected compartment UID");
    let base = Path::new("/var/lib/mesh-compartments");
    let trusted = |path: &Path| {
        path.symlink_metadata()
            .is_ok_and(|m| m.is_dir() && m.uid() == 0 && m.mode() & 0o022 == 0)
    };
    ensure!(
        base.ancestors().all(trusted),
        "unsafe compartment directory"
    );
    let active = instances()?;
    let name = active
        .iter()
        .filter_map(|i| i.label().rsplit_once('@').map(|p| p.0))
        .find(|name| trusted(&base.join(format!("{uid}-{name}"))))
        .context("no active compartment for chooser")?;
    let executable = |name| {
        super::resolve(name)
            .and_then(|p| p.into_os_string().into_string().ok())
            .context("missing portal executable")
    };
    let argv = [
        executable("wayland-run")?,
        "--bus".into(),
        "--activation".into(),
        "--".into(),
        executable(program)?,
    ];
    confirm(start_terminal(Path::new(SOCKET), name, Some(&argv))?, &[])
}

pub(super) fn compartment(app: &super::Desktop, target: Option<&Target>, name: &str) -> Result<()> {
    let cmd = app.local_command(&read_entry(&app.path)?, target)?;
    let runner = super::resolve("wayland-run").context("missing wayland-run")?;
    let mut argv = vec![
        runner
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid runner path"))?,
        "--bus".into(),
        "--activation".into(),
    ];
    if let Some(cwd) = cmd.get_current_dir() {
        argv.push("--cwd".into());
        argv.push(cwd.to_str().context("invalid desktop Path")?.into());
    }
    argv.push("--".into());
    for arg in std::iter::once(cmd.get_program()).chain(cmd.get_args()) {
        argv.push(arg.to_str().context("invalid desktop argument")?.into());
    }
    let socket = start_terminal(Path::new(SOCKET), name, Some(&argv))?;
    confirm(socket, &[])
}

fn request(path: &Path, name: &str, frame: Option<&[u8]>) -> Result<()> {
    let socket = start_terminal(path, name, None)?;
    let Some(frame) = frame else { return Ok(()) };
    confirm(socket, frame)
}

fn confirm(mut socket: UnixStream, frame: &[u8]) -> Result<()> {
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    socket.write_all(frame)?;
    socket.shutdown(Shutdown::Write)?;
    // Cold start can register a private bus and Wayland listener (5s each).
    socket.set_read_timeout(Some(Duration::from_secs(12)))?;
    let mut reply = Vec::new();
    socket.take(7).read_to_end(&mut reply)?;
    ensure!(reply == SUCCESS, "desktop activation failed");
    Ok(())
}

fn encode(id: &str, target: Option<&str>) -> Result<Vec<u8>> {
    ensure!(
        !id.is_empty() && id.len() <= 255 && !id.contains(['/', '\0']),
        "invalid desktop ID"
    );
    let mut e = fval::wire::Encoder::to_vec();
    e.begin_tagged()?;
    for v in [1, 1, 2, 1, 3, 1, 5] {
        e.u64(v)?;
    }
    e.begin_tagged()?;
    e.u64(1)?;
    e.bytes(id.as_bytes())?;
    if let Some(t) = target {
        lock_common::bar::open_frame(t)?;
        e.u64(2)?;
        e.bytes(t.as_bytes())?;
    }
    e.end()?;
    e.end()?;
    Ok(e.finish_vec())
}

pub(super) fn launch(path: &Path, id: &str, target: Option<&Target>) -> Result<()> {
    let frame = encode(id, target.map(|t| t.uri.as_str()))?;
    request(path, "desktop-launch", Some(&frame))
}

/// Session and compositor shortcuts use the same admission protocol as the bar.
pub fn launch_desktop(id: &str) -> Result<()> {
    let config = super::super::Config::load()?;
    let app = cache::load(None, &config.app_dirs)?
        .into_iter()
        .find(|app| app.id == id)
        .context("unknown desktop app")?;
    let identity = config.launch.identity(id, &app.route);
    app.launch_with(None, identity).map(|_| ())
}

pub fn run() -> Result<()> {
    let uid = unsafe { libc::geteuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::getuid() },
        "desktop UID required"
    );
    let mut socket = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    ensure!(ipc::peer_uid(&socket)? == uid, "wrong desktop user");
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut frame = Vec::new();
    (&socket).take(65537).read_to_end(&mut frame)?;
    ensure!(frame.len() <= 65536, "oversized launch request");
    let req = wire::decode_request_with(
        &frame,
        "desktop",
        &["desktop"],
        |m| (m == 1).then_some("launch"),
        |_, v| {
            wire::map_tagged_env(v, |t| match t {
                1 => Some("id"),
                2 => Some("target"),
                _ => None,
            })
        },
    )?;
    let id = req
        .params
        .get("id")
        .and_then(JsonValue::as_str)
        .context("missing ID")?;
    let raw = req.params.get("target").and_then(JsonValue::as_str);
    ensure!(encode(id, raw)? == frame, "invalid launch request");
    ensure!(
        route(id, Path::new("/home"), uid) == Some(Route::Local),
        "managed ID"
    );
    let target = raw.map(|s| Target::for_app(s.into(), id)).transpose()?;
    let app = cache::snapshot(target.as_ref())?
        .into_iter()
        .find(|app| app.id == id && app.route == Route::Local)
        .context("unknown desktop app")?;
    let mut cmd = app.local_command(&read_entry(&app.path)?, target.as_ref())?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // The duplicate closes on successful exec. An exec failure appends a byte.
    socket.write_all(&SUCCESS)?;
    let err = cmd.exec();
    let _ = socket.write_all(&[1]);
    Err(err.into())
}
