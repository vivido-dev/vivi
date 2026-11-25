# Vivi

`vivi` is the Vivid Protocol 1.5 image viewer and media player for
[Vivido](../vivido/). It is a clean 1.5 producer and does not negotiate or emit Vivid 1.1.

Vivido exports private transport discovery and a root secret to its terminal child:

```text
VIVID_ENDPOINT_CONTROL=unix:/private/path/to/control.sock
VIVID_ENDPOINT_REALTIME=unix:/optional/private/realtime.sock
VIVID_ENDPOINT_BULK=unix:/optional/private/bulk.sock
VIVID_ROOT_SECRET=<64 hexadecimal characters>
```

The realtime endpoint falls back to bulk and then control; bulk falls back to control. The root
secret is read only from the environment and has no command-line option. Media bytes use
authenticated track connections, never the terminal PTY. Stdout contains ordinary terminal output
and, when safe, one bounded authenticated anchor-v3 marker.

## Media model

- Every visual input owns a stable `generic-content-v1` surface and terminal scene node.
- PNG and JPEG normally use a live encoded-image poster track with exact dimensions, length, and
  SHA-256. A presenter cache hit needs no track connection. Unsupported encoded-image
  configurations fall back to a complete RGBA8 raster track. SVG and SVGZ inputs are rendered
  locally with resvg and use the same RGBA8 path; relative image assets are confined to the SVG's
  directory tree.
- Video uses a timed primary-video track on the bulk lane. Vivi performs a complete inspection pass
  before allocation to establish canonical codec metadata, maximum access-unit size, and finite
  rate/bitrate claims.
- Presenter audio uses an independent timed audio track on the realtime lane. Audio pre-roll cannot
  be blocked by video flow, and the active audio slot is the surface playback clock.
- Opus uses canonical `OpusHead`, Vorbis uses Xiph-laced initialization headers, and FLAC uses the
  raw 34-byte STREAMINFO payload.
- Track activation waits for current-generation decoded output and applies video/audio slot changes
  atomically. EOS is ordered on each track channel and buffered playback completes afterward.
- Repeated visibility changes supersede in-progress recovery by hold serial, so a new hide/resume
  cannot be suppressed by an earlier replacement awaiting activation.
- A local Vivi may fall back to CPAL when presenter audio is unsupported. Remote and vvmux sessions disable local fallback by default. `VIVID_AUDIO_FALLBACK=allow`
  explicitly selects local-device fallback; `deny` disables it even in a local session.

Terminal placement uses marker v3 with complete context identity. Windows SSH sessions select the
bounded ConPTY form with `VIVID_ANCHOR_TRANSPORT=conpty`. Vivi suppresses markers under an
untrusted tmux/screen intermediary and uses a viewport-grid node instead.

## Build

Vivi uses Rust edition 2024 and FFmpeg development libraries for `libavformat`, `libavcodec`,
`libavutil`, and `libswresample`, plus Clang/libclang for bindings generated from the selected
FFmpeg headers. Runtime library majors must match those headers.

```bash
cd vivi
cargo build
```

Typical dependencies:

```bash
sudo apt install clang libclang-dev pkg-config libavformat-dev libavcodec-dev libavutil-dev libswresample-dev libasound2-dev
brew install ffmpeg pkg-config
```

On Windows, use the MSVC Rust toolchain and an FFmpeg vcpkg triplet. The build stages the required
FFmpeg DLLs beside Cargo's `vivi.exe`, so a successful build runs without a developer-specific
`PATH`.

## Usage

Inside Vivido:

```bash
vivi photo.png
vivi drawing.svg
vivi clip.mkv
vivi song.mp3
vivi -z 1.5 photo.webp clip.mp4
vivi -i clip.mkv
vivi --bulk-endpoint unix:/private/media.sock clip.mkv
```

Video and audio use the full terminal window by default. `-i`/`--inline` preserves the previous
inline placement and non-interactive playback behavior. Full-window playback uses the same keys as
Kitim: Space pauses or resumes, `f`/`b` seek 10 seconds, Left/Right seek 5 seconds, Up/Down change
volume by 5%, `g` opens a timestamp prompt, and `q` or Ctrl-C stops the current file. Seeking while
paused holds the new position until Space is pressed again. Images remain inline unless
`-f`/`--fullscreen` is given: then each image is centered on the alternate screen, scaled to fill
it, until a key is pressed.

For video hosted directly in an SDK GUI pane without a terminal, use
`vivi --fullscreen FILE`. Fullscreen placement works without a TTY and does not
request an inline terminal anchor. Terminal playback controls are available only
when stdin and stdout are terminals.

Audio and video playback can recover when a synchronized native presenter retires
media while retaining the authenticated control session. Vivi keeps the surface
and pane, waits for the recovery hold to release, and replaces the affected group
with its original configurations. Linked members retire before replacement
channels open, and each keeps its own media epoch. Pause, seek, volume, mute and
quit remain available while waiting. Explicit seeks override the saved checkpoint;
paused replacement installs PLAY and PAUSE before priming either member.
Control-session loss remains a playback error. Native synchronization is still
under frontend and platform acceptance and is not offered by ordinary native-host attachments.

Run its device-free native conformance tests with
`cargo test --all-targets --features native-media-testing`. That feature selects
test support explicitly; normal builds do not gain a native presenter or renderer.

### File manager previews

`--preview` shows an image or plays video/audio inside a file manager's preview pane, as
[vfm](https://github.com/wensheng/vfm) runs it inside Vivido:

```bash
vivi --preview photo.png 48 27 52 2      # FILE COLUMNS ROWS [COLUMN ROW]
vivi --preview clip.mp4 48 27 52 2
vivi --preview song.mp3 48 27 52 2
vivi --mute --preview clip.mp4 48 27 52 2
```

The media is placed with a grid node at that 0-based cell rectangle of the window, centered across
it and at its top, never larger than its natural size. Nothing is written to the terminal. Video
and audio loop with sound; audio uses the same small blank surface as normal audio playback.
`--mute` suppresses audio tracks and local audio output, leaving the preview surface in place.
The preview lasts until stdin closes; stdin lines `hide`
and `show` toggle it while something covers the pane, and other lines are ignored. Errors go to
stderr.

Audio uses presenter tracks when supported, with the existing local-device fallback for local
sessions. Local fallback pauses while hidden; remote sessions keep their presenter audio route.
Files without audio extensions are recognized by the media demuxer after image/video probing.
Dry runs submit one pass and exit instead of looping.

Current Vivid 1.5 vvmux is supported, including a remote vvmux session entered through vvssh.
For remote use, run `vvssh`; see [Remote Linux audio](docs/ssh-linux-audio.md). A separate media
transport may provide `VIVID_ENDPOINT_BULK`; realtime audio inherits the protocol fallback chain.

Installing Vivi also installs the small Linux `vvreceive` companion. A current `vvssh` starts it
quietly before the login shell so a confirmed local file drop can be copied into that shell's
current directory. Older remote installations keep the existing filename-paste behavior; pass
`vvssh --no-receive-drops` to suppress helper startup explicitly.

Generate protocol fixtures without a presenter:

```bash
vivi --dry-run --verbose photo.png
vivi --trace-dir /tmp/vivi-trace --verbose clip.mkv
```

Traces contain bounded metadata about Vivid 1.5 control and media activity, with payload bytes
and capability material excluded. Dry-run and trace modes do not read a root secret or open an
audio device.

`--no-wait` still submits ordered media and EOS, but skips presentation/playback completion waits
and local video audio. Audio-only input still uses a presenter audio track; it does not fall back
to a local audio device in this mode.

See [Migrating Vivi from Vivid 1.1 to 1.5](docs/vivid-1.1-to-1.5-migration.md) for the breaking
discovery and object-model changes. The normative contract is
[Vivid Protocol 1.5](../vivid_protocol/vivid-protocol-1.5-spec.md).
