#!/usr/bin/env python3
"""Qualify one private Vivido/Vivi route across reproducible RTT and throughput limits."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time


def linked(tracks):
    picture = any(
        t.get("kind") == "video" and t.get("last_presented_pts_us") is not None
        for t in tracks
    )
    clocks = [(t.get("playback") or {}) for t in tracks if t.get("kind") == "audio"]
    return picture and any(
        clock.get("paused") is False and clock.get("clock_pts_us") is not None
        for clock in clocks
    )


def measure(args, rtt):
    scripts = Path(__file__).resolve().parent
    with tempfile.TemporaryDirectory(prefix="vivi-rtt-", dir="/tmp") as temp:
        root = Path(temp)
        env = dict(os.environ, XDG_RUNTIME_DIR=temp, AGENT_MESH_WATCH="off")
        env.pop("VIVIDO_SOCKET", None)
        env.pop("VIVIDO_WINDOW_ID", None)
        route = root / "route.json"
        startup = root / "startup"
        child = [
            sys.executable, scripts / "fixtures/delayed_vivi.py", "--vivi", args.vivi,
            "--media", args.media, "--rtt-ms", str(rtt), "--report", route,
            *(["--trace-control"] if args.trace_control else []),
        ]
        with startup.open("w") as out:
            host = subprocess.Popen(
                [args.vivido, "--headless", "--foreground", "--session", f"vivi-rtt-{rtt}",
                 "--headless-size", "120x40", "-e", *child],
                env=env, stdout=out, stderr=subprocess.DEVNULL, start_new_session=True,
            )
        started = time.monotonic()
        deadline = started + 90
        socket = window = None
        result = {"rtt_ms": rtt, "transition_deadline_s": args.transition_timeout}

        def msg(*parts):
            return subprocess.check_output(
                [args.vivido, "msg", "--socket", socket, *parts], env=env, text=True, timeout=10,
            )

        try:
            while time.monotonic() < deadline and host.poll() is None:
                found = re.search(r"^VIVIDO_SOCKET=(.+?); export VIVIDO_SOCKET$", startup.read_text(), re.M)
                if found:
                    socket = found[1]
                    break
                time.sleep(0.05)
            if not socket:
                raise RuntimeError("private presenter did not start")
            window = str(json.loads(msg("list-windows"))["windows"][0]["window_id"])
            while time.monotonic() < deadline and host.poll() is None:
                if linked(json.loads(msg("vivid", "tracks", "--window-id", window))["tracks"]):
                    break
                time.sleep(0.15)
            else:
                raise RuntimeError("linked playback did not start within 90 seconds")
            result["linked_start_ms"] = round((time.monotonic() - started) * 1000, 1)
            smoke = subprocess.run(
                [sys.executable, scripts / "playback_smoke.py", "--binary", args.vivido,
                 "--socket", socket, "--window", window, "--cycles", str(args.cycles),
                 "--frame-us", "41667", "--transition-timeout", str(args.transition_timeout),
                 *(["--resume-during-advance"] if args.resume_during_advance else []),
                 *(["--trace-control"] if args.trace_control else []),
                 *(["--paused-eof-pts-us", str(args.paused_eof_pts_us)]
                   if args.paused_eof_pts_us is not None else [])],
                env=env, capture_output=True, text=True,
                timeout=10 + args.cycles * (2 + 4 * args.transition_timeout),
            )
            result["cycles"] = [
                json.loads(line) for line in smoke.stdout.splitlines() if line.startswith("{")
            ]
            if smoke.returncode:
                raise RuntimeError(smoke.stderr.strip().splitlines()[-1])
            result["passed"] = True
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as exc:
            result.update(passed=False, error=str(exc))
            if args.trace_control and socket and window and host.poll() is None:
                try:
                    batch = json.loads(msg("vivid", "trace", "--category", "lifecycle", "--tail",
                                           "--limit", "128", "--window-id", window))
                    losses = []
                    for event in batch["events"]:
                        if event["event"] == "track_lost":
                            state = event["data"]
                            failure = state["failure"]
                            losses.append({"track": event["track"], "generation": state["channel_generation"],
                                           "kind": failure["kind"], "io_kind": failure["io_kind"],
                                           "error_code": failure["error_code"]})
                    result["track_losses"] = losses
                except (KeyError, ValueError, OSError, subprocess.SubprocessError):
                    pass
        finally:
            if socket and host.poll() is None:
                if window:
                    try:
                        msg("typing", "q", "--window-id", window)
                    except (OSError, subprocess.SubprocessError):
                        pass
                    end = time.monotonic() + 4
                    while not route.exists() and time.monotonic() < end:
                        time.sleep(0.05)
                try:
                    msg("quit")
                except (OSError, subprocess.SubprocessError):
                    pass
            if host.poll() is None:
                host.terminate()
            try:
                host.wait(timeout=8)
            except subprocess.TimeoutExpired:
                host.kill()
                host.wait()
            if route.exists():
                transport = json.loads(route.read_text())
                result["transport"] = transport
                if result.get("passed") and (transport["refused_connections"] or transport["producer_exit"]):
                    result.update(passed=False, error="relay rejected a connection or producer exited with an error")
            elif result.get("passed"):
                result.update(passed=False, error="producer did not retire within the fixture teardown deadline")
        return result


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    for name in ("vivi", "vivido", "media", "output"):
        cli.add_argument("--" + name, type=lambda value: Path(value).resolve(), required=True)
    cli.add_argument("--rtt-ms", nargs="+", type=int, choices=(0, 50, 150, 400), default=[0, 50, 150, 400])
    cli.add_argument("--transition-timeout", type=int, choices=range(1, 61), default=8, metavar="SECONDS")
    cli.add_argument("--paused-eof-pts-us", type=int)
    cli.add_argument("--resume-during-advance", action="store_true")
    cli.add_argument("--trace-control", action="store_true")
    cli.add_argument("--cycles", type=int, default=3)
    arguments = cli.parse_args()
    if not 1 <= arguments.cycles <= 50:
        cli.error("cycles must be between 1 and 50")
    rows = []
    for latency in arguments.rtt_ms:
        rows.append(measure(arguments, latency))
        arguments.output.write_text(json.dumps(rows, indent=2) + "\n")
        print(latency, rows[-1].get("error", "passed"), flush=True)
    raise SystemExit(int(any(not row["passed"] for row in rows)))
