#!/usr/bin/env python3
"""Push plain-text snapshots of one tmux pane to one forwarded Unix socket."""

import argparse
import re
import socket
import struct
import subprocess


def snapshot(data, rows, cols):
    lines = data.split(b"\n")
    if lines[-1] == b"":
        lines.pop()
    lines = [line.rstrip(b" ") for line in lines]
    while lines and not lines[-1]:
        lines.pop()
    return b"\n".join(
        bytes(c if 32 <= c <= 126 else 63 for c in line[:cols])
        for line in lines[-rows:]
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pane", help="stable tmux pane ID, e.g. %%3")
    parser.add_argument("socket", help="local Unix socket or SSH forward")
    parser.add_argument("--tmux-socket", help="tmux server socket name (tmux -L)")
    parser.add_argument("--rows", type=int, default=20)
    parser.add_argument("--cols", type=int, default=80)
    args = parser.parse_args()
    if not re.fullmatch(r"%[0-9]+", args.pane):
        parser.error("specify a pane ID such as %3 (see tmux list-panes -a)")
    if not (1 <= args.rows <= 32 and 1 <= args.cols <= 120):
        parser.error("rows must be 1–32 and cols 1–120")
    tmux = ["tmux"]
    if args.tmux_socket is not None:
        tmux += ["-L", args.tmux_socket]
    command = tmux + ["capture-pane", "-p", "-t", args.pane]
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as out:
            out.settimeout(5)
            out.connect(args.socket)
            previous = None
            while True:
                frame = snapshot(subprocess.check_output(command, timeout=5), args.rows, args.cols)
                if frame != previous:
                    out.sendall(struct.pack("!I", len(frame)) + frame)
                    previous = frame
                # The receiver has no output channel: EOF also works when
                # the captured pane hasn't changed and we haven't written.
                out.settimeout(0.5)
                try:
                    out.recv(1)
                except socket.timeout:
                    pass
                else:
                    return
                out.settimeout(5)
    except KeyboardInterrupt:
        pass
    except (OSError, subprocess.SubprocessError) as error:
        parser.exit(1, f"tmux-display: {error}\n")


if __name__ == "__main__":
    main()
