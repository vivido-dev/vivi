"""Regression for holding a record header across arbitrary Unix stream read boundaries."""
import asyncio
import tempfile
import unittest
from pathlib import Path

from fixtures.delayed_vivi import (
    ControlRecords,
    InjectedDisconnect,
    SeekGate,
    disconnect_after_accept,
    forward,
)


def preface(kind):
    return b"VIVD" + bytes((1, 5, kind, 0)) + (4096).to_bytes(4, "big") + bytes(4)


class SeekGateTest(unittest.TestCase):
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
