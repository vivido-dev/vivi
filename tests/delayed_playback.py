#!/usr/bin/env python3
"""Qualify one private Vivido/Vivi route across reproducible RTT and throughput limits."""
import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from fixtures.delayed_vivi import DEMUX_FAULTS, SEEK_PHASES
from fixtures.sway_windows import visible_rectangles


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


def playback_status_label(row):
    """Keep only the playback label from the synthetic player's status bar."""
    match = re.match(r"^\d+(?::\d{2}){1,2} / (?:\d+(?::\d{2}){1,2}|--:--) \| "
                     r"(?:Vol (?:\d+%|--)|Muted) \| (.*)", row.strip())
    if match:
        for field in match[1].split(" | "):
            if field.startswith("Goto> "):
                return "Goto"
            if field in ("Paused", "Resumed", "Buffering"):
                return field
    return "unknown"


def measure(args, rtt):
    scripts = Path(__file__).resolve().parent
    with tempfile.TemporaryDirectory(prefix="vivi-rtt-", dir="/tmp") as temp:
        root = Path(temp)
        env = dict(os.environ, XDG_RUNTIME_DIR=temp, AGENT_MESH_WATCH="off")
        env.pop("VIVIDO_SOCKET", None)
        env.pop("VIVIDO_WINDOW_ID", None)
        route = root / "route.json"
        startup = root / "startup"
        phase = "flush-audio" if args.demux_fault else args.disconnect_seek or args.hold_seek
        eof_peer = args.delay_eof_audio and args.seek_peer
        observe_retirement = bool(args.disconnect_seek or args.demux_fault or eof_peer)
        child = [
            sys.executable, scripts / "fixtures/delayed_vivi.py", "--vivi", args.vivi,
            "--media", args.media, "--rtt-ms", str(rtt), "--report", route,
            *(["--trace-control"] if args.trace_control else []),
            *(["--delay-eof-audio"] if args.delay_eof_audio else []),
            *(["--hold-seek", phase] if phase else []),
            *(["--disconnect"] if args.disconnect_seek else []),
            *(["--demux-fault", args.demux_fault] if args.demux_fault else []),
            *(["--disconnect-retry"] if args.disconnect_retry else []),
            *(["--resource-check"] if args.resource_check else []),
            *(["--after-accept"] if args.after_accept else []),
        ]
        if args.resource_check:
            subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror",
                            scripts / "fixtures/macos_playback_resources.c", "-o", root / "sample"], check=True)
        peer_command = [args.vivi, "--fullscreen", args.peer_media or args.media]
        if args.wayland_windows:
            # Tiling the second window changes the first window's geometry. Start
            # the two players once both native views have received a rectangle.
            layout_ready = root / "layout-ready"
            wait_for_layout = [
                "sh", "-c", 'printf "\\n"; while [ ! -f "$1" ]; do sleep 0.05; done; shift; exec "$@"',
                "playback-layout", layout_ready,
            ]
            child = [*wait_for_layout, *child]
            peer_command = [*wait_for_layout, *peer_command]
            display = Path(os.environ.get("WAYLAND_DISPLAY", "wayland-0"))
            if not display.is_absolute():
                display = Path(os.environ["XDG_RUNTIME_DIR"]) / display
            env["WAYLAND_DISPLAY"] = str(display)
            native_socket = root / "presenter.sock"
            native_size = ["-o", "window.dimensions.columns=120", "-o", "window.dimensions.lines=40"]
            backend = ["--socket", str(native_socket), *native_size]
        else:
            backend = ["--headless", "--foreground", "--session", f"vivi-rtt-{rtt}",
                       "--headless-size", "120x40"]
        with startup.open("w") as out:
            host = subprocess.Popen(
                [args.vivido, *backend, *(["--hold"] if observe_retirement else []), "-e", *child],
                env=env, stdout=out, stderr=subprocess.DEVNULL, start_new_session=True,
            )
        started = time.monotonic()
        deadline = started + 90
        socket = window = peer_socket = peer_host = None
        native_pids = [host.pid]
        result = {"rtt_ms": rtt, "transition_deadline_s": args.transition_timeout}

        def msg(*parts, address=None):
            return subprocess.check_output(
                [args.vivido, "msg", "--socket", address or socket, *parts], env=env, text=True, timeout=10,
            )

        try:
            while time.monotonic() < deadline and host.poll() is None:
                if args.wayland_windows:
                    if native_socket.is_socket():
                        socket = str(native_socket)
                        break
                else:
                    found = re.search(r"^VIVIDO_SOCKET=(.+?); export VIVIDO_SOCKET$", startup.read_text(), re.MULTILINE)
                    if found:
                        socket = found[1]
                        break
                time.sleep(0.05)
            if not socket:
                raise RuntimeError("private presenter did not start")
            while time.monotonic() < deadline and host.poll() is None and not route.exists():
                windows = json.loads(msg("list-windows"))["windows"]
                if windows:
                    window = str(windows[0]["window_id"])
                    break
                time.sleep(0.05)
            if window is None:
                raise RuntimeError("private producer window did not stay open")
            peer = None
            if args.seek_peer or observe_retirement or args.resource_check:
                if args.wayland_windows:
                    # The Linux shell owns one native tab strip per process.
                    peer_socket = root / "peer.sock"
                    peer_host = subprocess.Popen(
                        [args.vivido, "--socket", peer_socket, *native_size, "-e", *peer_command],
                        env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True,
                    )
                    native_pids.append(peer_host.pid)
                    while time.monotonic() < deadline and peer_host.poll() is None:
                        if peer_socket.is_socket():
                            windows = json.loads(msg("list-windows", address=peer_socket))["windows"]
                            if windows:
                                peer = str(windows[0]["window_id"])
                                break
                        time.sleep(0.05)
                    if peer is None:
                        raise RuntimeError("independent native peer did not start")
                else:
                    peer = msg("create-window", "--no-activate", "-e", *peer_command).strip()
            if args.wayland_windows:
                map_deadline = min(deadline, time.monotonic() + 10)
                while True:
                    try:
                        result["sway_rectangles"] = visible_rectangles(native_pids)
                        break
                    except RuntimeError:
                        if time.monotonic() >= map_deadline or host.poll() is not None:
                            raise
                        time.sleep(0.05)
                layout_ready.touch()
            while time.monotonic() < deadline and host.poll() is None:
                if route.exists():
                    raise RuntimeError("producer retired before linked playback started")
                targets = [(socket, window), (peer_socket or socket, peer)] if peer else [(socket, window)]
                if all(linked(json.loads(msg("vivid", "tracks", "--window-id", w, address=addr))["tracks"])
                       for addr, w in targets):
                    break
                time.sleep(0.15)
            else:
                raise RuntimeError("linked playback did not start within 90 seconds")
            result["linked_start_ms"] = round((time.monotonic() - started) * 1000, 1)
            if args.wayland_windows:
                result["wayland_windows"] = []
                for addr, target in targets:
                    state = json.loads(msg("diagnose", "--window-id", target, address=addr))["renderer"]
                    if state["headless"] or not state["has_presented_frame"]:
                        raise RuntimeError("Wayland window did not present a native frame")
                    result["wayland_windows"].append({"window_id": int(target),
                                                      "frame_sequence": state["frame_sequence"]})
            smoke = subprocess.run(
                [sys.executable, scripts / "playback_smoke.py", "--binary", args.vivido,
                 "--socket", socket, "--window", window, "--cycles", str(args.cycles),
                 "--frame-us", "41667", "--transition-timeout", str(args.transition_timeout),
                 *(["--resume-during-advance"] if args.resume_during_advance else []),
                 *(["--first-resume-control", args.first_resume_control] if args.first_resume_control else []),
                 *(["--resource-dir", root, "--presenter-pid", str(host.pid)] if args.resource_check else []),
                 *(["--seek-gate-dir", root] if phase else []),
                 *(["--demux-fault", args.demux_fault] if args.demux_fault else []),
                 *(["--disconnect-seek", phase] if args.disconnect_seek else []),
                 *(["--disconnect-retry"] if args.disconnect_retry else []),
                 *(["--peer-window", peer] if peer else []),
                 *(["--peer-socket", peer_socket] if peer_socket else []),
                 *(["--sway-presenter-pid", *map(str, native_pids)] if args.wayland_windows else []),
                 *(["--eof-peer-dir", root] if eof_peer else []),
                 *(["--trace-control"] if args.trace_control else []),
                 *(["--paused-eof-pts-us", str(args.paused_eof_pts_us)]
                   if args.paused_eof_pts_us is not None else [])],
                env=env, capture_output=True, text=True, check=False,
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
                if args.wayland_windows:
                    try:
                        state = []
                        for w in json.loads(msg("list-windows"))["windows"]:
                            tracks = json.loads(msg("vivid", "tracks", "--window-id", str(w["window_id"])))["tracks"]
                            state.append({
                                "window_id": w["window_id"], "occluded": w.get("occluded"),
                                "visible": w.get("visible"),
                                "tracks": [{k: t.get(k) for k in ("kind", "channel_generation", "lifecycle",
                                                                  "last_presented_pts_us", "last_presentation_id")}
                                           for t in tracks],
                            })
                        result["window_state_at_failure"] = state
                    except (KeyError, ValueError, OSError, subprocess.SubprocessError):
                        pass
                try:
                    row = msg("get-text", "--rows", "1", "--window-id", window)
                    result["player_status_label"] = playback_status_label(row)
                except (OSError, subprocess.SubprocessError):
                    pass
                try:
                    batch = json.loads(msg("vivid", "trace", "--category", "lifecycle", "--tail",
                                           "--limit", "128", "--window-id", window))
                    losses = []
                    for event in batch["events"]:
                        if event["event"] == "track_lost":
                            state = event["data"]
                            failure = state["failure"]
                            loss = {"track": event["track"], "generation": state["channel_generation"],
                                    "kind": failure["kind"], "io_kind": failure["io_kind"],
                                    "error_code": failure["error_code"]}
                            diagnostic = failure.get("diagnostic", "")
                            if diagnostic == "linked audio output clock stalled":
                                loss["cause"] = "linked_clock_stall"
                            elif diagnostic.startswith("audio output stream error:"):
                                loss["cause"] = "output_stream_error"
                            losses.append(loss)
                    result["track_losses"] = losses
                except (KeyError, ValueError, OSError, subprocess.SubprocessError):
                    pass
        finally:
            if peer_host is not None and peer_host.poll() is None:
                try:
                    msg("quit", address=peer_socket)
                    peer_host.wait(timeout=5)
                except (OSError, subprocess.SubprocessError):
                    peer_host.kill()
                    peer_host.wait()
            if phase:
                # Let a failed driver retire Vivi even if it stopped before sending Resume.
                (root / "release").touch()
            if socket and host.poll() is None:
                if window and not route.exists():
                    try:
                        if result.get("player_status_label") == "Goto":
                            msg("key", "Escape", "--window-id", window)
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
                if transport.get("source_setup_error"):
                    result.update(passed=False, error=transport["source_setup_error"])
                control_lost = args.disconnect_seek and phase not in ("open-audio", "open-video")
                video_lost = args.demux_fault in ("video-read", "video-seek") or (phase == "open-video" and args.disconnect_retry)
                expected_exit = int(bool(control_lost or video_lost))
                if result.get("passed") and (transport["refused_connections"] or transport["producer_exit"] != expected_exit):
                    result.update(passed=False, error="relay refused a connection or producer exit status was unexpected")
                if args.delay_eof_audio and result.get("passed"):
                    phases = {step["phase"]: step["monotonic_ns"] for step in result["cycles"] if "phase" in step}
                    if not (phases["paused_eof_start"] <= transport.get("eof_audio_held_ns", 0)
                            < transport.get("eof_audio_released_ns", 0) <= phases["paused_eof_back"]):
                        result.update(passed=False, error="expected delayed audio payload during the paused EOF seek")
                if phase and result.get("passed") and "held_ms" not in transport["seek_gate"]:
                    result.update(passed=False, error="seek request did not observe a gate release")
                if args.demux_fault and result.get("passed"):
                    details = transport["seek_gate"].get("source_fault", {})
                    if details.get("kind") != args.demux_fault or transport["half_close_timeouts"]:
                        result.update(passed=False, error="source fault did not run or relay failed to drain")
                    elif args.demux_fault == "audio-seek" and transport.get("audio_failures") != {"worker_NotSeekable": 1}:
                        result.update(passed=False, error="expected one NotSeekable error from the replacement audio worker")
                    elif args.demux_fault == "video-seek" and (
                        transport.get("producer_error") != "vivi: could not seek media on a non-seekable input"
                        or transport.get("audio_failures")
                    ):
                        result.update(passed=False, error="expected the active video seek to fail with NotSeekable")
                    elif args.demux_fault == "audio-reopen" and transport.get("audio_failures") not in (
                        {"worker_Other": 1}, {"worker_NotFound": 1},
                    ):
                        result.update(passed=False, error="expected one native audio worker failure")
                    elif args.demux_fault == "video-read" and transport.get("producer_error") not in (
                        "vivi: access-unit NAL exceeds packet", "vivi: truncated access-unit NAL length",
                    ):
                        result.update(passed=False, error="expected the truncated video access unit to be rejected")
                if result.get("passed") and args.resource_check:
                    expected = {"BULK": (args.cycles + 1) // 2, "REALTIME": args.cycles // 2}
                    if transport.get("resource_drops") != expected or transport["half_close_timeouts"]:
                        result.update(passed=False, error="resource trial disconnect counts or relay drain failed")
                if result.get("passed") and args.disconnect_seek:
                    gate = transport["seek_gate"]
                    expected = 1 + args.disconnect_retry
                    if gate.get("disconnections") != expected or transport["half_close_timeouts"]:
                        result.update(passed=False, error="unexpected number of disconnects or relay drain timeout")
                    elif args.after_accept and gate.get("acceptances_withheld") != expected:
                        result.update(passed=False, error="presenter acceptance was not withheld on each disconnected lane")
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
    phase = cli.add_mutually_exclusive_group()
    phase.add_argument("--delay-eof-audio", action="store_true",
                       help="delay the first replacement audio packet during a paused seek to the final picture")
    phase.add_argument("--hold-seek", choices=SEEK_PHASES,
                       help="hold this outgoing request until the smoke test sends Resume")
    phase.add_argument("--disconnect-seek", choices=SEEK_PHASES,
                       help="disconnect at this seek phase and check isolation against a second producer")
    phase.add_argument("--resource-check", action="store_true",
                       help="on macOS, count live workers and descriptors after alternating media lane losses")
    phase.add_argument("--demux-fault", choices=DEMUX_FAULTS,
                       help="exercise a failed audio reopen, a non-seekable audio or video input, or truncated H.264 pre-roll")
    cli.add_argument("--disconnect-retry", action="store_true", help="also disconnect the replacement lane's retry")
    cli.add_argument("--after-accept", action="store_true", help="disconnect after the presenter accepts the new lane")
    cli.add_argument("--peer-media", type=lambda value: Path(value).resolve(),
                     help="longer clip for the unaffected owner in repeated seek trials")
    cli.add_argument("--seek-peer", action="store_true",
                     help="require a second Vivi in the same presenter to keep playing during the hold")
    cli.add_argument("--wayland-windows", action="store_true",
                     help="present in native windows on the current Linux Wayland display")
    cli.add_argument("--trace-control", action="store_true")
    cli.add_argument("--first-resume-control", choices=("unbound-key", "timestamp-editor"),
                     help="expect a first-cycle timeout with the selected input control")
    cli.add_argument("--cycles", type=int, default=3)
    arguments = cli.parse_args()
    if arguments.wayland_windows and (sys.platform != "linux" or not os.environ.get("SWAYSOCK")):
        cli.error("--wayland-windows requires a Linux Sway display")
    if arguments.first_resume_control and not (arguments.trace_control and arguments.delay_eof_audio):
        cli.error("--first-resume-control requires a traced delayed EOF trial")
    if not 1 <= arguments.cycles <= 50:
        cli.error("cycles must be between 1 and 50")
    if arguments.delay_eof_audio and (arguments.paused_eof_pts_us is None or not arguments.trace_control
                                      or arguments.resume_during_advance):
        cli.error("--delay-eof-audio requires --paused-eof-pts-us and --trace-control on a dedicated EOF trial")
    if arguments.resource_check and (sys.platform != "darwin" or arguments.cycles < 2
                                     or arguments.paused_eof_pts_us is not None or arguments.resume_during_advance):
        cli.error("--resource-check requires macOS and at least two dedicated seek cycles")
    if arguments.peer_media and not (
        arguments.resource_check or arguments.seek_peer or arguments.disconnect_seek or arguments.demux_fault
    ):
        cli.error("--peer-media requires a two-owner trial")
    if arguments.seek_peer and not (arguments.hold_seek or arguments.disconnect_seek or arguments.delay_eof_audio):
        cli.error("--seek-peer requires a held seek or delayed EOF audio")
    if (arguments.disconnect_seek or arguments.demux_fault) and (arguments.paused_eof_pts_us is not None or arguments.resume_during_advance):
        cli.error("run playback cycles and paused EOF separately from the disconnect trial")
    if (arguments.disconnect_retry or arguments.after_accept) and arguments.disconnect_seek not in ("open-video", "open-audio"):
        cli.error("--disconnect-retry and --after-accept require an audio or video lane disconnect")
    rows = []
    for latency in arguments.rtt_ms:
        rows.append(measure(arguments, latency))
        arguments.output.write_text(json.dumps(rows, indent=2) + "\n")
        print(latency, rows[-1].get("error", "passed"), flush=True)
    raise SystemExit(int(any(not row["passed"] for row in rows)))
