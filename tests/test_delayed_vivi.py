"""Regression for holding a record header across arbitrary Unix stream read boundaries."""
import asyncio
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from delayed_playback import playback_status_label
from fixtures.delayed_vivi import (
    ControlRecords,
    EofAudioDelay,
    InjectedDisconnect,
    SeekGate,
    disconnect_after_accept,
    forward,
    nonseekable_audio,
    prepare_demux_fault,
)
from fixtures.sway_windows import visible_rectangles


def preface(kind):
    return b"VIVD" + bytes((1, 5, kind, 0)) + (4096).to_bytes(4, "big") + bytes(4)


class SwayVisibilityTest(unittest.TestCase):
    @patch.dict(os.environ, {"SWAYSOCK": "/fixture/socket"})
    @patch("fixtures.sway_windows.subprocess.check_output")
    def test_only_visible_nonoverlapping_views_of_the_presenter_qualify(self, get_tree):
        def view(pid, x):
            return {"type": "con", "pid": pid, "visible": True,
                    "rect": {"x": x, "y": 0, "width": 100, "height": 100}}
        left, right = view(41, 0), view(43, 100)
        tree = {"nodes": [left, view(42, 0)], "floating_nodes": [right]}
        get_tree.return_value = json.dumps(tree)
        self.assertEqual(visible_rectangles([41, 43]), [left["rect"], right["rect"]])
        for key, value in (("visible", False), ("rect", left["rect"]), ("pid", 42)):
            with self.subTest(key=key), patch.dict(right, {key: value}):
                get_tree.return_value = json.dumps(tree)
                with self.assertRaises(RuntimeError):
                    visible_rectangles([41, 43])


class PlaybackStatusTest(unittest.TestCase):
    def test_failure_report_keeps_only_the_player_label(self):
        prefix = "0:20 / 2:35 | Vol 100% | "
        for text, label in (
            (prefix + "Paused | Buffering | Space pause/resume", "Paused"),
            (prefix + "Goto> 1:30  Enter seek Esc cancel", "Goto"),
            ("1:00:00 / --:-- | Muted | Resumed | Space pause/resume", "Resumed"),
            (prefix + "arbitrary terminal text", "unknown"),
            ("some other output | Resumed", "unknown"),
        ):
            with self.subTest(label=label):
                self.assertEqual(playback_status_label(text), label)


class SeekGateTest(unittest.TestCase):
    def test_eof_delay_holds_only_the_first_audio_packet_after_channel_open(self):
        def record(kind, body):
            return len(body).to_bytes(4, "big") + kind.to_bytes(2, "big") + bytes(18) + body

        opened = preface(2) + record(0x8000, b"test")
        audio = record(0x8007, b"audio")
        stream = opened + audio * 2
        for split in range(len(stream) + 1):
            parser = ControlRecords("send", None, [True], connection_kind=2)
            gate = EofAudioDelay({})
            offsets = []
            for start, chunk in ((0, stream[:split]), (split, stream[split:])):
                match = parser.observe(chunk, gate)
                if match is not None:
                    offsets.append(start + match)
            self.assertEqual(offsets, [len(opened) + 23], split)

    def test_second_flush_holds_only_its_final_header_byte(self):
        body = bytes(range(64))
        header = len(body).to_bytes(4, "big") + b"\x03\x03" + bytes(18)
        stream = preface(0) + (header + body) * 3
        expected = len(preface(0) + header + body + header) - 1
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "armed").touch()
            for split in range(len(stream) + 1):
                records = []
                parser = ControlRecords("send", records, [True])
                gate = SeekGate(root, "flush-audio")
                offsets = []
                for start, chunk in ((0, stream[:split]), (split, stream[split:])):
                    match = parser.observe(chunk, gate)
                    if match is not None:
                        offsets.append(start + match)
                self.assertEqual(offsets, [expected], split)
                self.assertEqual([r[2] for r in records], [0x0303] * 3, split)

    def test_unarmed_control_and_media_do_not_consume_gate(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            gate = SeekGate(root, "play")
            header = bytes(4) + b"\x03\x00" + bytes(18)
            control = ControlRecords("send", None, [True])
            self.assertIsNone(control.observe(preface(0) + header, gate))
            (root / "armed").touch()
            media = ControlRecords("send", None, [True])
            self.assertIsNone(media.observe(preface(2) + header, gate))
            self.assertEqual(control.observe(header, gate), len(header) - 1)


class DemuxFaultTest(unittest.TestCase):
    @unittest.skipUnless(Path("/dev/fd").is_dir(), "audio-seek uses Unix /dev/fd")
    def test_seek_source_switches_only_the_next_open_and_closes_its_descriptor(self):
        def write_packets(*args, stdout, **kwargs):
            stdout.write(b"two packets")

        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            source = directory / "original.webm"
            source.write_bytes(b"original")
            with (
                patch("fixtures.delayed_vivi.subprocess.run", side_effect=write_packets),
                nonseekable_audio(source, directory) as (alias, switch, (fd,)),
                alias.open("rb") as existing,
            ):
                self.assertEqual(switch()["kind"], "audio-seek")
                with alias.open("rb") as reopened:
                    self.assertFalse(reopened.seekable())
                    self.assertEqual(reopened.read(), b"two packets")
                self.assertEqual(existing.read(), b"original")
            with self.assertRaises(OSError):
                os.fstat(fd)
            self.assertEqual(source.read_bytes(), b"original")

    def test_withdrawal_only_removes_the_private_name(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            source = directory / "original.mp4"
            source.write_bytes(b"intact")
            alias, withdraw = prepare_demux_fault("audio-reopen", source, directory)
            with alias.open("rb") as existing:
                withdraw()
                self.assertFalse(alias.exists())
                self.assertEqual(existing.read(), b"intact")
            self.assertEqual(source.read_bytes(), b"intact")

    def test_video_seek_reopens_the_intact_clip_without_removing_the_segment(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            source = directory / "original file.webm"
            source.write_bytes(b"original clip")
            media, restore = prepare_demux_fault("video-seek", source, directory)
            with media.open("rb") as existing:
                self.assertEqual(restore()["kind"], "video-seek")
                self.assertEqual(existing.read(), b"ffconcat version 1.0\nfile segment\n")
                self.assertTrue((directory / "segment").samefile(source))
                self.assertTrue(media.samefile(source))
            self.assertEqual(source.read_bytes(), b"original clip")

    def test_truncation_changes_only_the_private_copy_after_release(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            source = directory / "original.mp4"
            content = bytes(range(64))
            source.write_bytes(content)
            probe = {"streams": [{"codec_name": "h264"}],
                     "packets": [{"pos": "20", "size": "12", "flags": "K__", "pts_time": "14.0"}]}
            reply = subprocess.CompletedProcess([], 0, stdout=json.dumps(probe))
            with patch("fixtures.delayed_vivi.subprocess.run", return_value=reply):
                copy, truncate = prepare_demux_fault("video-read", source, directory)
            self.assertEqual(copy.read_bytes(), content)
            self.assertEqual(truncate()["remaining_bytes"], 26)
            self.assertEqual(copy.read_bytes(), content[:26])
            self.assertEqual(source.read_bytes(), content)


class SeekDisconnectTest(unittest.IsolatedAsyncioTestCase):
    async def test_partial_control_request_is_never_delivered(self):
        class Sink(bytearray):
            write = bytearray.extend

            async def drain(self):
                pass

        header = bytes(4) + b"\x03\x03" + bytes(18)
        stream = preface(0) + header * 3
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "armed").touch()
            (root / "release").touch()
            reader = asyncio.StreamReader()
            reader.feed_data(stream)
            reader.feed_eof()
            sink = Sink()
            with self.assertRaises(InjectedDisconnect):
                await asyncio.wait_for(forward(reader, sink, 0, {"split_chunks": 0, "bytes_forwarded": 0},
                                              ControlRecords("send", None, [True]), SeekGate(root, "flush-audio", True)), 1)
            self.assertEqual(sink, preface(0) + header + header[:-1])

    async def test_loss_after_acceptance_leaves_the_reply_body_unread(self):
        body = b"fixture"
        reader = asyncio.StreamReader()
        reader.feed_data(len(body).to_bytes(4, "big") + b"\x80\x08" + bytes(18) + body)
        reader.feed_eof()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "release").touch()
            gate = SeekGate(root, "open-audio", True)
            with self.assertRaises(InjectedDisconnect):
                await disconnect_after_accept(reader, gate, False)
            self.assertEqual(gate.result["acceptances_withheld"], 1)
            self.assertEqual(await reader.read(), body)
