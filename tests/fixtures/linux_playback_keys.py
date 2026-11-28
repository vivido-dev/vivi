#!/usr/bin/env python3
"""Observe standalone space reads by a synthetic playback producer on Linux."""
import json
import os
import re
import signal
import subprocess
import sys
import time
from pathlib import Path

# strace -xx -s 1 prints exactly this buffer for a successful, one-byte space read.
SPACE_READ = re.compile(rb'^\s*(\d+)\s+read\(\d+, "\\x20", \d+\)\s+= 1$')


def main():
    player = Path(os.environ["A01_PLAYER"]).resolve(strict=True)
    report = Path(os.environ["A01_KEY_REPORT"])
    tty = os.ttyname(0)
    read_fd, write_fd = os.pipe()
    with os.fdopen(read_fd, "rb") as lines, os.fdopen(write_fd, "wb") as sink:
        command = [
            "strace", "--kill-on-exit", "--seccomp-bpf", "-qq", "-f", "-xx", "-s", "1",
            "-e", "trace=read", "-e", "status=successful", "-P", tty, "-P", "/dev/tty",
            "-o", f"/proc/self/fd/{write_fd}", "--", str(player), *sys.argv[1:],
        ]
        with report.open("a", encoding="ascii", buffering=1) as output:
            traced = subprocess.Popen(command, pass_fds=(write_fd,))
            sink.close()

            def stop(signum, _frame):
                raise SystemExit(128 + signum)

            signal.signal(signal.SIGTERM, stop)
            signal.signal(signal.SIGHUP, stop)
            try:
                count = 0
                for line in lines:
                    read = SPACE_READ.match(line.rstrip())
                    if read and count < 1024:
                        count += 1
                        event = {
                            "observed_ns": time.monotonic_ns(),
                            "space_read": count,
                            "reader_tid": int(read[1]),
                            "wrapper_pid": os.getpid(),
                        }
                        output.write(json.dumps(event) + "\n")
                return traced.wait()
            finally:
                if traced.poll() is None:
                    traced.kill()
                traced.wait()


if __name__ == "__main__":
    sys.exit(main())
