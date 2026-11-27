#!/usr/bin/env python3
"""Opt-in physical playback check in a dedicated Vivido automation window.

Start the desired route and AV1/Opus fixture first. This sends playback keys only to the supplied
automation instance/window. It records bounded metadata, never screenshots, media or credentials.
Example: python3 tests/playback_smoke.py --instance vivi-test --window 1 --cycles 50
"""
import argparse
import json
import subprocess
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="vivido", help="Vivido automation client")
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument("--instance")
    target.add_argument("--socket", help="private socket of an isolated presenter fixture")
    parser.add_argument("--window", required=True)
    parser.add_argument("--cycles", type=int, default=50)
    parser.add_argument("--transition-timeout", type=int, default=8, choices=range(1, 61), metavar="SECONDS")
    parser.add_argument("--resume-during-advance", action="store_true",
                        help="resume after a seek changes a track generation and before its target picture")
    parser.add_argument("--trace-control", action="store_true")
    parser.add_argument("--frame-us", type=int, default=40_000)
    parser.add_argument("--seek-targets", default="20,35", help="alternating seek positions in seconds")
    parser.add_argument("--paused-eof-pts-us", type=int, help="test a paused seek to the last picture, then back")
    args = parser.parse_args()
    targets = [int(value) for value in args.seek_targets.split(",")]
    if args.cycles < 1 or not targets:
        parser.error("positive cycles and at least one seek target are required")
    base = [args.binary, "msg"] + (["--socket", args.socket] if args.socket else ["-t", args.instance])

    def command(*parts):
        return subprocess.check_output(
            base + list(parts) + ["--window-id", args.window], text=True, timeout=10
        )

    last_tracks = []

    def tracks():
        nonlocal last_tracks
        windows = json.loads(subprocess.check_output(base + ["list-windows"], text=True, timeout=10))["windows"]
        window = next(w for w in windows if str(w["window_id"]) == args.window)
        if window.get("occluded") or not window.get("visible", True):
            raise RuntimeError("test window is occluded or hidden; expose it before measuring physical presentation")
        values = json.loads(command("vivid", "tracks"))["tracks"]
        last_tracks = [
            (track["kind"], track["lifecycle"], track["media_epoch"], track["channel_generation"],
             track.get("last_presented_pts_us"), (track.get("playback") or {}).get("clock_pts_us"),
             (track.get("playback") or {}).get("paused")) for track in values
        ]
        video = [t for t in values if t["kind"] == "video" and t["lifecycle"] == 1]
        audio = [t for t in values if t["kind"] == "audio" and t["lifecycle"] == 1]
        if not video or not audio:
            return None
        return max(video, key=lambda t: t["track_id"]), max(audio, key=lambda t: t["track_id"])

    def current_pair(phase):
        state = tracks()
        if state is None:
            raise RuntimeError(f"linked tracks disappeared {phase}, tracks={last_tracks}")
        return state

    def wait_for(predicate, phase="playback transition", started=None):
        seconds = args.transition_timeout
        deadline = (time.monotonic() if started is None else started) + seconds
        while True:
            state = tracks()
            if time.monotonic() >= deadline:
                raise RuntimeError(f"{phase} timed out after {seconds}s, tracks={last_tracks}")
            if state is not None and predicate(*state):
                return state
            time.sleep(0.05)

    def trace(phase):
        if args.trace_control:
            print(json.dumps({"phase": phase, "monotonic_ns": time.clock_gettime_ns(time.CLOCK_MONOTONIC)}),
                  flush=True)

    initial = wait_for(lambda v, a: a["playback"]["paused"] is not None)
    if args.resume_during_advance:
        if not initial[1]["playback"]["paused"]:
            command("typing", " ")
        old_video, old_audio = wait_for(lambda v, a: a["playback"]["paused"] is True)
        video_gen = old_video["channel_generation"]
        audio_gen = old_audio["channel_generation"]
        target_us = targets[0] * 1_000_000
        trace("interrupted_seek_start")
        command("typing", f"g{targets[0]}")
        command("key", "Enter")
        deadline = time.monotonic() + args.transition_timeout
        while time.monotonic() < deadline:
            tracks()
            changed = any((kind == "video" and generation > video_gen)
                          or (kind == "audio" and generation > audio_gen)
                          for kind, _, _, generation, _, _, _ in last_tracks)
            shown = any(kind == "video" and generation > video_gen and pts is not None
                        and pts >= target_us for kind, _, _, generation, pts, _, _ in last_tracks)
            if shown:
                raise RuntimeError("target picture arrived before the interruption")
            if changed:
                break
            time.sleep(0.02)
        else:
            raise RuntimeError("seek never exposed a replacement generation")
        resume_started = time.monotonic()
        trace("interrupted_resume")
        edge = [(kind, epoch, generation, pts) for kind, _, epoch, generation, pts, _, _ in last_tracks]
        command("typing", " ")
        resumed_video, resumed_audio = wait_for(
            lambda v, a: v["channel_generation"] > video_gen
            and a["channel_generation"] > audio_gen and a["playback"]["paused"] is False
            and (v["last_presented_pts_us"] or 0) > target_us + args.frame_us,
            "resume during seek", resume_started,
        )
        resume_ms = round((time.monotonic() - resume_started) * 1000, 1)
        trace("interrupted_resume_shown")
        first = resumed_video["last_presented_pts_us"]
        wait_for(lambda v, a: a["playback"]["paused"] is False and
                 (v["last_presented_pts_us"] or 0) >= first + 500_000, "continued seek playback")
        print(json.dumps({"resume_during_advance": "passed", "before": [video_gen, audio_gen], "edge": edge,
                          "after": [resumed_video["channel_generation"], resumed_audio["channel_generation"]],
                          "resumed_pts_us": first, "resume_ms": resume_ms}), flush=True)
        initial = current_pair("after seek recovery")
    if args.paused_eof_pts_us is not None:
        if not initial[1]["playback"]["paused"]:
            command("typing", " ")
        old_video, old_audio = wait_for(lambda v, a: a["playback"]["paused"] is True)
        eof_start = time.monotonic()
        trace("paused_eof_start")
        command("typing", "g999999")
        command("key", "Enter")
        eof_video, eof_audio = wait_for(
            lambda v, a: v["channel_generation"] > old_video["channel_generation"]
            and a["channel_generation"] > old_audio["channel_generation"] and v["last_presentation_id"] > 0
            and v["last_presented_pts_us"] == args.paused_eof_pts_us and a["playback"]["paused"] is True
            and abs(a["playback"]["clock_pts_us"] - args.paused_eof_pts_us) < args.frame_us, "paused EOF", eof_start)
        trace("paused_eof_shown")
        time.sleep(0.3)
        still_video, still_audio = current_pair("while the target was paused")
        assert still_video["last_presented_pts_us"] == eof_video["last_presented_pts_us"]
        assert still_audio["playback"]["clock_pts_us"] == eof_audio["playback"]["clock_pts_us"]
        back_start = time.monotonic()
        trace("paused_eof_back")
        command("typing", f"g{targets[0]}")
        command("key", "Enter")
        wait_for(lambda v, a: v["channel_generation"] > eof_video["channel_generation"]
                 and a["channel_generation"] > eof_audio["channel_generation"] and v["last_presentation_id"] > 0
                 and v["last_presented_pts_us"] is not None
                 and targets[0] * 1_000_000 <= v["last_presented_pts_us"]
                 <= targets[0] * 1_000_000 + args.frame_us
                 and a["playback"]["paused"] is True
                 and abs(a["playback"]["clock_pts_us"] - targets[0] * 1_000_000) < args.frame_us,
                 "paused seek back from EOF", back_start)
        trace("paused_eof_back_shown")
        print(json.dumps({"paused_eof_then_seek": "passed"}), flush=True)
        initial = current_pair("after seek recovery")
    if initial[1]["playback"]["paused"]:
        command("typing", " ")
    offsets = []
    for cycle in range(args.cycles):
        wait_for(lambda v, a: a["playback"]["paused"] is False)
        command("typing", " ")
        video, audio = wait_for(lambda v, a: a["playback"]["paused"] is True)
        frozen = audio["playback"]["clock_pts_us"]
        time.sleep(0.2)
        _, still = current_pair("while playback was paused")
        assert still["playback"]["clock_pts_us"] == frozen, "paused audio clock moved"
        latency_ms = None
        timings = {}
        if cycle % 3 == 0:
            target = targets[(cycle // 3) % len(targets)]
            started = time.monotonic()
            if args.trace_control:
                timings["seek_start_ns"] = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
            command("typing", f"g{target}")
            command("key", "Enter")
            previous_video = video["channel_generation"]
            previous_audio = audio["channel_generation"]
            video, audio = wait_for(
                lambda v, a: v["channel_generation"] > previous_video
                and a["channel_generation"] > previous_audio and v["last_presentation_id"] > 0
                and v["last_presented_pts_us"] is not None
                and target * 1_000_000 <= v["last_presented_pts_us"]
                <= target * 1_000_000 + args.frame_us
                and a["playback"]["paused"] is True
                and abs(a["playback"]["clock_pts_us"] - target * 1_000_000) < args.frame_us,
                "paused seek to requested frame", started,
            )
            if args.trace_control:
                timings["seek_end_ns"] = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
            latency_ms = round((time.monotonic() - started) * 1000, 1)
            frame = video["last_presented_pts_us"]
            clock = audio["playback"]["clock_pts_us"]
            if args.trace_control:
                timings.update(target_us=target * 1_000_000, paused_video_us=frame, paused_audio_us=clock,
                               video_generation=video["channel_generation"], audio_generation=audio["channel_generation"],
                               video_epoch=video["media_epoch"], audio_epoch=audio["media_epoch"],
                               presentation_id=video["last_presentation_id"])
            time.sleep(0.2)
            still_video, still_audio = current_pair("while the target was paused")
            assert still_video["last_presented_pts_us"] == frame, "paused target picture advanced"
            assert still_audio["playback"]["clock_pts_us"] == clock, "paused target clock advanced"
        before = video["last_presented_pts_us"]
        command("typing", " ")
        wait_for(lambda v, a: a["playback"]["paused"] is False and v["last_presented_pts_us"] > before)
        time.sleep(0.4)
        video, audio = current_pair("after playback resumed")
        offset = audio["playback"]["clock_pts_us"] - video["last_presented_pts_us"]
        offsets.append(offset)
        assert abs(offset) <= 80_000, f"A/V offset exceeded 80 ms: {offset}"
        print(json.dumps({"cycle": cycle + 1, "offset_us": offset, "seek_ms": latency_ms, **timings}), flush=True)
    print(json.dumps({"cycles": args.cycles, "max_abs_offset_us": max(map(abs, offsets))}), flush=True)


if __name__ == "__main__":
    main()
