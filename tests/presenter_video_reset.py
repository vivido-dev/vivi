"""Qualify Vivi's response to a presenter decoder reset using two isolated macOS windows."""

import argparse
import json
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

from decoder_fixture import decoder_windows, wait


def select_sample(source, key, at=6):
    data = json.loads(
        subprocess.check_output(
            [
                "ffprobe",
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-read_intervals",
                f"{at}%+#4097",
                "-show_streams",
                "-show_packets",
                "-show_entries",
                "stream=codec_name:packet=pts_time,pos,size,flags",
                "-of",
                "json",
                source,
            ],
            timeout=10,
        )
    )
    if [s["codec_name"] for s in data["streams"]] != ["vp9"]:
        raise ValueError("expected the 24 fps VP9/AAC indexed MP4 fixture")
    packets = data["packets"]
    if len(packets) > 4096:
        raise ValueError("expected a short indexed video fixture")
    sample = next(p for p in packets if at <= float(p["pts_time"]) < at + 0.1 and ("K" in p["flags"]) == key)
    next_key = next(
        (
            round(float(p["pts_time"]) * 1_000_000)
            for p in packets
            if "K" in p["flags"] and float(p["pts_time"]) > float(sample["pts_time"])
        ),
        None,
    )
    return sample, next_key


def lose_payload(source, sample):
    # Simulate a lost picture payload after admission in the fixture's own copy.
    # The file index and the first VP9 byte still identify the picture and its type.
    size, offset = int(sample["size"]), int(sample["pos"])
    if not (1 < size <= 1024 * 1024 and 0 <= offset <= source.stat().st_size - size):
        raise ValueError("indexed video sample exceeds fixture bounds")
    with source.open("r+b") as stream:
        stream.seek(offset + 1)
        stream.write(bytes(size - 1))


def reset_generations(presenter, window, binding):
    _, session, context, surface, track, _, _ = binding
    events = json.loads(
        presenter.msg(
            "vivid",
            "trace",
            "--recovery-only",
            "--session-id",
            str(session),
            "--context-id",
            str(context),
            "--surface-id",
            str(surface),
            "--track-id",
            str(track),
            "--window-id",
            window,
        )
    )["events"]
    return sorted(
        {
            e["data"]["channel_generation"]
            for e in events
            if e["event"] == "need_keyframe_written" and e["data"]["reason"] == 2
        }
    )


def run(args, root):
    source = root / "subject.mp4"
    shutil.copyfile(args.media, source)
    sample, next_key = select_sample(source, args.sample == "key")
    if (args.action in ("repair", "exhausted")) != (next_key is None):
        raise ValueError(
            "repair and exhausted need a final group without another keyframe; other cases need a later one"
        )
    with decoder_windows(args, root, source) as (p, w, peer):
        peer_start = wait(lambda: p.sample(peer, True), "peer playback")
        (root / "start").touch()
        first = wait(lambda: p.sample(w, True), "linked subject playback")
        vb, ab = first["bindings"]
        for actual, other in zip(first["bindings"], peer_start["bindings"], strict=True):
            assert actual[0] != other[0] and actual[1:] == other[1:]
        nodes, peer_nodes = p.nodes(w, vb), p.nodes(peer, peer_start["bindings"][0])
        p.advance(w, first)
        generations = []
        waiting = None
        hold_s = None
        final_stall = None
        if args.action != "intact":
            lose_payload(source, sample)
            second_sample = None
            if args.action == "second-repair":
                second_sample, _ = select_sample(source, True, at=7)
                lose_payload(source, second_sample)

            def rejected_twice():
                events = reset_generations(p, w, vb)
                if len(events) >= 2:
                    return events

            generations = wait(rejected_twice, "decoder resets on the original and replay generations")
            begin = time.monotonic()
            assert generations == [vb[6], vb[6] + 1], generations

            def parked():
                tracks = p.query(w, "tracks")
                return next(
                    (t for t in tracks if t["kind"] == "video" and t["channel_generation"] == vb[6] + 2), None
                )

            stalled = wait(parked, "fenced video generation")
            waiting = stalled["last_presented_pts_us"]
            during = p.sample(peer, True)
            assert during and during["bindings"] == peer_start["bindings"]
            assert during["pts_us"] >= peer_start["pts_us"] + 1_000_000
            assert during["audio_us"] >= peer_start["audio_us"] + 1_000_000
            if args.action in ("repair", "second-repair"):
                damaged = sample
                if second_sample is not None:

                    def rejected_after_jump():
                        return any(g >= vb[6] + 3 for g in reset_generations(p, w, vb))

                    wait(rejected_after_jump, "decoder reset on the forward jump", timeout=15)
                    damaged = second_sample
                offset, size = int(damaged["pos"]), int(damaged["size"])
                with args.media.open("rb") as original, source.open("r+b") as copy:
                    original.seek(offset)
                    copy.seek(offset)
                    copy.write(original.read(size))
            elif args.action == "exhausted":
                time.sleep(13)
                stalled = sorted(p.query(w, "tracks"), key=lambda t: t["kind"] != "video")
                assert (
                    len(stalled) == 2 and stalled[0]["track_id"] == vb[4] and stalled[1]["track_id"] == ab[4]
                )
                final_stall = [stalled[0]["channel_generation"], stalled[1]["channel_generation"]]
                assert vb[6] + 3 <= final_stall[0] <= vb[6] + 5 and final_stall[1] == ab[6] + 1
                assert stalled[0]["last_presented_pts_us"] < 7_000_000
            elif args.action == "seek":
                p.msg("typing", "g12", "--window-id", w)
                p.msg("key", "Enter", "--window-id", w)
            elif args.action == "pause":
                p.msg("typing", " ", "--window-id", w)
                paused_at = time.monotonic()
                peer_paused = p.sample(peer, True)
                time.sleep(10.5)
                held = parked()
                assert held and held["last_presented_pts_us"] == waiting
                assert len(reset_generations(p, w, vb)) == 2
                peer_resumed = p.sample(peer, True)
                assert peer_paused and peer_resumed and peer_paused["bindings"] == peer_resumed["bindings"]
                assert peer_resumed["audio_us"] - peer_paused["audio_us"] >= 9_000_000
                hold_s = time.monotonic() - paused_at
                p.msg("typing", " ", "--window-id", w)

        recovered = None
        elapsed = None
        if args.action not in ("quit", "exhausted"):
            target = 12_000_000 if args.action == "seek" else next_key or 7_000_000

            if args.action == "second-repair":
                target = next_key + 250_000

            def active():
                current = p.sample(w, True)
                if current and min(current["pts_us"], current["audio_us"]) >= target:
                    return current

            recovered = wait(
                active,
                "presented picture and audio after the damaged group",
                timeout=32 if args.action in ("repair", "second-repair") else 18,
            )
            if args.action == "intact":
                assert recovered["bindings"] == first["bindings"]
                assert not reset_generations(p, w, vb)
            else:
                elapsed = time.monotonic() - begin
                active_seconds = elapsed - (hold_s or 0)
                if args.action == "seek":
                    assert active_seconds < 5, active_seconds
                elif args.action == "repair":
                    assert 9 <= active_seconds <= 27, active_seconds
                elif args.action == "second-repair":
                    assert 9 <= active_seconds <= 28, active_seconds
                    assert target <= recovered["pts_us"] < 8_000_000
                else:
                    assert 9 <= active_seconds <= 15, active_seconds
                nv, na = recovered["bindings"]
                assert nv[:5] == vb[:5] and na[:5] == ab[:5]
                if args.action == "second-repair":
                    assert nv[6] <= vb[6] + 6 and na[6] == ab[6] + 2 and na[5] == nv[5]
                elif args.action == "repair":
                    assert na[5] == nv[5] and na[6] == ab[6] + 1 and nv[6] == vb[6] + 3
                else:
                    assert nv[5] == na[5] and nv[6] == vb[6] + 3 and na[6] == ab[6] + 1
                    assert len(reset_generations(p, w, vb)) == 2
            p.advance(w, recovered)
        assert p.nodes(w, vb) == nodes
        closing = time.monotonic()
        p.msg("typing", "q", "--window-id", w)
        wait(lambda: (root / "exit").exists(), "subject cleanup", timeout=4)
        assert json.loads((root / "exit").read_text())["exit_status"] == 0
        counts = {k: len(p.query(w, k)) for k in ("tracks", "sessions", "surfaces")}
        assert not any(counts.values()), counts
        closed = time.monotonic() - closing
        peer_exit = p.sample(peer, True)
        assert peer_exit and peer_exit["bindings"] == peer_start["bindings"]
        after = p.advance(peer, peer_exit)
        assert p.nodes(peer, peer_start["bindings"][0]) == peer_nodes
        assert not reset_generations(p, peer, peer_start["bindings"][0])
        return {
            "action": args.action,
            "sample": sample,
            "next_key_us": next_key,
            "original_bindings": first["bindings"],
            "reset_generations": generations,
            "last_picture_before_retry_us": waiting,
            "final_stall_generations": final_stall,
            "recovered": recovered,
            "peer_bindings": after["bindings"],
            "peer_advance_after_exit_us": [
                after["pts_us"] - peer_exit["pts_us"],
                after["audio_us"] - peer_exit["audio_us"],
            ],
            "remaining": counts,
            "quit_s": round(closed, 3),
            "reset_to_recovery_s": round(elapsed, 3) if elapsed is not None else None,
            "paused_s": round(hold_s, 3) if hold_s is not None else None,
        }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("vivido", "vivi", "media", "peer-media"):
        parser.add_argument("--" + option, type=Path, required=True)
    parser.add_argument(
        "--action",
        choices=("intact", "auto", "pause", "seek", "quit", "repair", "exhausted", "second-repair"),
        required=True,
    )
    parser.add_argument("--sample", choices=("key", "delta"), default="delta")
    args = parser.parse_args()
    for option in ("vivido", "vivi", "media", "peer_media"):
        setattr(args, option, getattr(args, option).resolve(strict=True))
    args.peer_vivi = args.vivi
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="vivi-video-reset-") as work:
        print(json.dumps(run(args, Path(work))))
