//! Manual, host-only benchmark. See BENCHMARK.md for the synthetic inputs.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use std::io::{BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Instant;

struct Pipe(Child);
impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(oracle: Option<&Path>, clip: &Path) -> Command {
    let mut cmd = match oracle {
        None => {
            let mut c = Command::new(env!("CARGO_BIN_EXE_td-video"));
            c.arg("--decode-bgra").arg(clip);
            c
        }
        Some(ffmpeg) => {
            let mut c = Command::new(ffmpeg);
            c.args(["-v", "error", "-threads", "1", "-filter_threads", "1", "-i"])
                .arg(clip)
                .args([
                    "-map",
                    "0:v:0",
                    "-an",
                    "-fps_mode",
                    "passthrough",
                    "-pix_fmt",
                    "bgra",
                    "-threads",
                    "1",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ]);
            c
        }
    };
    cmd.env_clear().stdin(Stdio::null());
    cmd
}

const FRAMES: usize = 120;
fn compare(clip: &Path, ffmpeg: &Path, pixels: usize) {
    let mut td = Pipe(command(None, clip).stdout(Stdio::piped()).spawn().unwrap());
    let mut reference = Pipe(
        command(Some(ffmpeg), clip)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut tr = BufReader::new(td.0.stdout.take().unwrap());
    let mut fr = BufReader::new(reference.0.stdout.take().unwrap());
    let mut a = vec![0; pixels * 4];
    let mut b = vec![0; pixels * 4];
    let (mut total, mut worst, mut max) = (0u64, 0, 0);
    for _ in 0..FRAMES {
        tr.read_exact(&mut a).unwrap();
        fr.read_exact(&mut b).unwrap();
        let mut error = 0u64;
        for (x, y) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0) {
            assert_eq!(x[3], 255);
            for i in 0..3 {
                let diff = x[i].abs_diff(y[i]);
                error += u64::from(diff);
                max = max.max(diff);
            }
        }
        total += error;
        worst = worst.max(error);
    }
    assert_eq!(tr.read(&mut a).unwrap(), 0);
    assert_eq!(fr.read(&mut b).unwrap(), 0);
    assert!(td.0.wait().unwrap().success());
    assert!(reference.0.wait().unwrap().success());
    let mean = total as f64 / (FRAMES * pixels * 3) as f64;
    let worst = worst as f64 / (pixels * 3) as f64;
    println!("{FRAMES} frames, RGB mean {mean:.4}, worst frame mean {worst:.4}, maximum {max}");
}

#[test]
#[ignore = "manual comparison using explicit host FFmpeg and clip paths"]
fn throughput_and_pixels() {
    let ffmpeg = std::env::var_os("TD_BENCH_FFMPEG").unwrap();
    let root = std::env::var_os("TD_BENCH_CLIPS").unwrap();
    let ffmpeg = Path::new(&ffmpeg);
    let root = Path::new(&root);
    assert!(ffmpeg.is_absolute() && root.is_absolute());
    for file in [
        "test.y4m",
        "test.avi",
        "test.mkv",
        "test.ivf",
        "test.webm",
        "hd.webm",
        "fullhd.webm",
    ] {
        let clip = root.join(file);
        println!("{file}");
        compare(
            &clip,
            ffmpeg,
            if file == "fullhd.webm" {
                1920 * 1080
            } else if file == "hd.webm" {
                1280 * 720
            } else {
                640 * 360
            },
        );
        let mut samples = [[0u128; 5]; 2];
        for round in 0..=5 {
            for j in 0..2 {
                let id = (round + j) % 2;
                let mut cmd = command((id == 1).then_some(ffmpeg), &clip);
                cmd.stdout(Stdio::null());
                let now = Instant::now();
                assert!(cmd.status().unwrap().success());
                if round > 0 {
                    samples[id][round - 1] = now.elapsed().as_micros();
                }
            }
        }
        for (name, times) in ["td-video", "FFmpeg"].iter().zip(&mut samples) {
            times.sort_unstable();
            println!(
                "{name} {times:?} us, {:.1} fps",
                FRAMES as f64 * 1e6 / times[2] as f64
            );
        }
    }
}
