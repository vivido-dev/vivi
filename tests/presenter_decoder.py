"""Check native decoder admission and audio fallback on a private macOS Vivido instance."""

import argparse
import json
import subprocess
import tempfile
import time
from pathlib import Path

from decoder_fixture import (
    compile_output_sampler,
    decoder_windows,
    omit_audio_packet,
    wait,
)
from playback_smoke import has_presented_picture


def midstream_seek(presenter, window, peer, first, peer_before, *, loss, paused):
    def beyond_packet():
        state = presenter.sample(window, not loss)
        if state and state["pts_us"] >= 6_500_000:
            return state

    before_seek = wait(beyond_packet, "subject video beyond the six-second audio sample")
    assert before_seek["bindings"] == first["bindings"][: 1 if loss else 2]
    peer_during = presenter.sample(peer, True)
    assert peer_during and peer_during["bindings"] == peer_before["bindings"]
    assert peer_during["audio_us"] >= peer_before["audio_us"] + 1_000_000
    assert peer_during["pts_us"] >= peer_before["pts_us"] + 1_000_000

    def paused_tracks(target=None):
        tracks = presenter.query(window, "tracks")
        if not tracks or not all((t.get("playback") or {}).get("paused") is True for t in tracks):
            return None
        video = next((t for t in tracks if t["kind"] == "video"), None)
        if (
            video
            and has_presented_picture(video)
            and (
                target is None
                or (
                    len(tracks) == 2
                    and video["media_epoch"] > first["bindings"][0][5]
                    and video["last_presented_pts_us"] == target
                )
            )
        ):
            return video["last_presented_pts_us"]

    if paused:
        presenter.msg("typing", " ", "--window-id", window)
        wait(paused_tracks, "paused subject before seek")
    target = 12_000_000
    started = time.monotonic()
    presenter.msg("typing", "g12", "--window-id", window)
    presenter.msg("key", "Enter", "--window-id", window)
    if paused:
        wait(lambda: paused_tracks(target), "first paused picture at the recovery target")
        time.sleep(0.2)
        assert paused_tracks(target) == target
        presenter.msg("typing", " ", "--window-id", window)

    def linked():
        state = presenter.sample(window, True)
        if state and state["pts_us"] >= target and state["audio_us"] >= target:
            return state

    recovered = wait(linked, "linked audio and video after seek")
    elapsed = round(time.monotonic() - started, 3)
    old_video, old_audio = first["bindings"]
    new_video, new_audio = recovered["bindings"]
    assert new_video[:5] == old_video[:5] and new_video[5] > old_video[5] and new_video[6] > old_video[6]
    assert new_audio[:4] == old_audio[:4] and new_audio[5] == new_video[5]
    if loss:
        assert new_audio[4] != old_audio[4], "retired audio track was reused"
    else:
        assert new_audio[4] == old_audio[4] and new_audio[6] > old_audio[6]
    return {
        "before_seek": before_seek,
        "paused_seek": paused,
        "seek_to_linked_s": elapsed,
        "recovered": recovered,
        "advanced": presenter.advance(window, recovered),
        "peer_during": peer_during,
    }


def trial(args, root, sampler):
    source = args.media
    packet = None
    if args.midstream == "loss":
        source = root / "subject.mp4"
        packet = omit_audio_packet(args.media, source)
    with decoder_windows(args, root, source, deny_local_audio=args.deny_local_audio) as (
        presenter,
        window,
        peer,
    ):
        before = wait(lambda: presenter.sample(peer, True), "peer playback")
        peer_id = before["bindings"][0]
        peer_nodes = presenter.nodes(peer, peer_id)
        started = time.monotonic()
        (root / "start").touch()
        subject = []
        output = None
        recovery = None
        expected_worker = {"missing_decoder": 0, "other_audio_failure": 0, "exit_status": 0}
        refused = args.expect in ("video-refusal", "audio-refusal")
        if refused:
            classification = (
                "video_probe_refused" if args.expect == "video-refusal" else "presenter_audio_required"
            )
            expected_worker.update(exit_status=1)
            expected_worker[classification] = 1
        else:
            linked = args.expect == "linked"

            def playing():
                if (root / "exit").exists():
                    raise RuntimeError("producer exited before admission: " + (root / "exit").read_text())
                return presenter.sample(window, linked)

            first = wait(playing, "subject playback")
            subject_id = first["bindings"][0]
            assert subject_id[0] != peer_id[0] and subject_id[1:5] == peer_id[1:5], "owner mismatch"
            if args.midstream:
                assert first["bindings"][1][1:5] == before["bindings"][1][1:5], "audio owner mismatch"
            subject_nodes = presenter.nodes(window, subject_id)
            subject = [first, presenter.advance(window, first)]
            if args.midstream:
                recovery = midstream_seek(
                    presenter, window, peer, first, before, loss=packet is not None, paused=args.paused_seek
                )
                recovery["packet"] = packet
            assert presenter.nodes(window, subject_id) == subject_nodes, "subject lost its scene node"
            pid = (root / "pid").read_text()
            output = subprocess.check_output([sampler, pid], text=True, timeout=5).strip()
            assert output == ("idle" if linked else "playing"), output
            presenter.msg("typing", "q", "--window-id", window)
        wait(lambda: (root / "exit").exists(), "producer exit")
        worker = json.loads((root / "exit").read_text())
        assert worker == expected_worker, worker

        def retired():
            counts = {k: len(presenter.query(window, k)) for k in ("sessions", "tracks", "surfaces")}
            return counts if not any(counts.values()) else None

        counts = wait(retired, "release of subject resources")
        elapsed = round(time.monotonic() - started, 3)
        at_exit = presenter.sample(peer, True)
        assert at_exit and at_exit["bindings"] == before["bindings"], "peer lost its track bindings"
        after = presenter.advance(peer, at_exit)
        assert presenter.nodes(peer, peer_id) == peer_nodes, "peer lost its scene node"
        return {
            "subject": subject,
            **({"midstream": recovery} if recovery else {}),
            "producer_output": output,
            "worker": worker,
            "remaining": counts,
            "start_to_retired_s": elapsed,
            "peer": [before, at_exit, after],
            "peer_nodes": peer_nodes,
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for opt in ("vivido", "vivi", "media", "peer-media"):
        parser.add_argument("--" + opt, type=Path, required=True)
    parser.add_argument(
        "--expect", required=True, choices=("linked", "local", "audio-refusal", "video-refusal")
    )
    parser.add_argument(
        "--deny-local-audio", action="store_true", help="apply Vivi's fallback policy to the subject"
    )
    parser.add_argument(
        "--midstream", choices=("loss", "control"), help="seek beyond a six-second AAC sample"
    )
    parser.add_argument(
        "--paused-seek", action="store_true", help="seek while paused and verify the target before resuming"
    )
    args = parser.parse_args()
    if args.midstream and args.expect != "linked":
        parser.error("--midstream requires --expect linked")
    if args.paused_seek and not args.midstream:
        parser.error("--paused-seek requires --midstream")
    if args.expect == "audio-refusal" and not args.deny_local_audio:
        parser.error("audio-refusal requires --deny-local-audio")
    if args.expect == "local" and args.deny_local_audio:
        parser.error("local output requires an enabled fallback")
    for field in ("vivido", "vivi", "media", "peer_media"):
        setattr(args, field, getattr(args, field).resolve(strict=True))
    args.peer_vivi = args.vivi
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="vivi-admission-") as work:
        root = Path(work)
        sampler = compile_output_sampler(root)
        print(json.dumps(trial(args, root, sampler)))


if __name__ == "__main__":
    main()
