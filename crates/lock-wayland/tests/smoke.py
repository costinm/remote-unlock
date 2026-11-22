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


def main():
    binary = str(Path(sys.argv[1]).resolve())
    for tool in ("labwc", "wtype"):
        if not shutil.which(tool):
            raise SystemExit(f"BLOCKED: missing {tool}; use nix develop")
    with tempfile.TemporaryDirectory(prefix="lock-wayland-", dir="/tmp/opencode") as tmp:
        root = Path(tmp)
        runtime = root / "runtime"
        runtime.mkdir(mode=0o750)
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
        init = subprocess.Popen([binary, "init"], env=env, stdin=slave, stdout=slave, stderr=slave, preexec_fn=terminal)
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
                if sent == 0 and b"New desktop-only passphrase:" in data:
                    os.write(master, fixture + b"\n")
                    sent = 1
                if sent == 1 and b"Repeat passphrase:" in data:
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

        def client(*args, pass_fds=()):
            log = open(root / f"client-{len(clients)}.log", "w+")
            client_logs.append(log)
            proc = subprocess.Popen(
                [binary, "lock", *args], env=env,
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
            credential = root / "config/lock-wayland/desktop.age"
            saved = credential.read_bytes()
            credential.unlink()
            private = runtime / "lock-wayland"
            assert subprocess.run([binary, "unlock"], env=env, capture_output=True).returncode != 0
            assert not private.exists(), "unlock created a missing endpoint directory"
            private.mkdir(mode=0o700)
            endpoint = private / "lock-wayland.sock"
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
            # Explicit selection failure must not fall through to wayland-0.
            for display in ("missing-session", str(runtime / "missing-session")):
                failed_env = dict(env, WAYLAND_DISPLAY=display)
                refused = subprocess.run([binary, "lock"], env=failed_env, capture_output=True, timeout=5)
                assert refused.returncode != 0 and b"LOCKED" not in refused.stdout
                assert not endpoint.exists()
            credential.write_bytes(saved)
            credential.chmod(0o600)
            # A real compositor locked event, denied competing lock, wrong
            # password stays locked, correct fixture unlocks.
            locker = client()
            assert "desktop passphrase" in wait_line(locker, "Unlock:")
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
            print("PASS: unset WAYLAND_DISPLAY default, enrolled plain lock, wrong/correct age passphrase")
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
            # Inherited socketpair current-lock capability.
            a, b = socket.socketpair()
            locker = client("--service-fd", str(a.fileno()), pass_fds=(a.fileno(),))
            a.close()
            methods = wait_line(locker, "Unlock:")
            assert "desktop passphrase" not in methods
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
            endpoint = private / "lock-wayland.sock"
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
                    assert ("run init first" if contents is None else "malformed age credential") in stderr
                    assert not endpoint.exists(), "invalid credential must not bind unlock socket"
                if contents is not None:
                    # Plain lock must refuse a present corrupt enrollment.
                    refused = client()
                    stdout, stderr = refused.communicate(timeout=5)
                    assert refused.returncode != 0 and not stdout
                    client_logs[-1].seek(0)
                    assert "malformed age credential" in client_logs[-1].read()
                    assert not endpoint.exists()
            credential.unlink()
            credential.symlink_to(root / "missing.age")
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
