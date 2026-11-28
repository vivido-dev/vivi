#!/usr/bin/env python3
"""Run one Vivi child behind delayed, fragmented copies of its fixture pane's Unix endpoints."""
import argparse
import asyncio
import json
import os
import re
import shutil
import signal
import subprocess
import tempfile
import time
from contextlib import ExitStack, contextmanager
from pathlib import Path

CHUNK = 4096
QUEUE = 32
BYTES_PER_SECOND = 4 * 1024 * 1024
CLASSES = ("CONTROL", "INTERACTIVE", "REALTIME", "BULK")
DEMUX_FAULTS = ("audio-reopen", "audio-seek", "video-read", "video-seek")
# Control-record types or dedicated endpoint names, in a paused linked seek.
SEEK_PHASES = {
    "advance-audio": (0x0128, 1), "advance-video": (0x0128, 2),
    "flush-video": (0x0303, 1), "flush-audio": (0x0303, 2),
    "open-video": ("BULK", 1), "open-audio": ("REALTIME", 1), "play": (0x0300, 1),
}


class ControlRecords:
    """Read only the preface and record types. Skip bodies without copying or decoding."""
    def __init__(self, direction, records, lane, connection_kind=0):
        self.direction = direction
        self.records = records
        self.prefix = bytearray()
        self.preface = direction == "send"
        self.lane = lane
        self.connection_kind = connection_kind
        self.skip = 0

    def observe(self, data, gate=None):
        """Return the offset of the last header byte when the one-shot gate matches."""
        view = memoryview(data)
        hold_at = None
        while view and self.lane[0]:
            if self.skip:
                n = min(self.skip, len(view))
                self.skip -= n
                view = view[n:]
                continue
            size = 16 if self.preface else 24
            n = min(size - len(self.prefix), len(view))
            self.prefix.extend(view[:n])
            view = view[n:]
            if len(self.prefix) < size:
                continue
            if self.preface:
                self.lane[0] = self.prefix[:4] == b"VIVD" and self.prefix[6] == self.connection_kind
                self.preface = False
            else:
                self.skip = int.from_bytes(self.prefix[:4], "big")
                kind = int.from_bytes(self.prefix[4:6], "big")
                if self.records is not None and len(self.records) < 32768:
                    self.records.append((time.clock_gettime_ns(time.CLOCK_MONOTONIC), self.direction, kind))
                if gate and gate.matches(kind):
                    hold_at = len(data) - len(view) - 1
            self.prefix.clear()
        return hold_at


class InjectedDisconnect(ConnectionError):
    """Close just the stream selected for the seek trial."""


class EofAudioDelay:
    """Delay only the first AUDIO_PACKET on the audio connection opened for the final seek."""
    def __init__(self, counters):
        self.counters = counters

    def matches(self, kind):
        if kind != 0x8007 or "eof_audio_held_ns" in self.counters:
            return False
        self.counters["eof_audio_held_ns"] = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
        return True

    async def hold(self):
        await asyncio.sleep(0.4)
        self.counters["eof_audio_released_ns"] = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
        return False


def prepare_demux_fault(mode, source, directory):
    """Return a fixture-owned playback path and the action to apply before releasing FLUSH."""
    media = directory / ("source" + source.suffix)
    if mode == "audio-reopen":
        media.symlink_to(source.resolve())

        def withdraw():
            media.unlink()  # The open video descriptor still refers to the original inode.
            return {"kind": mode}

        return media, withdraw

    if mode == "video-seek":
        # A finite concat input without a segment duration allows sequential inspection
        # and playback, but av_seek_frame rejects the nonzero target on the open context.
        segment = directory / "segment"
        segment.symlink_to(source.resolve())
        media.write_text("ffconcat version 1.0\nfile segment\n")
        replacement = directory / "replacement"
        replacement.symlink_to(source.resolve())

        def restore_seekable_source():
            # Any replacement worker opens the ordinary clip. Only existing contexts
            # retain the non-seekable playlist when the seek resumes after audio FLUSH.
            replacement.replace(media)
            return {"kind": mode, "format": "concat", "declared_segment_duration": False}

        return media, restore_seekable_source

    # The smoke driver seeks to 20 seconds. Shorten only a new copy inside the key packet
    # that the H.264 demuxer needs for that seek, after Vivi has inspected the intact source.
    shutil.copyfile(source, media)
    probe = subprocess.run([
        "ffprobe", "-v", "error", "-select_streams", "v:0", "-read_intervals", "20%+#1",
        "-show_packets", "-show_streams", "-show_entries", "stream=codec_name:packet=flags,pos,size,pts_time",
        "-of", "json", str(media),
    ], capture_output=True, text=True, check=True, timeout=15)
    info = json.loads(probe.stdout)
    if len(info["packets"]) != 1 or len(info["streams"]) != 1:
        raise ValueError("missing video key packet")
    packet, = info["packets"]
    offset, size = int(packet["pos"]), int(packet["size"])
    length = media.stat().st_size
    if (info["streams"][0]["codec_name"] != "h264" or "K" not in packet["flags"] or size < 8
        or not 0 <= float(packet["pts_time"]) <= 20 or offset < 0 or offset + size > length):
        raise ValueError("video-read requires a seekable H.264 fixture with a key packet at or before 20 s")

    def truncate():
        end = offset + size // 2
        with media.open("r+b") as private_copy:
            private_copy.truncate(end)
        return {"kind": mode, "original_bytes": length, "remaining_bytes": end,
                "packet_offset": offset, "packet_size": size, "packet_pts_s": packet["pts_time"]}

    return media, truncate


@contextmanager
def nonseekable_audio(source, directory):
    """Expose two valid Opus packets on a pipe when the replacement audio worker opens its input."""
    media = directory / ("source" + source.suffix)
    media.symlink_to(source.resolve())
    read_fd, write_fd = os.pipe()
    with os.fdopen(read_fd, "rb") as reader:
        with os.fdopen(write_fd, "wb") as writer:
            # No reader consumes bytes until after FLUSH. Bound the preparation even for a
            # source with oversized packets or tags, and close the writer to leave a finite input.
            os.set_blocking(write_fd, False)
            subprocess.run([
                "ffmpeg", "-nostdin", "-v", "error", "-i", str(source), "-map", "0:a:0",
                "-map_metadata", "-1", "-frames:a", "2", "-c:a", "copy", "-f", "opus", "pipe:1",
            ], stdout=writer, stderr=subprocess.DEVNULL, check=True, timeout=15)
        pipe_path = Path(f"/dev/fd/{reader.fileno()}")
        if not pipe_path.exists():
            raise ValueError("audio-seek requires /dev/fd")
        replacement = directory / "replacement"
        replacement.symlink_to(pipe_path)

        def switch():
            replacement.replace(media)
            return {"kind": "audio-seek", "format": "ogg", "codec": "opus"}

        yield media, switch, (reader.fileno(),)


class SeekGate:
    def __init__(self, directory, phase, disconnect=False):
        self.directory = directory
        self.kind, self.remaining = SEEK_PHASES[phase]
        self.disconnect = disconnect
        self.result = {"phase": phase}
        self.source_fault = None

    def matches(self, kind):
        if kind != self.kind or not self.remaining or not (self.directory / "armed").exists():
            return False
        self.remaining -= 1
        return self.remaining == 0

    async def hold(self):
        (self.directory / "held").touch()
        start = time.monotonic()
        while not (self.directory / "release").exists():
            if time.monotonic() - start >= 10:
                self.result["timed_out"] = True
                return
            await asyncio.sleep(0.005)
        self.result["held_ms"] = round((time.monotonic() - start) * 1000, 1)
        if self.source_fault:
            self.result["source_fault"] = self.source_fault()
        return self.disconnect


async def disconnect_after_accept(reader, gate, retry):
    # The positive reply starts with a record header (only the producer sends a preface).
    # Drop it before Vivi sees acceptance. No reply body or media is needed.
    header = await asyncio.wait_for(reader.readexactly(24), 10)
    if int.from_bytes(header[4:6], "big") == 0x8008:
        gate.result["acceptances_withheld"] = gate.result.get("acceptances_withheld", 0) + 1
        if retry or await gate.hold():
            raise InjectedDisconnect


async def forward(reader, writer, rtt_ms, counters, trace=None, gate=None):
    """Preserve ordered bytes with bounded independent delay and backpressure in this direction."""
    queue = asyncio.Queue(maxsize=QUEUE)
    loop = asyncio.get_running_loop()

    async def receive():
        while True:
            try:
                data = await reader.read(CHUNK)
            except OSError as error:
                await queue.put((loop.time(), error))
                return
            if trace and trace.direction == "send":
                hold_at = trace.observe(data, gate)
                if hold_at is not None:
                    # Forward everything up to the last header byte. The presenter
                    # can finish preceding records but cannot dispatch this request.
                    if hold_at:
                        await queue.put((loop.time(), data[:hold_at]))
                    if await gate.hold():
                        # Let the forwarding task drain the prefix before it closes the stream.
                        await queue.put((loop.time(), InjectedDisconnect()))
                        return
                    data = data[hold_at:]
            await queue.put((loop.time(), data))
            if not data:
                return

    receiver = asyncio.create_task(receive())
    due = loop.time()
    sequence = 0
    try:
        while True:
            arrival, data = await queue.get()
            if isinstance(data, OSError):
                raise data
            if not data:
                if writer.can_write_eof():
                    writer.write_eof()
                return
            # Repeat a deterministic +/-25% one-way variation around half the requested RTT.
            variation = (0, -1, 0, 1)[sequence % 4]
            delay = (rtt_ms / 2000) * (1 + variation / 4)
            due = max(due + len(data) / BYTES_PER_SECOND, arrival + delay)
            await asyncio.sleep(max(0, due - loop.time()))
            # Preserve frame contents while exercising incremental reads at record boundaries.
            writer.write(data[:1])
            await writer.drain()
            if len(data) > 1:
                await asyncio.sleep(0)
                writer.write(data[1:])
                await writer.drain()
                counters["split_chunks"] += 1
            if trace and trace.direction == "receive":
                trace.observe(data)
            counters["bytes_forwarded"] += len(data)
            sequence += 1
    finally:
        receiver.cancel()
        await asyncio.gather(receiver, return_exceptions=True)


async def run(args):
    environment = os.environ.copy()
    counters = {
        "connections": 0, "peak_connections": 0, "refused_connections": 0,
        "half_close_timeouts": 0, "bytes_forwarded": 0, "split_chunks": 0,
    }
    records = [] if args.trace_control else None
    gate = SeekGate(args.report.parent, args.hold_seek, args.disconnect) if args.hold_seek else None
    pending = set()
    servers = []
    routes = {}
    audio_connections = 0

    async def relay(reader, writer, upstream, name):
        nonlocal audio_connections
        task = asyncio.current_task()
        if len(pending) >= 16:
            counters["refused_connections"] += 1
            writer.close()
            return
        pending.add(task)
        counters["peak_connections"] = max(counters["peak_connections"], len(pending))
        peer = None
        pumps = []
        try:
            if args.resource_check and name in ("BULK", "REALTIME"):
                marker = args.report.parent / f"drop-{name}"
                if marker.exists():
                    marker.unlink()
                    drops = counters.setdefault("resource_drops", {})
                    drops[name] = drops.get(name, 0) + 1
                    return
            retry = args.disconnect_retry and name == gate.kind and gate.result.get("disconnections") == 1
            selected = retry or (gate and gate.matches(name))
            if selected and not args.after_accept and (retry or await gate.hold()):
                raise InjectedDisconnect
            upstream_reader, peer = await asyncio.open_unix_connection(upstream, limit=CHUNK * QUEUE)
            counters["connections"] += 1
            # Only the producer sends a preface. Its kind also selects tracing for the reply stream.
            lane = [True]
            delay_audio = False
            if args.delay_eof_audio and name == "REALTIME":
                audio_connections += 1
                delay_audio = audio_connections == 2
            outgoing = ControlRecords("send", records, lane) if args.trace_control or gate else None
            outgoing_gate = gate
            if delay_audio:
                outgoing = ControlRecords("send", None, [True], connection_kind=2)
                outgoing_gate = EofAudioDelay(counters)
                lane[0] = False
            pumps = [
                asyncio.create_task(forward(reader, peer, args.rtt_ms, counters, outgoing, outgoing_gate)),
                asyncio.create_task(disconnect_after_accept(upstream_reader, gate, retry)
                                    if selected and args.after_accept else
                                    forward(upstream_reader, writer, args.rtt_ms, counters,
                                            ControlRecords("receive", records, lane) if args.trace_control else None)),
            ]
            # Closing a Vivid channel shuts down both socket directions. Leave enough time for
            # the bounded reverse queue and its final delayed reply, then release both endpoints.
            # A peer that keeps its write half open must not consume a relay slot forever.
            completed, draining = await asyncio.wait(pumps, return_when=asyncio.FIRST_COMPLETED)
            for pump in completed:
                pump.result()
            if draining:
                drain_seconds = 1 + 2 * args.rtt_ms / 1000 + QUEUE * CHUNK / BYTES_PER_SECOND
                finished, overdue = await asyncio.wait(draining, timeout=drain_seconds)
                if overdue:
                    if args.resource_check:
                        key = name + ("-to-presenter" if pumps[0] in overdue else "-to-producer")
                        stalls = counters.setdefault("drain_timeouts", {})
                        stalls[key] = stalls.get(key, 0) + 1
                    raise TimeoutError
                for pump in finished:
                    pump.result()
        except InjectedDisconnect:
            gate.result["disconnections"] = gate.result.get("disconnections", 0) + 1
        except TimeoutError:
            counters["half_close_timeouts"] += 1
        except (BrokenPipeError, ConnectionResetError, asyncio.IncompleteReadError):
            pass
        finally:
            for pump in pumps:
                pump.cancel()
            await asyncio.gather(*pumps, return_exceptions=True)
            if peer:
                peer.close()
            writer.close()
            pending.discard(task)

    async def errors(stream):
        # Only the dedicated child's final CLI error is useful here. Never include endpoint
        # names or capability material from its inherited discovery and authentication environment.
        async for line in stream:
            if line.startswith(b"vivi: "):
                message = line.decode(errors="replace").strip()
                for key, value in environment.items():
                    if key.startswith("VIVID_") and value:
                        message = message.replace(value, "<redacted>")
                counters["producer_error"] = message[:512]
                if args.trace_control or args.demux_fault:
                    # Record the worker's error class or transition stage, never peer error bodies.
                    failure = re.fullmatch(r"vivi: presenter audio track [0-9]+ worker failed with ([A-Za-z]+)", message)
                    stage = re.match(r"vivi: presenter audio track [0-9]+ could not (advance|open) (?:after|for) seek", message)
                    if failure or stage:
                        key = "worker_" + failure[1] if failure else "seek_" + stage[1]
                        failures = counters.setdefault("audio_failures", {})
                        failures[key] = failures.get(key, 0) + 1

    process = None
    with tempfile.TemporaryDirectory(prefix="vivi-delay-", dir="/tmp") as temp, ExitStack() as resources:
        try:
            lane_gate = args.delay_eof_audio or args.resource_check or (gate and gate.kind in CLASSES)
            endpoints = {name: environment.get(f"VIVID_ENDPOINT_{name}") for name in CLASSES}
            if lane_gate:
                # Mirror SDK discovery before assigning separate local listeners. Some
                # presenters serve every class on one upstream Unix socket.
                endpoints["BULK"] = endpoints["BULK"] or endpoints["CONTROL"]
                endpoints["REALTIME"] = endpoints["REALTIME"] or endpoints["BULK"]
            for name in CLASSES:
                key = f"VIVID_ENDPOINT_{name}"
                endpoint = endpoints[name]
                if not endpoint:
                    continue
                route_key = (endpoint, name if lane_gate else None)
                if route_key not in routes:
                    if not endpoint.startswith("unix:/"):
                        raise ValueError("this fixture requires an inherited local Unix endpoint")
                    local = Path(temp) / f"route-{len(routes)}"

                    async def accept(reader, writer, path=endpoint[5:], lane_name=name):
                        await relay(reader, writer, path, lane_name)

                    servers.append(await asyncio.start_unix_server(accept, path=local, limit=CHUNK * QUEUE))
                    routes[route_key] = f"unix:{local}"
                environment[key] = routes[route_key]
            if "VIVID_ENDPOINT_CONTROL" not in environment:
                raise ValueError("launch this fixture inside its dedicated presenter pane")
            media = args.media
            pass_fds = ()
            if args.demux_fault:
                try:
                    if args.demux_fault == "audio-seek":
                        media, gate.source_fault, pass_fds = resources.enter_context(nonseekable_audio(media, Path(temp)))
                    else:
                        media, gate.source_fault = prepare_demux_fault(args.demux_fault, media, Path(temp))
                except (OSError, KeyError, ValueError, subprocess.SubprocessError):
                    counters["source_setup_error"] = {
                        "video-read": "video-read needs ffprobe and a seekable H.264 clip covering 20 seconds",
                        "video-seek": "could not prepare the private FFmpeg concat input",
                        "audio-seek": "audio-seek needs /dev/fd, ffmpeg and a clip with Opus audio",
                        "audio-reopen": "could not prepare the private audio source",
                    }[args.demux_fault]
                    return 2
            verbose = args.trace_control or args.demux_fault
            process = await asyncio.create_subprocess_exec(
                args.vivi, *(["--verbose"] if verbose else []), "--fullscreen", media,
                env=environment, stderr=asyncio.subprocess.PIPE, pass_fds=pass_fds,
            )
            if args.resource_check:
                (args.report.parent / "producer.pid").write_text(str(process.pid))
            error_task = asyncio.create_task(errors(process.stderr))
            loop = asyncio.get_running_loop()
            loop.add_signal_handler(signal.SIGTERM, process.terminate)
            try:
                counters["producer_exit"] = await process.wait()
                await error_task
                if counters["producer_exit"] == 0:
                    counters.pop("producer_error", None)
                return counters["producer_exit"]
            finally:
                loop.remove_signal_handler(signal.SIGTERM)
        finally:
            for server in servers:
                server.close()
                await server.wait_closed()
            if process and process.returncode is None:
                process.terminate()
                await process.wait()
            tasks = list(pending)
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
            if args.trace_control:
                counters["control_trace"] = records
                counters["control_trace_saturated"] = len(records) == 32768
            if gate:
                counters["seek_gate"] = gate.result
            args.report.write_text(json.dumps(dict(rtt_ms=args.rtt_ms,
                bytes_per_second_per_direction=BYTES_PER_SECOND, **counters)) + "\n")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--trace-control", action="store_true")
    cli.add_argument("--delay-eof-audio", action="store_true")
    cli.add_argument("--hold-seek", choices=SEEK_PHASES)
    cli.add_argument("--disconnect", action="store_true")
    cli.add_argument("--disconnect-retry", action="store_true")
    cli.add_argument("--resource-check", action="store_true")
    cli.add_argument("--demux-fault", choices=DEMUX_FAULTS)
    cli.add_argument("--after-accept", action="store_true")
    cli.add_argument("--rtt-ms", type=int, required=True, choices=(0, 50, 150, 400))
    cli.add_argument("--vivi", type=Path, required=True)
    cli.add_argument("--media", type=Path, required=True)
    cli.add_argument("--report", type=Path, required=True)
    options = cli.parse_args()
    if options.demux_fault and (options.hold_seek != "flush-audio" or options.disconnect):
        cli.error("source faults require a held audio FLUSH with connected lanes")
    if options.disconnect and not options.hold_seek:
        cli.error("--disconnect requires --hold-seek")
    if (options.disconnect_retry or options.after_accept) and not (
        options.disconnect and options.hold_seek in ("open-video", "open-audio")
    ):
        cli.error("acceptance and retry faults require a selected media lane disconnect")
    raise SystemExit(asyncio.run(run(options)))
