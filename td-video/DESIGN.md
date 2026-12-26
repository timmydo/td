# td-video

A standalone native Wayland player for local progressive video. On Linux,
`./install-apps` installs `~/.local/bin/td-video`. Run `td-video FILE` or
build just the player from the checkout as below. It runs as the invoking
user and is outside the td image. Open only trusted local files.

```text
cargo build --release --frozen --manifest-path td-video/Cargo.toml
td-video/target/release/td-video clip.webm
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
keys. Press m to mute or unmute a soundtrack. Escape, q or Ctrl+q
closes the player. The preview writes the same
view paused at the requested zero-based frame as an 800 by 600 binary
PPM with the embedded bitmap face. Use `--font-license` for notices.

## Files and bounds

One seekable regular file, up to 4096 pixels per axis, 1 through 240
frames per second at a constant rational rate with a denominator up to
1,000,000. The opener identifies the file by content. Frames are
validated on decode. MP4, H.264, HEVC, VP9, AV1 and compressed audio
(including Opus and Vorbis) are unsupported. WebM plays silently.

- WebM takes VP8. Matroska takes VP8 or self-contained baseline Motion
  JPEG pictures. The first supported video track must be declared
  before its clusters. A segment can have unknown size. Clusters have
  finite sizes and a timestamp before the blocks. SimpleBlock and
  BlockGroup carry one unlaced video packet per block. No compression
  of block headers, encryption or track time scaling. At most two
  million element reads. The first eligible Matroska PCM track can
  play if it starts with the video and consists of contiguous unlaced
  signed 16-bit little-endian samples with the same channel and rate
  bounds as AVI. Gaps over 1.05 ms disable sound.
- IVF takes VP80 with a 32-byte version zero header. The index follows
  packet lengths to EOF. The header supplies the timestamp unit.
- These indexed formats admit up to 500,000 video packets of at most
  16 MiB each. The player uses the track's default duration or the
  mean visible interval, falling back to one second for a single
  frame. Visible timestamps must increase and agree with the cadence
  within two milliseconds or one timestamp tick, whichever is longer.
  The index keeps packet spans and reference flags in the shared
  budget. The player assumes square pixels and fixed dimensions.
- [td-webp](../td-webp/DESIGN.md) decodes VP8 on the CPU. The worker
  updates references even on invisible packets or skipped displays.
  The window identifies the displayed frame on each worker request.
  The decoder retains its planes even when decoding ahead fails. A
  resize can rescale those planes without a seek or a second decode.
  The worker converts only the requested frame and restarts at a
  keyframe on other backward seeks.
  Seeking across more than 512 dependent packets in one request fails.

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
  00dc and 00db payload offsets and sizes. Chunk payloads and word
  padding must fit their enclosing list. The file's index is ignored.
  A video chunk holds a
  complete self-contained baseline JPEG of the declared dimensions up
  to 16 MiB compressed. [td-jpeg](../td-jpeg/DESIGN.md) supplies the
  decoder and chooses a reduced transform when it covers the display.
  No abbreviated JPEG tables, interlaced field assembly, nested
  records or OpenDML continuation segments.

- AVI stream one may be WAVE_FORMAT_PCM, mono or stereo signed 16-bit
  little-endian at 8 to 96 kHz, with zero start time on both streams.
  Its 01wb chunks each contain whole sample frames, at most 500,000
  nonempty chunks in total. Other streams and compressed audio are
  skipped. The indexes and audio worker signal share a 40 MiB budget.

## Sound and synchronization

A demuxer supplies a Pcm index of contiguous sound from time zero.
Offsets name absolute byte spans in the open file. A separate audio
thread uses positional reads on a duplicate descriptor, duplicates
mono and interpolates to stereo at 48 kHz. Absolute sample positions
preserve fractional phase across packet boundaries and seeks.

Playback uses [td-pulse](../applications/audio.md) on
`/run/td-audio/native` or, if absent, `$XDG_RUNTIME_DIR/pulse/native`.
While playing sound, the picture follows the stream's read index
minus reported sink latency, sampled about every 8 ms and clamped
between the previous position and samples sent. Only granted bytes
are written. The final write triggers even a short stream. The worker
drains once the mixer has at most 1024 frames left in this stream,
independent of the device's persistent sink latency.
Sound stops at the end of the video. A shorter soundtrack,
mute or unavailable output leaves the monotonic video clock running.
Preview never opens audio.

Pause, seek, stepping and mute invalidate the stream generation.
The worker disconnects and resumes on a fresh connection from the
requested sample. Already mixed device samples can still be audible.
Socket I/O uses 750 ms deadlines. A failed output or three seconds
without progress disables sound for the file. The worker holds no UI
lock across I/O. Closing signals it without waiting for socket connect,
which can block on a full listener backlog.

## Presentation

Without sound the td-ui window uses monotonic milliseconds. A
millisecond advances the clock by the rate numerator and a frame spans
1000 times the denominator, so fractional rates keep their timing.
Playback begins counting after the first decode. During playback the
worker prepares the next picture in the existing back buffer. The UI
holds it or its error until the clock reaches that frame. Pausing and
scrubbing request only the selected frame. Late playback requests
the current frame and skips intervening displays. The worker owns the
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

The worker converts to opaque BGRA at the fitted display size. For
even-width 4:2:0 and 4:2:2, pairs share chroma and use signed 16-bit
arithmetic equivalent to the scalar BT.601 conversion. Native-size
output goes directly into the display buffer. For 4:2:0 widths divisible
by 32, each pair of rows shares chroma. Equal 32-sample luma strips
reuse the first row's converted pixels. A completely constant strip
needs only one conversion. Resizing maps pixel
centres once per column and reuses repeated rows. For reductions
beyond 4:1 horizontally, only sampled pixels need conversion.

Two display buffers are each bounded by the toolkit's 32 MiB surface
limit. Scaling uses up to 16 KiB of column positions and one 16 KiB
source row on the stack. The index budget excludes these, the raw
frame, decoder scratch, reference pictures and UI storage. Retaining
the live VP8 display shares its decoded planes without copying. It
keeps at most one extra picture of up to 24 MiB outside the index
budget. The preview and unpaced output omit this retention. The native
compositor test observes playback, a step back and resumed playback
in captured pixels, then checks that the process closes.

`td-video --decode-bgra FILE` writes every visible frame at native
size as tightly packed opaque BGRA to standard output, within the
same 32 MiB surface limit. It runs unpaced without sound, GPU or a
window. See the [host benchmark](BENCHMARK.md) for the independent
FFmpeg comparison and synthetic input commands.
