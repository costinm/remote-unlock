#!/usr/bin/env python3
"""No-enrollment smoke test on disposable headless labwc, without wtype.

With --external-unlock, run unlock as the test UID in the same disposable
mount namespace.
"""
import argparse
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time

from smoke import test_runtime, wait_line


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("--external-unlock", action="store_true")
    args = parser.parse_args()
    binary = str(Path(args.binary).resolve(strict=True))
    if not shutil.which("labwc"):
        raise SystemExit("BLOCKED: missing labwc")
    # Use the invoking user's disposable temp area, not their desktop runtime.
    with tempfile.TemporaryDirectory(prefix="lock-wayland-default-") as tmp:
        root = Path(tmp)
        runtime = test_runtime()
        runtime.chmod(0o750)
        config = root / "labwc"
        config.mkdir()
        for name in ("autostart", "environment", "shutdown"):
            (config / name).write_text("")
        (config / "rc.xml").write_text("<labwc_config/>")
        # Whitelist environment: no inherited Wayland FD, display, session bus,
        # compositor hooks or production HOME/configuration.
        env = {
            "PATH": os.environ["PATH"],
            "HOME": str(root),
            "TMPDIR": str(root),
            "XDG_RUNTIME_DIR": str(runtime),
            "XDG_CONFIG_HOME": str(root / "config"),
            "XDG_CONFIG_DIRS": str(root / "empty"),
            "WLR_BACKENDS": "headless",
            "WLR_HEADLESS_OUTPUTS": "2",
            "WLR_RENDERER": "pixman",
            "LIBGL_ALWAYS_SOFTWARE": "1",
        }
        clients = []
        with (root / "labwc.log").open("w+") as log:
            compositor = subprocess.Popen(
                ["labwc", "-d", "-C", str(config)], env=env,
                stdout=log, stderr=subprocess.STDOUT,
            )

            def client():
                proc = subprocess.Popen(
                    [Path(binary).parent / "examples/wayland-standalone", "lock"], env=env, stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE, text=True, bufsize=1,
                )
                clients.append(proc)
                return proc

            try:
                deadline = time.monotonic() + 15
                while True:
                    sockets = [p for p in runtime.glob("wayland-*") if p.is_socket()]
                    if sockets:
                        break
                    if compositor.poll() is not None or time.monotonic() > deadline:
                        log.seek(0)
                        raise AssertionError("headless labwc startup failed:\n" + log.read())
                    time.sleep(0.05)
                assert any(p.name == "wayland-0" for p in sockets)
                assert "WAYLAND_DISPLAY" not in env
                private = runtime / "seat-local"
                endpoint = private / "lock.sock"
                assert subprocess.run(
                    [Path(binary).with_name("barctl"), "unlock"], env=env, capture_output=True, timeout=5,
                ).returncode != 0
                assert not private.exists(), "unlock created a missing directory"
                assert not endpoint.exists(), "unlock created a missing endpoint"
                credential = root / "config/remote-unlock/pin.hash"
                assert not credential.exists()
                # A stale pathname is not readiness. Only a new locker may reclaim it.
                private.mkdir(mode=0o700)
                stale = socket.socket(socket.AF_UNIX)
                stale.bind(str(endpoint))
                stale.close()
                assert subprocess.run(
                    [Path(binary).with_name("barctl"), "unlock"], env=env, capture_output=True, timeout=5,
                ).returncode != 0
                assert endpoint.is_socket()
                locker = client()
                print(wait_line(locker, "Unlock:").strip(), flush=True)
                print(wait_line(locker, "LOCKED outputs=2").strip(), flush=True)
                assert endpoint.is_socket()
                competitor = client()
                stdout, _ = competitor.communicate(timeout=5)
                assert competitor.returncode != 0 and "LOCKED" not in stdout
                assert locker.poll() is None
                assert not credential.exists(), "default lock enrolled a credential"
                if args.external_unlock:
                    print(f"EXTERNAL_UNLOCK_TEST_PID={os.getpid()}", flush=True)
                else:
                    subprocess.run(
                        [Path(binary).with_name("barctl"), "unlock"],
                        env=dict(env, XDG_RUNTIME_DIR="/missing-unlock-runtime"),
                        check=True,
                        capture_output=True, timeout=5,
                    )
                print(wait_line(locker, "UNLOCKED", timeout=60).strip(), flush=True)
                assert locker.wait(timeout=5) == 0
                assert not endpoint.exists()
                assert runtime.stat().st_mode & 0o7777 == 0o750
                assert private.stat().st_mode & 0o7777 == 0o700
                assert not credential.exists()
                assert subprocess.run(
                    [Path(binary).with_name("barctl"), "unlock"], env=env, capture_output=True, timeout=5,
                ).returncode != 0
                assert compositor.poll() is None
                print("PASS: canonical socket, no enrollment, stale socket recovery, two-output confirmed lock, "
                      "duplicate refusal, same-UID unlock, endpoint cleanup", flush=True)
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


if __name__ == "__main__":
    main()
