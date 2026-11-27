#!/usr/bin/env python3
"""Run one Vivi child behind delayed, fragmented copies of its fixture pane's Unix endpoints."""
import argparse
import asyncio
import json
import os
from pathlib import Path
import re
import signal
import tempfile
import time


CHUNK = 4096
QUEUE = 32
BYTES_PER_SECOND = 4 * 1024 * 1024
CLASSES = ("CONTROL", "INTERACTIVE", "REALTIME", "BULK")


class ControlRecords:
    """Read only the preface and record types. Skip bodies without copying or decoding."""
    def __init__(self, direction, records, lane):
        self.direction = direction
        self.records = records
        self.prefix = bytearray()
        self.preface = direction == "send"
        self.lane = lane
        self.skip = 0

    def observe(self, data):
        view = memoryview(data)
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
                self.lane[0] = self.prefix[:4] == b"VIVD" and self.prefix[6] == 0
                self.preface = False
            else:
                self.skip = int.from_bytes(self.prefix[:4], "big")
                kind = int.from_bytes(self.prefix[4:6], "big")
                if len(self.records) < 32768:
                    self.records.append((time.clock_gettime_ns(time.CLOCK_MONOTONIC), self.direction, kind))
            self.prefix.clear()


async def forward(reader, writer, rtt_ms, counters, trace=None):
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
                trace.observe(data)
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
    records = []
    pending = set()
    servers = []
    routes = {}

    async def relay(reader, writer, upstream):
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
            upstream_reader, peer = await asyncio.open_unix_connection(upstream, limit=CHUNK * QUEUE)
            counters["connections"] += 1
            # Only the producer sends a preface. Its kind also selects tracing for the reply stream.
            lane = [True]
            pumps = [
                asyncio.create_task(forward(reader, peer, args.rtt_ms, counters,
                                            ControlRecords("send", records, lane) if args.trace_control else None)),
                asyncio.create_task(forward(upstream_reader, writer, args.rtt_ms, counters,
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
                await asyncio.wait_for(asyncio.gather(*draining), drain_seconds)
        except TimeoutError:
            counters["half_close_timeouts"] += 1
        except (BrokenPipeError, ConnectionResetError):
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
                if args.trace_control:
                    # Record the worker's error class or transition stage, never peer error bodies.
                    failure = re.fullmatch(r"vivi: presenter audio track [0-9]+ worker failed with ([A-Za-z]+)", message)
                    stage = re.match(r"vivi: presenter audio track [0-9]+ could not (advance|open) (?:after|for) seek", message)
                    if failure or stage:
                        key = "worker_" + failure[1] if failure else "seek_" + stage[1]
                        failures = counters.setdefault("audio_failures", {})
                        failures[key] = failures.get(key, 0) + 1

    process = None
    with tempfile.TemporaryDirectory(prefix="vivi-delay-", dir="/tmp") as temp:
        try:
            for name in CLASSES:
                key = f"VIVID_ENDPOINT_{name}"
                endpoint = environment.get(key)
                if not endpoint:
                    continue
                if endpoint not in routes:
                    if not endpoint.startswith("unix:/"):
                        raise ValueError("this fixture requires an inherited local Unix endpoint")
                    local = Path(temp) / f"route-{len(routes)}"

                    async def accept(reader, writer, path=endpoint[5:]):
                        await relay(reader, writer, path)

                    servers.append(await asyncio.start_unix_server(accept, path=local, limit=CHUNK * QUEUE))
                    routes[endpoint] = f"unix:{local}"
                environment[key] = routes[endpoint]
            if "VIVID_ENDPOINT_CONTROL" not in environment:
                raise ValueError("launch this fixture inside its dedicated presenter pane")
            process = await asyncio.create_subprocess_exec(
                args.vivi, *(["--verbose"] if args.trace_control else []), "--fullscreen", args.media, env=environment, stderr=asyncio.subprocess.PIPE,
            )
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
            args.report.write_text(json.dumps(dict(rtt_ms=args.rtt_ms,
                bytes_per_second_per_direction=BYTES_PER_SECOND, **counters)) + "\n")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--trace-control", action="store_true")
    cli.add_argument("--rtt-ms", type=int, required=True, choices=(0, 50, 150, 400))
    cli.add_argument("--vivi", type=Path, required=True)
    cli.add_argument("--media", type=Path, required=True)
    cli.add_argument("--report", type=Path, required=True)
    raise SystemExit(asyncio.run(run(cli.parse_args())))
