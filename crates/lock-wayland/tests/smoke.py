#!/usr/bin/env python3
"""Only disposable headless labwc; never connects to an existing session."""
import os
import fcntl
from pathlib import Path
import pty
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import termios
import time


def wait_line(proc, expected, timeout=30):
    end = time.monotonic() + timeout
    line = b""
    seen = []
    while time.monotonic() < end:
        if select.select([proc.stdout], [], [], 0.1)[0]:
            # Do not mix select with TextIOWrapper read-ahead: ACCEPTED and
            # UNLOCKED can arrive in one write and leave the latter buffered.
            byte = os.read(proc.stdout.fileno(), 1)
            if not byte:
                raise AssertionError(f"client exited before {expected}, code={proc.poll()}")
            line += byte
            if byte == b"\n":
                text = line.decode()
                seen.append(text.strip())
                if "INPUT_READY" in text:
                    proc.test_input_ready = True
                transcript = getattr(proc, "test_transcript", None)
                if transcript:
                    with transcript.open("a") as log:
                        log.write(text)
                if expected in text:
                    return text
                line = b""
    raise AssertionError(f"timeout waiting for {expected}; stdout={seen!r}; code={proc.poll()}")


def test_runtime():
    parent = Path("/run/user")
    runtime = parent / str(os.geteuid())
    if not parent.is_mount() or not (parent / ".remote-unlock-test").is_file():
        raise SystemExit("Run with a private /run/user mount (see docs/building.md)")
    if os.geteuid() == 0 or not runtime.is_dir() or any(runtime.iterdir()):
        raise SystemExit("Expected an empty runtime directory for the non-root test UID")
    return runtime


def main():
    binary = str(Path(sys.argv[1]).resolve())
    unlock_bin = str(Path(binary).with_name("unlock"))
    standalone = Path(binary).parent / "examples/wayland-standalone"
    binary = Path(binary).with_name("barctl")
    for tool in ("labwc", "wtype"):
        if not shutil.which(tool):
            raise SystemExit(f"BLOCKED: missing {tool}; use nix develop")
    with tempfile.TemporaryDirectory(prefix="lock-wayland-") as tmp:
        root = Path(tmp)
        runtime = test_runtime()
        runtime.chmod(0o750)
        config = root / "labwc"
        config.mkdir()
        # Explicit empty hooks/config avoid sourcing user or system autostarts.
        for name in ("autostart", "environment", "shutdown"):
            (config / name).write_text("")
        (config / "rc.xml").write_text("<labwc_config/>")
        env = {"PATH": os.environ["PATH"]}
        env.update(
            XDG_RUNTIME_DIR=str(runtime),
            XDG_CONFIG_HOME=str(root / "config"),
            XDG_CONFIG_DIRS=str(root / "empty"),
            HOME=str(root),
            WLR_BACKENDS="headless",
            WLR_HEADLESS_OUTPUTS="2",
            WLR_RENDERER="pixman",
            LIBGL_ALWAYS_SOFTWARE="1",
        )
        # Explicit init through a disposable terminal. Fixture password is never
        # passed in argv/environment or printed.
        fixture = b"headless fixture only 7h2!"
        master, slave = pty.openpty()
        def terminal():
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)
        init = subprocess.Popen([unlock_bin, "pin"], env=env, stdin=slave, stdout=slave, stderr=slave, preexec_fn=terminal)
        os.close(slave)
        data = b""
        end = time.monotonic() + 60
        sent = 0
        while init.poll() is None and time.monotonic() < end:
            if select.select([master], [], [], 0.1)[0]:
                try:
                    data += os.read(master, 4096)
                except OSError:
                    break
                if sent == 0 and b"New local PIN/passphrase:" in data:
                    os.write(master, fixture + b"\n")
                    sent = 1
                if sent == 1 and b"Repeat PIN/passphrase:" in data:
                    os.write(master, fixture + b"\n")
                    sent = 2
        os.close(master)
        if init.wait(timeout=10) != 0:
            raise AssertionError("fixture initialization failed")
        compositor_log = open(root / "labwc.log", "w+")
        compositor = subprocess.Popen(
            ["labwc", "-d", "-C", str(config)], env=env,
            stdout=compositor_log, stderr=subprocess.STDOUT,
        )
        clients = []
        client_logs = []

        def client(*args, pass_fds=(), command="lock"):
            log = open(root / f"client-{len(clients)}.log", "w+")
            client_logs.append(log)
            proc = subprocess.Popen(
                [standalone, command, *args], env=env,
                stdout=subprocess.PIPE, stderr=log,
                text=True, bufsize=1, pass_fds=pass_fds,
            )
            proc.test_transcript = root / f"client-{len(clients)}-stdout.log"
            clients.append(proc)
            return proc

        input_ready = set()

        def type_password(password):
            # wtype installs its keyboard before reading stdin. Hold the text
            # until this lock has actually received keyboard focus, not merely
            # ext-session-lock.locked (which can precede mapping/focus).
            keyboard_env = dict(env, WAYLAND_DISPLAY="wayland-0")
            keyboard = subprocess.Popen(
                ["wtype", "-", "-k", "Return"], stdin=subprocess.PIPE,
                env=keyboard_env,
            )
            try:
                if locker not in input_ready and not getattr(locker, "test_input_ready", False):
                    wait_line(locker, "INPUT_READY")
                input_ready.add(locker)
                keyboard.communicate(input=password, timeout=10)
                assert keyboard.returncode == 0
            finally:
                if keyboard.poll() is None:
                    keyboard.kill()
                keyboard.wait()

        try:
            deadline = time.monotonic() + 15
            while not list(runtime.glob("wayland-*")):
                if compositor.poll() is not None or time.monotonic() > deadline:
                    compositor_log.seek(0)
                    raise AssertionError("headless labwc startup failed:\n" + compositor_log.read())
                time.sleep(0.05)
            sockets = [p for p in runtime.glob("wayland-*") if not p.name.endswith(".lock")]
            assert any(p.name == "wayland-0" for p in sockets)
            assert "WAYLAND_DISPLAY" not in env
            credential = root / "config/remote-unlock/pin.hash"
            saved = credential.read_bytes()
            credential.unlink()
            private = runtime / "seat-local"
            assert subprocess.run([binary, "unlock"], env=env, capture_output=True).returncode != 0
            assert not private.exists(), "unlock created a missing endpoint directory"
            private.mkdir(mode=0o700)
            endpoint = private / "lock.sock"
            # Default has no credential dependency and ignores all keyboard
            # authentication. Invalid endpoints must refuse before requesting lock.
            for options in ((), ("--service-fd", "999999")):
                endpoint.write_text("conflicting pathname")
                refused = client(*options)
                stdout, _ = refused.communicate(timeout=5)
                assert refused.returncode != 0
                assert "LOCKED" not in stdout
                assert endpoint.read_text() == "conflicting pathname"
                endpoint.unlink()
            runtime.chmod(0o770)
            refused = client()
            stdout, _ = refused.communicate(timeout=5)
            assert refused.returncode != 0 and "LOCKED" not in stdout
            runtime.chmod(0o750)
            locker = client()
            assert "same-UID local command" in wait_line(locker, "Unlock:")
            assert "outputs=2" in wait_line(locker, "LOCKED")
            competitor = client()
            assert competitor.wait(timeout=10) != 0
            type_password(b"arbitrary keys")
            time.sleep(0.5)
            assert locker.poll() is None, "keyboard unlocked passwordless lock"
            subprocess.run([binary, "unlock"], env=env, capture_output=True, check=True, timeout=5)
            wait_line(locker, "UNLOCKED")
            assert locker.wait(timeout=5) == 0
            assert not endpoint.exists()
            assert runtime.stat().st_mode & 0o7777 == 0o750
            assert private.stat().st_mode & 0o7777 == 0o700
            print("PASS: no-credential default, endpoint failures refuse lock, keyboard ignored, same-UID unlock")

            display = private / "display.sock"
            keyboard_env = dict(env, WAYLAND_DISPLAY="wayland-0")

            def press(key, target=None):
                target = locker if target is None else target
                # Install the virtual keyboard and wait for lock-surface focus
                # before the first press, just as for passphrase entry.
                with subprocess.Popen(
                    ["wtype", "-", "-k", key], stdin=subprocess.PIPE, env=keyboard_env
                ) as keyboard:
                    try:
                        if target not in input_ready and not getattr(target, "test_input_ready", False):
                            wait_line(target, "INPUT_READY")
                        input_ready.add(target)
                        keyboard.communicate(input=b"", timeout=5)
                        assert keyboard.returncode == 0
                    finally:
                        if keyboard.poll() is None:
                            keyboard.kill()

            def wait_display(present, path=display, target=None):
                target = locker if target is None else target
                deadline = time.monotonic() + 5
                while path.exists() != present:
                    assert target.poll() is None, "display client exited unexpectedly"
                    assert time.monotonic() < deadline, f"{path.name} present={path.exists()}"
                    time.sleep(0.05)

            preview_path = private / "display-preview.sock"
            refused = client("--password", command="run")
            assert refused.wait(timeout=5) != 0
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as reserved:
                reserved.bind(str(display))
                reserved.listen()
                inode = display.stat().st_ino
                preview = client(command="run")
                wait_line(preview, "PREVIEW_INPUT_READY")
                assert not preview_path.exists(), "preview receiver opened without local consent"
                assert not endpoint.exists(), "preview bound an unlock endpoint"
                press("F2", preview)
                wait_display(True, preview_path, preview)
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sender:
                    sender.connect(str(preview_path))
                    sender.sendall(b"\x00\x00\x00\x05hello")
                    # A separate client can acquire a real lock while preview is live.
                    locker = client()
                    wait_line(locker, "LOCKED")
                    assert preview.poll() is None
                    assert display.stat().st_ino == inode
                    subprocess.run([binary, "unlock"], env=env, capture_output=True, check=True, timeout=5)
                    assert locker.wait(timeout=5) == 0
                wait_display(False, preview_path, preview)
                assert not endpoint.exists() and display.stat().st_ino == inode
                preview.terminate()
                stdout, _ = preview.communicate(timeout=5)
                assert "LOCKED" not in stdout and "Unlock:" not in stdout
            display.unlink()
            print("PASS: preview requires consent, isolates sockets, and does not lock the compositor")

            locker = client("--remote-display")
            wait_line(locker, "LOCKED")
            assert not display.exists(), "receiver opened without local consent"
            press("F2")
            wait_display(True)
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sender:
                sender.connect(str(display))
                sender.sendall(b"\x00\x00\x00\x05hello")
                press("Escape")
                wait_display(False)
            press("F2")
            wait_display(True)
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sender:
                sender.connect(str(display))
                sender.sendall(b"\x00\x00\x10\x01")  # invalid: 4097 bytes
                wait_display(False)
            press("F2")
            wait_display(True)
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sender:
                sender.connect(str(display))
                sender.sendall(b"\x00\x00\x00\x07unlock\n")
            wait_display(False)
            press("F2")
            wait_display(True)
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sender:
                sender.connect(str(display))
                assert locker.poll() is None
                subprocess.run([binary, "unlock"], env=env, capture_output=True, check=True, timeout=5)
                wait_line(locker, "UNLOCKED")
                assert locker.wait(timeout=5) == 0
            assert not display.exists()
            print("PASS: local Remote Display consent, Escape/disconnect, frame bound, independent unlock")

            passive_preview = private / "display-preview.sock"
            passive_lock = private / "display.sock"
            preview = client("--passive-display", command="run")
            wait_display(True, passive_preview, preview)
            assert not endpoint.exists()
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sender:
                sender.connect(str(passive_preview))
                sender.sendall(b"\x00\x00\x00\x04left")
                locker = client("--passive-display")
                wait_line(locker, "LOCKED")
                wait_display(True, passive_lock)
                for frame in (b"right", b"right again"):
                    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as lock_sender:
                        lock_sender.connect(str(passive_lock))
                        lock_sender.sendall(len(frame).to_bytes(4, "big") + frame)
                        time.sleep(0.55)  # allow acceptance and decoding
                    time.sleep(0.3)  # allow disconnect detection
                    assert passive_lock.exists() and locker.poll() is None
                subprocess.run([binary, "unlock"], env=env, capture_output=True, check=True, timeout=5)
                assert locker.wait(timeout=5) == 0
                assert not passive_lock.exists() and passive_preview.exists()
            preview.terminate()
            preview.communicate(timeout=5)
            print("PASS: separate passive receivers start automatically and accept reconnects")

            # Explicit selection failure must not fall through to wayland-0.
            for display in ("missing-session", str(runtime / "missing-session")):
                failed_env = dict(env, WAYLAND_DISPLAY=display)
                refused = subprocess.run([standalone, "lock"], env=failed_env, capture_output=True, timeout=5)
                assert refused.returncode != 0 and b"LOCKED" not in refused.stdout
                assert not endpoint.exists()
            credential.write_bytes(saved)
            credential.chmod(0o600)
            # A real compositor locked event, denied competing lock, wrong
            # password stays locked, correct fixture unlocks.
            locker = client()
            assert "local PIN" in wait_line(locker, "Unlock:")
            assert "outputs=2" in wait_line(locker, "LOCKED"), "expected two headless lock surfaces"
            competitor = client()
            assert competitor.wait(timeout=10) != 0, "competing lock was not denied"
            type_password(b"wrong fixture")
            wait_line(locker, "REJECTED", timeout=60)
            time.sleep(1.1)
            assert locker.poll() is None, "wrong passphrase unlocked"
            type_password(fixture)
            wait_line(locker, "UNLOCKED", timeout=60)
            assert locker.wait(timeout=5) == 0
            print("PASS: unset WAYLAND_DISPLAY default, enrolled plain lock, wrong/correct scrypt passphrase")
            # Explicit password still requires and supports the same enrollment.
            # Regress the original immediate first attempt after the previous
            # lock exits: no competitor/wrong attempt may accidentally delay it.
            locker = client("--password")
            wait_line(locker, "LOCKED")
            type_password(fixture)
            wait_line(locker, "UNLOCKED", timeout=60)
            assert locker.wait(timeout=5) == 0
            locker = client("--password")
            wait_line(locker, "LOCKED")
            type_password(b"wrong fixture")
            wait_line(locker, "REJECTED", timeout=60)
            time.sleep(1.1)
            assert locker.poll() is None, "explicit password accepted wrong passphrase"
            type_password(fixture)
            wait_line(locker, "UNLOCKED", timeout=60)
            assert locker.wait(timeout=5) == 0
            print("PASS: explicit password immediate first attempt and wrong/correct alternative")
            # Plain one-shot lock can blank independently of watch. The wake
            # keystroke (including repeats until release) must not enter auth.
            env["LOCK_WAYLAND_BLANK_SECONDS"] = "2"
            locker = client("--password")
            wait_line(locker, "LOCKED")
            wait_line(locker, "BLANKED")
            type_password(b"x")
            wait_line(locker, "WOKE still locked")
            assert locker.poll() is None
            type_password(fixture)
            wait_line(locker, "UNLOCKED", timeout=60)
            assert locker.wait(timeout=5) == 0
            del env["LOCK_WAYLAND_BLANK_SECONDS"]
            print("PASS: independent black blank; wake key discarded; correct passphrase preserved")
            # With no blank timer the bar must still consume a DPMS wake key.
            locker = subprocess.Popen([Path(binary).with_name("lock-wayland")], env=env,
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            clients.append(locker)
            wait_line(locker, "WATCH armed")
            subprocess.run([binary, "idle", "lock"], env=env, check=True, capture_output=True, timeout=5)
            wait_line(locker, "LOCKED")
            subprocess.run([binary, "idle", "dpms", "off"], env=env, check=True,
                           capture_output=True, timeout=5)
            wait_line(locker, "DPMS off")
            type_password(b" ")
            wait_line(locker, "WOKE still locked")
            type_password(fixture)
            wait_line(locker, "UNLOCKED", timeout=60)
            locker.terminate()
            assert locker.wait(timeout=5) == 0
            print("PASS: DPMS wake key discarded before first PIN attempt")
            # Inherited socketpair current-lock capability.
            a, b = socket.socketpair()
            locker = client("--service-fd", str(a.fileno()), pass_fds=(a.fileno(),))
            a.close()
            methods = wait_line(locker, "Unlock:")
            assert "local PIN" not in methods
            wait_line(locker, "LOCKED")
            assert not endpoint.exists(), "service-only mode published a UID socket"
            assert subprocess.run([binary, "unlock"], env=env, capture_output=True).returncode != 0
            type_password(fixture)
            time.sleep(0.5)
            assert locker.poll() is None, "service-only mode accepted enrolled password"
            b.sendall(b"unlock\n")
            wait_line(locker, "UNLOCKED")
            assert locker.wait(timeout=5) == 0
            b.close()
            print("PASS: compositor-confirmed lock and dedicated inherited capability unlock")
            # Same-UID default command, including malformed and stale requests.
            assert subprocess.run([binary, "unlock"], env=env, capture_output=True).returncode != 0
            locker = client()
            wait_line(locker, "LOCKED")
            bad = socket.socket(socket.AF_UNIX)
            bad.connect(str(endpoint))
            bad.sendall(b"unlock\nextra")
            bad.shutdown(socket.SHUT_WR)
            bad.close()
            time.sleep(0.2)
            assert locker.poll() is None, "malformed local command unlocked"
            subprocess.run([binary, "unlock"], env=env, capture_output=True, check=True, timeout=5)
            wait_line(locker, "UNLOCKED")
            assert locker.wait(timeout=5) == 0
            assert not endpoint.exists()
            assert subprocess.run([binary, "unlock"], env=env, capture_output=True).returncode != 0
            print("PASS: same-user local command, malformed rejection, current-lock cleanup")
            # Explicit local + service selection supports either mechanism.
            a, b = socket.socketpair()
            locker = client("--service-fd", str(a.fileno()), "--local-unlock", pass_fds=(a.fileno(),))
            a.close()
            wait_line(locker, "LOCKED")
            assert endpoint.exists()
            subprocess.run([binary, "unlock"], env=env, capture_output=True, check=True, timeout=5)
            wait_line(locker, "UNLOCKED")
            assert locker.wait(timeout=5) == 0
            b.close()
            print("PASS: explicit service plus local command")
            credential.unlink()
            for contents in (None, b"corrupt"):
                if contents is not None:
                    credential.write_bytes(contents)
                    credential.chmod(0o600)
                for options in ((), ("--local-unlock",), ("--service-fd",)):
                    a, b = socket.socketpair()
                    args = (*options, str(a.fileno())) if options == ("--service-fd",) else options
                    args = ("--password", *args)
                    refused = client(*args, pass_fds=(a.fileno(),))
                    a.close()
                    stdout, stderr = refused.communicate(timeout=5)
                    b.close()
                    assert refused.returncode != 0, "unenrolled/corrupt lock must fail closed"
                    assert not stdout, "invalid credential must refuse before locking"
                    client_logs[-1].seek(0)
                    stderr = client_logs[-1].read()
                    assert ("run 'unlock pin' first" if contents is None else "malformed PIN hash") in stderr
                    assert not endpoint.exists(), "invalid credential must not bind unlock socket"
                if contents is not None:
                    # Plain lock must refuse a present corrupt enrollment.
                    refused = client()
                    stdout, stderr = refused.communicate(timeout=5)
                    assert refused.returncode != 0 and not stdout
                    client_logs[-1].seek(0)
                    assert "malformed PIN hash" in client_logs[-1].read()
                    assert not endpoint.exists()
            credential.unlink()
            credential.symlink_to(root / "missing.hash")
            refused = client()
            stdout, _ = refused.communicate(timeout=5)
            assert refused.returncode != 0 and not stdout
            assert not endpoint.exists()
            credential.unlink()
            credential.write_bytes(saved)
            credential.chmod(0o600)
            print("PASS: required enrollment missing refusal; plain corrupt/dangling enrollment refuses")
            # Early traffic and EOF must not authorize; killing the lock client must leave labwc
            # alive. Recovery is confined to this disposable compositor.
            a, b = socket.socketpair()
            b.sendall(b"unlock\n")  # Queued before confirmation is not authority.
            locker = client("--service-fd", str(a.fileno()), pass_fds=(a.fileno(),))
            a.close()
            wait_line(locker, "LOCKED")
            b.close()
            time.sleep(0.5)
            assert locker.poll() is None
            locker.kill()
            locker.wait()
            assert compositor.poll() is None
            print("PASS: early capability/EOF does not unlock; compositor survives client death")
        finally:
            for proc in clients:
                if proc.poll() is None:
                    proc.kill()
                proc.wait()
            compositor.terminate()
            try:
                compositor.wait(timeout=5)
            except subprocess.TimeoutExpired:
                compositor.kill()
                compositor.wait()
            compositor_log.close()
            for log in client_logs:
                log.close()
            evidence = os.environ.get("LOCK_WAYLAND_TEST_EVIDENCE")
            if evidence:
                destination = Path(evidence)
                destination.mkdir(parents=True, exist_ok=True)
                for log in root.glob("*.log"):
                    shutil.copyfile(log, destination / log.name)


if __name__ == "__main__":
    main()
