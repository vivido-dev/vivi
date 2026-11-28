"""Observe two media owners in a fixture-owned headless Vivido session."""

import json
import os
import re
import shutil
import subprocess
import sys
import time
from contextlib import contextmanager
from pathlib import Path

from playback_smoke import binding, has_presented_picture

MISSING = "FFmpeg has no decoder for the audio stream"


def run_producer(root, vivi, media, policy=None):
    wait(lambda: (root / "start").exists(), "peer startup", timeout=30)
    env = os.environ.copy()
    if policy == "deny":
        env["VIVID_AUDIO_FALLBACK"] = "deny"
    proc = subprocess.Popen([vivi, "--fullscreen", "--verbose", media], env=env, stderr=subprocess.PIPE)
    (root / "pid").write_text(str(proc.pid))
    diagnostics = {"missing_decoder": 0, "other_audio_failure": 0}
    for line in proc.stderr:
        # Only retain classifications. Verbose diagnostic text can include paths.
        if line.rstrip().endswith(b"presenter rejected the video track configuration"):
            diagnostics["video_probe_refused"] = diagnostics.get("video_probe_refused", 0) + 1
        elif line.rstrip().endswith(b"presenter audio unavailable and local audio fallback is disabled"):
            diagnostics["presenter_audio_required"] = diagnostics.get("presenter_audio_required", 0) + 1
        elif line.rstrip().endswith(MISSING.encode()):
            diagnostics["missing_decoder"] += 1
        elif b"could not submit an audio packet" in line or b"could not decode an audio frame" in line:
            diagnostics["packet_error"] = diagnostics.get("packet_error", 0) + 1
        elif b"after local output preparation failed" in line or b"local audio completion failed" in line:
            diagnostics["other_audio_failure"] += 1
    result = root / "exit.tmp"
    result.write_text(json.dumps(dict(exit_status=proc.wait(), **diagnostics)))
    result.replace(root / "exit")


def omit_audio_packet(media, copy):
    # Erase one complete encoded sample in a private copy. The MP4 index and video stay intact.
    shutil.copyfile(media, copy)
    listing = subprocess.check_output(
        [
            "ffprobe",
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-read_intervals",
            "6%+2",
            "-show_packets",
            "-show_entries",
            "packet=pts_time,pos,size",
            "-of",
            "json",
            copy,
        ],
        timeout=10,
    )
    sample = next((p for p in json.loads(listing)["packets"] if 6 <= float(p["pts_time"]) < 6.1), None)
    if sample is None:
        raise ValueError("fixture needs an indexed audio sample near six seconds")
    offset, size = int(sample["pos"]), int(sample["size"])
    if not (0 < size <= 1024 * 1024 and 0 <= offset <= copy.stat().st_size - size):
        raise ValueError("audio sample lies outside fixture bounds")
    with copy.open("r+b") as stream:
        stream.seek(offset)
        stream.write(bytes(size))
    return {"pts_s": sample["pts_time"], "offset": offset, "bytes": size}


def compile_output_sampler(root):
    sampler = root / "output-state"
    subprocess.run(
        [
            "cc",
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            Path(__file__).parent / "fixtures/macos_output_state.c",
            "-framework",
            "CoreAudio",
            "-o",
            sampler,
        ],
        check=True,
    )
    return sampler


def wait(probe, label, timeout=8):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = probe()
        if value:
            return value
        time.sleep(0.04)
    raise RuntimeError(f"timed out waiting for {label}")


class Presenter:
    def __init__(self, msg):
        self.msg = msg

    def query(self, window, key):
        return json.loads(self.msg("vivid", key, "--window-id", window))[key]

    def nodes(self, window, identity):
        scene = json.loads(
            self.msg("vivid", "scene-status", "--session-id", str(identity[1]), "--window-id", window)
        )
        values = sorted(
            (n["owning_context_id"], n["node_id"], n["surface_context_id"], n["surface_id"])
            for n in scene["nodes"]
        )
        assert any(n[2:] == tuple(identity[2:4]) for n in values), "video surface lost its scene node"
        return values

    def sample(self, window, audio):
        tracks = self.query(window, "tracks")
        if len(tracks) != 1 + int(audio):
            return None
        tracks = sorted(tracks, key=lambda track: track["kind"] != "video")
        v = tracks[0]
        if any(t["lifecycle"] != 1 for t in tracks):
            return None
        if v["kind"] != "video" or not has_presented_picture(v):
            return None
        state = {
            "bindings": [binding(t) for t in tracks],
            "pts_us": v["last_presented_pts_us"],
            "receipt": v["last_presentation_id"],
        }
        if audio:
            a = tracks[1]
            clock = a.get("playback") or {}
            if a["kind"] != "audio" or clock.get("paused") is not False or clock.get("clock_pts_us") is None:
                return None
            state["audio_us"] = clock["clock_pts_us"]
        return state

    def advance(self, window, previous):
        audio = "audio_us" in previous
        interval_us = 1_000_000 if audio else 500_000

        def advanced():
            state = self.sample(window, audio)
            if state:
                assert state["bindings"] == previous["bindings"], "track bindings changed"
                if (
                    state["receipt"] > previous["receipt"]
                    and state["pts_us"] >= previous["pts_us"] + interval_us
                    and (not audio or state["audio_us"] >= previous["audio_us"] + interval_us)
                ):
                    return state

        return wait(advanced, "successive frame acknowledgments")


@contextmanager
def decoder_windows(args, root, source, *, deny_local_audio=False):
    env = dict(os.environ, XDG_RUNTIME_DIR=str(root), AGENT_MESH_WATCH="off")
    for name in (
        "VIVIDO_SOCKET",
        "VIVIDO_WINDOW_ID",
        "VIVID_AUDIO_FALLBACK",
        "VVMUX_SESSION",
        "VIVID_REMOTE",
    ):
        env.pop(name, None)
    startup = root / "startup"
    with startup.open("w") as out:
        host = subprocess.Popen(
            [
                args.vivido,
                "--headless",
                "--foreground",
                "--session",
                "decoder-check",
                "--hold",
                "--headless-size",
                "120x40",
                "-e",
                sys.executable,
                "-B",
                Path(__file__).resolve(),
                root,
                args.vivi,
                source,
                *(["deny"] if deny_local_audio else []),
            ],
            env=env,
            stdout=out,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
    socket = None

    def msg(*parts):
        return subprocess.check_output(
            [args.vivido, "msg", "--socket", socket, *parts], env=env, text=True, timeout=5
        )

    try:

        def address():
            if host.poll() is not None:
                raise RuntimeError("private presenter exited during startup")
            return re.search(
                r"^VIVIDO_SOCKET=(.+?); export VIVIDO_SOCKET$", startup.read_text(), re.MULTILINE
            )

        socket = wait(address, "presenter socket")[1]
        window = str(
            wait(lambda: json.loads(msg("list-windows"))["windows"], "subject window")[0]["window_id"]
        )
        peer = msg(
            "create-window",
            "--no-activate",
            "-e",
            args.peer_vivi,
            "--fullscreen",
            args.peer_media,
        ).strip()
        yield Presenter(msg), window, peer
    finally:
        if socket and host.poll() is None:
            try:
                msg("quit")
            except (OSError, subprocess.SubprocessError):
                pass
        try:
            host.wait(timeout=2)
        except subprocess.TimeoutExpired:
            host.kill()
            host.wait()


if __name__ == "__main__":
    run_producer(Path(sys.argv[1]), *sys.argv[2:])
