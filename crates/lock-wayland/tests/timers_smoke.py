#!/usr/bin/env python3
"""Opt-in timers/events on a NEW isolated headless labwc, never a live desktop."""
import os
from pathlib import Path
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time

from smoke import wait_line


def main():
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    for tool in ("labwc", "wtype"):
        assert shutil.which(tool), f"missing {tool}; use standalone nix develop"
    with tempfile.TemporaryDirectory(prefix="lock-wayland-timers-", dir="/tmp/opencode") as tmp:
        root = Path(tmp)
        runtime = root / "runtime"
        runtime.mkdir(mode=0o700)
        config = root / "labwc"
        config.mkdir()
        for name in ("autostart", "environment", "shutdown"):
            (config / name).write_text("")
        (config / "rc.xml").write_text("<labwc_config/>")
        env = dict(
            PATH=os.environ["PATH"], HOME=str(root), TMPDIR=str(root),
            XDG_RUNTIME_DIR=str(runtime), XDG_CONFIG_HOME=str(root / "config"),
            XDG_CONFIG_DIRS=str(root / "empty"), WLR_BACKENDS="headless",
            WLR_HEADLESS_OUTPUTS="2", WLR_RENDERER="pixman",
            LIBGL_ALWAYS_SOFTWARE="1",
        )
        sink = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
        sink.bind(str(root / "events.sock"))
        sink.settimeout(10)
        enabled = dict(env, LOCK_WAYLAND_IDLE_SECONDS="3",
                       LOCK_WAYLAND_BLANK_SECONDS="1",
                       LOCK_WAYLAND_EVENT_SOCKET=str(root / "events.sock"))
        clients = []

        def event(expected):
            value = sink.recv(128)
            assert value == expected.encode(), (value, expected)

        def unlock():
            subprocess.run([binary, "unlock"], env=env, check=True,
                           capture_output=True, timeout=5)

        with (root / "labwc.log").open("w+") as log:
            compositor = subprocess.Popen(["labwc", "-d", "-C", str(config)],
                                          env=env, stdout=log, stderr=log)
            try:
                deadline = time.monotonic() + 15
                while not (runtime / "wayland-0").is_socket():
                    if compositor.poll() is not None or time.monotonic() > deadline:
                        log.seek(0)
                        raise AssertionError(log.read())
                    time.sleep(.05)
                for value in (None, "0"):
                    disabled = dict(env)
                    if value is not None:
                        disabled["LOCK_WAYLAND_IDLE_SECONDS"] = value
                    result = subprocess.run([binary, "watch"], env=disabled,
                                            capture_output=True, timeout=5)
                    assert result.returncode == 0 and b"WATCH disabled" in result.stdout
                    assert not (runtime / "lock-wayland").exists()
                inherited = subprocess.run([binary, "watch"],
                    env=dict(enabled, WAYLAND_SOCKET="999999"), capture_output=True, timeout=5)
                assert inherited.returncode != 0 and b"requires a named" in inherited.stderr
                watch = subprocess.Popen([binary, "watch"], env=enabled,
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                clients.append(watch)
                wait_line(watch, "WATCH armed")
                duplicate = subprocess.run([binary, "watch"], env=enabled,
                                           capture_output=True, timeout=5)
                assert duplicate.returncode != 0 and b"another watcher" in duplicate.stderr
                event("idle")
                wait_line(watch, "LOCKED outputs=2")
                event("locked")
                wait_line(watch, "BLANKED")
                keyboard = subprocess.Popen(["wtype", "-"], env=env, stdin=subprocess.PIPE)
                try:
                    wait_line(watch, "INPUT_READY")
                    keyboard.communicate(input=b"x", timeout=10)
                    assert keyboard.returncode == 0
                finally:
                    if keyboard.poll() is None:
                        keyboard.kill()
                    keyboard.wait()
                wait_line(watch, "WOKE still locked")
                # Watch resumed and lock interaction are on different clients;
                # either datagram ordering is valid.
                assert {sink.recv(128), sink.recv(128)} == {b"resumed", b"unlock-interaction"}
                subprocess.run(["wtype", "-k", "y"], env=env, check=True, timeout=5)
                assert watch.poll() is None
                unlock()
                wait_line(watch, "UNLOCKED")
                event("unlocked")
                # Fresh timer must start AFTER unlock, not reuse the old idle.
                start = time.monotonic()
                event("idle")
                assert time.monotonic() - start >= 2.5, "stale immediate relock"
                wait_line(watch, "LOCKED outputs=2")
                event("locked")
                # Killing watcher must NOT kill its active lock child.
                watch.terminate()
                watch.wait(timeout=5)
                endpoint = runtime / "lock-wayland/lock-wayland.sock"
                assert endpoint.is_socket()
                unlock()
                event("unlocked")
                deadline = time.monotonic() + 5
                while endpoint.exists() and time.monotonic() < deadline:
                    time.sleep(.05)
                assert not endpoint.exists()
                manual = subprocess.Popen([binary, "lock"], env=enabled,
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                clients.append(manual)
                wait_line(manual, "LOCKED")
                event("locked")
                watch = subprocess.Popen([binary, "watch"], env=enabled,
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                clients.append(watch)
                wait_line(watch, "WATCH armed")
                event("idle")
                assert manual.poll() is None and watch.poll() is None
                assert not select.select([watch.stdout], [], [], .2)[0], \
                    "watch spawned a duplicate of manual lock"
                unlock()
                wait_line(manual, "UNLOCKED")
                assert manual.wait(timeout=5) == 0
                event("unlocked")
                start = time.monotonic()
                event("idle")
                assert time.monotonic() - start >= 2.5, "manual unlock did not rearm"
                wait_line(watch, "LOCKED")
                event("locked")
                watch.terminate()
                watch.wait(timeout=5)
                unlock()
                event("unlocked")
                print("PASS: disabled settings; real ext-idle; singleton; two-output lock/blank; "
                      "wake stays locked; coarse events; fresh rearm; watcher exit preserves child; "
                      "manual lock independent and unlock rearms")
            finally:
                for proc in clients:
                    if proc.poll() is None:
                        proc.terminate()
                    proc.wait(timeout=5)
                compositor.terminate()
                try:
                    compositor.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    compositor.kill()
                    compositor.wait()
                sink.close()


if __name__ == "__main__":
    main()
