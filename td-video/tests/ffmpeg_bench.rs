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

#[derive(Clone, Copy)]
enum Program<'a> {
    Player(&'a Path),
    Ffmpeg(&'a Path),
}
const PLAYER: &str = env!("CARGO_BIN_EXE_td-video");

fn command(program: Program<'_>, clip: &Path) -> Command {
    let mut cmd = match program {
        Program::Player(path) => {
            let mut c = Command::new(path);
            c.arg("--decode-bgra").arg(clip);
            c
        }
        Program::Ffmpeg(ffmpeg) => {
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
fn compare(clip: &Path, ffmpeg: &Path, pixels: usize, baseline: Option<&Path>) {
    let mut td = Pipe(
        command(Program::Player(Path::new(PLAYER)), clip)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut reference = Pipe(
        command(Program::Ffmpeg(ffmpeg), clip)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut old = baseline.map(|path| {
        Pipe(
            command(Program::Player(path), clip)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    });
    let mut tr = BufReader::new(td.0.stdout.take().unwrap());
    let mut fr = BufReader::new(reference.0.stdout.take().unwrap());
    let mut a = vec![0; pixels * 4];
    let mut b = vec![0; pixels * 4];
    let (mut total, mut worst, mut max) = (0u64, 0, 0);
    for frame in 0..FRAMES {
        tr.read_exact(&mut a).unwrap();
        if let Some(old) = old.as_mut() {
            old.0.stdout.as_mut().unwrap().read_exact(&mut b).unwrap();
            assert!(a == b, "pixel mismatch against baseline at frame {frame}");
        }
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
    if let Some(mut old) = old {
        assert_eq!(old.0.stdout.as_mut().unwrap().read(&mut b).unwrap(), 0);
        assert!(old.0.wait().unwrap().success());
        println!("Baseline pixels identical");
    }
    assert!(td.0.wait().unwrap().success());
    assert!(reference.0.wait().unwrap().success());
    let mean = total as f64 / (FRAMES * pixels * 3) as f64;
    let worst = worst as f64 / (pixels * 3) as f64;
    println!("{FRAMES} frames, RGB mean {mean:.4}, worst frame mean {worst:.4}, maximum {max}");
}

#[test]
#[ignore = "manual comparison using explicit host FFmpeg and clip paths"]
fn throughput_and_pixels() {
    benchmark(&[
        ("test.y4m", 640 * 360),
        ("test.avi", 640 * 360),
        ("test.mkv", 640 * 360),
        ("test.ivf", 640 * 360),
        ("test.webm", 640 * 360),
        ("hd.webm", 1280 * 720),
        ("fullhd.webm", 1920 * 1080),
    ]);
}

#[test]
#[ignore = "manual comparison with deterministic grain, see BENCHMARK.md"]
fn textured_video() {
    benchmark(&[("grain.avi", 1280 * 720), ("grain.webm", 1280 * 720)]);
}

fn benchmark(inputs: &[(&str, usize)]) {
    let ffmpeg = std::env::var_os("TD_BENCH_FFMPEG").unwrap();
    let root = std::env::var_os("TD_BENCH_CLIPS").unwrap();
    let ffmpeg = Path::new(&ffmpeg);
    let root = Path::new(&root);
    assert!(ffmpeg.is_absolute() && root.is_absolute());
    let path = std::env::var_os("TD_BENCH_BASELINE");
    let baseline = path.as_deref().map(Path::new);
    let mut programs = vec![
        ("td-video", Program::Player(Path::new(PLAYER))),
        ("FFmpeg", Program::Ffmpeg(ffmpeg)),
    ];
    if let Some(path) = baseline {
        assert!(path.is_absolute());
        programs.push(("baseline", Program::Player(path)));
    }
    for &(file, pixels) in inputs {
        let clip = root.join(file);
        println!("{file}");
        compare(&clip, ffmpeg, pixels, baseline);
        let mut samples = vec![[0u128; 5]; programs.len()];
        for round in 0..=5 {
            for j in 0..programs.len() {
                let id = (round + j) % programs.len();
                let mut cmd = command(programs[id].1, &clip);
                cmd.stdout(Stdio::null());
                let now = Instant::now();
                assert!(cmd.status().unwrap().success());
                if round > 0 {
                    samples[id][round - 1] = now.elapsed().as_micros();
                }
            }
        }
        for ((name, _), times) in programs.iter().zip(&mut samples) {
            times.sort_unstable();
            println!(
                "{name} {times:?} us, {:.1} fps",
                FRAMES as f64 * 1e6 / times[2] as f64
            );
        }
    }
}
