"""Exercise the installed helper and standalone broker without a compositor."""
from pathlib import Path
import os
import subprocess as sp
import sys
import tempfile
import time

bins = Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    control = root / "control"
    control.mkdir()
    control.chmod(0o2750)
    runtime = root / "private bus"
    runtime.mkdir(mode=0o700)
    env = dict(PATH=os.environ["PATH"], HOME=tmp, XDG_RUNTIME_DIR=str(runtime),
               MESH_BUS_SOCKET=str(control / "broker.sock"),
               DBUS_SESSION_BUS_ADDRESS="unix:path=/invalid", WAYLAND_DISPLAY="invalid")

    def launch(*cmd, check=True):
        return sp.run([bins / "wayland-run", "--bus-only", *cmd], env=env,
                      timeout=5, capture_output=True, check=check, text=True)

    def get_id():
        return launch("dbus-send", "--session", "--print-reply=literal",
                      "--dest=org.freedesktop.DBus", "/org/freedesktop/DBus",
                      "org.freedesktop.DBus.GetId").stdout.strip()

    marker = root / "must-not-start"
    assert launch("touch", marker, check=False).returncode and not marker.exists()
    assert not (runtime / "mesh-bus").exists()
    previous = None
    for _ in range(2):
        with sp.Popen([bins / "mesh-bus"], env=env) as broker:
            try:
                deadline = time.monotonic() + 5
                while launch("true", check=False).returncode != 0:
                    assert broker.poll() is None and time.monotonic() < deadline
                    time.sleep(.02)
                output = launch("env").stdout
                assert "WAYLAND_DISPLAY=" not in output
                assert "DBUS_SESSION_BUS_ADDRESS=unix:path=" in output and "%20bus/mesh-bus" in output
                assert not (runtime / "wayland-0").exists()
                current = get_id()
                assert current and current != previous and get_id() == current
                previous = current
            finally:
                broker.terminate()
    print("PASS: standalone private bus, fail closed, reuse and broker restart")
