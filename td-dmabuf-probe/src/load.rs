//! A final progress check under CPU load, outside the hostile clients'
//! timing checks. The build and all the runnable workers inherit the
//! human's session, a competitor of the compositor's service subtree.

use crate::fail::{Fail, Res};
use std::fs::File;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

/// Only this single-threaded probe moves itself, before dropping root.
pub fn join_session() -> Res<()> {
    File::options()
        .write(true)
        .open("/sys/fs/cgroup/td-user-1000/session/cgroup.procs")
        .and_then(|mut file| file.write_all(b"0\n"))
        .map_err(|e| Fail::io("join the human's session", &e))
}

fn require<const N: usize>(path: &'static str, expected: &[u8; N]) -> Res<()> {
    let mut file = File::open(path).map_err(|e| Fail::io(path, &e))?;
    let mut value = [0; N];
    file.read_exact(&mut value)
        .map_err(|e| Fail::io(path, &e))?;
    if value != *expected || file.read(&mut [0]).map_err(|e| Fail::io(path, &e))? != 0 {
        return Err(Fail::new(path));
    }
    Ok(())
}

pub fn run(draw: impl FnMut(usize) -> Res<()>) -> Res<(usize, usize)> {
    require("/proc/self/cgroup", b"0::/td-user-1000/session\n")?;
    require("/sys/fs/cgroup/td-user-1000/cpu.weight", b"100\n")?;
    require("/sys/fs/cgroup/system/cpu.weight", b"1000\n")?;
    require("/sys/fs/cgroup/system/wayland/cpu.weight", b"1000\n")?;
    let cpus = thread::available_parallelism()
        .map_err(|e| Fail::io("count guest CPUs", &e))?
        .get();
    if cpus != 2 {
        return Err(Fail::with("expected two guest CPUs", cpus as u64));
    }
    let frames = busy(cpus, || build(draw))?;
    Ok((cpus, frames))
}

fn busy<T>(cpus: usize, work: impl FnOnce() -> Res<T>) -> Res<T> {
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let started = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        // Stop before the scope joins, including on a partial spawn.
        let _stop = Stop(&stop);
        for _ in 0..cpus {
            thread::Builder::new()
                .spawn_scoped(scope, || {
                    started.fetch_add(1, Ordering::Relaxed);
                    while !stop.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                })
                .map_err(|e| Fail::io("start CPU load", &e))?;
        }
        while started.load(Ordering::Relaxed) != cpus {
            thread::yield_now();
        }
        work()
    })
}

/// Use the image recipe's packer and the guest's own init. Close the
/// reader before waiting, even if a frame failed with a full pipe.
fn build(draw: impl FnMut(usize) -> Res<()>) -> Res<usize> {
    let (input, mut spec) = io::pipe().map_err(|e| Fail::io("pipe initramfs spec", &e))?;
    spec.write_all(b"file /init /bin/td-init 0755 0 0\n")
        .map_err(|e| Fail::io("write initramfs spec", &e))?;
    drop(spec);
    let mut child = Command::new("/bin/td-util")
        .args(["gen_init_cpio", "-t", "1", "-c", "-"])
        .stdin(input)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| Fail::io("start initramfs build", &e))?;
    let frames = child
        .stdout
        .take()
        .ok_or(Fail::new("no initramfs pipe"))
        .and_then(|archive| progress(archive, draw));
    let status = child
        .wait()
        .map_err(|e| Fail::io("wait for initramfs", &e))?;
    let frames = frames?;
    if !status.success() {
        return Err(Fail::new("initramfs build failed"));
    }
    Ok(frames)
}

/// Alternate fresh frames and reads larger than the guest's pipe buffer.
/// The packer must make progress again between frames and finish cleanly.
fn progress(mut archive: impl Read, mut draw: impl FnMut(usize) -> Res<()>) -> Res<usize> {
    const FRAMES: usize = 4;
    const CHUNK: u64 = 128 * 1024;
    let read = |e| Fail::io("read initramfs", &e);
    let mut magic = [0; 6];
    archive.read_exact(&mut magic).map_err(read)?;
    if &magic != b"070702" {
        return Err(Fail::new("wrong initramfs header"));
    }
    for frame in 0..FRAMES {
        draw(frame)?;
        if io::copy(&mut archive.by_ref().take(CHUNK), &mut io::sink()).map_err(read)? != CHUNK {
            return Err(Fail::new("initramfs ended before the last frame"));
        }
    }
    let rest = io::copy(&mut archive, &mut io::sink()).map_err(read)?;
    if (rest + magic.len() as u64) % 512 != 0 {
        return Err(Fail::new("incomplete initramfs block"));
    }
    Ok(FRAMES)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive() -> impl Read {
        b"070702"
            .as_slice()
            .chain(io::repeat(0).take(1024 * 1024 - 6))
    }

    #[test]
    fn each_frame_needs_more_build_output() {
        let mut frames = 0;
        let result = busy(2, || {
            progress(archive(), |frame| {
                assert_eq!(frame, frames);
                frames += 1;
                Ok(())
            })
        });
        assert_eq!(result, Ok(4));
        assert_eq!(frames, 4);
        assert!(progress(b"070701".as_slice(), |_| Ok(())).is_err());
        assert!(progress(archive().take(300 * 1024), |_| Ok(())).is_err());
        assert!(progress(archive().take(1024 * 1024 - 1), |_| Ok(())).is_err());
    }

    #[test]
    fn a_failed_frame_also_stops_the_load() {
        let failure = Fail::new("no frame");
        let result = busy(2, || progress(archive(), |_| Err(failure)));
        assert_eq!(result, Err(failure));
    }
}
