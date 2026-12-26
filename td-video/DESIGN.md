# td-video

A standalone native Wayland player for local progressive video. On Linux,
`./install-apps` installs `~/.local/bin/td-video`. Run `td-video FILE` or
build just the player from the checkout as below. It runs as the invoking
user and is outside the td image. Open only trusted local files. No audio
is played.

```text
cargo build --release --frozen --manifest-path td-video/Cargo.toml
td-video/target/release/td-video clip.avi
td-video/target/release/td-video clip.y4m
td-video/target/release/td-video --preview 0 clip.y4m > first.ppm
```

For a small two-frame test clip, run the following in a fresh directory.
Each solid colour lasts a second. The final frame stays until replay.

```sh
printf 'YUV4MPEG2 W2 H2 F1:1 Ip A1:1 C420jpeg\nFRAME\n\121\121\121\121\132\360FRAME\n\051\051\051\051\360\156' > clip.y4m
```

## Controls

Playback starts on open. Click the picture or transport button, or press
Space or k to pause, resume or replay. Click or drag the timeline to
seek. Dragging suspends playback until release. Left and Right move five
seconds. Home goes to the start and End pauses on the last frame. Comma
and period pause and step backward and forward by frame. F1 lists the
keys. Escape, q or Ctrl+q closes the player. The preview writes the same
view paused at the requested zero-based frame as an 800 by 600 binary
PPM with the embedded bitmap face. Use `--font-license` for notices.

## Files and bounds

One seekable regular file, up to 4096 pixels per axis, 1 through 240
frames per second at a constant rational rate with a denominator up to
1,000,000. The opener identifies the file by content. Neither reader
validates frames playback never requests.

- YUV4MPEG2 uses a header of at most 1024 bytes including the newline,
  explicit dimensions and frame rate, square or unspecified pixel
  aspect, progressive or unspecified scan and plain `FRAME` lines ending
  in LF. The frame size fixes the count and every offset. At most
  100,000,000 frames. Eight-bit planar 420 (default, jpeg, mpeg2 or
  paldv), 422 and 444 use BT.601 with limited range unless
  `XCOLORRANGE=FULL`. Chroma samples repeat over their block without
  siting correction. Chroma dimensions round up.
- Motion JPEG AVI uses one RIFF segment with stream zero video, MJPG
  compression, an explicit stream length up to 500,000 frames and a
  flat movi list. Opening walks up to one million chunks and records
  00dc and 00db payload offsets and sizes under a 24 MiB index budget.
  Chunk payloads and word padding must fit their enclosing list. Other
  streams and the file's index are ignored. A video chunk holds a
  complete self-contained baseline JPEG of the declared dimensions up
  to 16 MiB compressed. [td-jpeg](../td-jpeg/DESIGN.md) supplies the
  decoder and chooses a reduced transform when it covers the display.
  No abbreviated JPEG tables, interlaced field assembly, nested
  records or OpenDML continuation segments.

## Presentation

The td-ui window drives playback from monotonic milliseconds. A
millisecond advances the clock by the rate numerator and a frame spans
1000 times the denominator, so fractional rates keep their timing.
Playback begins counting after the first decode. Late playback requests
the current frame and skips intervening frames. The worker owns the
file, reads one frame at a time and recycles its raw buffer and the old
display buffer. A seek or resize supersedes an outstanding result for a
different target. A failed decode stops playback and shows the reason.
Closing joins the worker after any outstanding read.

The live window offers the [td-ui GPU path](../td-ui/DESIGN.md#the-gpu-path)
when the compositor advertises Linux DMA-BUF v4. It requires a
[qualified gfx1103 render node](../td-gpu-linux/DESIGN.md), matching
device feedback and linear XRGB8888. The player passes the toolkit's
mixed frame directly to a reusable GPU image for each import slot
through `td_ui::window::image_renderer`.
The GPU draws literal picture colors and resolves text coverage.
The toolkit waits for release before reusing an image and uses
shared memory while importing, for unsupported sizes or devices, and
after a failed render or import. The toolkit bounds mixed scratch at
32 MiB. Each of up to three slots holds a code page and input and
output objects of at most 32 MiB each. Preview remains CPU-only.

The worker converts to opaque BGRA at the fitted display size with
nearest-neighbour sampling. Two display buffers are each bounded by the
toolkit's 32 MiB surface limit. The AVI index budget excludes these,
the raw frame, JPEG decoder scratch and UI storage. The native
compositor test observes playback, a step back and resumed playback
in captured pixels, then checks that the process closes.
