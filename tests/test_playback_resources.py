"""Check the macOS sampler against known changes in a fixture-owned process."""
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path


@unittest.skipUnless(sys.platform == "darwin", "requires macOS libproc")
class PlaybackResourceTest(unittest.TestCase):
    def test_held_sockets_and_worker_appear_then_retire(self):
        source = Path(__file__).parent / "fixtures/macos_playback_resources.c"
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / "sample"
            subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", source, "-o", binary], check=True)

            def sample():
                return json.loads(subprocess.check_output([binary, str(os.getpid())], timeout=2))

            before = sample()
            left, right = socket.socketpair()
            with left, right:
                stop = threading.Event()
                worker = threading.Thread(target=stop.wait)
                worker.start()
                try:
                    held = sample()
                finally:
                    stop.set()
                    worker.join()
            self.assertEqual(held["sockets"], before["sockets"] + 2)
            self.assertEqual(held["fds"], before["fds"] + 2)
            self.assertEqual(held["threads"], before["threads"] + 1)
            self.assertEqual(sample(), before)
