#!/usr/bin/env python3
"""Exercise two private native Vivi/vvmux foregrounds, then retire and replace one media presenter."""
import argparse
from contextlib import ExitStack
import json
import os
import re
from pathlib import Path
import shlex
import subprocess
import tempfile
import time


def wait_until(label, predicate, timeout=8, started=None):
    start = time.monotonic() if started is None else started
    last = None
    while time.monotonic() - start < timeout:
        try:
            last = predicate()
        except (OSError, ValueError, subprocess.CalledProcessError):
            last = None
        if last and time.monotonic() - start < timeout:
            return last
        time.sleep(0.045)
    raise RuntimeError(f"{label} timed out after {timeout}s")


class Foreground:
    def __init__(self, stack, directory, role, opts):
        self.path = path = directory / role
        path.mkdir(mode=0o700)
        self.opts = opts
        self.env = {k: v for k, v in os.environ.items()
                    if not k.startswith(("VIVID", "VVMUX", "VVAGENT", "AGENT_MESH"))}
        self.env.update(XDG_RUNTIME_DIR=str(path), XDG_CONFIG_HOME=str(path), XDG_STATE_HOME=str(path),
                        XDG_DATA_HOME=str(path), AGENT_MESH_WATCH="off", SHELL="/bin/sh")
        self.target = f"{directory.name}-{role}"
        if opts.drop_ssh:
            self.env["VIVI_TEST_SSH_ROUTE"] = str(path)
        self.socket = path / "host"
        self.config = path / "mux.toml"
        q = lambda arg: shlex.quote(str(arg))
        def script(name, source):
            output = path / name
            output.write_text("#!/bin/sh\n" + source)
            output.chmod(0o700)
            return output
        player = script("player", f'''if [ "$1" = "-c" ]; then exec /bin/sh "$@"; fi
echo "$$" > {q(path / "producer-pid")}
exec {q(opts.vivi)} --fullscreen {q(opts.media)}''')
        self.config.write_text("[general]\nshell = " + json.dumps(str(player)) + "\n")
        client = f"{q(opts.vvmux)} --config {q(self.config)}"
        if opts.loopback_ssh:
            # The remote login shares the test directory, but gets its own vvssh endpoints.
            # Forward only the private mux paths. SSH provisions the outer Vivid session itself.
            remote = script("remote-client", f'''test -n "$SSH_CONNECTION" && test "$VIVID_REMOTE" = 1 || exit 1
printf '%s\\n' "$$" >> {q(path / "ssh-clients")}
exec env XDG_RUNTIME_DIR={q(path)} XDG_CONFIG_HOME={q(path)} XDG_STATE_HOME={q(path)} \\
    XDG_DATA_HOME={q(path)} AGENT_MESH_WATCH=off SHELL=/bin/sh {client} "$@"''')
            client = shlex.join([*opts.loopback_ssh, str(remote)])
        # The same host PTY and inner process survive replacement of its vvmux foreground.
        shell = script("foreground", f'''{client} new -s {q(self.target)}
for round in 1 2; do
    touch {q(path)}/detached-$round
    while [ ! -f {q(path)}/attach-$round ]; do sleep .02; done
    {client} attach -t {q(self.target)}
done
exec /bin/sh''')
        name = self.target
        if opts.headless:
            host_args = ["--headless", "--foreground", "--headless-size", "80x28", "--session", name]
        else:
            x = 20 if role == "affected" else 660
            host_args = ["--no-activate", "--automation-name", name, "-s", str(self.socket),
                         "-o", "window.dimensions={columns=55,lines=23}",
                         f"window.position={{x={x},y=55}}"]
        output = stack.enter_context((path / "startup").open("w"))
        self.host = subprocess.Popen([opts.vivido, *host_args, "-e", shell], env=self.env,
                                     stdout=output, stderr=subprocess.DEVNULL)
        stack.callback(self.close)
        if opts.headless:
            match = wait_until("private Vivido startup", lambda: re.search(
                r"^VIVIDO_SOCKET=(.+?); export VIVIDO_SOCKET$", (path / "startup").read_text(), re.M))
            self.socket = match[1]
        self.window = wait_until("private Vivido window", lambda: self.vivido("list-windows")["windows"])[0]["window_id"]

    def visible_window(self):
        info = next(w for w in self.vivido("list-windows")["windows"] if w["window_id"] == self.window)
        assert info["visible"] and not info["occluded"], "test window is hidden or occluded"
        return {k: info[k] for k in ("pixels", "position", "visible", "occluded")}

    def call(self, parts, check=True):
        return subprocess.run(parts, env=self.env, capture_output=True, text=True, timeout=5, check=check)

    def vivido(self, *args):
        return json.loads(self.call([self.opts.vivido, "msg", "-s", self.socket, *args]).stdout)

    def mux(self, *args):
        return json.loads(self.call([self.opts.vvmux, "--config", self.config,
                                    "msg", "-t", self.target, *args]).stdout)

    def close(self):
        self.call([self.opts.vvmux, "--config", self.config, "kill-session", "-t", self.target], False)
        self.call([self.opts.vivido, "msg", "-s", self.socket, "quit"], False)
        if self.host.poll() is None:
            self.host.terminate()
        try:
            self.host.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.host.kill()
            self.host.wait()

    def bindings(self):
        state = self.mux("inspect-media", "--pane-id", "1")
        tracks = {track["kind"]: track for track in state["tracks"] if track["kind"] in ("audio", "video")}
        keys = ("producer_id", "context_id", "surface_id", "track_id")
        pid = int((self.path / "producer-pid").read_text())
        os.kill(pid, 0)  # Check the original producer is still alive.
        return {
            "pid": pid,
            "bridge": state["bridge_instance_id"],
            "tracks": {kind: {**{k: track[k] for k in keys}, "generation": track["inner_channel_generation"],
                              "epoch": track["epoch"], "visible": track["visible"],
                              "mapped": track["outer_mapping_fresh"]} for kind, track in tracks.items()},
        }

    def ssh_clients(self):
        return [int(pid) for pid in (self.path / "ssh-clients").read_text().splitlines()]

    def connections(self):
        import fcntl
        connected = set()
        for path in self.path.glob("connected-*"):
            try:
                with path.open("rb") as marker:
                    fcntl.flock(marker, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                connected.add(path.name)
            except FileNotFoundError:
                pass
        return connected

    def playback_diagnostic(self):
        inner = self.mux("inspect-media", "--pane-id", "1")["tracks"]
        outer = self.vivido("vivid", "tracks", "--window-id", str(self.window))["tracks"]
        inner_fields = ("kind", "epoch", "inner_channel_generation", "keyframe_needed", "queued_packets",
                        "queued_bytes", "available_packet_credit", "available_byte_credit", "outer_mapping_fresh")
        outer_fields = ("kind", "session_id", "channel_generation", "media_epoch", "last_media_id",
                        "last_decoded_pts_us", "last_presentation_id", "last_presented_pts_us", "streaming")

        def media_tracks(tracks, fields):
            return [{k: t[k] for k in fields} for t in tracks if t["kind"] in ("audio", "video")]

        window = next(w for w in self.vivido("list-windows")["windows"] if w["window_id"] == self.window)
        return {"inner": media_tracks(inner, inner_fields), "outer": media_tracks(outer, outer_fields),
                "window": {k: window[k] for k in ("visible", "occluded")}}

    def sample(self):
        tracks = self.vivido("vivid", "tracks", "--window-id", str(self.window))["tracks"]
        physical = {t["kind"]: t for t in tracks if t["kind"] in ("audio", "video") and t["lifecycle"] == 1}
        if set(physical) != {"video", "audio"}:
            return None
        video, audio = physical["video"], physical["audio"]
        assert video["session_id"] == audio["session_id"], "linked tracks belong to different sessions"
        clock = audio.get("playback") or {}
        if not video.get("last_presentation_id") or clock.get("clock_pts_us") is None:
            return None
        return {"video_us": video["last_presented_pts_us"], "receipt": video["last_presentation_id"],
                "outer_session_id": video["session_id"],
                "audio_us": clock["clock_pts_us"], "paused": clock["paused"],
                "outer_video": [video[k] for k in ("context_id", "surface_id", "track_id", "channel_generation", "media_epoch")],
                "outer_audio": [audio[k] for k in ("context_id", "surface_id", "track_id", "channel_generation", "media_epoch")]}

    def interruption_sample(self, evidence, role, mode):
        sample = self.sample()
        if sample is None:
            try:
                evidence["pre_interruption_diagnostic"] = self.playback_diagnostic()
            except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
                evidence["pre_interruption_diagnostic"] = {"observation_error": type(error).__name__}
            raise RuntimeError(f"{role} lost linked playback before {mode} interruption")
        return sample

    def observed(self, label, predicate, started=None):
        def sample():
            s = self.sample()
            return s if s and predicate(s) else None
        try:
            return wait_until(label, sample, started=started)
        except RuntimeError as error:
            raise RuntimeError(f"{error}, last playback {self.sample()}") from None

    def input(self, *args):
        self.call([self.opts.vivido, "msg", "-s", self.socket, *args, "--window-id", str(self.window)])


def keys(binding):
    return {kind: tuple(track[k] for k in ("producer_id", "context_id", "surface_id", "track_id"))
            for kind, track in binding["tracks"].items()}


def peer_progress(peer, before):
    after = peer.observed("independent peer second",
                          lambda s: s["paused"] is False and s["video_us"] >= before["video_us"] + 1_000_000
                          and s["audio_us"] >= before["audio_us"] + 1_000_000
                          and s["receipt"] > before["receipt"])
    assert after["outer_audio"] == before["outer_audio"], "peer audio binding changed"
    assert after["outer_video"] == before["outer_video"], "peer video binding changed"
    assert after["outer_session_id"] == before["outer_session_id"], "peer presenter session changed"
    return after


def run(opts, evidence):
    with tempfile.TemporaryDirectory(prefix="a01mx-", dir="/tmp") as temp, ExitStack() as stack:
        peer = Foreground(stack, Path(temp), "peer", opts)
        owner = Foreground(stack, Path(temp), "affected", opts)
        active = lambda sample: sample["paused"] is False and sample["video_us"] > 500_000
        peer.observed("peer linked startup", active)
        owner.observed("affected linked startup", active)
        peer_identity, owner_identity = peer.bindings(), owner.bindings()
        evidence["original"] = {"affected": owner_identity, "peer": peer_identity}
        assert keys(peer_identity) == keys(owner_identity), "owners did not reuse the same inner IDs"
        assert peer_identity["pid"] != owner_identity["pid"], "targets reached the same producer"
        evidence["windows"] = [owner.visible_window(), peer.visible_window()]
        if opts.loopback_ssh:
            assert len(owner.ssh_clients()) == len(peer.ssh_clients()) == 1
            peer_client, = peer.ssh_clients()

        for number, mode in enumerate(("playing", "paused"), 1):
            row = {"mode": mode}
            evidence["rounds"].append(row)
            if mode == "paused":
                owner.input("typing", " ")
                owner.observed("pause before seek", lambda s: s["paused"] is True)
                owner.input("typing", "g20")
                owner.input("key", "Enter")
                owner.observed("exact paused seek", lambda s: s["paused"] is True
                               and s["video_us"] == 20_000_000 and abs(s["audio_us"] - 20_000_000) < 41_667)
            sampled_at = time.monotonic()
            row["before"] = owner.interruption_sample(row, "affected owner", mode)
            peer_before = peer.interruption_sample(row, "peer", mode)
            row["peer_before"] = peer_before
            inner_before = owner.bindings()
            client = owner.mux("list-clients")["clients"][0]["client_id"]
            if opts.drop_ssh:
                peer_links = peer.connections()
                affected_links = owner.connections()
                assert len(peer_links) == len(affected_links) == 3, "expected control, realtime and bulk SSH streams"
                (owner.path / "offline").touch()
            else:
                owner.mux("detach-client", "--client-id", str(client))
            wait_until("previous foreground exit", (owner.path / f"detached-{number}").exists)
            assert not owner.mux("list-clients")["clients"]
            detached_at = time.monotonic()
            hidden = wait_until("unprojected tracks", lambda: (b if (b := owner.bindings())["bridge"] is None
                                and all(not t["mapped"] and not t["visible"] for t in b["tracks"].values()) else None))
            row["hidden"] = hidden
            assert keys(hidden) == keys(owner_identity) and hidden["pid"] == owner_identity["pid"]
            assert not owner.vivido("vivid", "tracks", "--window-id", str(owner.window))["tracks"]
            # Sample throughout longer outages so progress just after detach cannot mask a stall.
            intervals = (opts.hold_seconds + 4) // 5
            peer_after = peer_before
            row["peer_during_hold"] = []
            for _ in range(intervals):
                time.sleep(opts.hold_seconds / intervals)
                try:
                    peer_after = peer_progress(peer, peer_after)
                except RuntimeError:
                    try:
                        row["stalled_peer"] = peer.playback_diagnostic()
                    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
                        row["stalled_peer"] = {"observation_error": type(error).__name__}
                    if opts.drop_ssh:
                        row["peer_streams_unchanged"] = peer.connections() == peer_links
                    raise
                row["peer_during_hold"].append({
                    **peer_after, "elapsed_ms": round((time.monotonic() - detached_at) * 1000, 1)
                })
            row["peer_detached_progress_us"] = [peer_after["video_us"] - peer_before["video_us"],
                                                peer_after["audio_us"] - peer_before["audio_us"]]
            assert peer_identity == peer.bindings()
            assert not owner.mux("list-clients")["clients"]
            assert not owner.vivido("vivid", "tracks", "--window-id", str(owner.window))["tracks"]
            hidden_end = owner.bindings()
            assert keys(hidden_end) == keys(owner_identity) and hidden_end["bridge"] is None
            row["detached_ms"] = round((time.monotonic() - detached_at) * 1000, 1)
            start = time.monotonic()
            if opts.drop_ssh:
                assert not owner.connections(), "affected SSH stream survived the link loss"
                assert peer.connections() == peer_links, "peer changed SSH streams during link loss"
                (owner.path / "offline").unlink()
            (owner.path / f"attach-{number}").touch()
            wait_until("fresh foreground client", lambda: any(c["client_id"] != client
                       for c in owner.mux("list-clients")["clients"]), started=start)
            if mode == "playing":
                first = owner.observed("fresh linked presentation", lambda s: s["paused"] is False
                                       and s["video_us"] >= row["before"]["video_us"] - 41_667, start)
            else:
                first = owner.observed("paused exact restoration", lambda s: s["paused"] is True
                                       and s["video_us"] == row["before"]["video_us"]
                                       and abs(s["audio_us"] - row["before"]["audio_us"]) < 41_667, start)
            row["restore_ms"] = round((time.monotonic() - start) * 1000, 1)
            row["restored"] = first
            peer_restored = peer.sample()
            assert peer_restored and all(
                peer_restored[k] == peer_after[k] for k in ("outer_session_id", "outer_audio", "outer_video")
            ), "peer disappeared or changed bindings during reattachment"
            if mode == "playing":
                # The producer can play between the last sample and detach, and again after
                # reattachment. Time spent with no presenter must never advance its media time.
                active_us = round((detached_at - sampled_at + time.monotonic() - start) * 1_000_000)
                assert first["video_us"] - row["before"]["video_us"] <= active_us + 41_667, "hidden media clock advanced"
            after = owner.bindings()
            assert keys(after) == keys(owner_identity) and owner_identity["pid"] == after["pid"]
            assert after["bridge"] != inner_before["bridge"] and all(t["mapped"] for t in after["tracks"].values())
            row["bindings"] = after
            if mode == "paused":
                time.sleep(0.25)
                frozen = owner.sample()
                assert frozen["video_us"] == first["video_us"] and frozen["audio_us"] == first["audio_us"] and frozen["paused"]
                row["frozen"] = frozen
                owner.input("typing", " ")
            later = owner.observed("continued linked output", lambda s: s["video_us"] >= first["video_us"] + 1_000_000
                                   and s["receipt"] > first["receipt"] and s["paused"] is False
                                   and abs(s["audio_us"] - s["video_us"]) <= 80_000)
            row["continued"] = later
            row["peer_restored"] = peer_restored
            row["peer_continued"] = peer_progress(peer, peer_restored)
            assert peer_identity == peer.bindings(), "peer producer or mapping changed after reattachment"
            if opts.loopback_ssh:
                clients = owner.ssh_clients()
                assert len(set(clients)) == len(clients) == number + 1
                assert peer.ssh_clients() == [peer_client]
                os.kill(clients[-1], 0)
                os.kill(peer_client, 0)
                row["ssh_client_pids"] = {"affected": clients, "peer": peer_client}
                if opts.drop_ssh:
                    fresh_links = owner.connections()
                    assert len(fresh_links) == 3 and fresh_links.isdisjoint(affected_links)
                    assert peer.connections() == peer_links
                    row["ssh_connections"] = {"lost": len(affected_links), "replacement": len(fresh_links),
                                              "uninterrupted_peer": len(peer_links)}
            owner.visible_window()
            peer.visible_window()


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run with assertions enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("vivido", "vvmux", "vivi", "media", "output"):
        parser.add_argument("--" + name, type=lambda p: Path(p).resolve(), required=True)
    parser.add_argument("--headless", action="store_true")
    parser.add_argument("--drop-ssh", action="store_true",
                        help="use the loopback fixture's per-owner SSH link cut in both rounds")
    parser.add_argument("--loopback-ssh", nargs=argparse.REMAINDER,
                        help="last option: vvssh executable, connection options and loopback destination")
    parser.add_argument("--hold-seconds", type=int, choices=range(1, 301), default=2, metavar="SECONDS")
    options = parser.parse_args()
    if options.drop_ssh and not options.loopback_ssh:
        parser.error("--drop-ssh requires the loopback SSH fixture")
    report = {"mode": "headless" if options.headless else "native-windows", "deadline_s": 8, "rounds": []}
    if options.loopback_ssh:
        report["route"] = "vvssh-loopback-vvmux"
        report["interruption"] = "transport-loss" if options.drop_ssh else "detach-client"
    try:
        run(options, report)
        report["passed"] = True
    except (AssertionError, RuntimeError, KeyError, OSError, subprocess.SubprocessError) as error:
        diagnostic = type(error).__name__ if isinstance(error, subprocess.SubprocessError) else str(error)
        report.update(passed=False, error=diagnostic)
        raise SystemExit(1) from None
    finally:
        options.output.write_text(json.dumps(report, indent=2) + "\n")
