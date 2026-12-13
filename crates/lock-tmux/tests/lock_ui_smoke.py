#!/usr/bin/env python3
"""End-to-end PTY security and lifecycle smoke test for `lock-tmux`.

Run as a regular user:
    python3 crates/lock-tmux/tests/lock_ui_smoke.py target/debug/lock-tmux [TMUX_BIN]
"""

import base64
import fcntl
import hashlib
import os
from pathlib import Path
import pty
import select
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import time


def controlling_terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def open_pty_process(argv, env, rows=24, cols=100):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    proc = subprocess.Popen(
        argv,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        preexec_fn=controlling_terminal,
        env=env,
    )
    os.close(slave)
    return master, proc


def drain_pty(fd, duration=0.15):
    out = b""
    deadline = time.monotonic() + duration
    while True:
        rem = deadline - time.monotonic()
        if rem <= 0:
            break
        if select.select([fd], [], [], rem)[0]:
            try:
                chunk = os.read(fd, 65536)
                if not chunk:
                    break
                out += chunk
            except OSError:
                break
    return out


def read_until(fd, marker, timeout=8.0):
    data = b""
    deadline = time.monotonic() + timeout
    while marker not in data:
        rem = deadline - time.monotonic()
        if rem <= 0:
            raise AssertionError(f"timeout waiting for {marker!r}; got tail: {data[-600:]!r}")
        if select.select([fd], [], [], min(rem, 0.2))[0]:
            chunk = os.read(fd, 65536)
            if not chunk:
                raise AssertionError(f"EOF waiting for {marker!r}; got tail: {data[-600:]!r}")
            data += chunk
    return data


def write_pin_fixture(config_home: Path, pin: str):
    d = config_home / "remote-unlock"
    d.mkdir(parents=True, mode=0o700)
    salt = b"0123456789abcdef"
    dk = hashlib.scrypt(pin.encode(), salt=salt, n=1 << 10, r=8, p=1, dklen=32)
    b64 = lambda b: base64.b64encode(b).decode().rstrip("=")
    phc = f"$scrypt$ln=10,r=8,p=1${b64(salt)}${b64(dk)}\n"
    p = d / "pin.hash"
    p.write_text(phc)
    os.chmod(p, 0o600)


def find_ui_socket(runtime: Path, timeout=5.0) -> Path:
    base = runtime / "seat-local"
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if base.exists():
            socks = sorted(base.glob("lock-tmux-*/ui.sock"))
            if socks:
                return socks[-1]
        time.sleep(0.05)
    raise AssertionError("locked UI tmux socket never appeared")


def tmux_out(tmux_bin: str, sock: Path, *args, env=None) -> str:
    clean_env = dict(env or os.environ)
    clean_env.pop("TMUX", None)
    clean_env.pop("TMUX_PANE", None)
    return subprocess.check_output(
        [tmux_bin, "-S", str(sock), *args],
        env=clean_env,
        text=True,
        stderr=subprocess.PIPE,
    )


def wait_tmux_predicate(tmux_bin: str, sock: Path, fn, desc: str, timeout=5.0, pty_fd=None):
    deadline = time.monotonic() + timeout
    last_err = None
    while time.monotonic() < deadline:
        if pty_fd is not None and select.select([pty_fd], [], [], 0.02)[0]:
            try:
                os.read(pty_fd, 65536)
            except OSError:
                pass
        try:
            res = fn()
            if res:
                return res
        except Exception as e:
            last_err = e
        time.sleep(0.05)
    raise AssertionError(f"timeout waiting for {desc} (last_err={last_err})")


def test_full_lifecycle_and_security(binary: str, tmux_bin: str):
    with tempfile.TemporaryDirectory(prefix="lock-tmux-smoke-") as td:
        root = Path(td)
        runtime = root / "run"
        config = root / "cfg"
        home = root / "home"
        runtime.mkdir(mode=0o700)
        config.mkdir(mode=0o700)
        home.mkdir(mode=0o700)
        write_pin_fixture(config, "1234")

        user_sock = root / "user-tmux.sock"
        status_sock = root / "status.sock"
        term_sock = root / "term.sock"
        unlock_sock = root / "unlock.sock"

        env = dict(
            os.environ,
            XDG_RUNTIME_DIR=str(runtime),
            XDG_CONFIG_HOME=str(config),
            HOME=str(home),
            TERM="xterm-256color",
        )
        env.pop("TMUX", None)
        env.pop("TMUX_PANE", None)

        notify_script = (
            "import os, time; "
            "print('NOTIFY_PANE_READY TMUX=' + repr(os.environ.get('TMUX')), flush=True); "
            "time.sleep(120)"
        )

        master, proc = open_pty_process(
            [
                binary,
                "run",
                "--tmux-bin", tmux_bin,
                "--user-socket", str(user_sock),
                "--user-config", "/dev/null",
                "--user-session", "work",
                "--status-socket", str(status_sock),
                "--term-socket", str(term_sock),
                "--test-unlock-sock", str(unlock_sock),
                "--notify-cmd", sys.executable,
                "--notify-arg", "-c",
                "--notify-arg", notify_script,
            ],
            env=env,
        )

        try:
            # 1. Locked UI starts with protected status bar and Window 0 Lock Screen.
            initial = read_until(master, b"PIN:")
            assert b"LOCAL LOCK SCREEN" in initial
            assert b"LOCKED" in initial
            assert b"SCREEN:OFF" in initial
            assert b"MIC:OFF" in initial
            assert b"MSG:0" in initial

            ui_sock = find_ui_socket(runtime)

            # Verify no dangerous bindings exist in any key table.
            keys = tmux_out(tmux_bin, ui_sock, "list-keys", env=env)
            for forbidden in (
                "command-prompt",
                "new-window",
                "split-window",
                "detach-client",
                "suspend-client",
                "copy-mode",
                "choose-tree",
                "display-menu",
                "run-shell",
                "MouseDown",
            ):
                assert forbidden not in keys, f"forbidden binding present: {forbidden}\n{keys}"

            # 2. Attempt keyboard breakouts (command prompt, new window, split, detach, copy-mode, choose-tree).
            for chord in (b"\x1d:", b"\x1dc", b'\x1d"', b"\x1d%", b"\x1dd", b"\x1d[", b"\x1dw", b"\x1d?", b"\x1d\x1a"):
                os.write(master, chord)
                time.sleep(0.03)
            drain_pty(master, 0.25)

            windows = tmux_out(tmux_bin, ui_sock, "list-windows", "-F", "#{window_index}:#{window_name}:#{window_panes}", env=env).splitlines()
            assert windows == ["0:lock:1", "1:remote:1", "2:notify:1"], windows
            clients = tmux_out(tmux_bin, ui_sock, "list-clients", "-F", "#{client_tty}", env=env).strip()
            assert clients, "client detached unexpectedly after breakout attempts"

            # 3. Switch to Window 2 (notify) and verify TMUX env was stripped by exec-pane.
            os.write(master, b"\x1d2")
            notify_out = read_until(master, b"NOTIFY_PANE_READY TMUX=None")
            assert b"TMUX=None" in notify_out

            # 4. Switch to Window 1 (remote term-pane) and test remote PTY + escape/status protection.
            os.write(master, b"\x1d1")
            read_until(master, b"REMOTE PTY (READ-ONLY)")

            # Connect a remote PTY sender via lock-common::term framing.
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                s.settimeout(5)
                s.connect(str(term_sock))
                hdr = s.recv(9)
                assert len(hdr) == 9 and hdr[0] == 2, hdr
                rows, cols = struct.unpack("!HH", hdr[5:9])
                assert rows == 23 and cols == 100, f"expected 23x100 (status row reserved), got {rows}x{cols}"

                # Wait for status bar to show SCREEN:MASTER.
                wait_tmux_predicate(
                    tmux_bin,
                    ui_sock,
                    lambda: tmux_out(tmux_bin, ui_sock, "show-option", "-gqv", "@screen_state", env=env).strip() == "MASTER",
                    "@screen_state == MASTER",
                    pty_fd=master,
                )

                # Send malicious escapes (RIS, cursor top-left spoof, DCS passthrough, rename) + payload.
                payload = (
                    b"\x1bc"
                    b"\x1b[1;1HSPOOF_BAR"
                    b"\x1bPtmux;\x1b\x1b]2;SPOOF_TITLE\x07\x1b\\"
                    b"\x1bkEVIL_NAME\x1b\\"
                    b"REMOTE_PAYLOAD_OK\r\n"
                )
                s.sendall(struct.pack("!BI", 1, len(payload)) + payload)
                read_until(master, b"REMOTE_PAYLOAD_OK")

                # Window name must NOT have changed, and status bar must still show SCREEN:MASTER.
                wname = tmux_out(tmux_bin, ui_sock, "display-message", "-p", "-t", "ui:1", "#{window_name}", env=env).strip()
                assert wname == "remote", f"pane renamed window to {wname!r}"
                assert tmux_out(tmux_bin, ui_sock, "show-option", "-gqv", "@screen_state", env=env).strip() == "MASTER"
                # Verify input is disabled on Window 1.
                inp_flag = tmux_out(tmux_bin, ui_sock, "display-message", "-p", "-t", "ui:1.0", "#{pane_input_off}", env=env).strip()
                assert inp_flag == "1", f"expected remote pane input disabled, got {inp_flag!r}"

            # After remote disconnects, status must return to SCREEN:OFF.
            wait_tmux_predicate(
                tmux_bin,
                ui_sock,
                lambda: tmux_out(tmux_bin, ui_sock, "show-option", "-gqv", "@screen_state", env=env).strip() == "OFF",
                "@screen_state == OFF after disconnect",
                pty_fd=master,
            )

            # 5. External status CLI + format-injection defense.
            subprocess.check_call(
                [binary, "status", "--socket", str(status_sock), "--mic", "LIVE", "--unread", "7"],
                env=env,
            )
            wait_tmux_predicate(
                tmux_bin,
                ui_sock,
                lambda: tmux_out(tmux_bin, ui_sock, "show-option", "-gqv", "@mic_state", env=env).strip() == "LIVE"
                and tmux_out(tmux_bin, ui_sock, "show-option", "-gqv", "@notify_unread", env=env).strip() == "7",
                "status bar MIC:LIVE + MSG:7",
                pty_fd=master,
            )

            pwn_file = root / "pwned"
            bad_cli = subprocess.run(
                [binary, "status", "--socket", str(status_sock), "--mic", f"#(touch {pwn_file})"],
                env=env,
                capture_output=True,
            )
            assert bad_cli.returncode != 0, "status CLI accepted format injection!"
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                s.connect(str(status_sock))
                s.sendall(f"mic=#(touch {pwn_file})\n".encode())
            time.sleep(0.2)
            assert not pwn_file.exists(), "format injection executed!"
            assert tmux_out(tmux_bin, ui_sock, "show-option", "-gqv", "@mic_state", env=env).strip() == "LIVE"

            # 6. Fail-closed test: kill locked UI tmux server WITHOUT unlocking.
            old_sock = ui_sock
            subprocess.run([tmux_bin, "-S", str(old_sock), "kill-server"], env=env, check=False)
            assert not user_sock.exists(), "FAIL OPEN: user tmux started after UI tmux crash!"
            read_until(master, b"LOCAL LOCK SCREEN", timeout=8.0)
            ui_sock = wait_tmux_predicate(
                tmux_bin,
                old_sock,
                lambda: (
                    socks[-1]
                    if (socks := sorted((runtime / "seat-local").glob("lock-tmux-*/ui.sock")))
                    and socks[-1] != old_sock
                    else None
                ),
                "restarted locked UI tmux socket",
                pty_fd=master,
            )
            assert not user_sock.exists(), "FAIL OPEN: user tmux exists after restart!"

            # 7. Switch to Window 0, enter wrong PIN -> rejected, then valid PIN -> attach user tmux!
            os.write(master, b"\x1d0")
            drain_pty(master, 0.2)
            os.write(master, b"9999\r")
            read_until(master, b"Not accepted")
            assert not user_sock.exists(), "wrong PIN unlocked!"

            # Wait past 1s throttle backoff, then enter valid PIN 1234.
            time.sleep(1.2)
            os.write(master, b"1234\r")

            # Wait for user tmux server to attach with session `work`.
            wait_tmux_predicate(
                tmux_bin,
                user_sock,
                lambda: user_sock.exists()
                and bool(tmux_out(tmux_bin, user_sock, "list-clients", "-F", "#{session_name}", env=env).strip()),
                "user tmux attached after PIN",
                timeout=8.0,
                pty_fd=master,
            )
            drain_pty(master, 0.3)

            # Verify full shell capability inside user tmux!
            os.write(master, b"echo USER_TMUX_SHELL_OK\r")
            read_until(master, b"USER_TMUX_SHELL_OK")

            # Detach from user tmux (Ctrl-b d) -> MUST immediately re-lock into locked UI tmux!
            os.write(master, b"\x02d")
            read_until(master, b"LOCAL LOCK SCREEN", timeout=8.0)

            # Verify user tmux session is STILL alive in background (zero attached clients).
            assert tmux_out(tmux_bin, user_sock, "list-clients", env=env).strip() == ""
            assert "work" in tmux_out(tmux_bin, user_sock, "list-sessions", "-F", "#{session_name}", env=env)

            # 8. Remote unlock via unlock_sock -> reattaches the SAME user tmux session!
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                s.settimeout(5)
                s.connect(str(unlock_sock))
                s.sendall(b"unlock\n")
                assert s.recv(16) == b"ok\n"

            wait_tmux_predicate(
                tmux_bin,
                user_sock,
                lambda: bool(tmux_out(tmux_bin, user_sock, "list-clients", "-F", "#{session_name}", env=env).strip()),
                "user tmux reattached after remote unlock",
                timeout=8.0,
                pty_fd=master,
            )
            # Confirm the previous shell output is still in the reattached user tmux pane!
            pane_text = tmux_out(tmux_bin, user_sock, "capture-pane", "-p", "-t", "work", env=env)
            assert "USER_TMUX_SHELL_OK" in pane_text, pane_text

            print("PASS: locked UI security, status bar protection, fail-closed restart, PIN + remote unlock handoff, and re-lock")
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
            os.close(master)
            subprocess.run([tmux_bin, "-S", str(user_sock), "kill-server"], env=env, capture_output=True)


def test_interactive_remote_prefix_escape(binary: str, tmux_bin: str):
    """Verify Window 1 --remote-cmd receives literal prefix via `<prefix> <prefix>`
    while `<prefix> 0` switches cleanly back to the Lock Screen."""
    with tempfile.TemporaryDirectory(prefix="lock-tmux-escape-") as td:
        root = Path(td)
        runtime = root / "run"
        config = root / "cfg"
        home = root / "home"
        runtime.mkdir(mode=0o700)
        config.mkdir(mode=0o700)
        home.mkdir(mode=0o700)
        write_pin_fixture(config, "1234")

        env = dict(
            os.environ,
            XDG_RUNTIME_DIR=str(runtime),
            XDG_CONFIG_HOME=str(config),
            HOME=str(home),
            TERM="xterm-256color",
        )
        env.pop("TMUX", None)
        env.pop("TMUX_PANE", None)

        echo_script = (
            "import os, sys, tty, termios\n"
            "fd = 0\n"
            "old = termios.tcgetattr(fd)\n"
            "tty.setraw(fd)\n"
            "os.write(1, b'INTERACTIVE_REMOTE_READY\\r\\n')\n"
            "try:\n"
            "  while True:\n"
            "    b = os.read(fd, 1)\n"
            "    if not b: break\n"
            "    os.write(1, f'GOT:{b[0]:02x}\\r\\n'.encode())\n"
            "finally:\n"
            "  termios.tcsetattr(fd, termios.TCSADRAIN, old)\n"
        )

        master, proc = open_pty_process(
            [
                binary,
                "run",
                "--tmux-bin", tmux_bin,
                "--user-socket", str(root / "user.sock"),
                "--user-config", "/dev/null",
                "--status-socket", str(root / "status.sock"),
                "--remote-cmd", sys.executable,
                "--remote-arg", "-c",
                "--remote-arg", echo_script,
                "--once",
            ],
            env=env,
        )
        try:
            read_until(master, b"LOCAL LOCK SCREEN")
            # Switch to Window 1 (interactive remote command).
            os.write(master, b"\x1d1")
            read_until(master, b"INTERACTIVE_REMOTE_READY")

            # Send double prefix (Ctrl-] Ctrl-]) -> remote receives literal 0x1d!
            os.write(master, b"\x1d\x1d")
            read_until(master, b"GOT:1d")

            # Send normal key 'A' -> remote receives 0x41.
            os.write(master, b"A")
            read_until(master, b"GOT:41")

            # Switch back to Window 0 Lock Screen via Ctrl-] 0, unlock, detach -> clean --once exit!
            os.write(master, b"\x1d0")
            read_until(master, b"LOCAL LOCK SCREEN")
            os.write(master, b"1234\r")
            user_sock = root / "user.sock"
            wait_tmux_predicate(
                tmux_bin,
                user_sock,
                lambda: user_sock.exists()
                and bool(tmux_out(tmux_bin, user_sock, "list-clients", env=env).strip()),
                "user tmux attached in --once test",
                pty_fd=master,
            )
            drain_pty(master, 0.2)
            os.write(master, b"\x02d")
            assert proc.wait(timeout=8) == 0, "run --once did not exit 0 on detach"
            print("PASS: interactive remote PTY prefix forwarding (Ctrl-] Ctrl-] -> 0x1d) and --once exit")
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=5)
            os.close(master)
            subprocess.run([tmux_bin, "-S", str(root / "user.sock"), "kill-server"], env=env, capture_output=True)


if __name__ == "__main__":
    binary = sys.argv[1]
    tmux_bin = sys.argv[2] if len(sys.argv) > 2 else shutil.which("tmux")
    assert tmux_bin, "tmux binary not found"
    test_full_lifecycle_and_security(binary, tmux_bin)
    test_interactive_remote_prefix_escape(binary, tmux_bin)
