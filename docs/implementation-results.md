# Vivi playback implementation results

Date: 2026-09-08. Implements the [audit plan](robustness-performance-plan.md) against Vivid 1.5.
Changes are in the working trees; installed applications and the remote checkout were not replaced.

## Behavior and implementation

- A persistent, bounded media sender lets pause, seek, volume, resize and quit run while a media
  write waits for credit or transport. Quit is independent of the command queue and cancels the
  SDK session after a two-second cleanup grace period. Workers own cancellation and join guards.
- Pause uses the current generation's physical audio position. The gateway propagates bounded,
  owner-qualified physical playback observations through private vvmux IPC. Admission to a virtual
  presenter is no longer reported as physical presentation.
- Streaming, draining and ended-video seeks share preparation, channel replacement, demux seek
  and audio restart. Paused pre-roll completes only after the requested picture is observed.
  Recovery rewinds to a preceding keyframe and preserves outstanding seek targets.
- The virtual presenter clears EOS at generation/epoch replacement. Completion feedback carries
  the decoder reset serial and active bridge instance, preventing late EOS from ending a new seek.
  The same SDK signature is adopted by vvbridge.
- A seek retires its channel generation **before** cancelling an in-flight write. Local Unix
  sockets exposed a race where cancellation EOF otherwise marked the live track lost. The
  regression forces EOF before opening the replacement and checks another owner with reused IDs.
- Video EOS is sent before waiting for linked audio, releasing delayed final B frames. Paused EOS
  remains interactive. Completion waits observe both outputs without a blocking audio drain.
  Vivido's bounded audio completion wait now observes the physical output without requiring a
  prior DRAIN request. The gateway also avoids synchronous EOS drain in its foreground bridge;
  its background status observer carries completion.
- Vivido applies group PLAY/PAUSE to the owning surface's physical audio. Paused seek permits the
  first picture at or after the target, while retaining the frozen audio position separately from
  that original target. Audio QUERY_TRACK fields remain canonically ordered.
- Local CPAL fallback is restarted at a seek target. Unsupported wire audio codecs are rejected
  before probing, allowing eligible local fallback. Vvmux panes explicitly deny local fallback;
  remote producers cannot accidentally open the remote host's audio device after negotiation fails.
- FFmpeg bindings come from selected headers, with runtime major-version checks before struct
  access. Native input has immediate RAII ownership, interruption/deadlines, true EOF/error
  distinction, checked packet/decode allocation limits and bounded inspection accounting.
- Image reads, SVGZ expansion and aggregate SVG assets have byte/pixel/nesting budgets. Metadata
  and submission use the same bytes. Terminal text is sanitized and clipped by grapheme/cell width.
- Playback skips copying unused audio packets, moves video payloads into one persistent writer,
  bounds/coalesces UI commands and throttles status/readiness work. Lockfiles and architecture /
  build / remote-audio documentation match the current SDK and header-derived bindings.

No Vivid wire assignment or profile changed. Full owner/context/surface/track/channel identities
remain authoritative. Deploying these playback fixes requires rebuilding the affected SDK,
gateway, vvmux and physical Vivido presenter together with vivi; updating vivi alone cannot fix
an older physical presenter or remove missing position feedback in an older gateway.

## Verification

macOS socket tests ran with socket creation allowed. All-feature, all-target results:

| Project | Passed | Ignored |
| --- | ---: | ---: |
| vivi | 76 | 1 opt-in benchmark |
| vivid_sdk | 161 | 0 |
| vivid_gateway | 26 | 0 |
| vvmux workspace | 601 | 0 |
| Vivido workspace | 666 | 10 platform/integration cases |
| vvbridge | 22 | 0 |

Formatting and strict all-target/all-feature Clippy pass for the affected projects. Default
all-target suites also passed. Vivido's complete all-feature suite was rerun serially after its
existing host-method-registration test failed once under parallel execution; the focused rerun
and full serial suite passed. Windows-only tests do not execute on this host.

The user-authorized Linux staging directory is `/tmp/vivi-plan-20260908/` on the supplied host.
Linux release builds and all-target/all-feature vivi tests pass against that host's FFmpeg 8
libraries (avformat 62.3.100, avcodec 62.11.100, avutil 60.8.100, swresample 6.1.100). Its existing checkout and installed binaries remain untouched.

### Physical playback

Fixture: `under_attack.webm`, 224.581 seconds, AV1 640×480 at 25 fps, Opus 48 kHz with a −7 ms
initial audio PTS. Measurements compare the physical audio clock with last presented video PTS.
Each 50-cycle run includes 17 seeks while paused, checks the frozen clock and picture, then checks
continued output after resume. Offset limits are sampled after settling, not a claim about every
instantaneous device callback or all networks.

| Route | Cycles | Maximum absolute sampled A/V offset |
| --- | ---: | ---: |
| Local direct | 10 | 38.9 ms |
| Local vvmux | 50 | 66.0 ms |
| vvssh direct, earlier full run | 50 | 60.8 ms |
| vvssh direct, final stack | 10 | 58.0 ms |
| vvssh → remote vvmux, final stack | 50 | 79.3 ms |

The final remote-vvmux run also pauses at the last picture (224.48 seconds), seeks back to
20 seconds while paused, and then performs all 50 cycles. It uses the final EOS/generation fixes.
Its 17 regular paused seeks took a median 940.6 ms and maximum 1,027.4 ms. Nested playback then
completed near EOF. The final direct-vvssh rerun also passed last-picture pause/seek-back and ten
cycles; quit left no live media tracks. Owned remote vvmux sessions and the test window were closed.

The opt-in harness is `tests/playback_smoke.py`; it requires an explicitly named dedicated
Vivido automation instance/window with playback already running. It carries only status metadata
and key commands. It rejects occluded/hidden test windows because physical presentation
timestamps deliberately stop advancing there. One later remote run was invalidated at cycle 39
by occlusion (decoding and audio continued); it was not counted as a passing run.
Media continues through the normal side channels, never the PTY.

Generated H.264/AAC B-frame fixtures exercise pausing on the final picture, seeking backward,
resuming and completing playback. Additional fixtures cover variable frame rate, a nonzero PTS
origin, audio-only WAV and local fallback. The B-frame run passed six cycles (maximum sampled offset 56 ms), including final-picture pause,
seek-back and clean EOS. Local AC3 fallback reached 5 seconds while paused and continued after
resume. WAV presenter playback froze at exactly 5 seconds after seeking, resumed, and separately
completed at EOS; its static raster backdrop remains retained. A video-only VFR fixture with
3-second PTS origin presented 5.04 seconds for a 2-second relative seek, stayed paused, and resumed.
These fixture checks use generated files outside the user's media directory.

### Allocation benchmark

Release builds, same AV1/Opus fixture, one warmup and five measured iterations. Baseline is vivi
`51385f5`, built in a separate temporary copy. Allocation counters cover Rust allocations on the
measured thread; `/usr/bin/time -l` supplies native-inclusive process peak RSS.

| Measurement | Before | After |
| --- | ---: | ---: |
| Steady video-demux allocation calls | 16,854 | 5,626 |
| Steady video-demux allocated bytes | 6,587,890 | 2,896,952 |
| Median steady demux elapsed | 10.418 ms | 10.101 ms |
| Inspection allocation calls | 16,872 | 16,873 |
| Inspection allocated bytes | 6,590,949 | 6,590,973 |
| Median inspection elapsed | 10.301 ms | 10.528 ms |
| Encoded video bytes | 2,896,745 | 2,896,745 |
| Peak process RSS | 14,712,832 B | 15,269,888 B |

Discarding unused audio payloads removes 66.6% of steady demux allocation calls and 56.0% of
allocated bytes. Timing differences are small; no throughput or peak-memory improvement is
claimed. Inspection remains a complete pass and adds a small ownership guard. End-to-end native
allocation profiling, PTY byte counts and queue occupancy were not measured by this benchmark.

## Remaining verification limits

The direct macOS VP9/Opus route completed 50 pause/resume cycles at each of 0, 50, 150 and
400 ms added RTT. To interrupt a particular seek phase, run `python3 tests/delayed_playback.py`
with `--hold-seek` and `--seek-peer`. The relay can hold either channel advance, either flush,
either replacement lane open, or the first PLAY after the seek. The test sends Resume while
that operation is pending and measures the other window's audio clock and presentation IDs.
On the 400 ms long-GOP H.264/AAC route this exposed a presenter watchdog that counted decoder
pre-roll toward its device timeout. The audio output now starts that interval when enabled.

On Debian 13 arm64, delaying the first replacement audio packet at the final picture caused
Vivi to exit a paused seek successfully before audio was ready. Vivi now sends video EOS once
and waits on that generation for linked output. To exercise the race, run
`tests/delayed_playback.py` with `--paused-eof-pts-us`, `--delay-eof-audio`,
`--trace-control` and `--seek-peer`. Set the EOF argument to the last video frame's exact PTS.
The peer must keep its original bindings and advance both clocks after the subject exits.

In a separate zero-delay trial, a PTY reported new rows and columns without pixel dimensions.
The former resize handler issued CSI 16 t and read a Pause keystroke while waiting for the reply.
Playback now uses the PTY's dimensions and, when needed, cell dimensions from the settled
presenter descriptor. The Linux fixture can place Pause inside the query/reply interval.
[PTY resize fixture](../tests/fixtures/resize_playback.py)

Use `--disconnect-seek` to close a private test connection at a selected seek boundary.
For `open-video` and `open-audio`, `--after-accept` withholds a positive opening reply and
`--disconnect-retry` also drops the retry. On a single disconnect Vivi now advances only the
affected lane, reopens it once, and keeps the linked seek on its existing surface and media
epoch. A second seek exercises the resulting unequal lane generations. If both openings fail,
video can continue without the audio lane, while failure of the primary video lane retires
the affected producer.

On macOS, `--resource-check` alternates failed bulk and realtime connections across repeated
paused seeks in one producer. It samples the native file descriptors, sockets and named workers
of Vivi and the private presenter's connection handlers after linked playback resumes. The peer
must keep its original bindings. This exposed a Vivido video reader waiting for an old picture
against the replacement channel's clock. Vivido now checks the generation during both scene
and linked-audio waits. Vivi names its audio sender so the sampler can count it independently.

Vivi sizes its video byte window for the inspected catch-up bitrate over the declared latency
horizon and reserves the linked audio allowance. On the seven-second-GOP H.264/AAC fixture at
400 ms RTT, the presenter granted 46,735 video bytes per window, up from 26,728, with the same
50-record limit. All six alternating bulk and realtime recoveries met the eight-second deadline.
After realtime loss, each backward seek held the exact 20-second picture and audio clock.

The macOS `--demux-fault` trial holds the audio FLUSH of a linked seek to 20 seconds.
With `audio-reopen`, the fixture withdraws a private filename before FFmpeg opens the
replacement audio demuxer. Both H.264/AAC and VP9/Opus continued on the original video
track and surface. With `video-read`, the fixture shortens a private H.264/MP4 copy inside
the key packet needed for pre-roll. Vivi rejected the incomplete access unit, exited with
status 1 and released the affected session. All twelve trials passed at 0, 50, 150 and
400 ms RTT. The peer kept its original bindings and advanced both while the seek was held
and after cleanup.

On the intact 400 ms H.264 control, a synchronous clock query after Resume stalled video delivery.
Three of five runs exceeded the 80 ms A/V limit. Vivi now uses one read-only clock observation
per session and keeps feeding the decoder until the reply arrives. All eleven integrated controls
passed. Four repeats at 400 ms measured 22.666–45.000 ms of audio lead. Six alternating lane
recoveries restored the original worker and descriptor counts.

On macOS arm64, Vivi built against FFmpeg 5.1.10, 6.1.6 and 7.1.5 and passed the default
suite on each. The resampler now passes the two owned channel layouts using pointers accepted
by all three header versions. A generated 10 ms mono clip produced exactly 480 stereo frames
at 48 kHz and returned audible samples after a seek. The embedded-presenter suite passed on
6.1.6 and 7.1.5. On 5.1.10, 13 presenter integration tests failed. The SDK native presenter
requires FFmpeg 6 or later.

Each older producer completed 20 two-owner macOS playback trials against a separate FFmpeg 9
Vivido presenter. Both codecs held the exact 20 s target. Losing the audio source preserved the
video track, and a truncated H.264 pre-roll packet retired only its owner.

The `--demux-fault audio-seek` fixture switches the replacement audio input to a finite Ogg/Opus
pipe during a held seek. Vivi now distinguishes FFmpeg's illegal-seek error at `av_seek_frame`
as `NotSeekable`. At 0, 50, 150 and 400 ms RTT, all four producer versions (5, 6, 7 and 9)
continued video on the original surface and node. The peer kept the same bindings and advanced
both during the hold and after cleanup.

Two native macOS windows also exercised 45-second mux detachments over loopback SSH. Both
VP9/Opus and H.264/AAC restored playing and paused media after an orderly detach. VP9/Opus
also recovered after the affected owner's control, realtime and bulk connections were cut.
In one H.264/AAC link-loss run the untouched peer's video stopped at 23.292 s while its
audio advanced to 39.413 s. Two native repeats passed both rounds. The mux reattachment fixture
now checks peer progress throughout the hold and again after reattachment.

The `--demux-fault video-seek` case uses a finite FFconcat playlist without a declared
segment duration. Both owners start linked playback. When the affected producer seeks to
20 seconds, its open video demuxer reports an illegal seek. All 32 macOS trials on FFmpeg
5, 6, 7 and 9 retired that window's sessions, surfaces and tracks within 1.074 seconds.
The peer kept its bindings and advanced during the hold and after cleanup. All 16 controls
using playlists with declared durations passed at 0 and 400 ms RTT.

On the direct macOS route, local audio decoder setup used to terminate a playable video when
a seek reopened an audio codec absent from the producer’s FFmpeg build. Vivi now preserves
video if optional local audio cannot open, including on seek and track replacement.
The two-owner [local decoder fixture](../tests/local_decoder.py) exercised startup and
playing and paused seeks on FFmpeg 5.1.10, 6.1.6, 7.1.5 and 9.0.1. It measured CoreAudio
output for the producer PID, the target frame PTS and scene identity, and peer progress
after cleanup. All 12 missing-decoder trials and 15 working-decoder controls passed.

One missing AC-3 packet at 6.011 seconds previously stopped the local audio worker and left
Pause and Resume using its retired clock. The player now reports the failure once, shows
**Audio unavailable**, and preserves video pause/resume on the presenter clock. An explicit seek
into intact audio reopens local output with the selected gain. Normal audio EOS also permits a
later seek back into the audio. The player and playback fixtures require the current generation's
PRESENTED milestone before treating a retained receipt and PTS as evidence of a paused seek.
On macOS, ten mid-stream packet losses and ten intact controls passed across FFmpeg 5, 6, 7
and 9. Four shorter-audio controls and four decoder-opening controls also passed. Each peer
advanced its original audio and video streams for a second after affected-owner cleanup.

The [presenter admission fixture](../tests/presenter_decoder.py) also ran with two macOS
presenters built from the same Vivido revision against different FFmpeg 9.0.1 decoder sets.
Vivi refused a missing HEVC decoder. When the presenter lacked AAC or 24-bit PCM, Vivi used
local CoreAudio if allowed. With local fallback disabled it reported the policy and exited.
The independent VP9/Opus owner retained its bindings after each refusal.

On the direct macOS route, a damaged AAC sample retired the presenter audio track.
Seeking to a clean point reopened audio and retained the video track and scene.
A damaged VP9 picture triggered a decoder reset on the original and replayed video
generations. Vivi now keeps one keyframe pending during repeated rejection and services
input while it waits. A later keyframe permits one coordinated forward seek. If the
last group becomes readable again, Vivi discards stale buffered bytes on its open input
and retries both tracks at the recovery position. [Two-window reset fixture](../tests/presenter_video_reset.py)

Linux distribution builds for these versions,
the full partial-write and remote reconnect matrix, and
native Windows playback still need qualification. One dedicated Vivido
regression instance stalled during application shutdown
and required terminating that owned test process; Vivido-wide shutdown was not changed by this
playback work. No user's network configuration was altered. Native input interruption is
cooperative; a decoder/library call that ignores interruption is not made preemptible by these
changes. These results establish the tested routes and regressions, not a guarantee for every
codec, device, relay failure or FFmpeg distribution.
