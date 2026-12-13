"""Run as a regular user: python3 crates/lock-console/tests/preview_smoke.py PATH_TO_BINARY."""

import fcntl
import os
from pathlib import Path
import pty
import select
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import time


def read_until(fd, marker):
    data = b""
    deadline = time.monotonic() + 5
    while marker not in data:
        if not select.select([fd], [], [], max(0, deadline - time.monotonic()))[0]:
            raise AssertionError((marker, data))
        chunk = os.read(fd, 4096)
        if not chunk:
            raise AssertionError((marker, data))
        data += chunk
    return data


def controlling_terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def on_pty(binary, command, env):
    master, slave = pty.openpty()
    saved = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    process = subprocess.Popen(
        [binary, *command], stdin=slave, stdout=slave, stderr=slave,
        preexec_fn=controlling_terminal, env=env,
    )
    os.close(slave)
    return master, process, saved


def main(binary):
    assert os.getuid() != 0, "run as a regular user"
    with tempfile.TemporaryDirectory() as runtime:
        env = dict(os.environ, XDG_RUNTIME_DIR=runtime)
        master, preview, saved = on_pty(binary, ["run"], env)
        try:
            assert b"LOCKED" not in read_until(master, b"Waiting for share-send")
            state = Path(runtime) / "seat-local"
            endpoint = state / "console-share.sock"
            inode = endpoint.stat().st_ino
            for command, message in [
                (["run"], b"bind separate console sharing socket"),
                (["lock", "--share"], b"foreground controlling Linux VT"),
            ]:
                other_master, other, _ = on_pty(binary, command, env)
                try:
                    assert other.wait(timeout=5) != 0
                    read_until(other_master, message)
                    assert endpoint.stat().st_ino == inode
                finally:
                    other.kill()
                    other.wait()
                    os.close(other_master)
            assert list(state.iterdir()) == [endpoint]
            for key, status in [(b"v", b"VIEW ONLY"), (b"i", b"KEYS SENT TO CONTROLLER")]:
                with subprocess.Popen(
                    [binary, "share-send"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE, env=env,
                ) as sender:
                    try:
                        pending = read_until(master, b"v: view only")
                        assert b"LOCKED" not in pending
                        os.write(master, key)
                        read_until(master, status)
                        sender.stdin.write(b"\x1b]52;demo\x07\n")
                        sender.stdin.flush()
                        screen = read_until(master, b"| ]52;demo")
                        assert b"\x1b]52" not in screen and b"\x07" not in screen
                        os.write(master, b"hello\r")
                        if key == b"i":
                            assert read_until(sender.stdout.fileno(), b"hello\n") == b"hello\n"
                            sender.stdin.close()  # EOF detaches
                        else:
                            os.write(master, b"\x1b")  # Esc detaches
                        read_until(master, b"Waiting for share-send")
                        assert sender.wait(timeout=5) == 0
                        assert not sender.stdout.read()
                    finally:
                        sender.kill()
            os.write(master, b"\x1b")
            read_until(master, b"\x1b[?1049l\x1b[0m\x1b[?25h")
            assert preview.wait(timeout=5) == 0
            assert termios.tcgetattr(master) == saved
            assert not list(state.iterdir())
        finally:
            preview.kill()
            preview.wait()
            os.close(master)
    print("console preview PTY smoke passed")


def passive(binary):
    with tempfile.TemporaryDirectory() as runtime:
        env = dict(os.environ, XDG_RUNTIME_DIR=runtime)
        master, preview, saved = on_pty(binary, ["run", "--passive-display"], env)
        state = Path(runtime) / "seat-local"
        endpoint = state / "display-preview.sock"
        try:
            assert b"LOCKED" not in read_until(master, b"Waiting for SSH sender")
            assert list(state.iterdir()) == [endpoint]
            for text in (b"FIRST\x1b[1;1H", b"SECOND"):
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sender:
                    sender.connect(str(endpoint))
                    sender.sendall(struct.pack("!I", len(text)) + text)
                    screen = read_until(master, text.replace(b"\x1b", b"?"))
                    assert b"\x1b[1;1HFIRST" not in screen
                    os.write(master, b"not forwarded\r")
                    assert not select.select([sender], [], [], 0.15)[0]
                assert b"FIRST" not in read_until(master, b"Waiting for SSH sender")
                assert list(state.iterdir()) == [endpoint]
            os.write(master, b"\x1b")
            assert preview.wait(timeout=5) == 0
            assert termios.tcgetattr(master) == saved
            assert not list(state.iterdir())
        finally:
            preview.kill()
            preview.wait()
            os.close(master)
    print("passive console preview PTY smoke passed")


if __name__ == "__main__":
    main(sys.argv[1])
    passive(sys.argv[1])
