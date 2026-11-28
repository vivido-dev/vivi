"""Check native decoder admission and audio fallback on a private macOS Vivido instance."""

import argparse
import json
import subprocess
import tempfile
import time
from pathlib import Path

from decoder_fixture import compile_output_sampler, decoder_windows, wait


def trial(args, root, sampler):
    with decoder_windows(args, root, args.media, deny_local_audio=args.deny_local_audio) as (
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
            subject_nodes = presenter.nodes(window, subject_id)
            subject = [first, presenter.advance(window, first)]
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
    args = parser.parse_args()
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
