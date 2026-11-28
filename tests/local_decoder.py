"""Two-owner local decoder qualification on a private macOS Vivido instance."""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from playback_smoke import binding, has_presented_picture

MISSING = "FFmpeg has no decoder for the audio stream"


def child(root, vivi, media):
    wait(lambda: (root / "start").exists(), "peer startup", timeout=30)
    proc = subprocess.Popen([vivi, "--fullscreen", "--verbose", media], stderr=subprocess.PIPE)
    (root / "pid").write_text(str(proc.pid))
    diagnostics = {"missing_decoder": 0, "other_audio_failure": 0}
    for line in proc.stderr:
        # Only retain classifications. Verbose diagnostic text can include paths.
        if line.rstrip().endswith(MISSING.encode()):
            diagnostics["missing_decoder"] += 1
        elif b"could not submit an audio packet" in line or b"could not decode an audio frame" in line:
            diagnostics["packet_error"] = diagnostics.get("packet_error", 0) + 1
        elif b"after local output preparation failed" in line or b"local audio completion failed" in line:
            diagnostics["other_audio_failure"] += 1
    result = root / "exit.tmp"
    result.write_text(json.dumps(dict(exit_status=proc.wait(), **diagnostics)))
    result.replace(root / "exit")


def wait(probe, label, timeout=8):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = probe()
        if value:
            return value
        time.sleep(0.04)
    raise RuntimeError(f"timed out waiting for {label}")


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


def trial(args, root):
    env = dict(os.environ, XDG_RUNTIME_DIR=str(root), AGENT_MESH_WATCH="off")
    for name in (
        "VIVIDO_SOCKET",
        "VIVIDO_WINDOW_ID",
        "VIVID_AUDIO_FALLBACK",
        "VVMUX_SESSION",
        "VIVID_REMOTE",
    ):
        env.pop(name, None)
    source = root / "subject.mp4"
    packet = None
    if args.midstream == "loss":
        packet = omit_audio_packet(args.media, source)
    else:
        source.symlink_to(args.media.resolve())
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
                Path(__file__).resolve(),
                "child",
                root,
                args.vivi,
                source,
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

    def query(window, key):
        return json.loads(msg("vivid", key, "--window-id", window))[key]

    def nodes(window, identity):
        scene = json.loads(
            msg("vivid", "scene-status", "--session-id", str(identity[1]), "--window-id", window)
        )
        values = sorted(
            (n["owning_context_id"], n["node_id"], n["surface_context_id"], n["surface_id"])
            for n in scene["nodes"]
        )
        assert any(n[2:] == tuple(identity[2:4]) for n in values), "video surface lost its scene node"
        return values

    def sample(window, audio):
        tracks = query(window, "tracks")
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
            if (
                a["kind"] != "audio"
                or clock.get("paused") is not False
                or clock.get("clock_pts_us") is None
            ):
                return None
            state["audio_us"] = clock["clock_pts_us"]
        return state

    def frozen():
        before = sample(window, False)
        time.sleep(0.2)
        return before is not None and sample(window, False) == before

    def advance(window, previous):
        audio = "audio_us" in previous
        interval_us = 1_000_000 if audio else 500_000

        def advanced():
            state = sample(window, audio)
            if state:
                assert state["bindings"] == previous["bindings"], "track bindings changed"
                if (
                    state["receipt"] > previous["receipt"]
                    and state["pts_us"] >= previous["pts_us"] + interval_us
                    and (not audio or state["audio_us"] >= previous["audio_us"] + interval_us)
                ):
                    return state

        return wait(advanced, "successive frame acknowledgments")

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
            "create-window", "--no-activate", "-e", args.peer_vivi, "--fullscreen", args.peer_media
        ).strip()
        peer_before = wait(lambda: sample(peer, True), "peer audio and video")
        peer_nodes = nodes(peer, peer_before["bindings"][0])
        (root / "start").touch()
        first = wait(lambda: sample(window, False), "video-only surface")
        subject_id, peer_id = first["bindings"][0], peer_before["bindings"][0]
        assert subject_id[:2] != peer_id[:2] and subject_id[2:5] == peer_id[2:5], "owner identities"
        subject_nodes = nodes(window, subject_id)
        second = advance(window, first)
        pid = (root / "pid").read_text()
        running = subprocess.check_output([args.sampler, pid], text=True, timeout=5).strip()
        assert running == ("idle" if args.missing else "playing"), (
            f"unexpected producer output state {running}"
        )
        peer_during = advance(peer, peer_before)
        seek = {}
        if args.midstream:

            def past_loss():
                state = sample(window, False)
                return state if state and state["pts_us"] >= 6_500_000 else None

            before_pause = wait(past_loss, "video beyond the six-second audio packet")
            assert before_pause["bindings"] == first["bindings"]
            output = subprocess.check_output([args.sampler, pid], text=True, timeout=5).strip()
            assert output == ("playing" if args.midstream == "control" else "idle"), output
            msg("typing", " ", "--window-id", window)
            wait(frozen, "pause after the audio packet")
            paused = sample(window, False)
            unavailable = "Audio unavailable" in msg("get-text", "--window-id", window)
            msg("typing", " ", "--window-id", window)

            def resumed():
                if (root / "exit").exists():
                    raise RuntimeError("producer ended on resume: " + (root / "exit").read_text())
                state = sample(window, False)
                if state and args.midstream == "loss":
                    assert state["pts_us"] >= paused["pts_us"], "resume reused the failed audio clock"
                return state if state and state["pts_us"] >= paused["pts_us"] + 500_000 else None

            post_resume = wait(resumed, "resume after the audio packet")
            assert post_resume["bindings"] == paused["bindings"] == first["bindings"]
            assert unavailable == (args.midstream == "loss"), "incorrect audio availability in the player"
            seek["midstream"] = {
                "packet": packet,
                "before_pause": before_pause,
                "paused": paused,
                "resumed": post_resume,
                "output": output,
                "audio_unavailable": unavailable,
            }
        if args.seek_media or args.midstream:
            if args.paused:
                msg("typing", " ", "--window-id", window)

                wait(frozen, "paused picture")
            if args.seek_media:
                (root / "replacement").symlink_to(args.seek_media.resolve())
                (root / "replacement").replace(source)
            target_seconds = 2 if args.midstream == "ended" else 7
            target_us = target_seconds * 1_000_000
            msg("typing", f"g{target_seconds}", "--window-id", window)
            msg("key", "Enter", "--window-id", window)

            def sought():
                if (root / "exit").exists():
                    raise RuntimeError("producer ended during seek: " + (root / "exit").read_text())
                state = sample(window, False)
                if not state:
                    return None
                new_id = state["bindings"][0]
                assert new_id[:5] == subject_id[:5], "seek replaced the video track"
                if (
                    new_id[5] > subject_id[5]
                    and new_id[6] > subject_id[6]
                    and state["pts_us"] >= target_us
                ):
                    return state

            third = wait(sought, "seek generation and target picture")
            if args.paused:
                assert third["pts_us"] == target_us, f"unexpected paused picture: {third}"
                until = time.monotonic() + 0.25
                while True:
                    time.sleep(0.04)
                    held = sample(window, False)
                    assert (
                        held
                        and held["bindings"] == third["bindings"]
                        and held["pts_us"] == third["pts_us"]
                    ), f"paused picture changed: {third} -> {held}"
                    if time.monotonic() >= until:
                        break
                seek["paused_receipts"] = [third["receipt"], held["receipt"]]
                msg("typing", " ", "--window-id", window)
            fourth = advance(window, third)
            assert nodes(window, subject_id) == subject_nodes, "seek replaced the scene node"
            after_output = subprocess.check_output([args.sampler, pid], text=True, timeout=5).strip()
            assert after_output == ("idle" if args.seek_missing else "playing"), after_output
            if args.midstream:
                wait(
                    lambda: "Audio unavailable" not in msg("get-text", "--window-id", window),
                    "restored audio availability",
                )
            seek.update(post_seek=[third, fourth], post_seek_output=after_output)
            seek["peer_after_seek"] = advance(peer, peer_during)
        started = time.monotonic()
        msg("typing", "q", "--window-id", window)
        wait(lambda: (root / "exit").exists(), "producer exit")

        def retired():
            counts = {k: len(query(window, k)) for k in ("sessions", "tracks", "surfaces")}
            return counts if not any(counts.values()) else None

        counts = wait(retired, "subject retirement")
        retire_s = round(time.monotonic() - started, 3)
        peer_at_exit = sample(peer, True)
        assert peer_at_exit and peer_at_exit["bindings"] == peer_during["bindings"], (
            "peer lost at cleanup"
        )
        peer_after = advance(peer, peer_at_exit)
        assert nodes(peer, peer_id) == peer_nodes, "peer scene changed"
        result = json.loads((root / "exit").read_text())
        assert result == {
            **({"packet_error": 1} if args.midstream == "loss" else {}),
            "exit_status": 0,
            "missing_decoder": int(args.missing) + int(args.seek_missing),
            "other_audio_failure": 0,
        }, result
        return dict(
            subject=[first, second],
            producer_output=running,
            retired=counts,
            retire_s=retire_s,
            subject_nodes=subject_nodes,
            peer_nodes=peer_nodes,
            worker=result,
            **seek,
            peer=[peer_before, peer_during, peer_at_exit, peer_after],
        )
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
    if sys.argv[1:2] == ["child"]:
        child(Path(sys.argv[2]), *sys.argv[3:])
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        for option in ["vivido", "vivi", "media", "peer-vivi", "peer-media"]:
            parser.add_argument("--" + option, type=Path, required=True)
        parser.add_argument(
            "--seek-media", type=Path, help="replacement file reopened by the local decoder at 7 s"
        )
        parser.add_argument(
            "--paused", action="store_true", help="pause before seeking and verify the frozen target"
        )
        parser.add_argument("--seek-missing", action="store_true")
        parser.add_argument("--missing", action="store_true")
        parser.add_argument(
            "--midstream",
            choices=["loss", "control", "ended"],
            help="check Pause and Resume after a missing or intact audio packet at 6 s, or a 4 s audio track",
        )
        args = parser.parse_args()
        if args.paused and not (args.seek_media or args.midstream):
            parser.error("--paused requires a seek trial")
        if args.seek_missing and not args.seek_media:
            parser.error("--seek-missing requires --seek-media")
        if args.midstream and (args.missing or args.seek_media):
            parser.error("--midstream exercises a single source with an available decoder")
        args.vivido = args.vivido.resolve()
        args.vivi = args.vivi.resolve()
        args.peer_vivi = args.peer_vivi.resolve()
        args.peer_media = args.peer_media.resolve()
        with tempfile.TemporaryDirectory(dir="/tmp", prefix="vivi-dec-") as work:
            root = Path(work)
            args.sampler = root / "output-state"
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
                    args.sampler,
                ],
                check=True,
            )
            print(json.dumps(trial(args, root)))
