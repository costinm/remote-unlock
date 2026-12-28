"""Exercise a disposable PipeWire/Pulse instance with no compositor."""
from contextlib import ExitStack
from pathlib import Path
import os
import subprocess as sp
import sys
import tempfile
import time

bins = Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
    root = Path(tmp)
    control = root / "control"
    control.mkdir()
    control.chmod(0o2750)
    env = dict(PATH=os.environ["PATH"], HOME=tmp, XDG_RUNTIME_DIR=tmp,
               MESH_BUS_SOCKET=str(control / "broker.sock"),
               DBUS_SYSTEM_BUS_ADDRESS=f"unix:path={root}/absent",
               PULSE_SERVER=f"unix:{root}/pulse/native")

    def start(cmd, socket):
        proc = stack.enter_context(sp.Popen(cmd, env=env))
        stack.callback(proc.terminate)
        deadline = time.monotonic() + 5
        while not (root / socket).is_socket():
            assert proc.poll() is None and time.monotonic() < deadline, cmd
            time.sleep(.02)

    start([bins / "mesh-bus"], "control/broker.sock")
    helper = [bins / "wayland-run", "--bus-only"]
    start([*helper, "pipewire", "-P", "{ module.x11.bell = false }"], "pipewire-0")
    start([*helper, "pipewire-pulse"], "pulse/native")
    result = sp.check_output([*helper, "pactl", "info"], env=env, text=True, timeout=5)
    assert "PipeWire" in result, result
    print("PASS: headless PipeWire Pulse server answered pactl info")
