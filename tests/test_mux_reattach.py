"""Regressions for independent playback during foreground replacement."""
import unittest
from unittest.mock import patch

from mux_reattach import Foreground, peer_progress


class PeerProgressTest(unittest.TestCase):
    def setUp(self):
        self.peer = object.__new__(Foreground)
        self.before = {"video_us": 23_291_666, "audio_us": 26_368_000, "receipt": 558,
                       "paused": False, "outer_session_id": 1, "outer_audio": [1, 1, 3, 1, 1],
                       "outer_video": [1, 1, 2, 1, 1]}

    def test_advancing_audio_does_not_hide_a_frozen_picture(self):
        # The native H.264 peer kept playing audio for thirteen seconds on the same picture.
        stalled = {**self.before, "audio_us": 39_413_333}
        with (
            patch.object(self.peer, "sample", return_value=stalled),
            patch("mux_reattach.time.monotonic", side_effect=[0, 0, 9]),
            patch("mux_reattach.time.sleep"),
            self.assertRaisesRegex(RuntimeError, "independent peer second timed out"),
        ):
            peer_progress(self.peer, self.before)

    def test_reused_track_ids_cannot_hide_a_replaced_session(self):
        replacement = {**self.before, "video_us": 25_000_000, "audio_us": 28_000_000,
                       "receipt": 582, "outer_session_id": 2}
        with patch.object(self.peer, "sample", return_value=replacement), self.assertRaisesRegex(
            AssertionError, "peer presenter session changed"
        ):
            peer_progress(self.peer, self.before)

    def test_missing_peer_sample_records_loss_before_interruption(self):
        evidence = {}
        diagnostic = {"inner": [{"kind": "video", "keyframe_needed": True}], "outer": []}
        with (
            patch.object(self.peer, "sample", return_value=None),
            patch.object(self.peer, "playback_diagnostic", return_value=diagnostic),
            self.assertRaisesRegex(RuntimeError, "peer lost linked playback before playing interruption"),
        ):
            self.peer.interruption_sample(evidence, "peer", "playing")
        self.assertEqual(evidence, {"pre_interruption_diagnostic": diagnostic})
