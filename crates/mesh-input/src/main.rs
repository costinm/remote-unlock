use anyhow::{ensure, Context, Result};
use evdev::{uinput::VirtualDevice, AttributeSet, Device, InputEvent, KeyCode, RelativeAxisCode};
use std::{
    collections::BTreeSet,
    fs, io,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::MetadataExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const KEY: u16 = 1;
const REL: u16 = 2;
const HEARTBEAT: Duration = Duration::from_millis(500);
const PREFIX: Duration = Duration::from_secs(2);
const USAGE: &str = "mesh-input receive /private/receiver.sock
mesh-input route [--local-unlock] /dev/input/by-id/DEVICE /private/local.sock [/private/target1.sock ...]";

type Event = (u16, u16, i32);

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let command = args.next().context(USAGE)?;
    if command == "--help" || command == "-h" {
        println!("{USAGE}");
        return Ok(());
    }
    let uid = unsafe { libc::getuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::geteuid() },
        "use a non-root account with explicit device permissions"
    );
    if command == "receive" {
        let path = PathBuf::from(args.next().context(USAGE)?);
        ensure!(args.next().is_none(), "{USAGE}");
        return receive(&path, uid);
    }
    ensure!(command == "route", "{USAGE}");
    let mut device = args.next().context(USAGE)?;
    let unlock = device == "--local-unlock";
    if unlock {
        device = args.next().context(USAGE)?;
    }
    let paths: Vec<PathBuf> = args.map(PathBuf::from).collect();
    ensure!((1..=10).contains(&paths.len()), "{USAGE}");
    for path in &paths {
        private_parent(path, uid)?;
    }
    route(Path::new(&device), &paths, unlock)
}

fn private_parent(path: &Path, uid: u32) -> Result<()> {
    ensure!(
        path.is_absolute() && path.file_name().is_some(),
        "use an absolute socket path"
    );
    let parent = path.parent().context("missing socket parent")?;
    let m = fs::symlink_metadata(parent)?;
    ensure!(
        m.is_dir() && m.uid() == uid && m.mode() & 0o7777 == 0o700,
        "socket parent must be owned by your UID and mode 0700: {}",
        parent.display()
    );
    Ok(())
}

fn supported((kind, code, value): Event) -> bool {
    match kind {
        // Keyboard and mouse buttons only. Drop system power/sleep/wakeup.
        KEY => {
            matches!(code, 1..=255 | 272..=279)
                && !matches!(code, 116 | 142 | 143)
                && (0..=2).contains(&value)
        }
        REL => matches!(code, 0 | 1 | 6 | 8 | 11 | 12) && (-32768..=32767).contains(&value),
        _ => false,
    }
}

fn encode((kind, code, value): Event) -> [u8; 8] {
    let mut out = [0; 8];
    out[..2].copy_from_slice(&kind.to_be_bytes());
    out[2..4].copy_from_slice(&code.to_be_bytes());
    out[4..].copy_from_slice(&value.to_be_bytes());
    out
}

fn decode(bytes: [u8; 8]) -> Event {
    (
        u16::from_be_bytes([bytes[0], bytes[1]]),
        u16::from_be_bytes([bytes[2], bytes[3]]),
        i32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
    )
}

fn create_devices() -> Result<(VirtualDevice, VirtualDevice)> {
    let mut keys = AttributeSet::<KeyCode>::new();
    let mut buttons = AttributeSet::<KeyCode>::new();
    for code in (1..=255).filter(|code| supported((KEY, *code, 1))) {
        keys.insert(KeyCode::new(code));
    }
    for code in 272..=279 {
        buttons.insert(KeyCode::new(code));
    }
    let mut axes = AttributeSet::<RelativeAxisCode>::new();
    for code in [0, 1, 6, 8, 11, 12] {
        axes.insert(RelativeAxisCode(code));
    }
    let keyboard = VirtualDevice::builder()?
        .name("mesh-input keyboard")
        .with_keys(&keys)?
        .build()?;
    let pointer = VirtualDevice::builder()?
        .name("mesh-input pointer")
        .with_keys(&buttons)?
        .with_relative_axes(&axes)?
        .build()?;
    Ok((keyboard, pointer))
}

type Devices = (VirtualDevice, VirtualDevice);

fn inject(devices: &mut Devices, (kind, code, value): Event) -> io::Result<()> {
    let device = if kind == REL || code >= 272 {
        &mut devices.1
    } else {
        &mut devices.0
    };
    device.emit(&[InputEvent::new(kind, code, value)])
}

fn consume(peer: &mut UnixStream, devices: &mut Devices, down: &mut BTreeSet<u16>) -> Result<()> {
    peer.set_read_timeout(Some(Duration::from_secs(3)))?;
    loop {
        let mut bytes = [0; 8];
        peer.read_exact(&mut bytes)?;
        let event = decode(bytes);
        if event == (0, 0, 0) {
            continue;
        }
        ensure!(supported(event), "unsupported event");
        let (kind, code, value) = event;
        if kind == KEY && !key_state(down, code, value) {
            continue;
        }
        inject(devices, event)?;
    }
}

fn key_state(down: &mut BTreeSet<u16>, code: u16, value: i32) -> bool {
    match value {
        0 => down.remove(&code),
        1 => down.insert(code),
        2 => down.contains(&code),
        _ => false,
    }
}

fn receive(path: &Path, uid: u32) -> Result<()> {
    private_parent(path, uid)?;
    let mut devices = create_devices().context("create virtual devices via /dev/uinput")?;
    let listener = UnixListener::bind(path)
        .context("bind input receiver (existing entries are not replaced)")?;
    println!("INPUT INJECTION ENABLED: {}", path.display());
    for peer in listener.incoming() {
        let mut peer = peer?;
        if lock_common::ipc::peer_uid(&peer).ok() != Some(uid) {
            continue;
        }
        let mut down = BTreeSet::new();
        if let Err(error) = consume(&mut peer, &mut devices, &mut down) {
            eprintln!("input stream ended: {error}");
        }
        for code in down {
            inject(&mut devices, (KEY, code, 0)).context("release held input; receiver exiting")?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Chord {
    ctrl: BTreeSet<u16>,
    consumed: BTreeSet<u16>,
    deadline: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Forward,
    Ignore,
    Target(usize),
    Unlock,
}

impl Chord {
    fn event(&mut self, (kind, code, value): Event, now: Instant) -> Action {
        if kind != KEY {
            return Action::Forward;
        }
        let code_is_ctrl = matches!(code, 29 | 97);
        if code_is_ctrl {
            key_state(&mut self.ctrl, code, value);
        }
        if self.consumed.contains(&code) {
            if value == 0 {
                self.consumed.remove(&code);
            }
            return Action::Ignore;
        }
        if code == 22 && value == 1 && !self.ctrl.is_empty() {
            self.consumed.insert(code);
            self.deadline = Some(now + PREFIX);
            return Action::Ignore;
        }
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.deadline = None;
        }
        if self.deadline.is_none() || code_is_ctrl || code >= 272 || value != 1 {
            return Action::Forward;
        }
        self.deadline = None;
        self.consumed.insert(code);
        if !self.ctrl.is_empty() {
            return Action::Ignore;
        }
        match code {
            11 => Action::Target(0),
            2..=10 => Action::Target((code - 1).into()),
            22 => Action::Unlock,
            _ => Action::Ignore,
        }
    }
}

fn connect(path: &Path) -> io::Result<UnixStream> {
    let peer = UnixStream::connect(path)?;
    peer.set_write_timeout(Some(Duration::from_millis(100)))?;
    Ok(peer)
}

fn route(path: &Path, targets: &[PathBuf], unlock: bool) -> Result<()> {
    let real = path.canonicalize()?;
    ensure!(
        real.parent() == Some(Path::new("/dev/input"))
            && real
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix("event"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())),
        "select an explicit /dev/input/event device"
    );
    let mut source = Device::open(real)?;
    ensure!(
        source.physical_path().is_some() && !source.name().unwrap_or("").starts_with("mesh-input "),
        "select a physical input device, not virtual output"
    );
    source.set_nonblocking(true)?;
    let mut socket =
        connect(&targets[0]).context("local receiver must be available before grabbing")?;
    source
        .grab()
        .context("grab input device (stop keyd on the source first)")?;
    let mut current = 0;
    let mut chord = Chord::default();
    let mut down = BTreeSet::new();
    let mut last_ping = Instant::now();
    loop {
        let events = match source.fetch_events() {
            Ok(events) => events.collect::<Vec<_>>(),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Vec::new(),
            Err(error) => return Err(error).context("read source input"),
        };
        let mut failure = false;
        for event in events {
            let event = (event.event_type().0, event.code(), event.value());
            if !supported(event) {
                continue;
            }
            match chord.event(event, Instant::now()) {
                Action::Ignore => {}
                Action::Target(target) if target != current && target < targets.len() => {
                    if let Ok(next) = connect(&targets[target]) {
                        socket = next;
                        current = target;
                        down.clear();
                        eprintln!("input route: {current}");
                    }
                }
                Action::Unlock if unlock && current == 0 => {
                    if let Err(error) = lock_common::request_unlock() {
                        eprintln!("local unlock failed: {error}");
                    }
                }
                Action::Forward => {
                    if event.0 != KEY || key_state(&mut down, event.1, event.2) {
                        if socket.write_all(&encode(event)).is_err() {
                            failure = true;
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        if last_ping.elapsed() >= HEARTBEAT {
            failure |= socket.write_all(&encode((0, 0, 0))).is_err();
            last_ping = Instant::now();
        }
        if failure {
            drop(socket);
            // If the local receiver is also down, exiting releases the
            // physical grab and returns input directly to the kernel.
            socket = connect(&targets[0])
                .context("lost input route and local receiver; releasing physical device")?;
            current = 0;
            down.clear();
            chord.deadline = None;
            eprintln!("input route lost; returned to local");
        }
        let wait_ms = HEARTBEAT
            .saturating_sub(last_ping.elapsed())
            .as_millis()
            .min(libc::c_int::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd: source.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut pfd, 1, wait_ms) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error).context("poll source input");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_prefix_and_selector_are_consumed() {
        let mut chord = Chord::default();
        let now = Instant::now();
        for (code, value, action) in [
            (29, 1, Action::Forward),
            (22, 1, Action::Ignore),
            (22, 2, Action::Ignore),
            (22, 0, Action::Ignore),
            (29, 0, Action::Forward),
            (4, 1, Action::Target(3)),
            (4, 0, Action::Ignore),
            (4, 1, Action::Forward),
        ] {
            assert_eq!(chord.event((KEY, code, value), now), action);
        }
    }

    #[test]
    fn delay_cancels_prefix_and_unmatched_releases_are_ignored() {
        let mut chord = Chord::default();
        let now = Instant::now();
        chord.event((KEY, 29, 1), now);
        chord.event((KEY, 22, 1), now);
        chord.event((KEY, 29, 0), now);
        assert_eq!(chord.event((KEY, 4, 1), now + PREFIX), Action::Forward);
        let mut down = BTreeSet::new();
        assert!(!key_state(&mut down, 4, 0));
        assert!(key_state(&mut down, 4, 1));
        assert!(!key_state(&mut down, 4, 1));
        assert!(key_state(&mut down, 4, 0));
    }

    #[test]
    fn portable_wire_records_and_supported_events() {
        for event in [(KEY, 22, 0), (REL, 1, -255), (0, 0, 0)] {
            assert_eq!(decode(encode(event)), event);
        }
        assert!(!supported((KEY, 116, 1)));
        assert!(!supported((KEY, 22, -1)));
        assert!(supported((KEY, 272, 1)));
        assert!(!supported((REL, 1, i32::MAX)));
    }
}
