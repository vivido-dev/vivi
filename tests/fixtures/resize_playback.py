#!/usr/bin/env python3
"""Type one playback control during a resize in a cell-only PTY on Linux."""
import errno
import fcntl
import json
import os
import pty
import select
import struct
import sys
import termios
import time
import tty
from pathlib import Path


def write_all(fd, data):
    while data:
        data = data[os.write(fd, data):]


def main():
    player = Path(os.environ["A01_PLAYER"]).resolve(strict=True)
    report = Path(os.environ["A01_RESIZE_REPORT"])
    trigger = int(os.environ.get("A01_RESIZE_SPACE", "1"))
    if trigger < 1:
        raise ValueError("A01_RESIZE_SPACE must select a positive space keystroke")
    winsize = struct.Struct("HHHH")
    rows, cols, _, _ = winsize.unpack(fcntl.ioctl(0, termios.TIOCGWINSZ, bytes(winsize.size)))
    if not rows or cols < 3:
        raise ValueError("a playback terminal with at least three columns is required")
    stderr = os.dup(2)
    pid, master = pty.fork()
    if pid == 0:
        os.dup2(stderr, 2)
        os.close(stderr)
        fcntl.ioctl(0, termios.TIOCSWINSZ, winsize.pack(rows, cols, 0, 0))
        os.execv(player, [str(player), *sys.argv[1:]])
    os.close(stderr)
    original = termios.tcgetattr(0)
    result = {"rows": rows, "columns": [cols, cols - 1], "space_number": trigger}
    spaces = 0
    pending = b""
    suffix = b""
    deadline = 0
    try:
        tty.setraw(0, termios.TCSANOW)
        while True:
            timeout = max(0, deadline - time.monotonic()) if pending else None
            ready, _, _ = select.select([master] if pending else [master, 0], [], [], timeout)
            if 0 in ready:
                data = os.read(0, 4096)
                if not data:
                    break
                if data == b" ":
                    spaces += 1
                if data == b" " and spaces == trigger:
                    result["resize_ns"] = time.monotonic_ns()
                    pending = data
                    deadline = time.monotonic() + 0.15
                    fcntl.ioctl(master, termios.TIOCSWINSZ, winsize.pack(rows, cols - 1, 0, 0))
                else:
                    write_all(master, data)
            if master in ready:
                try:
                    data = os.read(master, 65536)
                except OSError as error:
                    if error.errno == errno.EIO:  # Linux PTY slave closed.
                        break
                    raise
                if not data:
                    break
                if pending and b"\x1b[16t" in suffix + data:
                    # Deliver the key before forwarding the query to the real terminal.
                    result["cell_query_ns"] = time.monotonic_ns()
                    write_all(master, pending)
                    result["delivered_ns"] = time.monotonic_ns()
                    pending = b""
                suffix = (suffix + data)[-4:]
                write_all(1, data)
            if pending and time.monotonic() >= deadline:
                write_all(master, pending)
                result["delivered_ns"] = time.monotonic_ns()
                pending = b""
    finally:
        os.close(master)
        termios.tcsetattr(0, termios.TCSANOW, original)
    _, status = os.waitpid(pid, 0)
    with report.open("a") as output:
        output.write(json.dumps(result) + "\n")
    if "delivered_ns" not in result:
        raise RuntimeError("playback ended before the selected resize and control")
    code = os.waitstatus_to_exitcode(status)
    return code if code >= 0 else 128 - code


if __name__ == "__main__":
    sys.exit(main())
