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
from pathlib import Path

from fixtures.sway_windows import visible_rectangles


def has_presented_picture(track):
    # FLUSH clears the PRESENTED milestone while the old receipt can remain visible in status.
    return (bool(track["milestones"] & (1 << 5)) and track["last_presentation_id"] > 0
            and track["last_presented_pts_us"] is not None)


def track_identity(track):
    return tuple(track[key] for key in ("window_id", "session_id", "context_id", "surface_id", "track_id"))


def binding(track):
    return (*track_identity(track), track["media_epoch"], track["channel_generation"])


def presentation_sample(video, audio):
    return {
        "video_binding": binding(video),
        "audio_binding": binding(audio),
        "video_us": video["last_presented_pts_us"],
        "receipt": video["last_presentation_id"],
        "audio_us": audio["playback"]["clock_pts_us"],
        "video_track_clock_us": (video.get("playback") or {}).get("clock_pts_us"),
        "decoded_video_us": video.get("last_decoded_pts_us"),
        "last_video_media_id": video["last_media_id"],
        "streaming": video["streaming"],
    }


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
    parser.add_argument("--first-resume-control", choices=("unbound-key", "timestamp-editor"),
                        help="negative control for tracing a stalled first resume")
    parser.add_argument("--resource-dir", type=Path, help="private relay directory with the macOS resource sampler")
    parser.add_argument("--presenter-pid", type=int, help="private headless presenter started by the fixture")
    parser.add_argument("--seek-gate-dir", type=Path, help="private directory of the one-shot seek relay")
    parser.add_argument("--disconnect-seek", help="selected disconnect phase of the isolated relay")
    parser.add_argument("--demux-fault", choices=("audio-reopen", "audio-seek", "video-read", "video-seek"),
                        help="observe the source failure injected by the private seek relay")
    parser.add_argument("--disconnect-retry", action="store_true")
    parser.add_argument("--peer-socket", help="automation socket of an independently hosted peer")
    parser.add_argument("--sway-presenter-pid", type=int, nargs="+",
                        help="check both playback windows directly on the private Sway output")
    parser.add_argument("--peer-window", help="second window whose linked tracks must progress during the hold")
    parser.add_argument("--eof-peer-dir", type=Path, help="private relay directory of a two-owner EOF trial")
    parser.add_argument("--frame-us", type=int, default=40_000)
    parser.add_argument("--seek-targets", default="20,35", help="alternating seek positions in seconds")
    parser.add_argument("--paused-eof-pts-us", type=int, help="test a paused seek to the last picture, then back")
    args = parser.parse_args()
    if args.first_resume_control and not args.trace_control:
        parser.error("--first-resume-control requires --trace-control")
    if args.resource_dir and not (args.presenter_pid and args.peer_window and args.cycles >= 2):
        parser.error("resource checks require the peer and at least two cycles")
    if args.peer_socket and (not args.socket or not args.peer_window or Path(args.socket).samefile(args.peer_socket)):
        parser.error("--peer-socket requires a peer window and a distinct subject socket")
    if args.peer_window and not (args.seek_gate_dir or args.resource_dir or args.eof_peer_dir):
        parser.error("--peer-window requires a held seek, delayed EOF audio or a resource check")
    if args.eof_peer_dir and not (args.peer_window and args.paused_eof_pts_us is not None):
        parser.error("--eof-peer-dir requires a peer window and exact paused EOF target")
    if (args.disconnect_seek or args.demux_fault) and not (args.seek_gate_dir and args.peer_window):
        parser.error("a disconnect trial requires its private relay and peer window")
    targets = [int(value) for value in args.seek_targets.split(",")]
    if args.cycles < 1 or not targets:
        parser.error("positive cycles and at least one seek target are required")
    base = [args.binary, "msg"] + (["--socket", args.socket] if args.socket else ["-t", args.instance])

    def command(*parts, window=args.window, address=None):
        endpoint = [args.binary, "msg", "--socket", address] if address else base
        return subprocess.check_output(
            endpoint + list(parts) + ["--window-id", window], text=True, timeout=10
        )

    last_tracks = []

    def tracks():
        nonlocal last_tracks
        windows = json.loads(subprocess.check_output(base + ["list-windows"], text=True, timeout=10))["windows"]
        window = next((w for w in windows if str(w["window_id"]) == args.window), None)
        if window is None:
            raise RuntimeError(f"playback window exited, last tracks={last_tracks}")
        if args.sway_presenter_pid:
            visible_rectangles(args.sway_presenter_pid)
        visible = window.get("visible", True)
        if window.get("occluded") or visible is False or (visible is None and not args.sway_presenter_pid):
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

    def paused_seek(target, old_video, old_audio, started):
        command("typing", f"g{target}")
        command("key", "Enter")
        pts = target * 1_000_000
        return wait_for(
            lambda v, a: v["channel_generation"] > old_video["channel_generation"]
            and a["channel_generation"] > old_audio["channel_generation"] and has_presented_picture(v)
            and pts <= v["last_presented_pts_us"] <= pts + args.frame_us
            and a["playback"]["paused"] is True and a["playback"]["clock_pts_us"] is not None
            and abs(a["playback"]["clock_pts_us"] - pts) < args.frame_us, "paused seek to requested frame", started)

    def trace(phase, **details):
        if args.trace_control:
            timestamp = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
            print(json.dumps({"phase": phase, "monotonic_ns": timestamp, **details}), flush=True)
            return timestamp

    def peer_sample():
        values = json.loads(command("vivid", "tracks", window=args.peer_window, address=args.peer_socket))["tracks"]
        video, = (t for t in values if t["kind"] == "video" and t["lifecycle"] == 1)
        audio, = (t for t in values if t["kind"] == "audio" and t["lifecycle"] == 1)
        assert audio["playback"]["paused"] is False, "peer paused during seek"
        return {"bindings": [binding(video), binding(audio)], "video_us": video["last_presented_pts_us"],
                "audio_us": audio["playback"]["clock_pts_us"], "receipt": video["last_presentation_id"]}

    def peer_second(start):
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            current = peer_sample()
            assert current["bindings"] == start["bindings"], "peer bindings changed during seek"
            if (current["video_us"] >= start["video_us"] + 1_000_000
                and current["audio_us"] >= start["audio_us"] + 1_000_000 and current["receipt"] > start["receipt"]):
                return current
            time.sleep(0.04)
        raise RuntimeError("peer failed to advance audio and video for one second")

    def scene_nodes(session):
        scene = json.loads(command("vivid", "scene-status", "--session-id", str(session)))
        return sorted((n["owning_context_id"], n["node_id"], n["surface_context_id"], n["surface_id"])
                      for n in scene["nodes"])

    def wait_retired():
        # The presenter keeps this window open after the CLI exits, so cleanup is observable.
        deadline = time.monotonic() + args.transition_timeout
        while time.monotonic() < deadline:
            if ((args.eof_peer_dir or args.seek_gate_dir) / "route.json").exists():
                counts = {key: len(json.loads(command("vivid", key))[key]) for key in ("tracks", "surfaces", "sessions")}
                if not any(counts.values()):
                    return counts
            time.sleep(0.04)
        raise RuntimeError("producer exit and presenter cleanup did not complete by the retirement deadline")

    def observe_retirement(old_video, target_us, nodes, started):
        deadline = started + args.transition_timeout
        result = {}
        if args.disconnect_seek == "open-audio" or args.demux_fault in ("audio-reopen", "audio-seek"):
            first = None
            while time.monotonic() < deadline:
                tracks = json.loads(command("vivid", "tracks"))["tracks"]
                if len(tracks) == 1:
                    video = tracks[0]
                    pts = video["last_presented_pts_us"]
                    if (video["kind"] == "video" and video["lifecycle"] == 1
                        and track_identity(video) == track_identity(old_video)
                        and video["channel_generation"] > old_video["channel_generation"]
                        and video["media_epoch"] > old_video["media_epoch"] and has_presented_picture(video) and pts >= target_us):
                        if first is None:
                            first = video
                        elif (binding(video) == binding(first) and pts >= first["last_presented_pts_us"] + 500_000
                              and video["last_presentation_id"] > first["last_presentation_id"]):
                            assert scene_nodes(video["session_id"]) == nodes
                            result.update(video_binding=binding(video), nodes=nodes,
                                          video_pts_us=[first["last_presented_pts_us"], pts],
                                          receipts=[first["last_presentation_id"], video["last_presentation_id"]],
                                          video_continued_ms=round((time.monotonic() - started) * 1000, 1))
                            break
                time.sleep(0.04)
            else:
                raise RuntimeError("video did not continue on its original surface after loss of the audio lane")
            command("typing", "q")
        result["retired"] = wait_retired()
        return result

    initial = wait_for(lambda v, a: a["playback"]["paused"] is not None)
    eof_peer = peer_sample() if args.eof_peer_dir else None
    if eof_peer:
        for subject, other in zip(initial, eof_peer["bindings"], strict=True):
            identity = track_identity(subject)
            assert identity[2:] == other[2:5], "owners did not reuse local context, surface and track IDs"
            if args.peer_socket:
                assert identity[:2] == other[:2], "independent presenters did not reuse window and session IDs"
            else:
                assert identity[:2] != other[:2], "subject and peer select the same owner on one presenter"
    if args.resource_dir:
        producer_pid = int((args.resource_dir / "producer.pid").read_text())

        def sample(pid):
            reading = subprocess.run([args.resource_dir / "sample", str(pid)], capture_output=True,
                                     text=True, timeout=2, check=False)
            return json.loads(reading.stdout) if reading.returncode == 0 else None

        def settled_resources(baseline):
            deadline = time.monotonic() + 3
            previous = None
            consecutive = 0
            while time.monotonic() < deadline:
                producer = sample(producer_pid)
                presenter = sample(args.presenter_pid)
                # The GPU and window event loop own other presenter threads independently.
                if presenter:
                    presenter = {k: presenter[k] for k in ("connections", "fds", "sockets")}
                counts = {"producer": producer, "presenter": presenter}
                if (producer and producer["writers"] == producer["audio_workers"] == 1 and producer["readers"] == 2
                    and presenter and presenter["connections"] == 6 and (baseline is None or counts == baseline)):
                    consecutive = consecutive + 1 if previous == counts else 1
                    if consecutive == 3:
                        return counts
                else:
                    consecutive = 0
                previous = counts
                time.sleep(0.1)
            raise RuntimeError(f"playback resources failed to settle: {counts=}, {baseline=}")

        def resumed_from(video, audio):
            return wait_for(lambda v, a: binding(v) == binding(video) and binding(a) == binding(audio)
                            and a["playback"]["paused"] is False
                            and (a["playback"]["clock_pts_us"] or 0) >= audio["playback"]["clock_pts_us"] + 500_000
                            and (v["last_presented_pts_us"] or 0) >= video["last_presented_pts_us"] + 500_000
                            and v["last_presentation_id"] > video["last_presentation_id"], "recovered playback")

        peer = peer_sample()
        peer_bindings = peer["bindings"]
        for track, other in zip(initial, peer_bindings):
            assert track_identity(track)[:2] != other[:2], "expected independent playback owners"
            assert track_identity(track)[2:] == other[2:5], "owners must reuse the local track IDs"
        baseline = None
        # Warm both media lanes with an ordinary seek before establishing the fixed baseline.
        for cycle in range(args.cycles + 1):
            command("typing", " ")
            old = wait_for(lambda v, a: a["playback"]["paused"] is True)
            lane = None if cycle == 0 else ("BULK" if cycle % 2 else "REALTIME")
            if lane:
                (args.resource_dir / f"drop-{lane}").touch(exist_ok=False)
            target = targets[cycle % len(targets)]
            started = time.monotonic()
            timings = {"seek_start_ns": time.clock_gettime_ns(time.CLOCK_MONOTONIC)} if args.trace_control else {}
            video, audio = paused_seek(target, *old, started)
            if args.trace_control:
                timings["seek_end_ns"] = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
            seek_ms = round((time.monotonic() - started) * 1000, 1)
            for prior, current, endpoint in zip(old, (video, audio), ("BULK", "REALTIME")):
                assert track_identity(prior) == track_identity(current), "seek replaced the track"
                assert current["media_epoch"] == prior["media_epoch"] + 1
                assert current["channel_generation"] == prior["channel_generation"] + 1 + (lane == endpoint)
            if args.trace_control:
                events = json.loads(command("vivid", "trace", "--category", "lifecycle", "--tail", "--limit", "128"))["events"]
                for track in (video, audio):
                    owner = {key: track[key] for key in ("session_id", "context_id", "surface_id", "track_id")}
                    opened, = (event["data"] for event in events
                               if event["event"] == "track_channel_accepted" and event["track"] == owner
                               and event["data"]["channel_generation"] == track["channel_generation"])
                    timings[track["kind"] + "_initial_credit"] = [
                        opened["maximum_body_bytes"], opened["maximum_media_records"],
                    ]
            # Give reordered output time to arrive while the same target remains paused.
            time.sleep(0.2)
            frozen_video, frozen_audio = current_pair("while holding the recovered target")
            assert binding(frozen_video) == binding(video) and binding(frozen_audio) == binding(audio)
            assert frozen_video["last_presented_pts_us"] == video["last_presented_pts_us"]
            assert frozen_audio["playback"]["paused"] is True
            assert frozen_audio["playback"]["clock_pts_us"] == audio["playback"]["clock_pts_us"]
            command("typing", " ")
            playing = resumed_from(video, audio)
            counts = settled_resources(baseline)
            if baseline is None:
                baseline = counts
            peer = peer_second(peer)
            assert peer["bindings"] == peer_bindings
            print(json.dumps({"cycle": cycle, "dropped": lane, "target_s": target, "seek_ms": seek_ms,
                              "bindings": [binding(t) for t in playing], **counts, **timings,
                              "paused_video_us": video["last_presented_pts_us"], "paused_audio_us": audio["playback"]["clock_pts_us"],
                              "video_us": playing[0]["last_presented_pts_us"], "audio_us": playing[1]["playback"]["clock_pts_us"],
                              "peer": peer}), flush=True)
        return
    if args.resume_during_advance or args.seek_gate_dir:
        if not initial[1]["playback"]["paused"]:
            command("typing", " ")
        old_video, old_audio = wait_for(lambda v, a: a["playback"]["paused"] is True)
        lane_lost = args.disconnect_seek in ("open-audio", "open-video")
        nodes = scene_nodes(old_video["session_id"]) if lane_lost or args.demux_fault else []
        if lane_lost or args.demux_fault:
            assert any(node[2:] == (old_video["context_id"], old_video["surface_id"]) for node in nodes)
        video_gen = old_video["channel_generation"]
        audio_gen = old_audio["channel_generation"]
        target_us = targets[0] * 1_000_000
        trace("interrupted_seek_start")
        if args.seek_gate_dir:
            (args.seek_gate_dir / "armed").touch()
        command("typing", f"g{targets[0]}")
        command("key", "Enter")
        deadline = time.monotonic() + args.transition_timeout
        while time.monotonic() < deadline:
            if args.seek_gate_dir and not (args.seek_gate_dir / "held").exists():
                time.sleep(0.005)
                continue
            tracks()
            changed = any((kind == "video" and generation > video_gen)
                          or (kind == "audio" and generation > audio_gen)
                          for kind, _, _, generation, _, _, _ in last_tracks)
            shown = any(kind == "video" and generation > video_gen and pts is not None
                        and pts >= target_us for kind, _, _, generation, pts, _, _ in last_tracks)
            if shown:
                raise RuntimeError("target picture arrived before the interruption")
            if changed or args.seek_gate_dir:
                break
            time.sleep(0.02)
        else:
            raise RuntimeError("seek never reached the requested interruption point")
        edge = [(kind, epoch, generation, pts) for kind, _, epoch, generation, pts, _, _ in last_tracks]
        peer = {}
        if args.peer_window:
            start = peer_sample()
            for other, affected in zip(start["bindings"], (old_video, old_audio)):
                local = track_identity(affected)
                assert other[0] != local[0] and other[2:5] == local[2:], "expected separate owners with reused IDs"
            current = peer_second(start)
            peer = {"peer": {"held_start": start, "held_end": current}}
        resume_started = time.monotonic()
        trace("interrupted_resume")
        command("typing", " ")
        if args.seek_gate_dir:
            (args.seek_gate_dir / "release").touch()
        if args.demux_fault or (args.disconnect_seek and (not lane_lost or args.disconnect_retry)):
            outcome = observe_retirement(old_video, target_us, nodes, resume_started)
            elapsed_ms = round((time.monotonic() - resume_started) * 1000, 1)
            after = peer_sample()
            assert after["bindings"] == current["bindings"]
            peer["peer"].update(after_cleanup=after, continued=peer_second(after))
            fault = {"demux_fault": args.demux_fault} if args.demux_fault else {"disconnect_seek": args.disconnect_seek}
            print(json.dumps({**fault, "edge": edge, "target_us": target_us, "elapsed_ms": elapsed_ms,
                              "original_bindings": [binding(old_video), binding(old_audio)], **outcome, **peer}), flush=True)
            return
        resumed_video, resumed_audio = wait_for(
            lambda v, a: track_identity(v) == track_identity(old_video) and track_identity(a) == track_identity(old_audio)
            and v["media_epoch"] > old_video["media_epoch"] and a["media_epoch"] > old_audio["media_epoch"]
            and v["channel_generation"] > video_gen
            and a["channel_generation"] > audio_gen and a["playback"]["paused"] is False
            and a["playback"]["clock_pts_us"] is not None and has_presented_picture(v)
            and v["last_presented_pts_us"] > target_us + args.frame_us,
            "resume during seek", resume_started,
        )
        resume_ms = round((time.monotonic() - resume_started) * 1000, 1)
        trace("interrupted_resume_shown")
        first = resumed_video["last_presented_pts_us"]
        first_clock = resumed_audio["playback"]["clock_pts_us"]

        next_video, next_audio = wait_for(
            lambda v, a: binding(v) == binding(resumed_video) and binding(a) == binding(resumed_audio)
            and a["playback"]["paused"] is False and (a["playback"]["clock_pts_us"] or 0) >= first_clock + 500_000
            and v["last_presentation_id"] > resumed_video["last_presentation_id"]
            and (v["last_presented_pts_us"] or 0) >= first + 500_000, "continued seek playback")
        if args.peer_window:
            after = peer_sample()
            assert after["bindings"] == current["bindings"] and after["receipt"] > current["receipt"]
            peer["peer"]["after_recovery"] = after
        if lane_lost:
            assert resumed_video["channel_generation"] == video_gen + 1 + (args.disconnect_seek == "open-video")
            assert resumed_audio["channel_generation"] == audio_gen + 1 + (args.disconnect_seek == "open-audio")
            assert resumed_video["media_epoch"] == old_video["media_epoch"] + 1
            assert resumed_audio["media_epoch"] == old_audio["media_epoch"] + 1
            # The repaired lane is a generation ahead of its sibling. Both still
            # participate in the next seek, each advancing from its own generation.
            command("typing", " ")
            wait_for(lambda v, a: a["playback"]["paused"] is True, "pause after lane recovery")
            seek_start = time.monotonic()
            video, audio = paused_seek(targets[-1], resumed_video, resumed_audio, seek_start)
            for previous, following in ((resumed_video, video), (resumed_audio, audio)):
                assert track_identity(previous) == track_identity(following)
                assert following["channel_generation"] == previous["channel_generation"] + 1
                assert following["media_epoch"] == previous["media_epoch"] + 1
            assert video["last_presentation_id"] > next_video["last_presentation_id"]
            peer["followup_seek"] = {
                "video_binding": binding(video), "audio_binding": binding(audio), "video_us": video["last_presented_pts_us"],
                "clock_us": audio["playback"]["clock_pts_us"], "receipt": video["last_presentation_id"],
                "elapsed_ms": round((time.monotonic() - seek_start) * 1000, 1),
            }
            assert scene_nodes(old_video["session_id"]) == nodes
            command("typing", "q")
            retired = wait_retired()
            after = peer_sample()
            assert after["bindings"] == current["bindings"]
            peer["peer"].update(after_cleanup=after, continued=peer_second(after))
            peer.update(disconnect_seek=args.disconnect_seek, retired=retired, nodes=nodes,
                        original_bindings=[binding(old_video), binding(old_audio)])
        print(json.dumps({"resume_during_advance": "passed", "before": [video_gen, audio_gen], "edge": edge,
                          "after": [resumed_video["channel_generation"], resumed_audio["channel_generation"]],
                          "resumed_pts_us": first, "resume_ms": resume_ms, "resumed_clock_us": first_clock,
                          "bindings": [binding(resumed_video), binding(resumed_audio)],
                          "continued_pts_us": next_video["last_presented_pts_us"],
                          "continued_clock_us": next_audio["playback"]["clock_pts_us"],
                          "presentation_ids": [resumed_video["last_presentation_id"], next_video["last_presentation_id"]],
                          **peer}), flush=True)
        if lane_lost:
            return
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
            and a["channel_generation"] > old_audio["channel_generation"] and has_presented_picture(v)
            and v["last_presented_pts_us"] == args.paused_eof_pts_us and a["playback"]["paused"] is True
            and abs(a["playback"]["clock_pts_us"] - args.paused_eof_pts_us) < args.frame_us, "paused EOF", eof_start)
        trace("paused_eof_shown")
        time.sleep(0.3)
        still_video, still_audio = current_pair("while the target was paused")
        assert still_video["last_presented_pts_us"] == eof_video["last_presented_pts_us"]
        assert still_audio["playback"]["clock_pts_us"] == eof_audio["playback"]["clock_pts_us"]
        back_start = time.monotonic()
        trace("paused_eof_back")
        paused_seek(targets[0], eof_video, eof_audio, back_start)
        trace("paused_eof_back_shown")
        print(json.dumps({"paused_eof_then_seek": "passed"}), flush=True)
        initial = current_pair("after seek recovery")
    if initial[1]["playback"]["paused"]:
        command("typing", " ")
    def check_cycle(cycle):
        wait_for(lambda v, a: a["playback"]["paused"] is False, f"playing before cycle {cycle + 1}")
        trace(f"cycle_{cycle + 1}_pause")
        command("typing", " ")
        video, audio = wait_for(lambda v, a: a["playback"]["paused"] is True, f"pause in cycle {cycle + 1}")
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
            video, audio = paused_seek(target, video, audio, started)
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
        if args.trace_control:
            control = args.first_resume_control if cycle == 0 else None
            if control == "timestamp-editor":
                command("typing", "g")
            timings["resume_requested_ns"] = trace(f"cycle_{cycle + 1}_resume_requested")
            receipt = json.loads(command("typing", "--report", "z" if control == "unbound-key" else " "))
            if str(receipt["window_id"]) != args.window or receipt["written_bytes"] != 1:
                raise RuntimeError("resume did not write one byte to the requested window")
            trace(f"cycle_{cycle + 1}_resume_typed", input_sequence=receipt["input_sequence"],
                  written_bytes=receipt["written_bytes"])
        else:
            command("typing", " ")
        wait_for(lambda v, a: a["playback"]["paused"] is False and v["last_presented_pts_us"] > before,
                 f"resumed picture in cycle {cycle + 1}")
        if args.trace_control:
            timings["resume_visible_ns"] = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
        time.sleep(0.4)
        video, audio = current_pair("after playback resumed")
        if args.trace_control:
            timings["offset_observed_ns"] = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
        offset = audio["playback"]["clock_pts_us"] - video["last_presented_pts_us"]
        if abs(offset) > 80_000 and args.trace_control:
            # Preserve the failing sample and whether the same bindings catch up afterward.
            observed = time.monotonic()
            samples = []
            for index in range(6):
                if index:
                    time.sleep(0.2)
                    video, audio = current_pair("while tracing the resumed A/V offset")
                samples.append({"elapsed_ms": round((time.monotonic() - observed) * 1000, 1),
                                **presentation_sample(video, audio)})
            print(json.dumps({"cycle": cycle + 1, "offset_failure_us": offset, "samples": samples, **timings}),
                  flush=True)
        assert abs(offset) <= 80_000, f"A/V offset exceeded 80 ms: {offset}"
        if args.trace_control:
            timings["presentation"] = presentation_sample(video, audio)
        print(json.dumps({"cycle": cycle + 1, "offset_us": offset, "seek_ms": latency_ms, **timings}), flush=True)
        return offset

    offsets = [check_cycle(cycle) for cycle in range(args.cycles)]
    if eof_peer:
        before_quit = peer_sample()
        assert before_quit["bindings"] == eof_peer["bindings"]
        assert all(before_quit[k] > eof_peer[k] for k in ("video_us", "audio_us", "receipt"))
        command("typing", "q")
        retired = wait_retired()
        after_quit = peer_sample()
        assert after_quit["bindings"] == eof_peer["bindings"]
        continued = peer_second(after_quit)
        print(json.dumps({"eof_peer": {"initial": eof_peer, "before_quit": before_quit,
                                      "retired": retired, "after_quit": after_quit, "continued": continued}}),
              flush=True)
    print(json.dumps({"cycles": args.cycles, "max_abs_offset_us": max(map(abs, offsets))}), flush=True)


if __name__ == "__main__":
    main()
