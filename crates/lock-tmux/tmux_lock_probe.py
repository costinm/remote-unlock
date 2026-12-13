#!/usr/bin/env python3
"""Probe stock tmux locking on an isolated server and a disposable PTY."""

import json
import os
import pathlib
import pty
import select
import shlex
import signal
import subprocess
import sys
import tempfile
import time


def probe(root, outcome):
    socket = root / "tmux.sock"
    report = root / "helper.json"
    marker = root / "pane-input"
    env = dict(os.environ, TERM="xterm")
    env.pop("TMUX", None)
    env.pop("TMUX_PANE", None)
    base = ["tmux", "-f", "/dev/null", "-S", str(socket)]

    def tmux(*args):
        return subprocess.check_output(base + list(args), env=env, text=True).strip()

    child, master = pty.fork()
    if child == 0:
        pane = (
            "stty -echo; IFS= read -r line; printf '%s' \"$line\" > "
            + shlex.quote(str(marker))
            + "; exec sleep 60"
        )
        os.execvpe("tmux", base + ["new-session", pane], env)

    def wait_for(predicate, description):
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if predicate():
                return
            if select.select([master], [], [], 0.05)[0]:
                os.read(master, 65536)
        raise AssertionError(f"timeout: {description}")

    def attached():
        if not socket.exists():
            return False
        return bool(tmux("list-clients", "-F", "#{client_tty}"))

    helper_pid = None
    try:
        wait_for(attached, "attach test client")
        tty = tmux("list-clients", "-F", "#{client_tty}")
        assert tty.startswith("/dev/pts/"), tty
        code = (
            "import json, os, pathlib, sys, time;"
            "p = pathlib.Path(sys.argv[1]);"
            "tmp = p.with_suffix('.tmp');"
            "tmp.write_text(json.dumps([os.getpid(), "
            "[os.ttyname(i) if os.isatty(i) else None for i in range(3)]]));"
            "tmp.rename(p);"
            "sys.exit(23) if sys.argv[2] == 'error' else time.sleep(60)"
        )
        # exec makes the PID reported by Python the actual lock-command child.
        command = "exec " + shlex.join([sys.executable, "-c", code, str(report), outcome])
        tmux("set-option", "-g", "lock-command", command)
        tmux("lock-client", "-t", tty)
        wait_for(report.exists, "run lock-command")
        helper_pid, fds = json.loads(report.read_text())
        assert fds == [tty] * 3, (tty, fds)
        if outcome == "kill":
            os.kill(helper_pid, signal.SIGKILL)
            helper_pid = None
        # Allow the client to process child termination before typing.
        deadline = time.monotonic() + 5
        while not marker.exists() and time.monotonic() < deadline:
            os.write(master, b"resumed\n")
            if select.select([master], [], [], 0.1)[0]:
                os.read(master, 65536)
        assert marker.exists() and marker.read_text() == "resumed", outcome
        print(f"{outcome}: client tty={tty}; helper tty fds={fds}; pane resumed without approval")
    finally:
        if outcome == "kill" and helper_pid is not None:
            try:
                os.kill(helper_pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        subprocess.run(base + ["kill-server"], env=env, capture_output=True)
        os.close(master)
        os.waitpid(child, 0)


if __name__ == "__main__":
    print(subprocess.check_output(["tmux", "-V"], text=True).strip())
    for result in ("error", "kill"):
        with tempfile.TemporaryDirectory(prefix="tmux-lock-") as directory:
            probe(pathlib.Path(directory), result)
