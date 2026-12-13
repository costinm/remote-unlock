#!/usr/bin/env python3
"""Isolated end-to-end smoke tests for remote-notify.

Tests:
1. D-Bus org.freedesktop.Notifications + Maildir inbox lifecycle & coalescing.
2. Locked-display priority (passive ASCII + raw-VT term) and headless labwc Wayland popup fallback.
3. Active tmux client detection, @notify_unread option, and #(...) literal safety.
4. Interactive console TUI in a PTY and stdio bridge.
5. Dual JSON-RPC 2.0 / MCP + Part 1 fval::wire notify.sock and selective UDS forwarding to ssh-mesh.
"""

import argparse
import json
import os
import pty
import select
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import fcntl
from pathlib import Path


def run(cmd, env, **kwargs):
    try:
        return subprocess.run(cmd, env=env, text=True, capture_output=True, **kwargs)
    except subprocess.CalledProcessError as e:
        sys.stderr.write(f"CMD FAILED: {cmd}\nSTDOUT:\n{e.stdout}\nSTDERR:\n{e.stderr}\n")
        raise


def wait_until(pred, timeout=10.0, msg="timeout"):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        val = pred()
        if val:
            return val
        time.sleep(0.05)
    raise AssertionError(msg)


def start_dbus(runtime: Path, env: dict):
    bus_sock = runtime / "bus"
    proc = subprocess.Popen(
        [
            "dbus-daemon",
            "--session",
            "--nofork",
            "--nopidfile",
            f"--address=unix:path={bus_sock}",
            "--print-address=1",
        ],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    addr = proc.stdout.readline().strip()
    assert addr.startswith("unix:"), f"unexpected dbus address: {addr!r}"
    wait_until(lambda: bus_sock.exists(), timeout=5.0, msg="dbus socket missing")
    return proc, addr


def wait_daemon_ready(binary: str, env: dict, daemon: subprocess.Popen):
    def check():
        if daemon.poll() is not None:
            out, err = daemon.communicate(timeout=1)
            raise AssertionError(f"daemon exited prematurely: {daemon.returncode}\n{out}\n{err}")
        res = run([binary, "status"], env)
        return res.stdout.strip() if res.returncode == 0 else None

    return wait_until(check, timeout=10.0, msg="remote-notify daemon failed to answer status")


def test_dbus_and_maildir(binary: str, root: Path, base_env: dict):
    print("[1/5] D-Bus org.freedesktop.Notifications + Maildir inbox...")
    rt = root / "rt1"
    rt.mkdir(mode=0o700)
    inbox = root / "inbox1"
    env = dict(
        base_env,
        XDG_RUNTIME_DIR=str(rt),
        XDG_DATA_HOME=str(root / "data1"),
        XDG_CONFIG_HOME=str(root / "cfg1"),
        HOME=str(root / "home1"),
        REMOTE_NOTIFY_INBOX=str(inbox),
    )
    (root / "home1").mkdir()

    dbus_proc, addr = start_dbus(rt, env)
    env["DBUS_SESSION_BUS_ADDRESS"] = addr
    daemon = None
    daemon2 = None
    try:
        daemon = subprocess.Popen(
            [binary, "daemon", "--no-wayland", "--no-tmux"],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        status = wait_daemon_ready(binary, env, daemon)
        assert "dbus=true" in status, f"expected dbus=true, got: {status}"

        # Second daemon without --replace must fail cleanly.
        dup = run([binary, "daemon", "--no-wayland", "--no-tmux"], env)
        assert dup.returncode != 0, "duplicate daemon without --replace unexpectedly succeeded"

        info = run(
            [
                "busctl",
                "--user",
                "call",
                "org.freedesktop.Notifications",
                "/org/freedesktop/Notifications",
                "org.freedesktop.Notifications",
                "GetServerInformation",
            ],
            env,
            check=True,
        )
        assert "remote-notify" in info.stdout, info.stdout

        caps = run(
            [
                "busctl",
                "--user",
                "call",
                "org.freedesktop.Notifications",
                "/org/freedesktop/Notifications",
                "org.freedesktop.Notifications",
                "GetCapabilities",
            ],
            env,
            check=True,
        )
        assert "persistence" in caps.stdout, caps.stdout

        intro = run(
            [
                "busctl",
                "--user",
                "introspect",
                "org.freedesktop.Notifications",
                "/org/freedesktop/Notifications",
            ],
            env,
            check=True,
        )
        assert "Notify" in intro.stdout and "ActionInvoked" in intro.stdout

        # Notify via busctl with hints (including urgency, stack-tag, transient=false).
        n1 = run(
            [
                "busctl",
                "--user",
                "call",
                "org.freedesktop.Notifications",
                "/org/freedesktop/Notifications",
                "org.freedesktop.Notifications",
                "Notify",
                "susssasa{sv}i",
                "smoke-app",
                "0",
                "",
                "DBus Build 1",
                "First build body",
                "4",
                "open",
                "Open",
                "skip",
                "Skip",
                "3",
                "urgency",
                "y",
                "2",
                "x-dunst-stack-tag",
                "s",
                "ci-build",
                "transient",
                "b",
                "false",
                "5000",
            ],
            env,
            check=True,
        )
        id1 = int(n1.stdout.strip().split()[-1])

        # Coalesce via same stack-tag over D-Bus.
        n2 = run(
            [
                binary,
                "send",
                "--via-dbus",
                "-a",
                "smoke-app",
                "--stack-tag",
                "ci-build",
                "-A",
                "open=Open",
                "DBus Build 2",
                "Updated body",
            ],
            env,
            check=True,
        )
        id2 = int(n2.stdout.strip())
        assert id2 == id1, f"expected stack-tag coalesce to keep id {id1}, got {id2}"

        # Transient OSD must NOT land in Maildir inbox.
        run(
            [binary, "send", "--via-dbus", "-a", "osd", "--transient", "Volume 70%"],
            env,
            check=True,
        )

        # Second regular notification.
        id3 = int(
            run(
                [binary, "send", "--via-dbus", "-a", "mail", "Hello Inbox", "Mail body"],
                env,
                check=True,
            ).stdout.strip()
        )
        assert id3 != id1

        new_files = list((inbox / "new").iterdir())
        assert len(new_files) == 2, f"expected 2 Maildir new files, got {new_files}"

        listed = run([binary, "list", "--unread"], env, check=True).stdout
        assert "DBus Build 2" in listed
        assert "DBus Build 1" not in listed
        assert "Volume 70%" not in listed
        assert "Hello Inbox" in listed

        # Action invocation marks read.
        run([binary, "action", str(id1), "open"], env, check=True)
        cur_files = list((inbox / "cur").iterdir())
        assert any(f.name.endswith(":2,S") for f in cur_files), cur_files

        # Read + Archive transition.
        run([binary, "read", str(id3)], env, check=True)
        run([binary, "archive", str(id3)], env, check=True)
        arch_files = list((inbox / "archive/cur").iterdir())
        assert len(arch_files) == 1 and arch_files[0].name.endswith(":2,S")

        # Cleanup daemon1 cleanly before testing SIGTERM.
        daemon.terminate()
        daemon.wait(timeout=5)
        daemon = None
    finally:
        for p in (daemon, daemon2, dbus_proc):
            if p and p.poll() is None:
                p.kill()
                p.wait(timeout=5)


def test_locked_display_and_wayland_fallback(binary: str, root: Path, base_env: dict):
    print("[2/5] Locked display priority + headless labwc Wayland popup fallback...")
    if not shutil.which("labwc"):
        raise AssertionError("missing labwc in PATH")

    rt = root / "rt2"
    rt.mkdir(mode=0o700)
    (rt / "seat-local").mkdir(mode=0o700)
    cfg_dir = root / "labwc-cfg"
    cfg_dir.mkdir()
    for name in ("autostart", "environment", "shutdown"):
        (cfg_dir / name).write_text("")
    (cfg_dir / "rc.xml").write_text("<labwc_config/>")

    env = dict(
        base_env,
        XDG_RUNTIME_DIR=str(rt),
        XDG_DATA_HOME=str(root / "data2"),
        XDG_CONFIG_HOME=str(root / "cfg2"),
        HOME=str(root / "home2"),
        WLR_BACKENDS="headless",
        WLR_HEADLESS_OUTPUTS="1",
        WLR_RENDERER="pixman",
        LIBGL_ALWAYS_SOFTWARE="1",
    )
    (root / "home2").mkdir()

    dbus_proc, addr = start_dbus(rt, env)
    env["DBUS_SESSION_BUS_ADDRESS"] = addr
    labwc_log = open(root / "labwc.log", "w+")
    labwc = subprocess.Popen(
        ["labwc", "-d", "-C", str(cfg_dir)],
        env=env,
        stdout=labwc_log,
        stderr=subprocess.STDOUT,
    )
    daemon = None
    term_sock_path = rt / "custom-term.sock"
    term_listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    term_listener.bind(str(term_sock_path))
    term_listener.listen(4)
    term_listener.setblocking(False)

    try:
        wait_until(
            lambda: any(
                p.name == "wayland-0" and not p.name.endswith(".lock")
                for p in rt.glob("wayland-*")
            ),
            timeout=15.0,
            msg="headless labwc failed to expose wayland-0",
        )
        env["WAYLAND_DISPLAY"] = "wayland-0"

        daemon = subprocess.Popen(
            [
                binary,
                "daemon",
                "--no-tmux",
                "--term-socket",
                str(term_sock_path),
            ],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        status = wait_daemon_ready(binary, env, daemon)
        assert (rt / "seat-local" / "notify.sock").is_socket()
        # Accept initial term connection, send RESIZE, then verify fallback after closing.
        term_conn = wait_until(
            lambda: _try_accept(term_listener),
            timeout=5.0,
            msg="daemon did not connect to configured term_socket",
        )
        # Send RESIZE 24x80 frame (tag=2, len=4, rows=24, cols=80).
        term_conn.sendall(struct.pack("!BIHH", 2, 4, 24, 80))

        # Also bind auto-detected seat-local/display.sock (passive ASCII locked display).
        passive_sock_path = rt / "seat-local" / "display.sock"
        passive_listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        passive_listener.bind(str(passive_sock_path))
        passive_listener.listen(4)
        passive_listener.setblocking(False)

        # Send first alert while locked displays are active.
        run(
            [binary, "send", "-u", "critical", "-a", "alert", "Locked Screen Alert", "Important body"],
            env,
            check=True,
        )
        passive_conn = wait_until(
            lambda: _try_accept(passive_listener),
            timeout=5.0,
            msg="daemon did not auto-connect to seat-local/display.sock",
        )

        # Verify passive display received a valid 4-byte BE ASCII frame <= 4096 bytes.
        passive_frame = _read_passive_frame(passive_conn, b"Locked Screen Alert")
        assert len(passive_frame) <= 4096

        # Verify term_socket received DATA frame with ANSI text.
        term_data = _read_term_data_frame(term_conn, b"Locked Screen Alert")
        assert b"Locked Screen Alert" in term_data, term_data

        st_locked = run([binary, "status"], env, check=True).stdout.strip()
        assert "locked_displays=2" in st_locked or "locked_displays=1" in st_locked, st_locked
        assert "wayland=true" in st_locked, st_locked

        # Now close both locked displays and remove sockets -> daemon must fall back to Wayland popups.
        passive_conn.close()
        passive_listener.close()
        passive_sock_path.unlink()
        term_conn.close()
        term_listener.close()
        term_sock_path.unlink()

        wait_until(
            lambda: "locked_displays=0" in run([binary, "status"], env, check=True).stdout,
            timeout=6.0,
            msg="daemon did not detect locked display disconnect",
        )

        # Send notification in Wayland-popup mode and verify daemon stays healthy.
        run(
            [binary, "send", "-a", "desktop", "Wayland Popup Fallback", "Should map layer-shell surface"],
            env,
            check=True,
        )
        time.sleep(0.3)
        st_wl = run([binary, "status"], env, check=True).stdout.strip()
        assert "locked_displays=0" in st_wl and "wayland=true" in st_wl, st_wl

        daemon.terminate()
        daemon.wait(timeout=5)
        daemon = None
    finally:
        for obj in (term_listener,):
            try:
                obj.close()
            except Exception:
                pass
        for p in (daemon, labwc, dbus_proc):
            if p and p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait()
        labwc_log.close()


def _try_accept(listener: socket.socket):
    try:
        conn, _ = listener.accept()
        conn.setblocking(True)
        conn.settimeout(5.0)
        return conn
    except BlockingIOError:
        return None


def _read_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError("unexpected EOF")
        buf.extend(chunk)
    return bytes(buf)


def _read_passive_frame(sock: socket.socket, needle: bytes) -> bytes:
    deadline = time.monotonic() + 5.0
    last = b""
    while time.monotonic() < deadline:
        hdr = _read_exact(sock, 4)
        length = struct.unpack("!I", hdr)[0]
        assert 0 < length <= 4096, f"bad passive frame length {length}"
        last = _read_exact(sock, length)
        if needle in last:
            return last
    raise AssertionError(f"did not receive passive frame containing {needle!r}; last={last!r}")


def _read_term_data_frame(sock: socket.socket, needle: bytes) -> bytes:
    deadline = time.monotonic() + 5.0
    last = b""
    while time.monotonic() < deadline:
        hdr = _read_exact(sock, 5)
        tag = hdr[0]
        length = struct.unpack("!I", hdr[1:5])[0]
        payload = _read_exact(sock, length)
        if tag == 1:
            last = payload
            if needle in payload:
                return payload
    raise AssertionError(f"did not receive DATA frame containing {needle!r}; last={last!r}")


def test_tmux_detection_and_injection_safety(binary: str, root: Path, base_env: dict):
    print("[3/5] Active tmux detection + @notify_unread + #(...) safety...")
    if not shutil.which("tmux"):
        raise AssertionError("missing tmux in PATH")

    rt = root / "rt3"
    rt.mkdir(mode=0o700)
    cfg_dir = root / "cfg3" / "remote-notify"
    cfg_dir.mkdir(parents=True)
    sock_name = f"rn-smoke-{os.getpid()}"
    (cfg_dir / "config").write_text(f"tmux_socket = {sock_name}\ntmux_timeout_ms = 1500\n")

    env = dict(
        base_env,
        XDG_RUNTIME_DIR=str(rt),
        XDG_DATA_HOME=str(root / "data3"),
        XDG_CONFIG_HOME=str(root / "cfg3"),
        HOME=str(root / "home3"),
        TERM="xterm-256color",
    )
    (root / "home3").mkdir()

    # Start isolated tmux server and attach a real PTY client so list-clients sees an active client.
    subprocess.run(["tmux", "-L", sock_name, "new-session", "-d", "sleep 30"], env=env, check=True)
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))

    def attach_setup():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)

    client = subprocess.Popen(
        ["tmux", "-L", sock_name, "attach-session"],
        env=env,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        preexec_fn=attach_setup,
    )
    os.close(slave)

    daemon = None
    sentinel = root / "pwned_by_tmux"
    try:
        wait_until(
            lambda: run(["tmux", "-L", sock_name, "list-clients"], env).stdout.strip() != "",
            timeout=5.0,
            msg="tmux client failed to attach",
        )

        daemon = subprocess.Popen(
            [binary, "daemon", "--no-dbus", "--no-wayland"],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        wait_daemon_ready(binary, env, daemon)
        wait_until(
            lambda: "tmux=true" in run([binary, "status"], env, check=True).stdout,
            timeout=3.0,
            msg="expected tmux=true in daemon status",
        )

        evil_summary = f"#(touch {sentinel}) Build OK"
        run([binary, "send", "-a", "ci", evil_summary, "Body"], env, check=True)

        unread_val = wait_until(
            lambda: run(
                ["tmux", "-L", sock_name, "show-options", "-gv", "@notify_unread"],
                env,
            ).stdout.strip()
            == "1",
            timeout=5.0,
            msg="@notify_unread did not become 1",
        )
        assert unread_val
        time.sleep(0.3)
        assert not sentinel.exists(), "SECURITY FAILURE: tmux executed #(...) shell command!"

        msgs = run(["tmux", "-L", sock_name, "show-messages"], env, check=True).stdout
        assert "Build OK" in msgs, f"expected notification in tmux show-messages, got:\n{msgs}"

        daemon.terminate()
        daemon.wait(timeout=5)
        daemon = None
    finally:
        if daemon and daemon.poll() is None:
            daemon.kill()
            daemon.wait()
        if client.poll() is None:
            client.terminate()
            client.wait(timeout=5)
        os.close(master)
        subprocess.run(["tmux", "-L", sock_name, "kill-server"], env=env, capture_output=True)


def test_tui_pty_and_bridge(binary: str, root: Path, base_env: dict):
    print("[4/5] Console TUI PTY + JSON-RPC stdio bridge...")
    rt = root / "rt4"
    rt.mkdir(mode=0o700)
    inbox = root / "inbox4"
    env = dict(
        base_env,
        XDG_RUNTIME_DIR=str(rt),
        XDG_DATA_HOME=str(root / "data4"),
        XDG_CONFIG_HOME=str(root / "cfg4"),
        HOME=str(root / "home4"),
        REMOTE_NOTIFY_INBOX=str(inbox),
        TERM="xterm-256color",
    )
    (root / "home4").mkdir()

    daemon = subprocess.Popen(
        [binary, "daemon", "--no-dbus", "--no-wayland", "--no-tmux"],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        wait_daemon_ready(binary, env, daemon)

        # Bridge smoke: send JSON-RPC notify.status over stdio relay.
        br = subprocess.run(
            [binary, "bridge"],
            input='{"jsonrpc":"2.0","id":1,"method":"notify.status","params":{}}\n',
            env=env,
            text=True,
            capture_output=True,
            timeout=5,
        )
        assert br.returncode == 0, (br.returncode, br.stdout, br.stderr)
        st_rpc = json.loads(br.stdout.strip())
        assert st_rpc["id"] == 1 and "unread" in st_rpc["result"], st_rpc

        run([binary, "send", "-a", "chat", "TUI Hello", "Msg body"], env, check=True)

        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))

        def tty_init():
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)

        tui = subprocess.Popen(
            [binary, "tui"],
            env=env,
            stdin=slave,
            stdout=slave,
            stderr=slave,
            preexec_fn=tty_init,
        )
        os.close(slave)

        captured = bytearray()
        try:
            wait_until(
                lambda: _drain_into(master, captured) and b"TUI Hello" in captured,
                timeout=5.0,
                msg=f"TUI did not render message; got={captured!r}",
            )
            # Switch to Chat view ('v'), verify CHAT banner, mark read ('m'), quit ('q').
            os.write(master, b"v")
            wait_until(
                lambda: _drain_into(master, captured) and b"CHAT" in captured,
                timeout=5.0,
                msg="TUI did not switch to CHAT view",
            )
            os.write(master, b"mq")
            rc = tui.wait(timeout=5)
            assert rc == 0, f"TUI exited with {rc}"
        finally:
            if tui.poll() is None:
                tui.kill()
                tui.wait()
            os.close(master)

        st = run([binary, "status"], env, check=True).stdout
        assert "unread=0" in st, f"expected unread=0 after marking read in TUI, got: {st}"

        daemon.terminate()
        daemon.wait(timeout=5)
        daemon = None
    finally:
        if daemon and daemon.poll() is None:
            daemon.kill()
            daemon.wait()


def _drain_into(fd: int, buf: bytearray) -> bool:
    while select.select([fd], [], [], 0.02)[0]:
        try:
            chunk = os.read(fd, 4096)
        except OSError:
            break
        if not chunk:
            break
        buf.extend(chunk)
    return True


def _fval_u64(n: int) -> bytes:
    if n < 128:
        return bytes([n])
    if n < 256:
        return bytes([0xE0, n])
    return bytes([0xE1]) + n.to_bytes(2, "little")


def _fval_str(s: str) -> bytes:
    b = s.encode("utf-8")
    assert len(b) < 80
    return bytes([0x80 | len(b)]) + b


def _fval_decode(buf: bytes, pos: int = 0):
    b = buf[pos]
    pos += 1
    if b < 0x80:
        return b, pos
    if b < 0xD0:
        ln = b & 0x7F
        raw = buf[pos : pos + ln]
        return raw.decode("utf-8", errors="replace"), pos + ln
    if b < 0xE0:
        return -1 - (b & 0x0F), pos
    if b == 0xE0:
        return buf[pos], pos + 1
    if b == 0xE1:
        return int.from_bytes(buf[pos : pos + 2], "little"), pos + 2
    if b == 0xE2:
        return int.from_bytes(buf[pos : pos + 4], "little"), pos + 4
    if b == 0xE3:
        return int.from_bytes(buf[pos : pos + 8], "little"), pos + 8
    if b == 0xE8:
        ln = buf[pos]
        pos += 1
        return buf[pos : pos + ln].decode("utf-8", errors="replace"), pos + ln
    if b == 0xF0:
        return None, pos
    if b == 0xF9:
        return False, pos
    if b == 0xFA:
        return True, pos
    if b in (0xF1, 0xF2):
        arr = []
        while buf[pos] not in (0xFF, 0xFE):
            v, pos = _fval_decode(buf, pos)
            arr.append(v)
        if buf[pos] == 0xFF:
            pos += 1
        return arr, pos
    if b in (0xF3, 0xF4):
        d = {}
        while buf[pos] not in (0xFF, 0xFE):
            k, pos = _fval_decode(buf, pos)
            v, pos = _fval_decode(buf, pos)
            d[k] = v
        if buf[pos] == 0xFF:
            pos += 1
        return d, pos
    raise ValueError(f"unsupported fval opcode 0x{b:02x} at {pos - 1}")


def _recv_fval_record(sock: socket.socket) -> dict:
    buf = bytearray()
    deadline = time.monotonic() + 5.0
    while time.monotonic() < deadline:
        try:
            rec, end = _fval_decode(bytes(buf), 0)
            return rec
        except IndexError:
            pass
        r, _, _ = select.select([sock], [], [], 0.1)
        if r:
            chunk = sock.recv(4096)
            if not chunk:
                raise AssertionError(f"EOF before complete fval record: {bytes(buf)!r}")
            buf.extend(chunk)
    raise AssertionError(f"timeout reading fval record: {bytes(buf)!r}")


def test_fval_and_jsonrpc_mesh_forwarding(binary: str, root: Path, base_env: dict):
    print("[5/5] Dual JSON-RPC 2.0 / MCP + Part 1 fval::wire notify.sock & ssh-mesh forwarding...")
    rt = root / "rt5"
    rt.mkdir(mode=0o700)
    cfg_dir = root / "cfg5" / "remote-notify"
    cfg_dir.mkdir(parents=True)
    inbox = root / "inbox5"

    mesh_sock = root / "ssh-mesh.sock"
    mesh_listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    mesh_listener.bind(str(mesh_sock))
    mesh_listener.listen(8)
    mesh_listener.settimeout(0.2)

    forwarded_records = []
    stop_mesh = threading.Event()
    mesh_lock = threading.Lock()

    def mesh_serve():
        while not stop_mesh.is_set():
            try:
                conn, _ = mesh_listener.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with conn:
                conn.settimeout(2.0)
                rec = _recv_fval_record(conn)
                with mesh_lock:
                    forwarded_records.append(rec)
                req_id = rec.get(3, 1)
                reply = (
                    b"\xF4"
                    + _fval_u64(1)
                    + _fval_str("")
                    + _fval_u64(2)
                    + _fval_str("")
                    + _fval_u64(3)
                    + _fval_u64(int(req_id))
                    + _fval_u64(6)
                    + b"\xF3"
                    + _fval_str("ok")
                    + b"\xFA\xFF\xFF"
                )
                conn.sendall(reply)

    mesh_thread = threading.Thread(target=mesh_serve, daemon=True)
    mesh_thread.start()

    (cfg_dir / "config").write_text(
        f"""
forward_socket = {mesh_sock}
forward_to = ntfy/alerts
forward_encoding = fval
forward_all = false

[priority>=4]
forward = true
"""
    )

    env = dict(
        base_env,
        XDG_RUNTIME_DIR=str(rt),
        XDG_DATA_HOME=str(root / "data5"),
        XDG_CONFIG_HOME=str(root / "cfg5"),
        HOME=str(root / "home5"),
        REMOTE_NOTIFY_INBOX=str(inbox),
    )
    (root / "home5").mkdir()

    daemon = None
    events_proc = None
    fval_sub = None
    try:
        daemon = subprocess.Popen(
            [binary, "daemon", "--no-dbus", "--no-wayland", "--no-tmux"],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        wait_daemon_ready(binary, env, daemon)
        notify_sock_path = rt / "seat-local" / "notify.sock"
        assert notify_sock_path.is_socket()

        events_proc = subprocess.Popen(
            [binary, "events", "--as-locked-display"],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        st_json = wait_until(
            lambda: _status_has_locked(binary, env, 1),
            timeout=5.0,
            msg="events --as-locked-display did not register locked_displays=1",
        )
        assert st_json["locked_displays"] == 1

        # Open a Part 1 fval::wire subscription directly on seat-local/notify.sock.
        fval_sub = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        fval_sub.connect(str(notify_sock_path))
        sub_wire = (
            b"\xF4"
            + _fval_u64(1)
            + _fval_str("notify")
            + _fval_u64(2)
            + _fval_u64(9)  # method_id 9 = subscribe
            + _fval_u64(3)
            + _fval_u64(5)
            + b"\xFF"
        )
        fval_sub.sendall(sub_wire)
        sub_ack = _recv_fval_record(fval_sub)
        assert sub_ack[3] == 5 and sub_ack[6]["subscribed"] is True, sub_ack

        # Inject JSON-RPC 2.0 notify.send requests using canonical ntfy fields.
        p1 = '{"jsonrpc":"2.0","id":10,"method":"notify.send","params":{"topic":"infra/disk","title":"Low disk on /","message":"95% used","priority":5,"tags":["disk","root"],"app":"monitor","host":"node1"}}\n'
        br1 = subprocess.run(
            [binary, "bridge"],
            input=p1,
            env=env,
            text=True,
            capture_output=True,
            timeout=5,
        )
        assert br1.returncode == 0, (br1.returncode, br1.stderr)
        ack1 = json.loads(br1.stdout.strip())
        assert ack1["jsonrpc"] == "2.0" and ack1["id"] == 10 and ack1["result"]["id"] == 1, ack1

        # Inject low-priority chat alert (priority=3 should NOT forward per [priority>=4]).
        p2 = '{"jsonrpc":"2.0","id":11,"method":"notify.send","params":{"app":"chat","title":"Lunch?","message":"At noon","priority":3}}\n'
        br2 = subprocess.run(
            [binary, "bridge"],
            input=p2,
            env=env,
            text=True,
            capture_output=True,
            timeout=5,
        )
        assert br2.returncode == 0, (br2.returncode, br2.stderr)
        ack2 = json.loads(br2.stdout.strip())
        assert ack2["jsonrpc"] == "2.0" and ack2["id"] == 11 and ack2["result"]["id"] == 2, ack2

        # Inject compact numeric-tag Part 1 fval::wire SendRequest directly on notify.sock (priority=4).
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as fval_cli:
            fval_cli.connect(str(notify_sock_path))
            fval_send = (
                b"\xF4"
                + _fval_u64(1)
                + _fval_str("notify")
                + _fval_u64(2)
                + _fval_u64(1)  # method_id 1 = send
                + _fval_u64(3)
                + _fval_u64(42)
                + _fval_u64(5)
                + b"\xF4"
                + _fval_u64(1)
                + _fval_str("esp32/temp")
                + _fval_u64(2)
                + _fval_str("Temp 42C")
                + _fval_u64(3)
                + _fval_str("Sensor node1")
                + _fval_u64(4)
                + _fval_u64(4)
                + _fval_u64(9)
                + _fval_str("esp32")
                + b"\xFF\xFF"
            )
            fval_cli.sendall(fval_send)
            send_ack = _recv_fval_record(fval_cli)
            assert send_ack[3] == 42 and send_ack[6]["id"] == 3, send_ack

        # Verify JSON-RPC events stream received all 3 notifications/received with canonical ntfy fields.
        ev_buf = bytearray()
        ev_lines = []
        ev_fd = events_proc.stdout.fileno()
        deadline = time.monotonic() + 5.0
        while len(ev_lines) < 3 and time.monotonic() < deadline:
            if select.select([ev_fd], [], [], 0.1)[0]:
                chunk = os.read(ev_fd, 4096)
                if not chunk:
                    break
                ev_buf.extend(chunk)
                while b"\n" in ev_buf:
                    raw_line, rest = ev_buf.split(b"\n", 1)
                    ev_buf = bytearray(rest)
                    if raw_line.strip():
                        ev_lines.append(json.loads(raw_line.decode("utf-8")))
        assert len(ev_lines) == 3, ev_lines
        assert ev_lines[0]["method"] == "notifications/received"
        assert ev_lines[0]["params"]["title"] == "Low disk on /"
        assert ev_lines[0]["params"]["topic"] == "infra/disk"
        assert ev_lines[0]["params"]["priority"] == 5
        assert ev_lines[0]["params"]["event"] == "message"
        assert ev_lines[1]["params"]["title"] == "Lunch?"
        assert ev_lines[2]["params"]["title"] == "Temp 42C"
        assert ev_lines[2]["params"]["topic"] == "esp32/temp"

        # Verify fval::wire subscriber also received native TAGGED notification events.
        fval_ev = _recv_fval_record(fval_sub)
        assert fval_ev[1] == "notify" and fval_ev[2] == "notifications/received", fval_ev
        assert fval_ev[5]["title"] == "Low disk on /" and fval_ev[5]["priority"] == 5

        # Verify MCP lifecycle (initialize, notifications/initialized, tools/list, tools/call).
        mcp_req = "\n".join(
            [
                '{"jsonrpc":"2.0","id":100,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}',
                '{"jsonrpc":"2.0","method":"notifications/initialized"}',
                '{"jsonrpc":"2.0","id":101,"method":"tools/list","params":{}}',
                '{"jsonrpc":"2.0","id":102,"method":"tools/call","params":{"name":"notify.list","arguments":{"unread_only":true,"topic":"infra/disk"}}}',
            ]
        ) + "\n"
        mcp_res = subprocess.run(
            [binary, "bridge"],
            input=mcp_req,
            env=env,
            text=True,
            capture_output=True,
            timeout=5,
        )
        assert mcp_res.returncode == 0, (mcp_res.returncode, mcp_res.stderr)
        mcp_lines = [json.loads(l) for l in mcp_res.stdout.strip().splitlines()]
        assert len(mcp_lines) == 3, mcp_lines  # notifications/initialized emits no reply
        assert mcp_lines[0]["id"] == 100 and mcp_lines[0]["result"]["serverInfo"]["name"] == "remote-notify"
        tool_names = {t["name"] for t in mcp_lines[1]["result"]["tools"]}
        assert {"notify.send", "notify.list", "notify.status"}.issubset(tool_names), tool_names
        listed_via_mcp = mcp_lines[2]["result"]["structuredContent"]["messages"]
        assert len(listed_via_mcp) == 1 and mcp_lines[2]["result"]["isError"] is False
        assert listed_via_mcp[0]["topic"] == "infra/disk" and listed_via_mcp[0]["priority"] == 5

        # Verify selective fval::wire UDS forwarding to mock ssh-mesh (only priority>=4 -> IDs 1 and 3).
        wait_until(
            lambda: len(forwarded_records) == 2,
            timeout=5.0,
            msg=f"expected 2 forwarded fval records, got {len(forwarded_records)}: {forwarded_records}",
        )
        time.sleep(0.2)
        with mesh_lock:
            assert len(forwarded_records) == 2, f"unexpected extra forwards: {forwarded_records}"
            fw = list(forwarded_records)
        fw_titles = {r[5]["title"]: r for r in fw}
        assert set(fw_titles.keys()) == {"Low disk on /", "Temp 42C"}, fw_titles
        for rec in fw:
            assert rec[1] == "notify" and rec[2] == "send" and rec[9] == "ntfy/alerts", rec

        # Verify list --json prints canonical ntfy fields for all 3 stored notifications.
        listed_json = run([binary, "list", "--json"], env, check=True).stdout.strip().splitlines()
        assert len(listed_json) == 3, listed_json
        objs = [json.loads(l) for l in listed_json]
        assert {o["title"] for o in objs} == {"Low disk on /", "Lunch?", "Temp 42C"}
        assert all(o["event"] == "message" for o in objs)

        fval_sub.close()
        fval_sub = None
        events_proc.terminate()
        events_proc.wait(timeout=5)
        events_proc = None
        daemon.terminate()
        daemon.wait(timeout=5)
        daemon = None
    finally:
        stop_mesh.set()
        mesh_listener.close()
        if fval_sub:
            fval_sub.close()
        for p in (events_proc, daemon):
            if p and p.poll() is None:
                p.kill()
                p.wait()


def _status_has_locked(binary: str, env: dict, expected: int):
    res = run([binary, "status", "--json"], env)
    if res.returncode != 0:
        return None
    data = json.loads(res.stdout)
    return data if data.get("locked_displays") == expected else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    args = parser.parse_args()
    binary = str(Path(args.binary).resolve(strict=True))

    base_env = {"PATH": os.environ["PATH"]}
    with tempfile.TemporaryDirectory(prefix="remote-notify-smoke-") as tmp:
        root = Path(tmp)
        test_dbus_and_maildir(binary, root, base_env)
        test_locked_display_and_wayland_fallback(binary, root, base_env)
        test_tmux_detection_and_injection_safety(binary, root, base_env)
        test_tui_pty_and_bridge(binary, root, base_env)
        test_fval_and_jsonrpc_mesh_forwarding(binary, root, base_env)
    print("ALL remote-notify SMOKE TESTS PASSED")


if __name__ == "__main__":
    main()
