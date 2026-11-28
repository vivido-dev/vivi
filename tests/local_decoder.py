"""Two-owner local decoder qualification on a private macOS Vivido instance."""

import argparse
import json
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

from decoder_fixture import compile_output_sampler, decoder_windows, wait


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
    source = root / "subject.mp4"
    packet = None
    if args.midstream == "loss":
        packet = omit_audio_packet(args.media, source)
    else:
        source.symlink_to(args.media.resolve())
    with decoder_windows(args, root, source) as (presenter, window, peer):
        msg, query = presenter.msg, presenter.query
        sample, nodes, advance = presenter.sample, presenter.nodes, presenter.advance

        def frozen():
            before = sample(window, False)
            time.sleep(0.2)
            return before is not None and sample(window, False) == before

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


if __name__ == "__main__":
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
        args.sampler = compile_output_sampler(root)
        print(json.dumps(trial(args, root)))
