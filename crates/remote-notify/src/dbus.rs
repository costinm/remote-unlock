//! Pure-Rust, zero-dependency Freedesktop D-Bus (`org.freedesktop.Notifications`)
//! wire-protocol server and client over the session bus.

use crate::{Action, IncomingNotification, Urgency};
use anyhow::{bail, ensure, Context, Result};
use lock_common::runtime;
use std::{
    env, fs,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;
const MSG_SIGNAL: u8 = 4;
const FLAG_NO_REPLY_EXPECTED: u8 = 0x01;

const NOTIF_SERVICE: &str = "org.freedesktop.Notifications";
const NOTIF_PATH: &str = "/org/freedesktop/Notifications";
const NOTIF_IFACE: &str = "org.freedesktop.Notifications";

const INTROSPECT_XML: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.DBus.Peer">
    <method name="Ping"/>
    <method name="GetMachineId">
      <arg type="s" name="machine_uuid" direction="out"/>
    </method>
  </interface>
  <interface name="org.freedesktop.DBus.Introspectable">
    <method name="Introspect">
      <arg type="s" name="xml_data" direction="out"/>
    </method>
  </interface>
  <interface name="org.freedesktop.Notifications">
    <method name="GetCapabilities">
      <arg type="as" name="capabilities" direction="out"/>
    </method>
    <method name="Notify">
      <arg type="s" name="app_name" direction="in"/>
      <arg type="u" name="replaces_id" direction="in"/>
      <arg type="s" name="app_icon" direction="in"/>
      <arg type="s" name="summary" direction="in"/>
      <arg type="s" name="body" direction="in"/>
      <arg type="as" name="actions" direction="in"/>
      <arg type="a{sv}" name="hints" direction="in"/>
      <arg type="i" name="expire_timeout" direction="in"/>
      <arg type="u" name="id" direction="out"/>
    </method>
    <method name="CloseNotification">
      <arg type="u" name="id" direction="in"/>
    </method>
    <method name="GetServerInformation">
      <arg type="s" name="name" direction="out"/>
      <arg type="s" name="vendor" direction="out"/>
      <arg type="s" name="version" direction="out"/>
      <arg type="s" name="spec_version" direction="out"/>
    </method>
    <signal name="NotificationClosed">
      <arg type="u" name="id"/>
      <arg type="u" name="reason"/>
    </signal>
    <signal name="ActionInvoked">
      <arg type="u" name="id"/>
      <arg type="s" name="action_key"/>
    </signal>
  </interface>
</node>
"#;

/// Inbound events from the session D-Bus thread to the daemon coordinator.
pub enum DbusInbound {
    Notify {
        notif: IncomingNotification,
        reply: mpsc::SyncSender<u32>,
    },
    Close(u32),
    Disconnected(String),
}

/// Outbound signals/commands sent from the daemon coordinator to D-Bus.
pub enum DbusOutbound {
    NotificationClosed { id: u32, reason: u32 },
    ActionInvoked { id: u32, action_key: String },
    Shutdown,
}

/// Handle to the running D-Bus server thread.
pub struct DbusHandle {
    tx: mpsc::Sender<DbusOutbound>,
    join: Option<JoinHandle<()>>,
}

impl DbusHandle {
    pub fn emit_closed(&self, id: u32, reason: u32) {
        let _ = self.tx.send(DbusOutbound::NotificationClosed { id, reason });
    }

    pub fn emit_action(&self, id: u32, action_key: String) {
        let _ = self.tx.send(DbusOutbound::ActionInvoked { id, action_key });
    }

    pub fn shutdown(&mut self) {
        let _ = self.tx.send(DbusOutbound::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for DbusHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BusAddress {
    UnixPath(PathBuf),
    UnixAbstract(Vec<u8>),
}

/// Parses `DBUS_SESSION_BUS_ADDRESS` entries (`unix:path=...`, `unix:abstract=...`,
/// `unix:runtime=yes`) in order.
pub fn parse_bus_addresses(raw: &str, runtime_dir: Option<&PathBuf>) -> Vec<BusAddress> {
    let mut out = Vec::new();
    for entry in raw.split(';') {
        let entry = entry.trim();
        let Some(params) = entry.strip_prefix("unix:") else {
            continue;
        };
        let mut path = None;
        let mut abstract_name = None;
        let mut runtime_yes = false;
        for kv in params.split(',') {
            if let Some((k, v)) = kv.split_once('=') {
                match k.trim() {
                    "path" => path = Some(PathBuf::from(percent_decode_str(v))),
                    "abstract" => abstract_name = Some(percent_decode_bytes(v)),
                    "runtime" if v.trim() == "yes" => runtime_yes = true,
                    _ => {}
                }
            }
        }
        if let Some(p) = path {
            out.push(BusAddress::UnixPath(p));
        } else if let Some(a) = abstract_name {
            out.push(BusAddress::UnixAbstract(a));
        } else if runtime_yes {
            if let Some(rt) = runtime_dir {
                out.push(BusAddress::UnixPath(rt.join("bus")));
            }
        }
    }
    out
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let raw = input.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let (Some(hi), Some(lo)) = (hex_val(raw[i + 1]), hex_val(raw[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

fn percent_decode_str(input: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(input)).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Encodes decimal UID string as ASCII-hex for SASL EXTERNAL.
pub fn sasl_uid_hex(uid: u32) -> String {
    let dec = uid.to_string();
    let mut hex = String::with_capacity(dec.len() * 2);
    for b in dec.as_bytes() {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

fn connect_address(addr: &BusAddress) -> Result<UnixStream> {
    match addr {
        BusAddress::UnixPath(p) => UnixStream::connect(p)
            .with_context(|| format!("connect D-Bus unix socket {}", p.display())),
        BusAddress::UnixAbstract(name) => {
            let fd = unsafe {
                libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
            };
            if fd < 0 {
                return Err(io::Error::last_os_error().into());
            }
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut sun: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            ensure!(
                !name.is_empty() && 1 + name.len() <= sun.sun_path.len(),
                "abstract socket name length invalid"
            );
            sun.sun_family = libc::AF_UNIX as _;
            sun.sun_path[0] = 0;
            for (dst, &src) in sun.sun_path[1..].iter_mut().zip(name.iter()) {
                *dst = src as _;
            }
            let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + 1 + name.len()) as _;
            if unsafe {
                libc::connect(
                    owned.as_raw_fd(),
                    (&sun as *const libc::sockaddr_un).cast(),
                    len,
                )
            } != 0
            {
                return Err(io::Error::last_os_error()).context("connect abstract D-Bus socket");
            }
            Ok(UnixStream::from(owned))
        }
    }
}

/// Connects to the session bus and completes SASL EXTERNAL authentication.
pub fn connect_session_bus() -> Result<UnixStream> {
    let rt = runtime::path().ok();
    let candidates = match env::var("DBUS_SESSION_BUS_ADDRESS") {
        Ok(val) if !val.trim().is_empty() => parse_bus_addresses(&val, rt.as_ref()),
        _ => match &rt {
            Some(dir) => vec![BusAddress::UnixPath(dir.join("bus"))],
            None => bail!("neither DBUS_SESSION_BUS_ADDRESS nor XDG_RUNTIME_DIR is set"),
        },
    };
    ensure!(!candidates.is_empty(), "no supported unix D-Bus address");

    let mut last_err = None;
    for addr in candidates {
        match connect_address(&addr).and_then(sasl_authenticate) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to connect session D-Bus")))
}

fn sasl_authenticate(mut stream: UnixStream) -> Result<UnixStream> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let uid = unsafe { libc::geteuid() };
    let hex_uid = sasl_uid_hex(uid);

    // D-Bus SASL starts with a single NUL byte followed by AUTH EXTERNAL <hex-uid>\r\n.
    stream.write_all(format!("\0AUTH EXTERNAL {hex_uid}\r\n").as_bytes())?;
    stream.flush()?;
    let line = read_crlf_line(&mut stream)?;
    if line.starts_with("REJECTED") {
        stream.write_all(b"AUTH EXTERNAL\r\n")?;
        stream.flush()?;
        let challenge = read_crlf_line(&mut stream)?;
        ensure!(
            challenge.starts_with("DATA"),
            "unexpected SASL challenge: {challenge}"
        );
        stream.write_all(b"DATA\r\n")?;
        stream.flush()?;
        let ok = read_crlf_line(&mut stream)?;
        ensure!(ok.starts_with("OK "), "SASL EXTERNAL rejected: {ok}");
    } else {
        ensure!(line.starts_with("OK "), "SASL EXTERNAL failed: {line}");
    }
    stream.write_all(b"BEGIN\r\n")?;
    stream.flush()?;
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    Ok(stream)
}

fn read_crlf_line(stream: &mut UnixStream) -> Result<String> {
    let mut buf = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    loop {
        stream.read_exact(&mut byte)?;
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n") {
            let len = buf.len() - 2;
            return Ok(String::from_utf8_lossy(&buf[..len]).into_owned());
        }
        ensure!(buf.len() < 4096, "SASL line too long");
    }
}

/// Decoded D-Bus message.
#[derive(Clone, Debug)]
pub struct Message {
    pub little_endian: bool,
    pub msg_type: u8,
    pub flags: u8,
    pub serial: u32,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub reply_serial: Option<u32>,
    pub destination: Option<String>,
    pub sender: Option<String>,
    pub signature: String,
    pub body: Vec<u8>,
}

/// Incremental nonblocking D-Bus stream decoder.
#[derive(Default)]
struct StreamDecoder {
    buf: Vec<u8>,
}

impl StreamDecoder {
    fn feed(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    fn next_message(&mut self) -> Result<Option<Message>> {
        if self.buf.len() < 16 {
            return Ok(None);
        }
        let little_endian = match self.buf[0] {
            b'l' => true,
            b'B' => false,
            other => bail!("invalid D-Bus endian byte: {other}"),
        };
        let msg_type = self.buf[1];
        let flags = self.buf[2];
        let version = self.buf[3];
        ensure!(version == 1, "unsupported D-Bus version {version}");
        let body_len = read_u32_raw(&self.buf[4..8], little_endian) as usize;
        let serial = read_u32_raw(&self.buf[8..12], little_endian);
        let fields_len = read_u32_raw(&self.buf[12..16], little_endian) as usize;

        let header_unpadded = 16usize
            .checked_add(fields_len)
            .context("header overflow")?;
        let header_padded = align_up(header_unpadded, 8);
        let total_len = header_padded
            .checked_add(body_len)
            .context("message overflow")?;
        ensure!(
            total_len <= MAX_MESSAGE_BYTES,
            "D-Bus message too large: {total_len}"
        );
        if self.buf.len() < total_len {
            return Ok(None);
        }

        let raw: Vec<u8> = self.buf.drain(..total_len).collect();
        let mut msg = Message {
            little_endian,
            msg_type,
            flags,
            serial,
            path: None,
            interface: None,
            member: None,
            error_name: None,
            reply_serial: None,
            destination: None,
            sender: None,
            signature: String::new(),
            body: raw[header_padded..].to_vec(),
        };

        let mut cur = Cursor::new(&raw[16..16 + fields_len], little_endian);
        while cur.remaining() > 0 {
            cur.align(8)?;
            if cur.remaining() == 0 {
                break;
            }
            let code = cur.read_u8()?;
            let sig = cur.read_signature()?;
            match (code, sig.as_str()) {
                (1, "o") => msg.path = Some(cur.read_string()?),
                (2, "s") => msg.interface = Some(cur.read_string()?),
                (3, "s") => msg.member = Some(cur.read_string()?),
                (4, "s") => msg.error_name = Some(cur.read_string()?),
                (5, "u") => msg.reply_serial = Some(cur.read_u32()?),
                (6, "s") => msg.destination = Some(cur.read_string()?),
                (7, "s") => msg.sender = Some(cur.read_string()?),
                (8, "g") => msg.signature = cur.read_signature()?,
                (_, other_sig) => cur.skip_value(other_sig)?,
            }
        }
        Ok(Some(msg))
    }
}

fn read_u32_raw(bytes: &[u8], le: bool) -> u32 {
    let arr = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if le {
        u32::from_le_bytes(arr)
    } else {
        u32::from_be_bytes(arr)
    }
}

fn align_up(pos: usize, align: usize) -> usize {
    if align <= 1 {
        return pos;
    }
    (pos + (align - 1)) & !(align - 1)
}

/// D-Bus binary reader respecting natural alignment.
struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
    le: bool,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8], le: bool) -> Self {
        Self { buf, pos: 0, le }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn align(&mut self, align: usize) -> Result<()> {
        let next = align_up(self.pos, align);
        ensure!(next <= self.buf.len(), "D-Bus alignment past EOF");
        self.pos = next;
        Ok(())
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).context("D-Bus length overflow")?;
        ensure!(end <= self.buf.len(), "D-Bus unexpected EOF");
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16> {
        self.align(2)?;
        let b = self.take(2)?;
        Ok(if self.le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    }

    fn read_u32(&mut self) -> Result<u32> {
        self.align(4)?;
        let b = self.take(4)?;
        Ok(read_u32_raw(b, self.le))
    }

    fn read_i32(&mut self) -> Result<i32> {
        Ok(self.read_u32()? as i32)
    }

    fn read_u64(&mut self) -> Result<u64> {
        self.align(8)?;
        let b = self.take(8)?;
        let arr = [b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]];
        Ok(if self.le {
            u64::from_le_bytes(arr)
        } else {
            u64::from_be_bytes(arr)
        })
    }

    fn read_bool(&mut self) -> Result<bool> {
        Ok(self.read_u32()? != 0)
    }

    fn read_string(&mut self) -> Result<String> {
        let len = self.read_u32()? as usize;
        let bytes = self.take(len)?;
        let nul = self.read_u8()?;
        ensure!(nul == 0, "D-Bus string missing NUL");
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    fn read_signature(&mut self) -> Result<String> {
        let len = self.read_u8()? as usize;
        let bytes = self.take(len)?;
        let nul = self.read_u8()?;
        ensure!(nul == 0, "D-Bus signature missing NUL");
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    fn read_string_array(&mut self) -> Result<Vec<String>> {
        let byte_len = self.read_u32()? as usize;
        // Arrays always align to element alignment (4 for strings) even if empty.
        self.align(4)?;
        let end = self.pos.checked_add(byte_len).context("array overflow")?;
        ensure!(end <= self.buf.len(), "string array past EOF");
        let mut items = Vec::new();
        while self.pos < end {
            items.push(self.read_string()?);
        }
        ensure!(self.pos == end, "string array overran byte_len");
        Ok(items)
    }

    fn skip_value(&mut self, sig: &str) -> Result<()> {
        let (item, rest) = split_one_type(sig)?;
        ensure!(rest.is_empty(), "expected single complete type, got {sig}");
        self.skip_item(item)
    }

    fn skip_item(&mut self, item: &str) -> Result<()> {
        let first = item.as_bytes().first().copied().context("empty type")?;
        match first {
            b'y' => {
                self.read_u8()?;
            }
            b'n' | b'q' => {
                self.read_u16()?;
            }
            b'b' | b'i' | b'u' | b'h' => {
                self.read_u32()?;
            }
            b'x' | b't' | b'd' => {
                self.read_u64()?;
            }
            b's' | b'o' => {
                let len = self.read_u32()? as usize;
                self.take(len + 1)?;
            }
            b'g' => {
                let len = self.read_u8()? as usize;
                self.take(len + 1)?;
            }
            b'v' => {
                let inner_sig = self.read_signature()?;
                self.skip_value(&inner_sig)?;
            }
            b'a' => {
                let elem = &item[1..];
                let byte_len = self.read_u32()? as usize;
                self.align(type_align(elem)?)?;
                let end = self.pos.checked_add(byte_len).context("array overflow")?;
                ensure!(end <= self.buf.len(), "array past EOF");
                if byte_len > 0 {
                    while self.pos < end {
                        self.skip_item(elem)?;
                    }
                    ensure!(self.pos == end, "array element overran byte_len");
                }
            }
            b'(' => {
                self.align(8)?;
                let mut inner = &item[1..item.len() - 1];
                while !inner.is_empty() {
                    let (field, rest) = split_one_type(inner)?;
                    self.skip_item(field)?;
                    inner = rest;
                }
            }
            b'{' => {
                self.align(8)?;
                let mut inner = &item[1..item.len() - 1];
                while !inner.is_empty() {
                    let (field, rest) = split_one_type(inner)?;
                    self.skip_item(field)?;
                    inner = rest;
                }
            }
            other => bail!("unsupported D-Bus type '{}'", other as char),
        }
        Ok(())
    }
}

fn type_align(item: &str) -> Result<usize> {
    match item.as_bytes().first().copied().context("empty type")? {
        b'y' | b'g' | b'v' => Ok(1),
        b'n' | b'q' => Ok(2),
        b'b' | b'i' | b'u' | b's' | b'o' | b'h' | b'a' => Ok(4),
        b'x' | b't' | b'd' | b'(' | b'{' => Ok(8),
        other => bail!("unsupported D-Bus type '{}'", other as char),
    }
}

fn split_one_type(sig: &str) -> Result<(&str, &str)> {
    let bytes = sig.as_bytes();
    ensure!(!bytes.is_empty(), "empty signature");
    match bytes[0] {
        b'a' => {
            let (elem, rest) = split_one_type(&sig[1..])?;
            let end = 1 + elem.len();
            Ok((&sig[..end], rest))
        }
        b'(' | b'{' => {
            let (open, close) = if bytes[0] == b'(' {
                (b'(', b')')
            } else {
                (b'{', b'}')
            };
            let mut depth = 0usize;
            for (idx, &b) in bytes.iter().enumerate() {
                if b == open {
                    depth += 1;
                } else if b == close {
                    depth -= 1;
                    if depth == 0 {
                        return Ok((&sig[..=idx], &sig[idx + 1..]));
                    }
                }
            }
            bail!("unclosed container in signature: {sig}");
        }
        b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g'
        | b'h' | b'v' => Ok((&sig[..1], &sig[1..])),
        other => bail!("unknown D-Bus signature char '{}'", other as char),
    }
}

/// D-Bus little-endian writer.
struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn align(&mut self, align: usize) {
        let target = align_up(self.buf.len(), align);
        if target > self.buf.len() {
            self.buf.resize(target, 0);
        }
    }

    fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn write_u32(&mut self, v: u32) {
        self.align(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn write_i32(&mut self, v: i32) {
        self.write_u32(v as u32);
    }

    fn write_bool(&mut self, v: bool) {
        self.write_u32(u32::from(v));
    }

    fn write_string(&mut self, s: &str) {
        self.write_u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }

    fn write_signature(&mut self, s: &str) {
        self.write_u8(s.len() as u8);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }

    fn write_string_array(&mut self, items: &[&str]) {
        self.align(4);
        let len_pos = self.buf.len();
        self.buf.extend_from_slice(&0u32.to_le_bytes());
        self.align(4);
        let start = self.buf.len();
        for s in items {
            self.write_string(s);
        }
        let byte_len = (self.buf.len() - start) as u32;
        self.buf[len_pos..len_pos + 4].copy_from_slice(&byte_len.to_le_bytes());
    }

    fn write_header_field_str(&mut self, code: u8, sig: &str, val: &str) {
        self.align(8);
        self.write_u8(code);
        self.write_signature(sig);
        self.write_string(val);
    }

    fn write_header_field_u32(&mut self, code: u8, val: u32) {
        self.align(8);
        self.write_u8(code);
        self.write_signature("u");
        self.write_u32(val);
    }

    fn write_header_field_sig(&mut self, code: u8, sig: &str) {
        self.align(8);
        self.write_u8(code);
        self.write_signature("g");
        self.write_signature(sig);
    }
}

#[derive(Default)]
struct MessageSpec<'a> {
    msg_type: u8,
    flags: u8,
    serial: u32,
    path: Option<&'a str>,
    interface: Option<&'a str>,
    member: Option<&'a str>,
    error_name: Option<&'a str>,
    reply_serial: Option<u32>,
    destination: Option<&'a str>,
    signature: Option<&'a str>,
    body: &'a [u8],
}

fn encode_message(spec: MessageSpec<'_>) -> Vec<u8> {
    let mut fields = Writer::new();
    if let Some(p) = spec.path {
        fields.write_header_field_str(1, "o", p);
    }
    if let Some(i) = spec.interface {
        fields.write_header_field_str(2, "s", i);
    }
    if let Some(m) = spec.member {
        fields.write_header_field_str(3, "s", m);
    }
    if let Some(e) = spec.error_name {
        fields.write_header_field_str(4, "s", e);
    }
    if let Some(rs) = spec.reply_serial {
        fields.write_header_field_u32(5, rs);
    }
    if let Some(d) = spec.destination {
        fields.write_header_field_str(6, "s", d);
    }
    if let Some(sig) = spec.signature.filter(|s| !s.is_empty()) {
        fields.write_header_field_sig(8, sig);
    }
    let fields_len = fields.buf.len() as u32;
    fields.align(8);

    let mut out = Vec::with_capacity(16 + fields.buf.len() + spec.body.len());
    out.push(b'l');
    out.push(spec.msg_type);
    out.push(spec.flags);
    out.push(1);
    out.extend_from_slice(&(spec.body.len() as u32).to_le_bytes());
    out.extend_from_slice(&spec.serial.to_le_bytes());
    out.extend_from_slice(&fields_len.to_le_bytes());
    out.extend_from_slice(&fields.buf);
    out.extend_from_slice(spec.body);
    out
}

/// Decodes the D-Bus `Notify(susssasa{sv}i)` body into [`IncomingNotification`].
pub fn decode_notify_body(body: &[u8], little_endian: bool) -> Result<IncomingNotification> {
    let mut cur = Cursor::new(body, little_endian);
    let app_name = cur.read_string()?;
    let replaces_id = cur.read_u32()?;
    let app_icon = cur.read_string()?;
    let summary = cur.read_string()?;
    let notif_body = cur.read_string()?;
    let action_list = cur.read_string_array()?;
    let mut actions = Vec::new();
    let mut pair_iter = action_list.chunks_exact(2);
    for pair in &mut pair_iter {
        actions.push(Action::simple(pair[0].clone(), pair[1].clone()));
    }

    let hints_len = cur.read_u32()? as usize;
    // Hints dict entries `{sv}` align to 8 even when `hints_len == 0`.
    cur.align(8)?;
    let hints_end = cur.pos.checked_add(hints_len).context("hints overflow")?;
    ensure!(hints_end <= cur.buf.len(), "hints array past EOF");

    let mut urgency = Urgency::Normal;
    let mut category: Option<String> = None;
    let mut transient = false;
    let mut resident = false;
    let mut stack_tag: Option<String> = None;

    if hints_len > 0 {
        while cur.pos < hints_end {
            cur.align(8)?;
            let key = cur.read_string()?;
            let sig = cur.read_signature()?;
            match (key.as_str(), sig.as_str()) {
                ("urgency", "y") => urgency = Urgency::from_byte(cur.read_u8()?),
                ("urgency", "u") => urgency = Urgency::from_byte(cur.read_u32()?.min(2) as u8),
                ("urgency", "i") => urgency = Urgency::from_byte(cur.read_i32()?.clamp(0, 2) as u8),
                ("category", "s") => {
                    let v = cur.read_string()?;
                    if !v.is_empty() {
                        category = Some(v);
                    }
                }
                ("transient", "b") => transient = cur.read_bool()?,
                ("transient", "y") => transient = cur.read_u8()? != 0,
                ("transient", "u") => transient = cur.read_u32()? != 0,
                ("transient", "i") => transient = cur.read_i32()? != 0,
                ("resident", "b") => resident = cur.read_bool()?,
                ("resident", "y") => resident = cur.read_u8()? != 0,
                ("x-dunst-stack-tag", "s") => {
                    let v = cur.read_string()?;
                    if !v.is_empty() {
                        stack_tag = Some(v);
                    }
                }
                ("synchronous" | "private-synchronous", "s") => {
                    let v = cur.read_string()?;
                    if stack_tag.is_none() && !v.is_empty() {
                        stack_tag = Some(v);
                    }
                }
                _ => cur.skip_value(&sig)?,
            }
        }
        ensure!(cur.pos == hints_end, "hints dict overran byte_len");
    }

    let expire_timeout = cur.read_i32()?;

    let mut tags = Vec::new();
    if let Some(cat) = &category {
        tags.push(cat.clone());
    }
    Ok(IncomingNotification {
        app_name,
        replaces_id,
        app_icon,
        summary,
        body: notif_body,
        actions,
        urgency,
        priority: urgency.to_priority(),
        topic: None,
        tags,
        click: None,
        category,
        transient,
        resident,
        stack_tag,
        expire_timeout,
        host: None,
    })
}

/// Encodes a D-Bus `Notify(susssasa{sv}i)` body (used by `send --via-dbus` and tests).
pub fn encode_notify_body(notif: &IncomingNotification) -> Vec<u8> {
    let mut w = Writer::new();
    w.write_string(&notif.app_name);
    w.write_u32(notif.replaces_id);
    w.write_string(&notif.app_icon);
    w.write_string(&notif.summary);
    w.write_string(&notif.body);

    let mut action_strs = Vec::with_capacity(notif.actions.len() * 2);
    for a in &notif.actions {
        action_strs.push(a.key.as_str());
        action_strs.push(a.label.as_str());
    }
    w.write_string_array(&action_strs);

    // Hints `a{sv}`.
    w.align(4);
    let len_pos = w.buf.len();
    w.buf.extend_from_slice(&0u32.to_le_bytes());
    w.align(8);
    let start = w.buf.len();

    w.align(8);
    w.write_string("urgency");
    w.write_signature("y");
    w.write_u8(notif.urgency as u8);

    if let Some(cat) = &notif.category {
        w.align(8);
        w.write_string("category");
        w.write_signature("s");
        w.write_string(cat);
    }
    if notif.transient {
        w.align(8);
        w.write_string("transient");
        w.write_signature("b");
        w.write_bool(true);
    }
    if let Some(tag) = &notif.stack_tag {
        w.align(8);
        w.write_string("x-dunst-stack-tag");
        w.write_signature("s");
        w.write_string(tag);
    }

    let byte_len = (w.buf.len() - start) as u32;
    w.buf[len_pos..len_pos + 4].copy_from_slice(&byte_len.to_le_bytes());

    w.write_i32(notif.expire_timeout);
    w.buf
}

fn next_serial(counter: &mut u32) -> u32 {
    *counter = counter.wrapping_add(1).max(1);
    *counter
}

fn call_sync(
    stream: &mut UnixStream,
    decoder: &mut StreamDecoder,
    serial_counter: &mut u32,
    destination: &str,
    path: &str,
    interface: &str,
    member: &str,
    signature: Option<&str>,
    body: &[u8],
) -> Result<Message> {
    let serial = next_serial(serial_counter);
    let frame = encode_message(MessageSpec {
        msg_type: MSG_METHOD_CALL,
        flags: 0,
        serial,
        path: Some(path),
        interface: Some(interface),
        member: Some(member),
        destination: Some(destination),
        signature,
        body,
        ..Default::default()
    });
    stream.write_all(&frame)?;
    stream.flush()?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut tmp = [0u8; 4096];
    loop {
        while let Some(msg) = decoder.next_message()? {
            if msg.reply_serial == Some(serial) {
                if msg.msg_type == MSG_ERROR {
                    let err_text = Cursor::new(&msg.body, msg.little_endian)
                        .read_string()
                        .unwrap_or_default();
                    bail!(
                        "D-Bus error {}: {}",
                        msg.error_name.as_deref().unwrap_or("unknown"),
                        err_text
                    );
                }
                return Ok(msg);
            }
        }
        ensure!(
            Instant::now() < deadline,
            "timed out waiting for D-Bus reply to {member}"
        );
        stream.set_read_timeout(Some(Duration::from_millis(200)))?;
        match stream.read(&mut tmp) {
            Ok(0) => bail!("D-Bus stream closed during {member}"),
            Ok(n) => decoder.feed(&tmp[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Sends a notification over the session D-Bus (`org.freedesktop.Notifications.Notify`)
/// and returns the assigned ID.
pub fn send_via_dbus(notif: &IncomingNotification) -> Result<u32> {
    let mut stream = connect_session_bus()?;
    let mut decoder = StreamDecoder::default();
    let mut serial = 0u32;
    call_sync(
        &mut stream,
        &mut decoder,
        &mut serial,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "Hello",
        None,
        &[],
    )?;
    let body = encode_notify_body(notif);
    let reply = call_sync(
        &mut stream,
        &mut decoder,
        &mut serial,
        NOTIF_SERVICE,
        NOTIF_PATH,
        NOTIF_IFACE,
        "Notify",
        Some("susssasa{sv}i"),
        &body,
    )?;
    let mut cur = Cursor::new(&reply.body, reply.little_endian);
    cur.read_u32()
}

/// Connects to the session D-Bus, claims `org.freedesktop.Notifications`,
/// and spawns the background message loop.
pub fn spawn(
    replace: bool,
    inbound_tx: mpsc::Sender<DbusInbound>,
) -> Result<DbusHandle> {
    let mut stream = connect_session_bus()?;
    let mut decoder = StreamDecoder::default();
    let mut serial = 0u32;

    call_sync(
        &mut stream,
        &mut decoder,
        &mut serial,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "Hello",
        None,
        &[],
    )
    .context("D-Bus Hello")?;

    // RequestName flags: ALLOW_REPLACEMENT (1) | DO_NOT_QUEUE (4), plus REPLACE_EXISTING (2).
    let mut flags = 0x1u32 | 0x4u32;
    if replace {
        flags |= 0x2;
    }
    let mut req_body = Writer::new();
    req_body.write_string(NOTIF_SERVICE);
    req_body.write_u32(flags);
    let reply = call_sync(
        &mut stream,
        &mut decoder,
        &mut serial,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "RequestName",
        Some("su"),
        &req_body.buf,
    )
    .context("D-Bus RequestName")?;
    let status = Cursor::new(&reply.body, reply.little_endian).read_u32()?;
    // 1 = PRIMARY_OWNER, 4 = ALREADY_OWNER, 3 = EXISTS.
    ensure!(
        status == 1 || status == 4,
        "another notification daemon already owns {NOTIF_SERVICE} (RequestName status {status}; pass --replace to take over)"
    );

    stream.set_read_timeout(None)?;
    stream.set_nonblocking(true)?;
    let (outbound_tx, outbound_rx) = mpsc::channel::<DbusOutbound>();
    let join = thread::spawn(move || {
        run_dbus_loop(stream, decoder, serial, inbound_tx, outbound_rx);
    });

    Ok(DbusHandle {
        tx: outbound_tx,
        join: Some(join),
    })
}

fn run_dbus_loop(
    mut stream: UnixStream,
    mut decoder: StreamDecoder,
    mut serial: u32,
    inbound_tx: mpsc::Sender<DbusInbound>,
    outbound_rx: mpsc::Receiver<DbusOutbound>,
) {
    let mut tmp = [0u8; 8192];
    loop {
        // Drain any messages already buffered from handshake/previous reads before polling.
        loop {
            match decoder.next_message() {
                Ok(Some(msg)) => {
                    if !handle_message(&mut stream, &mut serial, &inbound_tx, &msg) {
                        return;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    let _ = inbound_tx.send(DbusInbound::Disconnected(format!(
                        "D-Bus decode error: {err}"
                    )));
                    return;
                }
            }
        }

        while let Ok(cmd) = outbound_rx.try_recv() {
            match cmd {
                DbusOutbound::Shutdown => return,
                DbusOutbound::NotificationClosed { id, reason } => {
                    let mut w = Writer::new();
                    w.write_u32(id);
                    w.write_u32(reason);
                    let frame = encode_message(MessageSpec {
                        msg_type: MSG_SIGNAL,
                        flags: 0,
                        serial: next_serial(&mut serial),
                        path: Some(NOTIF_PATH),
                        interface: Some(NOTIF_IFACE),
                        member: Some("NotificationClosed"),
                        signature: Some("uu"),
                        body: &w.buf,
                        ..Default::default()
                    });
                    if write_all_nonblocking(&mut stream, &frame).is_err() {
                        let _ = inbound_tx.send(DbusInbound::Disconnected("D-Bus write failed".into()));
                        return;
                    }
                }
                DbusOutbound::ActionInvoked { id, action_key } => {
                    let mut w = Writer::new();
                    w.write_u32(id);
                    w.write_string(&action_key);
                    let frame = encode_message(MessageSpec {
                        msg_type: MSG_SIGNAL,
                        flags: 0,
                        serial: next_serial(&mut serial),
                        path: Some(NOTIF_PATH),
                        interface: Some(NOTIF_IFACE),
                        member: Some("ActionInvoked"),
                        signature: Some("us"),
                        body: &w.buf,
                        ..Default::default()
                    });
                    if write_all_nonblocking(&mut stream, &frame).is_err() {
                        let _ = inbound_tx.send(DbusInbound::Disconnected("D-Bus write failed".into()));
                        return;
                    }
                }
            }
        }

        let mut pfd = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            let _ = inbound_tx.send(DbusInbound::Disconnected(format!("D-Bus poll error: {err}")));
            return;
        }

        loop {
            match stream.read(&mut tmp) {
                Ok(0) => {
                    let _ = inbound_tx.send(DbusInbound::Disconnected("session D-Bus closed".into()));
                    return;
                }
                Ok(n) => decoder.feed(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = inbound_tx.send(DbusInbound::Disconnected(format!("D-Bus read error: {e}")));
                    return;
                }
            }
        }

        loop {
            match decoder.next_message() {
                Ok(Some(msg)) => {
                    if !handle_message(&mut stream, &mut serial, &inbound_tx, &msg) {
                        return;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    let _ = inbound_tx.send(DbusInbound::Disconnected(format!(
                        "D-Bus decode error: {err}"
                    )));
                    return;
                }
            }
        }
    }
}

fn handle_message(
    stream: &mut UnixStream,
    serial: &mut u32,
    inbound_tx: &mpsc::Sender<DbusInbound>,
    msg: &Message,
) -> bool {
    if msg.msg_type == MSG_SIGNAL
        && msg.interface.as_deref() == Some("org.freedesktop.DBus")
        && msg.member.as_deref() == Some("NameLost")
    {
        if let Ok(lost_name) = Cursor::new(&msg.body, msg.little_endian).read_string() {
            if lost_name == NOTIF_SERVICE {
                let _ = inbound_tx.send(DbusInbound::Disconnected(format!(
                    "lost D-Bus name {NOTIF_SERVICE}"
                )));
                return false;
            }
        }
        return true;
    }

    if msg.msg_type != MSG_METHOD_CALL {
        return true;
    }

    let iface = msg.interface.as_deref().unwrap_or("");
    let member = msg.member.as_deref().unwrap_or("");
    let no_reply = (msg.flags & FLAG_NO_REPLY_EXPECTED) != 0;
    let sender = msg.sender.as_deref();

    match (iface, member) {
        (NOTIF_IFACE, "Notify") | ("", "Notify") => {
            match decode_notify_body(&msg.body, msg.little_endian) {
                Ok(notif) => {
                    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                    if inbound_tx
                        .send(DbusInbound::Notify {
                            notif,
                            reply: reply_tx,
                        })
                        .is_err()
                    {
                        return false;
                    }
                    let assigned_id = reply_rx
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap_or(1);
                    if !no_reply {
                        let mut w = Writer::new();
                        w.write_u32(assigned_id);
                        let frame = encode_message(MessageSpec {
                            msg_type: MSG_METHOD_RETURN,
                            flags: 0,
                            serial: next_serial(serial),
                            reply_serial: Some(msg.serial),
                            destination: sender,
                            signature: Some("u"),
                            body: &w.buf,
                            ..Default::default()
                        });
                        let _ = write_all_nonblocking(stream, &frame);
                    }
                }
                Err(err) => {
                    if !no_reply {
                        send_error(
                            stream,
                            serial,
                            msg.serial,
                            sender,
                            "org.freedesktop.DBus.Error.InvalidArgs",
                            &err.to_string(),
                        );
                    }
                }
            }
        }
        (NOTIF_IFACE, "CloseNotification") | ("", "CloseNotification") => {
            if let Ok(id) = Cursor::new(&msg.body, msg.little_endian).read_u32() {
                let _ = inbound_tx.send(DbusInbound::Close(id));
            }
            if !no_reply {
                send_empty_reply(stream, serial, msg.serial, sender);
            }
        }
        (NOTIF_IFACE, "GetCapabilities") | ("", "GetCapabilities") => {
            if !no_reply {
                let mut w = Writer::new();
                w.write_string_array(&["body", "body-markup", "actions", "persistence"]);
                let frame = encode_message(MessageSpec {
                    msg_type: MSG_METHOD_RETURN,
                    flags: 0,
                    serial: next_serial(serial),
                    reply_serial: Some(msg.serial),
                    destination: sender,
                    signature: Some("as"),
                    body: &w.buf,
                    ..Default::default()
                });
                let _ = write_all_nonblocking(stream, &frame);
            }
        }
        (NOTIF_IFACE, "GetServerInformation") | ("", "GetServerInformation") => {
            if !no_reply {
                let mut w = Writer::new();
                w.write_string("remote-notify");
                w.write_string("remote-unlock");
                w.write_string(env!("CARGO_PKG_VERSION"));
                w.write_string("1.2");
                let frame = encode_message(MessageSpec {
                    msg_type: MSG_METHOD_RETURN,
                    flags: 0,
                    serial: next_serial(serial),
                    reply_serial: Some(msg.serial),
                    destination: sender,
                    signature: Some("ssss"),
                    body: &w.buf,
                    ..Default::default()
                });
                let _ = write_all_nonblocking(stream, &frame);
            }
        }
        ("org.freedesktop.DBus.Introspectable", "Introspect") | ("", "Introspect") => {
            if !no_reply {
                let mut w = Writer::new();
                w.write_string(INTROSPECT_XML);
                let frame = encode_message(MessageSpec {
                    msg_type: MSG_METHOD_RETURN,
                    flags: 0,
                    serial: next_serial(serial),
                    reply_serial: Some(msg.serial),
                    destination: sender,
                    signature: Some("s"),
                    body: &w.buf,
                    ..Default::default()
                });
                let _ = write_all_nonblocking(stream, &frame);
            }
        }
        ("org.freedesktop.DBus.Peer", "Ping") => {
            if !no_reply {
                send_empty_reply(stream, serial, msg.serial, sender);
            }
        }
        ("org.freedesktop.DBus.Peer", "GetMachineId") => {
            if !no_reply {
                let id = machine_id();
                let mut w = Writer::new();
                w.write_string(&id);
                let frame = encode_message(MessageSpec {
                    msg_type: MSG_METHOD_RETURN,
                    flags: 0,
                    serial: next_serial(serial),
                    reply_serial: Some(msg.serial),
                    destination: sender,
                    signature: Some("s"),
                    body: &w.buf,
                    ..Default::default()
                });
                let _ = write_all_nonblocking(stream, &frame);
            }
        }
        _ => {
            if !no_reply {
                send_error(
                    stream,
                    serial,
                    msg.serial,
                    sender,
                    "org.freedesktop.DBus.Error.UnknownMethod",
                    &format!("unknown method {iface}.{member}"),
                );
            }
        }
    }
    true
}

fn send_empty_reply(stream: &mut UnixStream, serial: &mut u32, reply_to: u32, dest: Option<&str>) {
    let frame = encode_message(MessageSpec {
        msg_type: MSG_METHOD_RETURN,
        flags: 0,
        serial: next_serial(serial),
        reply_serial: Some(reply_to),
        destination: dest,
        signature: None,
        body: &[],
        ..Default::default()
    });
    let _ = write_all_nonblocking(stream, &frame);
}

fn send_error(
    stream: &mut UnixStream,
    serial: &mut u32,
    reply_to: u32,
    dest: Option<&str>,
    name: &str,
    text: &str,
) {
    let mut w = Writer::new();
    w.write_string(text);
    let frame = encode_message(MessageSpec {
        msg_type: MSG_ERROR,
        flags: 0,
        serial: next_serial(serial),
        error_name: Some(name),
        reply_serial: Some(reply_to),
        destination: dest,
        signature: Some("s"),
        body: &w.buf,
        ..Default::default()
    });
    let _ = write_all_nonblocking(stream, &frame);
}

fn write_all_nonblocking(stream: &mut UnixStream, mut data: &[u8]) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !data.is_empty() {
        match stream.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let mut pfd = libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                unsafe { libc::poll(&mut pfd, 1, 50) };
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn machine_id() -> String {
    for path in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        if let Ok(raw) = fs::read_to_string(path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "00000000000000000000000000000000".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bus_addresses_and_uid_hex() {
        let rt = PathBuf::from("/run/user/1000");
        let addrs = parse_bus_addresses(
            "unix:path=/tmp/dbus%20sock,guid=abc;unix:abstract=/tmp/dbus-123;unix:runtime=yes",
            Some(&rt),
        );
        assert_eq!(
            addrs,
            vec![
                BusAddress::UnixPath(PathBuf::from("/tmp/dbus sock")),
                BusAddress::UnixAbstract(b"/tmp/dbus-123".to_vec()),
                BusAddress::UnixPath(PathBuf::from("/run/user/1000/bus")),
            ]
        );
        assert_eq!(sasl_uid_hex(1000), "31303030");
    }

    #[test]
    fn empty_hints_dict_preserves_8_byte_alignment() {
        let mut w = Writer::new();
        w.write_string("app");
        w.write_u32(7);
        w.write_string("icon");
        w.write_string("sum");
        w.write_string("body");
        w.write_string_array(&[]);
        // Empty a{sv}: 4-byte length = 0, then MUST align to 8 before trailing i32.
        w.write_u32(0);
        w.align(8);
        w.write_i32(4321);

        let decoded = decode_notify_body(&w.buf, true).unwrap();
        assert_eq!(decoded.app_name, "app");
        assert_eq!(decoded.replaces_id, 7);
        assert_eq!(decoded.summary, "sum");
        assert_eq!(decoded.body, "body");
        assert_eq!(decoded.expire_timeout, 4321);
    }

    #[test]
    fn roundtrips_notify_with_complex_image_data_hint() {
        // Build Notify payload containing standard hints plus nested image-data `(iiibiiay)`.
        let mut w = Writer::new();
        w.write_string("signal");
        w.write_u32(99);
        w.write_string("");
        w.write_string("New msg");
        w.write_string("Hello world");
        w.write_string_array(&["open", "Open"]);

        w.align(4);
        let len_pos = w.buf.len();
        w.buf.extend_from_slice(&0u32.to_le_bytes());
        w.align(8);
        let start = w.buf.len();

        // Hint 1: image-data = (iiibiiay)
        w.align(8);
        w.write_string("image-data");
        w.write_signature("(iiibiiay)");
        w.align(8);
        w.write_i32(1);
        w.write_i32(1);
        w.write_i32(4);
        w.write_bool(true);
        w.write_i32(8);
        w.write_i32(4);
        w.write_u32(4); // ay length
        w.buf.extend_from_slice(&[255, 0, 0, 255]);

        // Hint 2: urgency = 2
        w.align(8);
        w.write_string("urgency");
        w.write_signature("y");
        w.write_u8(2);

        // Hint 3: x-dunst-stack-tag
        w.align(8);
        w.write_string("x-dunst-stack-tag");
        w.write_signature("s");
        w.write_string("chat-42");

        let byte_len = (w.buf.len() - start) as u32;
        w.buf[len_pos..len_pos + 4].copy_from_slice(&byte_len.to_le_bytes());
        w.write_i32(5000);

        let frame = encode_message(MessageSpec {
            msg_type: MSG_METHOD_CALL,
            flags: 0,
            serial: 5,
            path: Some(NOTIF_PATH),
            interface: Some(NOTIF_IFACE),
            member: Some("Notify"),
            signature: Some("susssasa{sv}i"),
            body: &w.buf,
            ..Default::default()
        });

        let mut dec = StreamDecoder::default();
        dec.feed(&frame);
        let msg = dec.next_message().unwrap().unwrap();
        assert_eq!(msg.member.as_deref(), Some("Notify"));
        let decoded = decode_notify_body(&msg.body, msg.little_endian).unwrap();
        assert_eq!(decoded.app_name, "signal");
        assert_eq!(decoded.replaces_id, 99);
        assert_eq!(decoded.urgency, Urgency::Critical);
        assert_eq!(decoded.stack_tag.as_deref(), Some("chat-42"));
        assert_eq!(decoded.actions.len(), 1);
        assert_eq!(decoded.expire_timeout, 5000);
    }

    #[test]
    fn decodes_big_endian_message_header_and_notify_body() {
        // Minimal big-endian Notify body: empty arrays/dicts, timeout=1234
        let mut body = Vec::new();
        let push_str = |b: &mut Vec<u8>, s: &str| {
            while b.len() % 4 != 0 {
                b.push(0);
            }
            b.extend_from_slice(&(s.len() as u32).to_be_bytes());
            b.extend_from_slice(s.as_bytes());
            b.push(0);
        };
        push_str(&mut body, "be-app");
        while body.len() % 4 != 0 {
            body.push(0);
        }
        body.extend_from_slice(&3u32.to_be_bytes()); // replaces_id
        push_str(&mut body, "");
        push_str(&mut body, "BE sum");
        push_str(&mut body, "BE body");
        while body.len() % 4 != 0 {
            body.push(0);
        }
        body.extend_from_slice(&0u32.to_be_bytes()); // empty actions
        body.extend_from_slice(&0u32.to_be_bytes()); // empty hints
        while body.len() % 8 != 0 {
            body.push(0);
        }
        body.extend_from_slice(&1234i32.to_be_bytes());

        let decoded = decode_notify_body(&body, false).unwrap();
        assert_eq!(decoded.app_name, "be-app");
        assert_eq!(decoded.replaces_id, 3);
        assert_eq!(decoded.summary, "BE sum");
        assert_eq!(decoded.expire_timeout, 1234);
    }
}
