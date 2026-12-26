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
chroma conversion. To include a previous release, export
`TD_BENCH_BASELINE` with its absolute executable path. The harness
then requires byte-identical BGRA output from the two players and
includes both in the timed runs.

After warming each command once, the harness times five separate
runs each with output sent to the null device, rotating which program
runs first. FPS is 120 divided by median wall seconds. The harness
prints all five samples in microseconds. On Linux with procfs it also
sums the child processes' user and kernel CPU ticks for the five timed
runs, excluding warm-up and pixel checks. Compare these totals as ratios
on the same host. They exclude scheduler wait time, but CPU frequency,
cache contention and the clock tick resolution still affect them.

When reporting results, identify the complete revisions of both players,
the FFmpeg version and host, and include the sample times. Shared host
load can change the order of close results. The two seeded noise clips
exercise detailed blocks that the plain pattern rarely encounters.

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
  "$TD_BENCH_FFMPEG" -v error -f lavfi -i 'testsrc2=s=1280x720:r=30:d=4,noise=alls=22:allf=t+u:all_seed=37' \
    -map 0:v -threads 1 -c:v libvpx -deadline realtime -cpu-used 4 -g 30 -b:v 4000k grain.webm \
    -map 0:v -threads 1 -c:v mjpeg -q:v 5 grain.avi
)
cargo test --release --frozen --manifest-path td-video/Cargo.toml \
  --test ffmpeg_bench -- --ignored --nocapture --test-threads=1
```
