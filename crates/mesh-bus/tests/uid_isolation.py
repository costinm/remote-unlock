"""Run inside a disposable user namespace mapping UIDs/GIDs 0 through 3."""
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import time

assert os.getuid() == 0 and Path("/proc/self/uid_map").read_text().split()[1] != "0"
bins = Path(sys.argv[1]).resolve()
query = ["dbus-send", "--session", "--print-reply=literal", "--dest=org.freedesktop.DBus",
         "/org/freedesktop/DBus", "org.freedesktop.DBus.GetId"]

with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    root.chmod(0o711)
    control = root / "control"
    control.mkdir()
    os.chown(control, 1, 1)
    control.chmod(0o2750)
    socket = control / "broker.sock"
    env = dict(PATH="/usr/bin:/bin", MESH_BUS_SOCKET=str(socket))
    with sp.Popen([bins / "mesh-bus"], env=env, user=1, group=1, extra_groups=[]) as broker:
        try:
            deadline = time.monotonic() + 5
            while not socket.is_socket():
                assert broker.poll() is None and time.monotonic() < deadline
                time.sleep(.02)
            ids = set()
            for uid in (2, 3):
                runtime = root / str(uid)
                runtime.mkdir(mode=0o700)
                os.chown(runtime, uid, uid)
                result = sp.run([bins / "wayland-run", "--bus-only", *query],
                                user=uid, group=uid, extra_groups=[1],
                                env=dict(env, XDG_RUNTIME_DIR=str(runtime)),
                                capture_output=True, timeout=5)
                assert result.returncode == 0, result.stderr
                ids.add(result.stdout.strip())
            assert len(ids) == 2
            # Deliberately remove the filesystem barrier to test broker policy.
            path = root / "2/mesh-bus"
            path.parent.chmod(0o711)
            path.chmod(0o666)
            for uid in (3, 2):
                result = sp.run(query, user=uid, group=uid, extra_groups=[],
                                env=dict(env, DBUS_SESSION_BUS_ADDRESS=f"unix:path={path}"),
                                timeout=5, capture_output=True)
                assert (result.returncode == 0) == (uid == 2), result
        finally:
            broker.terminate()
    print("PASS: independent bus IDs and cross-UID denial with accessible socket")
