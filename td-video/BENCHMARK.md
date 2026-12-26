# td-video CPU playback benchmark

The optional host comparison runs the release player on the same input
as an independently supplied FFmpeg. The application has no FFmpeg
build or runtime dependency. Ordinary tests skip the benchmark.

Each input contains four seconds of the synthetic testsrc2 pattern
at 30 fps. Both commands demux, decode and produce native-size BGRA.
The player uses `--decode-bgra`. FFmpeg runs with one decoder, filter
and output thread and passthrough timestamps. Neither command opens
a window or audio device. This measures unpaced throughput including
process startup, indexing, input and color conversion. It does not
measure GPU presentation, resizing, sound sync or frame pacing.

The [harness](tests/ffmpeg_bench.rs) first reads both streams in
lockstep, checking for exactly 120 frames, opaque player output, EOF
and successful exit. It reports absolute RGB channel differences on
a 0–255 scale. Small differences are expected from rounding and
chroma conversion. It then warms each command once and times five
separate runs each with output sent to the null device, alternating
which program runs first. FPS is 120 divided by median wall seconds.
The harness prints all five samples in microseconds.

## Sample run

Shared x86-64 Linux VM, Intel Xeon at 2.80 GHz, FFmpeg 7.0.2-static.
Load varied. These are observations on short synthetic inputs.

| Input | Size | td-video fps | FFmpeg fps | Mean error | Max error |
| --- | --- | ---: | ---: | ---: | ---: |
| Y4M 4:2:0 | 640×360 | 1758.3 | 4963.6 | 0.6164 | 3 |
| MJPEG AVI | 640×360 | 179.6 | 1574.6 | 0.2300 | 4 |
| MJPEG MKV | 640×360 | 165.7 | 1599.4 | 0.2300 | 4 |
| VP8 IVF | 640×360 | 260.5 | 1473.0 | 0.6340 | 3 |
| VP8 WebM | 640×360 | 265.4 | 1466.5 | 0.6340 | 3 |
| VP8 WebM | 1280×720 | 63.1 | 464.1 | 0.6058 | 3 |
| VP8 WebM | 1920×1080 | 27.9 | 206.2 | 0.6160 | 3 |

The 720p input finished in 1.84 to 2.27 seconds in td-video. The
1080p input took 3.98 to 4.41 seconds. Four of its five runs exceeded
the four-second clip duration even before presentation.

## Reproduce

Use a trusted host FFmpeg with libvpx and an empty directory for
the generated clips. Set `TD_BENCH_FFMPEG` to the absolute executable
path and `TD_BENCH_CLIPS` to the absolute directory path. From the
repository root, run these commands.

```sh
export TD_BENCH_FFMPEG TD_BENCH_CLIPS
(
  cd "$TD_BENCH_CLIPS" || exit 1
  "$TD_BENCH_FFMPEG" -v error -f lavfi -i testsrc2=s=640x360:r=30:d=4 \
    -map 0:v -threads 1 -c:v libvpx -deadline realtime -cpu-used 4 -g 30 -b:v 1200k test.webm \
    -map 0:v -threads 1 -c:v mjpeg -q:v 5 test.avi \
    -map 0:v -threads 1 -pix_fmt yuv420p test.y4m
  "$TD_BENCH_FFMPEG" -v error -i test.webm -map 0:v -c copy test.ivf
  "$TD_BENCH_FFMPEG" -v error -i test.avi -map 0:v -c copy test.mkv
  "$TD_BENCH_FFMPEG" -v error -f lavfi -i testsrc2=s=1280x720:r=30:d=4 \
    -map 0:v -threads 1 -c:v libvpx -deadline realtime -cpu-used 4 -g 30 -b:v 3000k hd.webm
  "$TD_BENCH_FFMPEG" -v error -f lavfi -i testsrc2=s=1920x1080:r=30:d=4 \
    -map 0:v -threads 1 -c:v libvpx -deadline realtime -cpu-used 4 -g 30 -b:v 5000k fullhd.webm
)
cargo test --release --frozen --manifest-path td-video/Cargo.toml \
  --test ffmpeg_bench -- --ignored --nocapture
```
