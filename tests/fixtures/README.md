`preview.webm` is a synthetic 0.3-second red 16×16 VP9 video with a 440 Hz Opus audio track.
It exercises preview audio setup without requiring a decoder or audio output device in tests.

Generate it with:

```sh
ffmpeg -nostdin -hide_banner -loglevel error \
  -f lavfi -i color=c=red:size=16x16:rate=10 \
  -f lavfi -i sine=frequency=440:sample_rate=48000 \
  -t 0.3 -c:v libvpx-vp9 -threads 1 -c:a libopus -b:a 24k \
  -map_metadata -1 -fflags +bitexact -flags:v +bitexact -flags:a +bitexact \
  preview.webm
```

`recovery.webm` uses the same synthetic content for three seconds, with one
random-access picture per second. Native host-replacement tests demux and decode
it with an explicit clocked audio fixture and presenter frame receipts.

```sh
ffmpeg -nostdin -hide_banner -loglevel error \
  -f lavfi -i color=c=red:size=16x16:rate=10 \
  -f lavfi -i sine=frequency=440:sample_rate=48000 \
  -t 3 -c:v libvpx-vp9 -threads 1 -g 10 -lag-in-frames 0 \
  -c:a libopus -b:a 24k -map_metadata -1 \
  -fflags +bitexact -flags:v +bitexact -flags:a +bitexact recovery.webm
```

`linked-360p.webm` contains two seconds of blue 640×360 VP9 at 24 fps and
silent stereo Opus. The native playback regression checks that the compositor's
64 MiB budget admits both tracks and that the producer plays to completion.

```sh
ffmpeg -f lavfi -i color=c=blue:s=640x360:r=24:d=2 -f lavfi -i anullsrc=r=48000:cl=stereo \
  -t 2 -c:v libvpx-vp9 -threads 1 -b:v 100k -pix_fmt yuv420p -colorspace bt709 \
  -color_trc bt709 -color_primaries bt709 -color_range tv -c:a libopus -b:a 16k \
  -map_metadata -1 -fflags +bitexact -flags:v +bitexact -flags:a +bitexact linked-360p.webm
```
