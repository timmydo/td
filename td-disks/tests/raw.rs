//! Raw reading and writing over a file in a disk's place: the child's half
//! and the caller's half on one connection. What only a block device has,
//! the exclusive claim above all, the guest test covers.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use td_disks::raw::write::{self, Shown, Source, Wait, Written};
use td_disks::raw::{read, Disk, Lines, Progress, Stop, Watch, STEP};
use td_disks::setting::{Write as Record, RAW_LABEL};
use td_disks_model::media::Media;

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

    fn watch(&self) -> Watch {
        Watch {
            node: self.path("disk"),
            diskseq: self.path("diskseq"),
            sequence: 7,
        }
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
        Disk::over(file, 512, self.watch())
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
        Err("the service for sdc ended without an answer".into())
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

const ID: [u8; 16] = [0xa5; 16];
const TEXT: &str = "a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5";

impl Stick {
    fn bytes(&self) -> Vec<u8> {
        fs::read(self.path("disk")).unwrap()
    }

    fn records(&self) -> PathBuf {
        self.path("writes")
    }

    fn wait(&self) -> Wait {
        Wait::new(&self.records(), &ID)
    }

    /// Whether a file of the write is left.
    fn waits(&self) -> bool {
        fs::read_dir(self.records()).is_ok_and(|mut left| left.next().is_some())
    }

    /// What the prompt shows, over a sysfs tree with two partitions.
    fn shown(&self) -> Shown {
        let entry = self.path("sys/disk");
        for (dir, name, text) in [
            ("device", "model", "Ultra\x1b[2J\n"),
            ("device", "serial", "  0815 \n"),
            ("disk2", "partition", "2\n"),
            ("disk1", "partition", "1\n"),
        ] {
            fs::create_dir_all(entry.join(dir)).unwrap();
            fs::write(entry.join(dir).join(name), text).unwrap();
        }
        fs::write(self.path("disk1"), "one").unwrap();
        fs::write(self.path("disk2"), "two").unwrap();
        Shown::of(&self.path("sys"), self.dir.path(), "disk", |mut device| {
            let mut text = String::new();
            io::Read::read_to_string(&mut device, &mut text).unwrap();
            Ok((text == "one").then(|| (Media::Vfat, Some("CAMERA".into()))))
        })
        .unwrap()
    }

    /// A writer's child in a thread, as `media-serve` starts it.
    fn writer(&self) -> (PathBuf, JoinHandle<Result<(), Stop>>) {
        let (disk, shown, wait) = (self.open(), self.shown(), self.wait());
        wait.create().unwrap();
        self.serve(move |caller, request| {
            assert_eq!(request, "write sdc");
            let ready = disk.map(|disk| (disk, shown));
            write::serve(&caller, ready, ("sdc", &ID), &wait, || true)
        })
    }

    /// The caller's half with an answer to the question.
    fn send(
        &self,
        socket: &Path,
        image: Source<impl io::Read>,
        answer: impl FnOnce(&Path) -> bool,
    ) -> Result<Written, String> {
        write::send(
            socket,
            "sdc",
            image,
            |id| {
                assert_eq!(id, TEXT);
                client(answer(&self.records()))
            },
            &mut Progress::new(),
        )
    }

    fn write(&self, image: Source<impl io::Read>) -> (Result<Written, String>, Result<(), Stop>) {
        let (socket, served) = self.writer();
        let sent = self.send(&socket, image, yes);
        (sent, served.join().unwrap())
    }
}

/// What td-authd's helper does after the person's Enter.
fn yes(dir: &Path) -> bool {
    write::approve(dir, TEXT).unwrap();
    true
}

/// A process that ends as td-authd's client does.
fn client(success: bool) -> io::Result<std::process::Child> {
    std::process::Command::new("/proc/self/exe")
        .arg(if success {
            "--list"
        } else {
            "--no-such-option"
        })
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
}

fn image(bytes: &[u8]) -> Source<&[u8]> {
    Source {
        input: bytes,
        length: None,
        size: None,
    }
}

const AGAIN: &str = "The disk has no partition table now and must be written again";

/// The image is on the disk to its last byte, what fills its last block and
/// the first MiB is zero, and what lies behind it is as it was.
#[test]
fn an_image_is_written_across_steps_and_told_after_the_compare() {
    let old = pattern(4 * STEP);
    for len in [1, 512, STEP - 1, STEP, STEP + 1, 3 * STEP, 4 * STEP] {
        let stick = Stick::new(&old);
        let new: Vec<u8> = pattern(len).iter().map(|b| b ^ 0x5a).collect();
        let (sent, served) = stick.write(image(&new));
        let filled = len.next_multiple_of(512) - len;
        assert_eq!(
            sent,
            Ok(Written {
                bytes: len as u64,
                filled: filled as u64,
                read: true
            })
        );
        served.unwrap();
        let bytes = stick.bytes();
        assert!(bytes[..len] == new, "{len}");
        let zeros = (len + filled).max(STEP);
        assert!(bytes[len..zeros].iter().all(|b| *b == 0), "{len}");
        assert!(bytes[zeros..] == old[zeros..], "{len}");
        assert!(!stick.waits());
    }
}

/// Before the yes the record tells root's authority what the write is for,
/// and a no leaves the disk and the record as they are.
#[test]
fn nothing_is_written_without_an_approval() {
    let stick = Stick::new(&pattern(2 * STEP));
    let (socket, served) = stick.writer();
    let mut record = String::new();
    let sent = stick.send(&socket, image(&[1; 4096]), |dir| {
        let path = dir.join(format!("write-{TEXT}"));
        record = fs::read_to_string(&path).unwrap();
        for path in [path, dir.join(format!("write-{TEXT}.s"))] {
            let mode =
                std::os::unix::fs::PermissionsExt::mode(&fs::metadata(path).unwrap().permissions());
            assert_eq!(mode & 0o777, 0o600);
        }
        false
    });
    assert_eq!(sent, Err("not approved; nothing was written".into()));
    assert!(matches!(served.join().unwrap(), Err(Stop::Caller)));
    assert!(stick.bytes() == pattern(2 * STEP));
    let mut labels = [[0; RAW_LABEL]; 2];
    assert_eq!(
        Record::parse(&record, &mut labels),
        Some(Record {
            id: ID,
            disk: "sdc",
            sequence: 7,
            bytes: 2 * STEP as u64,
            model: Some(b"Ultra\x1b[2J"),
            serial: Some(b"0815"),
            holds: "vfat CAMERA; unknown",
        })
    );
    // The record that is left tells media-serve that nothing was written.
    assert!(stick.wait().remove());
    assert!(!stick.waits());
    assert!(write::approve(&stick.records(), TEXT).is_err());
    assert!(!stick.waits());
}

/// The records' directory is root's alone from its first moment, and one
/// that others can enter is used by neither side.
#[test]
fn an_approval_needs_a_directory_that_is_roots_alone() {
    use std::os::unix::fs::PermissionsExt;
    let stick = Stick::new(&pattern(2 * STEP));
    let mode = |mode| fs::set_permissions(stick.records(), fs::Permissions::from_mode(mode));
    stick.wait().create().unwrap();
    let made = fs::metadata(stick.records()).unwrap().permissions();
    assert_eq!(made.mode() & 0o077, 0);
    assert!(stick.wait().remove());
    for open in [0o755, 0o711, 0o770] {
        mode(open).unwrap();
        assert!(stick.wait().create().is_err(), "{open:o}");
        mode(0o700).unwrap();
        // It was private when the write was admitted, and no longer when
        // its child opens the socket.
        let (socket, served) = stick.writer();
        mode(open).unwrap();
        let sent = stick.send(&socket, image(&[1; 4096]), |_| panic!("asked"));
        assert!(sent.unwrap_err().starts_with("sdc: the write's record: "));
        assert!(served.join().unwrap().is_err());
        assert!(write::approve(&stick.records(), TEXT).is_err());
        mode(0o700).unwrap();
        assert!(stick.wait().remove());
    }
    assert!(stick.bytes() == pattern(2 * STEP));
}

/// The confined worker that reads a label may be the disk maker's by now:
/// whatever it answers is one name in the prompt's row.
#[test]
fn a_label_forges_no_other_partition() {
    let stick = Stick::new(&[0; 512]);
    let shown = |label: &str| {
        let sys = stick.path("sys");
        fs::create_dir_all(sys.join("disk")).unwrap();
        Shown::of(&sys, stick.dir.path(), "disk", |_| {
            Ok(Some((Media::Vfat, Some(label.into()))))
        })
        .unwrap()
        .holds()
        .to_owned()
    };
    assert_eq!(shown("BACKUP; ext4 HOME"), "vfat BACKUP__ext4_HOME");
    assert_eq!(shown("a:\x1b[2J\n"), "vfat a___2J_");
    assert_eq!(shown(&"L".repeat(58)), format!("vfat {}", "L".repeat(32)));
    assert_eq!(shown("; "), "vfat");
}

/// A program that reaches the approval's socket without being root's helper
/// approves nothing, and the person's own answer still counts.
#[test]
fn a_stranger_at_the_approvals_socket_approves_nothing() {
    let old = pattern(2 * STEP);
    for answer in [false, true] {
        let stick = Stick::new(&old);
        let (socket, served) = stick.writer();
        let sent = stick.send(&socket, image(&[1; 4096]), |dir| {
            let at = dir.join(format!("write-{TEXT}.s"));
            let stream = UnixStream::connect(&at);
            let elsewhere = stick.path("elsewhere");
            for sender in [
                UnixDatagram::unbound().unwrap(),
                UnixDatagram::bind(elsewhere).unwrap(),
            ] {
                let _ = sender.send_to(b"approve", &at);
            }
            thread::sleep(std::time::Duration::from_millis(500));
            drop(stream);
            assert!(stick.bytes() == old, "a stranger's approval was taken");
            answer && yes(dir)
        });
        if answer {
            assert_eq!(sent.map(|sent| sent.bytes), Ok(4096));
            served.join().unwrap().unwrap();
        } else {
            assert_eq!(sent, Err("not approved; nothing was written".into()));
            assert!(matches!(served.join().unwrap(), Err(Stop::Caller)));
            assert!(stick.bytes() == old);
        }
    }
}

/// The stick that was shown is pulled out and another one is put in before
/// the answer: the answer is not for that one.
#[test]
fn an_approval_is_not_for_a_disk_exchanged_after_the_question() {
    let stick = Stick::new(&pattern(2 * STEP));
    let (socket, served) = stick.writer();
    let sent = stick.send(&socket, image(&[1; 4096]), |dir| {
        stick.exchange();
        // The writer may have seen the exchange already.
        let _ = write::approve(dir, TEXT);
        true
    });
    assert_eq!(
        sent,
        Err("sdc: the disk was pulled out or exchanged; nothing was written".into())
    );
    assert!(matches!(served.join().unwrap(), Err(Stop::Exchanged)));
    assert!(stick.bytes() == pattern(2 * STEP));
}

/// Whatever ends a write early leaves no table on the disk, and is told as
/// that and not as "written".
#[test]
fn a_write_that_ends_early_leaves_no_table_and_says_so() {
    let gone = |stick: &Stick| stick.bytes()[..STEP].iter().all(|b| *b == 0);

    // Longer than the disk, which a pipe only shows at the disk's end.
    let stick = Stick::new(&pattern(2 * STEP));
    let (sent, served) = stick.write(image(&pattern(2 * STEP + 1)));
    assert_eq!(
        sent,
        Err(format!("sdc: the image is longer than the disk. {AGAIN}"))
    );
    assert!(matches!(served, Err(Stop::Long)) && gone(&stick));
    // A disk that is smaller than one step.
    let stick = Stick::new(&pattern(4096));
    let (sent, _) = stick.write(image(&pattern(STEP)));
    assert_eq!(
        sent,
        Err(format!("sdc: the image is longer than the disk. {AGAIN}"))
    );
    assert!(stick.bytes().iter().all(|b| *b == 0));

    // An image whose own table is for more than what came.
    let mut table = pattern(STEP + 512);
    table[512..520].copy_from_slice(b"EFI PART");
    table[536..544].copy_from_slice(&1u64.to_le_bytes());
    table[544..552].copy_from_slice(&(STEP as u64 / 512 + 1).to_le_bytes());
    let stick = Stick::new(&pattern(2 * STEP));
    let (sent, served) = stick.write(image(&table));
    assert_eq!(
        sent,
        Err(format!(
            "sdc: the image ends early: 1049088 bytes came and its partition table is for \
             1049600. {AGAIN}"
        ))
    );
    assert!(matches!(served, Err(Stop::Short(..))) && gone(&stick));
    // The same bytes in a header that names another block are no table.
    let mut other = table.clone();
    other[536] = 2;
    let (sent, _) = Stick::new(&pattern(2 * STEP)).write(image(&other));
    assert!(sent.is_ok());
    // Its size, when the person gives it, decides instead.
    let size = Some(table.len() as u64);
    let stick = Stick::new(&pattern(2 * STEP));
    let (sent, _) = stick.write(Source {
        size,
        ..image(&table)
    });
    assert!(sent.is_ok());
    assert!(stick.bytes()[..table.len()] == table);
    let stick = Stick::new(&pattern(2 * STEP));
    let (sent, served) = stick.write(Source {
        size,
        ..image(&table[1..])
    });
    assert_eq!(
        sent,
        Err(format!(
            "the image has 1049087 bytes and not 1049088. {AGAIN}"
        ))
    );
    assert!(matches!(served, Err(Stop::Caller)) && gone(&stick));
}

/// A pipe that goes on past `--size` is left at the first step that shows
/// it: nothing behind the size's own step is written.
#[test]
fn an_image_longer_than_its_size_is_not_written_on() {
    let old = pattern(4 * STEP);
    let stick = Stick::new(&old);
    let (sent, served) = stick.write(Source {
        input: io::repeat(0x5a),
        length: None,
        size: Some(2 * STEP as u64),
    });
    assert_eq!(
        sent,
        Err(format!(
            "the image has more than {} bytes. {AGAIN}",
            2 * STEP
        ))
    );
    assert!(matches!(served, Err(Stop::Caller)));
    let bytes = stick.bytes();
    assert!(bytes[..STEP].iter().all(|b| *b == 0));
    assert!(bytes[2 * STEP..] == old[2 * STEP..]);
}

/// A write that the caller gives up is told by what the child says of the
/// disk, and only once the child has said it.
#[test]
fn a_write_given_up_is_told_by_what_became_of_the_disk() {
    const UNSURE: &str = "What is on the disk now is not the image, and it must be written again";
    struct Broken;
    impl io::Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("the download broke"))
        }
    }
    for (last, told) in [
        ("cut the caller went away\n", AGAIN),
        ("check 0\ncut the caller went away\n", AGAIN),
        ("error the disk was pulled out or exchanged\n", UNSURE),
        ("", UNSURE),
    ] {
        for approved in [true, false] {
            let stick = Stick::new(&[]);
            let (socket, served) = stick.serve(move |mut caller, _| {
                let ask = format!("ask {TEXT} {} vfat CAMERA\n", 8 * STEP);
                caller.write_all(ask.as_bytes()).unwrap();
                if !approved {
                    // The approval came, but its helper failed after it.
                    io::copy(&mut caller, &mut io::sink()).unwrap();
                }
                caller.write_all(b"began\n").unwrap();
                io::copy(&mut caller, &mut io::sink()).unwrap();
                caller.write_all(last.as_bytes()).unwrap();
            });
            let first = &pattern(STEP)[..];
            let source = Source {
                input: io::Read::chain(first, Broken),
                length: None,
                size: None,
            };
            let why = if approved {
                "read the image: the download broke"
            } else {
                "the approval failed"
            };
            assert_eq!(
                stick.send(&socket, source, |_| approved),
                Err(format!("{why}. {told}")),
                "{last:?}"
            );
            served.join().unwrap();
        }
    }
}

/// An input that breaks, a caller that is killed and a stick pulled out in
/// the middle.
#[test]
fn a_write_whose_input_or_disk_goes_away_is_not_written() {
    struct Then<F: FnMut() -> io::Result<()>>(F, usize);
    impl<F: FnMut() -> io::Result<()>> io::Read for Then<F> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.1 == 0 {
                (self.0)()?;
            }
            self.1 = self.1.saturating_sub(1);
            out.fill(1);
            Ok(out.len())
        }
    }
    fn source<R>(input: R) -> Source<R> {
        Source {
            input,
            length: None,
            size: None,
        }
    }
    let stick = Stick::new(&pattern(8 * STEP));
    let broken = || Err(io::Error::other("the download broke"));
    let (sent, served) = stick.write(source(Then(broken, 2)));
    assert_eq!(
        sent,
        Err(format!("read the image: the download broke. {AGAIN}"))
    );
    assert!(matches!(served, Err(Stop::Caller)));
    assert!(stick.bytes()[..STEP].iter().all(|b| *b == 0));

    // A stick that is not there cannot be cleared either.
    let stick = Stick::new(&pattern(8 * STEP));
    let pulled = || {
        stick.exchange();
        Ok(())
    };
    let (sent, served) = stick.write(source(Then(pulled, 2)));
    assert_eq!(
        sent,
        Err(format!(
            "sdc: the disk was pulled out or exchanged. {AGAIN}"
        ))
    );
    assert!(matches!(served, Err(Stop::Exchanged)));

    // The caller dies after the approval: its connection just ends.
    let stick = Stick::new(&pattern(8 * STEP));
    let (socket, served) = stick.writer();
    let caller = UnixStream::connect(&socket).unwrap();
    (&caller).write_all(b"write sdc\n").unwrap();
    let mut lines = Lines::default();
    assert_eq!(
        lines.next(&caller).unwrap().unwrap(),
        format!("ask {TEXT} {} vfat CAMERA; unknown", 8 * STEP)
    );
    yes(&stick.records());
    assert_eq!(lines.next(&caller).unwrap().unwrap(), "began");
    td_disks::raw::piece(&caller, &[1; 1000]).unwrap();
    drop(caller);
    assert!(matches!(served.join().unwrap(), Err(Stop::Caller)));
    assert!(stick.bytes()[..STEP].iter().all(|b| *b == 0));
}

/// What can be known before the question is refused before it.
#[test]
fn an_image_that_cannot_be_written_asks_nobody() {
    let unasked = |source: Source<&[u8]>| {
        let stick = Stick::new(&pattern(4096));
        let (socket, served) = stick.writer();
        let sent = stick.send(&socket, source, |_| panic!("asked"));
        if served.is_finished() || UnixStream::connect(&socket).is_ok() {
            let _ = served.join();
        }
        assert!(stick.bytes() == pattern(4096));
        sent.unwrap_err()
    };
    assert_eq!(
        unasked(Source {
            length: Some(8192),
            ..image(&[1; 8192])
        }),
        "the image has 8192 bytes and sdc only 4096; nothing was written"
    );
    // What the first MiB of a pipe shows of its length is known as well.
    static ONES: [u8; STEP + 1] = [1; STEP + 1];
    let piped = |len: usize, size| {
        unasked(Source {
            size,
            ..image(&ONES[..len])
        })
    };
    for (len, size) in [(1000, 999), (1000, 1001), (1000, 1 << 40)] {
        assert_eq!(
            piped(len, Some(size)),
            format!("the image has {len} bytes and not {size}; nothing was written")
        );
    }
    assert_eq!(
        piped(STEP + 1, Some(1000)),
        "the image has more than 1000 bytes; nothing was written"
    );
    assert_eq!(
        piped(4097, None),
        "the image has 4097 bytes and sdc only 4096; nothing was written"
    );
    assert_eq!(
        write::send(
            Path::new("/nonexistent"),
            "sdc",
            image(&[]),
            |_| panic!("asked"),
            &mut Progress::new()
        ),
        Err("no image came on standard input; nothing was written".into())
    );
    assert_eq!(
        write::send(
            Path::new("/nonexistent"),
            "sdc",
            Source {
                length: Some(1),
                size: Some(2),
                ..image(&[1])
            },
            |_| panic!("asked"),
            &mut Progress::new()
        ),
        Err("the image has 1 bytes and not 2; nothing was written".into())
    );
}

/// The records a dead service left are gone with its successor's start, and
/// nothing else in the directory is.
#[test]
fn a_new_service_forgets_the_writes_of_the_last() {
    let stick = Stick::new(&[0; 512]);
    stick.wait().create().unwrap();
    for end in [".s", ".a"] {
        fs::write(stick.records().join(format!("write-{TEXT}{end}")), "").unwrap();
    }
    fs::write(stick.records().join("other"), "").unwrap();
    write::sweep(&stick.records());
    let left: Vec<_> = fs::read_dir(stick.records())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["other"]);
}

/// A disk that only the page cache would answer for, one of an impossible
/// size and one that is no block device are refused before a run begins.
#[test]
fn a_disk_that_cannot_be_read_past_the_cache_is_refused() {
    let stick = Stick::new(&pattern(4096));
    let watched = || stick.watch();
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
