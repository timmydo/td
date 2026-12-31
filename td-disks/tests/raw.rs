//! Raw reading and writing over a file in a disk's place: the child's half
//! and the caller's half on one connection. What only a block device has,
//! the exclusive claim above all, the guest test covers.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use td_disks::raw::{read, Disk, Lines, Progress, Stop, STEP};

const O_DIRECT: i32 = 0o40000;

struct Stick {
    dir: td_fs::TempDir,
}

impl Stick {
    fn new(bytes: &[u8]) -> Self {
        let dir = td_fs::TempDir::new("td-disks-raw").unwrap();
        fs::write(dir.path().join("disk"), bytes).unwrap();
        fs::write(dir.path().join("diskseq"), "7\n").unwrap();
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn exchange(&self) {
        fs::write(self.path("diskseq"), "8\n").unwrap();
    }

    fn open(&self) -> Result<Disk, Stop> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_DIRECT)
            .open(self.path("disk"))
            .unwrap();
        Disk::over(file, 512, (self.path("diskseq"), 7))
    }

    /// One caller's connection, given with its request to `child`.
    fn serve<T: Send + 'static>(
        &self,
        child: impl FnOnce(UnixStream, String) -> T + Send + 'static,
    ) -> (PathBuf, JoinHandle<T>) {
        let socket = self.path("media");
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let served = thread::spawn(move || {
            let (caller, _) = listener.accept().unwrap();
            let request = Lines::default().next(&caller).unwrap().unwrap();
            child(caller, request)
        });
        (socket, served)
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|at| (at / 512 * 7 + at) as u8).collect()
}

fn fetch(socket: &Path, out: &mut impl Write) -> Result<u64, String> {
    read::fetch(socket, "sdc", out, &mut Progress::new())
}

#[test]
fn a_disk_is_read_whole_across_steps() {
    for len in [512, STEP, 2 * STEP + 1536] {
        let stick = Stick::new(&pattern(len));
        let disk = stick.open();
        let (socket, served) = stick.serve(move |caller, request| {
            assert_eq!(request, "read sdc");
            read::serve(&caller, disk)
        });
        let mut out = Vec::new();
        assert_eq!(fetch(&socket, &mut out), Ok(len as u64));
        served.join().unwrap().unwrap();
        assert!(out == pattern(len));
    }
}

/// Output that stops taking bytes tells the test when the run is under way.
struct Then<F: FnMut()>(F, usize);

impl<F: FnMut()> Write for Then<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.1 == 0 {
            (self.0)();
        }
        self.1 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_disk_exchanged_while_it_is_read_is_no_success() {
    let stick = Stick::new(&pattern(32 * STEP));
    let disk = stick.open();
    let (socket, served) = stick.serve(move |caller, _| read::serve(&caller, disk));
    let mut out = Then(|| stick.exchange(), 0);
    assert_eq!(
        fetch(&socket, &mut out),
        Err("sdc: the disk was pulled out or exchanged".into())
    );
    assert!(matches!(served.join().unwrap(), Err(Stop::Exchanged)));
    assert!(out.1 < 32 * STEP);
}

#[test]
fn a_reader_that_dies_is_no_end_of_the_disk() {
    let stick = Stick::new(&pattern(STEP));
    let (socket, served) = stick.serve(|mut caller, _| {
        // Two whole pieces of a longer disk, and then nothing.
        caller.write_all(b"go 4096\n\0\0\x02\0").unwrap();
        caller.write_all(&[1; 512]).unwrap();
    });
    let mut out = Vec::new();
    assert_eq!(
        fetch(&socket, &mut out),
        Err("the reader of sdc ended without an answer".into())
    );
    served.join().unwrap();
}

#[test]
fn a_refusal_and_a_caller_that_leaves_are_told_apart() {
    let stick = Stick::new(&pattern(512));
    let (socket, served) = stick.serve(|caller, _| read::serve(&caller, Err(Stop::Held)));
    assert_eq!(
        fetch(&socket, &mut Vec::new()),
        Err("sdc: the disk or a part of it is in use".into())
    );
    assert!(served.join().unwrap().is_err());

    let stick = Stick::new(&pattern(8 * STEP));
    let disk = stick.open();
    let (socket, served) = stick.serve(move |caller, _| read::serve(&caller, disk));
    let mut caller = UnixStream::connect(&socket).unwrap();
    caller.write_all(b"read sdc\n").unwrap();
    drop(caller);
    assert!(matches!(served.join().unwrap(), Err(Stop::Caller)));
}

/// A disk that only the page cache would answer for, one of an impossible
/// size and one that is no block device are refused before a run begins.
#[test]
fn a_disk_that_cannot_be_read_past_the_cache_is_refused() {
    let stick = Stick::new(&pattern(4096));
    let watched = || (stick.path("diskseq"), 7);
    // procfs refuses O_DIRECT, as a device without it would.
    let refused = OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECT)
        .open("/proc/self/status");
    assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    for (len, block) in [(0, 512), (513, 512), (4096, 500), (4096, 256)] {
        fs::write(stick.path("odd"), vec![0; len]).unwrap();
        let file = File::open(stick.path("odd")).unwrap();
        assert!(Disk::over(file, block, watched()).is_err(), "{len} {block}");
    }
    let sys = stick.path("sys");
    fs::create_dir_all(sys.join("disk/queue")).unwrap();
    fs::write(sys.join("disk/dev"), "8:32\n").unwrap();
    let claimed = Disk::claim(&sys, stick.dir.path(), "disk", 7, false);
    assert!(matches!(claimed, Err(Stop::Exchanged)));
}
