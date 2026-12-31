//! The data disk of a server that keeps its state apart from the disk its
//! image is on (DESIGN.md, "A server's data disk").
use crate::probe::{self, Found};
use crate::runtime::{self, Places};
use crate::setting::{Kind, Mode, Uuid};
use crate::table::Row;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{fchown, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How much of either end of a disk must be zero before it counts as blank.
/// The start holds every partition table and filesystem header, and the
/// second copy of a Btrfs one at 64 MiB.
const ENDS: u64 = 128 << 20;
/// The smallest disk that may be formatted.
const SMALLEST: u64 = 32 << 30;
/// How long the kernel may take to show the disk.
const WAIT: Duration = Duration::from_secs(60);
/// How long the kernel's list of disks must stay the same before a blank one
/// is formatted. Disks of one controller come within a second or two of each
/// other, and those of a slow one within a few more.
const STILL: Duration = Duration::from_secs(10);
// x86-64 Linux O_DIRECTORY | O_NOFOLLOW.
const DIRECTORY: i32 = 0o200000 | 0o400000;

/// What one look at the disks came to.
#[derive(Debug)]
enum Look {
    Mounted,
    /// The filesystem was made, and the kernel may not show it yet.
    Formatted,
    /// The kernel's list changed a moment ago.
    Changing,
    /// This may change by waiting.
    Not(&'static str),
}

/// What the kernel lists, and since when.
#[derive(Default)]
struct Listed {
    disks: Vec<[String; 3]>,
    since: Option<Instant>,
}

impl Listed {
    /// Whether `disks` are the same as for [`STILL`] by now.
    fn still(&mut self, disks: Vec<[String; 3]>, now: Instant) -> bool {
        match self.since {
            Some(since) if self.disks == disks => now.saturating_duration_since(since) >= STILL,
            _ => {
                (self.disks, self.since) = (disks, Some(now));
                false
            }
        }
    }
}

/// Look until the disk is mounted, for up to `patience`. One that comes late
/// and is formatted gets all of it again. `look` is told whether it still may
/// format, which it may do once.
fn wait(
    patience: Duration,
    mut look: impl FnMut(bool) -> Result<Look, String>,
) -> Result<(), String> {
    let mut until = Instant::now() + patience;
    let mut blank = true;
    loop {
        let (why, end) = match look(blank)? {
            Look::Mounted => return Ok(()),
            Look::Formatted => {
                blank = false;
                until = Instant::now() + patience;
                continue;
            }
            // The last disk may have come late.
            Look::Changing => ("no data disk, and the disks still change", until + STILL),
            Look::Not(why) => (why, until),
        };
        if Instant::now() >= end {
            return Err(why.into());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// The filesystems there are, and what could not be read.
type Scanned = (Vec<Found>, Vec<String>);

/// What reads the disks and the clock. A test has none.
struct Reads<'a> {
    /// By where the kernel lists disks and their nodes.
    scan: &'a dyn Fn(&Path, &Path) -> Scanned,
    /// Whether a disk has nothing on it, by its entry, node and name. That
    /// it is the data disk is an error: the scan before did not find it.
    blank: &'a dyn Fn(&Path, &Path, &str, Uuid) -> io::Result<bool>,
    now: &'a dyn Fn() -> Instant,
}
const READS: Reads<'_> = Reads {
    scan: &scan,
    blank: &is_blank,
    now: &Instant::now,
};

/// What the unit names: the filesystem, where it goes and whose it is.
pub struct Data<'a> {
    pub uuid: Uuid,
    pub at: &'a Path,
    pub owner: u32,
}

impl Data<'_> {
    /// Mount the disk, and format it before if it is blank.
    pub fn mount(&self, places: &Places) -> Result<(), String> {
        let mut listed = Listed::default();
        wait(WAIT, |may_format| {
            self.look(places, may_format.then_some(&mut listed), &READS)
        })
    }

    /// `format` is given while a blank disk may be formatted.
    fn look(
        &self,
        places: &Places,
        format: Option<&mut Listed>,
        reads: &Reads<'_>,
    ) -> Result<Look, String> {
        let not = |why| Ok(Look::Not(why));
        let mounts = crate::mounts(&places.mounts, Vec::new())?;
        if !mounts.iter().any(|(_, at)| Path::new(at) == self.at) {
            let (found, notes) = (reads.scan)(&places.sys, &places.dev);
            let unread = !notes.is_empty();
            for note in notes {
                let _ = writeln!(io::stderr(), "td-disks: {note}");
            }
            let (members, complete) = probe::members(&found, self.uuid, Kind::Btrfs);
            if members.is_empty() {
                let Some(listed) = format else {
                    return not("the new filesystem is not there");
                };
                // It may be the data disk, however it reads a moment later.
                let again = |listed: &mut Listed| {
                    listed.since = None;
                    not("no data disk, and one that cannot be read")
                };
                if unread {
                    return again(listed);
                }
                if !listed.still(list(&places.sys)?, (reads.now)()) {
                    return Ok(Look::Changing);
                }
                let (blank, all) = self.blank_disks(places, &listed.disks, reads);
                if !all {
                    return again(listed);
                }
                let [disk] = blank.as_slice() else {
                    return not(if blank.is_empty() {
                        "no data disk: it must be this server's or blank"
                    } else {
                        "more than one blank disk: attach only the data disk"
                    });
                };
                // Reading them took a while.
                if !listed.still(list(&places.sys)?, (reads.now)()) {
                    return Ok(Look::Changing);
                }
                self.directory()?;
                self.format(places, disk)?;
                return Ok(Look::Formatted);
            }
            if !complete {
                return Err(
                    "more than one disk says that it is the data disk, or a part \
                            of it is not there"
                        .into(),
                );
            }
            if runtime::in_use(&found, &mounts).any(|member| member.uuid == self.uuid) {
                return Err("the data disk is already mounted elsewhere".into());
            }
            self.directory()?;
            let row = Row {
                name: String::new(),
                uuid: self.uuid,
                kind: Kind::Btrfs,
                mode: Mode::Data,
            };
            let args = runtime::mount_args(&row, &members, self.at).ok_or("no member")?;
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let _ = writeln!(
                io::stdout(),
                "td-disks: mounting the data disk, which takes long after a power cut"
            );
            runtime::run(&places.mount, &args)?;
        }
        let at = self.directory()?;
        self.own(&at).map_err(|e| self.refused(&e))?;
        Ok(Look::Mounted)
    }

    /// Those of `disks` with nothing on them, and whether all could be read
    /// and none is the data disk.
    fn blank_disks(
        &self,
        places: &Places,
        disks: &[[String; 3]],
        reads: &Reads<'_>,
    ) -> (Vec<PathBuf>, bool) {
        let (mut found, mut all) = (Vec::new(), true);
        for [_, _, name] in disks {
            let node = places.dev.join(name);
            match (reads.blank)(&places.sys.join(name), &node, name, self.uuid) {
                Ok(true) => found.push(node),
                Ok(false) => {}
                Err(e) => {
                    all = false;
                    let _ = writeln!(io::stderr(), "td-disks: {name}: {e}");
                }
            }
        }
        (found, all)
    }

    fn refused(&self, why: &io::Error) -> String {
        format!("{}: {why}", self.at.display())
    }

    /// The directory the disk goes to, which must be one and no link.
    fn directory(&self) -> Result<File, String> {
        OpenOptions::new()
            .read(true)
            .custom_flags(DIRECTORY)
            .open(self.at)
            .map_err(|e| self.refused(&e))
    }

    fn format(&self, places: &Places, disk: &Path) -> Result<(), String> {
        let _ = writeln!(
            io::stdout(),
            "td-disks: {} is blank and becomes the data disk",
            disk.display()
        );
        let (uuid, disk) = (self.uuid.to_string(), disk.to_string_lossy());
        let args = ["--quiet", "--uuid", &uuid, "--label", "td-data", &disk];
        runtime::run(&places.mkfs, &args)
    }

    /// The new filesystem's directory is root's.
    fn own(&self, at: &File) -> io::Result<()> {
        let meta = at.metadata()?;
        if meta.uid() != self.owner || meta.gid() != self.owner {
            fchown(at, Some(self.owner), Some(self.owner))?;
        }
        at.set_permissions(fs::Permissions::from_mode(0o700))
    }
}

fn names(sys: &Path) -> Result<Vec<String>, String> {
    probe::names(sys).map_err(|e| format!("{}: {e}", sys.display()))
}

/// The disks and partitions there are, each with its number and size.
fn list(sys: &Path) -> Result<Vec<[String; 3]>, String> {
    // What cannot be read is one that comes or goes.
    let read = |path: PathBuf| fs::read_to_string(path).unwrap_or_default();
    let listed = names(sys)?.into_iter().map(|name| {
        let entry = sys.join(&name);
        [read(entry.join("dev")), read(entry.join("size")), name]
    });
    Ok(listed.collect())
}

/// Every filesystem on a disk that is not on USB, as one there is no data
/// disk.
fn scan(sys: &Path, dev: &Path) -> Scanned {
    probe::scan_only(sys, dev, |entry| !matches!(probe::on_usb(entry), Ok(true)))
}

/// Whether the disk has nothing on it.
fn is_blank(entry: &Path, node: &Path, name: &str, data: Uuid) -> io::Result<bool> {
    if probe::on_usb(entry)? {
        return Ok(false);
    }
    let Some(disk) = probe::open(entry, node, name)? else {
        return Ok(false);
    };
    is_empty(&disk, data, !entry.join("partition").try_exists()?)
}

/// Whether it is a `whole` disk with zeros at both ends. A header that is
/// damaged or cannot be read is an error, however small the disk, and so is a
/// disk that has no size yet.
fn is_empty(disk: &File, data: Uuid, whole: bool) -> io::Result<bool> {
    let found = probe::identify(disk)?;
    if matches!(found, Some((uuid, Kind::Btrfs, _)) if uuid == data) {
        return Err(io::Error::other(
            "the data disk, which was not found before",
        ));
    }
    let size = io::Seek::seek(&mut &*disk, io::SeekFrom::End(0))?;
    if size == 0 {
        return Err(io::Error::other("it has no size"));
    }
    if found.is_some() || size < SMALLEST || !whole {
        return Ok(false);
    }
    let mut part = vec![0; 1 << 20];
    for start in [0, size - ENDS] {
        let mut at = start;
        while at < start + ENDS {
            disk.read_exact_at(&mut part, at)?;
            if part.iter().any(|byte| *byte != 0) {
                return Ok(false);
            }
            at += part.len() as u64;
        }
    }
    Ok(true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_disk_that_was_formatted_late_is_still_mounted() {
        let run = |patience, looks: Vec<Look>| {
            let (mut looks, mut may) = (looks.into_iter(), Vec::new());
            let result = wait(patience, |blank| {
                may.push(blank);
                Ok(looks.next().unwrap())
            });
            (result, may)
        };
        let done = (Ok(()), vec![true, false]);
        let looks = vec![Look::Formatted, Look::Mounted];
        assert_eq!(run(Duration::ZERO, looks), done);
        let looks = vec![Look::Not("no data disk"), Look::Mounted];
        let refused = (Err("no data disk".to_owned()), vec![true]);
        assert_eq!(run(Duration::ZERO, looks), refused);
        // One that came a moment ago gets its time.
        let looks = vec![Look::Changing, Look::Mounted];
        assert_eq!(run(Duration::ZERO, looks), (Ok(()), vec![true, true]));
        // However long it waits, it never formats again.
        let gone = || Look::Not("gone");
        let looks = [Look::Formatted, gone(), gone()];
        let looks = looks.into_iter().chain([Look::Mounted]).collect();
        let done = (Ok(()), vec![true, false, false, false]);
        assert_eq!(run(Duration::from_secs(60), looks), done);
    }

    const UUID: Uuid = Uuid([7; 16]);

    /// A machine whose kernel lists the disks that a test adds.
    struct Machine {
        dir: td_fs::TempDir,
        places: Places,
        at: PathBuf,
        listed: Listed,
        start: Instant,
        /// What reading the disks takes.
        reading: u64,
    }

    impl Machine {
        fn new(disks: &[&str]) -> Self {
            let dir = td_fs::TempDir::new("td-disks-look").unwrap();
            let places = Places {
                sys: dir.path().join("sys/class/block"),
                dev: dir.path().join("dev"),
                mounts: dir.path().join("mounts"),
                mkfs: dir.path().join("mkfs"),
                mount: dir.path().join("mount"),
                ..Places::system()
            };
            fs::write(&places.mounts, "").unwrap();
            for part in [&places.sys, &places.dev] {
                fs::create_dir_all(part).unwrap();
            }
            let at = dir.path().join("at");
            fs::create_dir(&at).unwrap();
            let machine = Self {
                dir,
                places,
                at,
                listed: Listed::default(),
                start: Instant::now(),
                reading: 0,
            };
            disks.iter().for_each(|disk| machine.add(disk));
            machine
        }

        fn add(&self, disk: &str) {
            let entry = self.places.sys.join(disk);
            fs::create_dir_all(entry.join("holders")).unwrap();
            fs::write(entry.join("dev"), "8:16\n").unwrap();
            fs::write(entry.join("size"), "134217728\n").unwrap();
        }

        /// What the look `seconds` after the start comes to. No program is
        /// there, so an attempt to run one is an error that names it.
        fn look(&mut self, seconds: u64, reads: &Reads<'_>) -> Result<String, String> {
            let data = Data {
                uuid: UUID,
                at: &self.at,
                owner: 0,
            };
            let now = std::cell::Cell::new(self.start + Duration::from_secs(seconds));
            let blank = |entry: &Path, node: &Path, name: &str, data| {
                now.set(now.get() + Duration::from_secs(self.reading));
                (reads.blank)(entry, node, name, data)
            };
            let reads = Reads {
                blank: &blank,
                now: &|| now.get(),
                ..*reads
            };
            let look = data.look(&self.places, Some(&mut self.listed), &reads)?;
            Ok(match look {
                Look::Not(why) => why.to_owned(),
                other => format!("{other:?}"),
            })
        }

        fn has(&self, disk: &str) -> Vec<Found> {
            vec![Found {
                device: self.places.dev.join(disk),
                uuid: UUID,
                kind: Kind::Btrfs,
                member: Some((1, 1)),
            }]
        }
    }

    fn nothing(_: &Path, _: &Path) -> Scanned {
        (Vec::new(), Vec::new())
    }
    const BLANK: Reads<'_> = Reads {
        scan: &nothing,
        blank: &|_, _, _, _| Ok(true),
        now: &Instant::now,
    };

    fn tried(result: Result<String, String>, program: &str) {
        let error = result.unwrap_err();
        assert!(error.contains(&format!("/{program}: ")), "{error}");
    }

    #[test]
    fn a_blank_disk_is_formatted_once_no_other_came_for_a_while() {
        let mut one = Machine::new(&["sdb"]);
        assert_eq!(one.look(0, &BLANK).unwrap(), "Changing");
        assert_eq!(one.look(9, &BLANK).unwrap(), "Changing");
        tried(one.look(10, &BLANK), "mkfs");

        // A second one comes late, or another size does.
        let mut two = Machine::new(&["sdb"]);
        assert_eq!(two.look(0, &BLANK).unwrap(), "Changing");
        two.add("sdc");
        assert_eq!(two.look(10, &BLANK).unwrap(), "Changing");
        fs::write(two.places.sys.join("sdc/size"), "0\n").unwrap();
        assert_eq!(two.look(15, &BLANK).unwrap(), "Changing");
        assert_eq!(two.look(24, &BLANK).unwrap(), "Changing");
        let more = "more than one blank disk: attach only the data disk";
        assert_eq!(two.look(25, &BLANK).unwrap(), more);

        // One comes while the first is read, which takes long.
        let mut late = Machine::new(&["sdb"]);
        late.reading = 20;
        assert_eq!(late.look(0, &BLANK).unwrap(), "Changing");
        let sys = late.places.sys.clone();
        let reads = Reads {
            blank: &|_, _, _, _| fs::create_dir_all(sys.join("sdc")).map(|()| true),
            ..BLANK
        };
        assert_eq!(late.look(10, &reads).unwrap(), "Changing");
        // It has its ten seconds from when the read was over, at 30.
        assert_eq!(late.look(31, &BLANK).unwrap(), "Changing");
        assert_eq!(late.look(39, &BLANK).unwrap(), "Changing");
        assert_eq!(late.look(40, &BLANK).unwrap(), more);
    }

    #[test]
    fn the_data_disk_is_mounted_however_late_it_comes() {
        let mut machine = Machine::new(&["sdb"]);
        assert_eq!(machine.look(0, &BLANK).unwrap(), "Changing");
        machine.add("sdc");
        let found = || machine.has("sdc");
        let (dev, sdc) = (machine.places.dev.clone(), found());
        let scan = |_: &Path, at: &Path| {
            assert_eq!(at, dev);
            let [disk] = sdc.as_slice() else {
                return nothing(at, at);
            };
            let disk = Found {
                device: disk.device.clone(),
                ..*disk
            };
            (vec![disk], Vec::new())
        };
        let reads = Reads {
            scan: &scan,
            ..BLANK
        };
        tried(machine.look(10, &reads), "mount");

        // It never goes to two places, nor to one that is no directory.
        let source = dev.join("sdc").display().to_string();
        fs::write(
            &machine.places.mounts,
            format!("{source} /srv btrfs rw 0 0\n"),
        )
        .unwrap();
        let elsewhere = "the data disk is already mounted elsewhere";
        assert_eq!(machine.look(11, &reads).unwrap_err(), elsewhere);
        let link = machine.dir.path().join("link");
        std::os::unix::fs::symlink(&machine.at, &link).unwrap();
        for mounts in [
            String::new(),
            format!("{source} {} btrfs rw 0 0\n", link.display()),
        ] {
            fs::write(&machine.places.mounts, mounts).unwrap();
            machine.at = link.clone();
            let error = machine.look(12, &reads).unwrap_err();
            assert!(
                error.starts_with(&format!("{}: ", link.display())),
                "{error}"
            );
        }
    }

    #[test]
    fn nothing_is_formatted_while_a_disk_cannot_be_read() {
        let mut machine = Machine::new(&["sdb", "sdc"]);
        let mut read = |seconds, bad: bool| {
            let blank = |_: &Path, _: &Path, name: &str, _| match name {
                "sdb" => Ok(true),
                _ if bad => Err(io::Error::other("no answer")),
                _ => Ok(false),
            };
            let reads = Reads {
                blank: &blank,
                ..BLANK
            };
            machine.look(seconds, &reads)
        };
        assert_eq!(read(0, true).unwrap(), "Changing");
        let why = "no data disk, and one that cannot be read";
        assert_eq!(read(10, true).unwrap(), why);
        // From then on the ten seconds start again.
        assert_eq!(read(11, false).unwrap(), "Changing");
        assert_eq!(read(20, false).unwrap(), "Changing");
        tried(read(21, false), "mkfs");

        // It fails in the scan alone.
        let mut machine = Machine::new(&["sdb", "sdc"]);
        let mut read = |seconds, bad: bool| {
            let notes = move |_: &Path, _: &Path| {
                let note = bad.then(|| "sdc: no answer".to_owned());
                (Vec::new(), note.into_iter().collect())
            };
            let reads = Reads {
                scan: &notes,
                blank: &|_, _, name, _| Ok(name == "sdb"),
                ..BLANK
            };
            machine.look(seconds, &reads)
        };
        assert_eq!(read(0, false).unwrap(), "Changing");
        assert_eq!(read(10, true).unwrap(), why);
        assert_eq!(read(11, false).unwrap(), "Changing");
        tried(read(21, false), "mkfs");

        // The real reader, at a disk whose node is not its own.
        let mut machine = Machine::new(&["sdb"]);
        fs::write(machine.places.dev.join("sdb"), "").unwrap();
        let reads = Reads {
            scan: &nothing,
            ..READS
        };
        assert_eq!(machine.look(0, &reads).unwrap(), "Changing");
        assert_eq!(machine.look(10, &reads).unwrap(), why);
        // And the real scan.
        assert_eq!(machine.look(30, &READS).unwrap(), why);
    }

    /// The scan does not find it, and the next read does.
    #[test]
    fn nothing_is_formatted_when_the_data_disk_shows_up_after_the_scan() {
        let mut machine = Machine::new(&["sdb", "sdc"]);
        let volume = machine.dir.path().join("volume");
        File::create(&volume).unwrap().set_len(256 << 20).unwrap();
        td_btrfs::mkfs::make(&td_btrfs::mkfs::Options {
            uuid: Some(UUID.0),
            target: volume.clone(),
            ..Default::default()
        })
        .unwrap();
        let blank = |_: &Path, _: &Path, name: &str, data| match name {
            "sdb" => Ok(true),
            _ => is_empty(&File::open(&volume)?, data, true),
        };
        let reads = Reads {
            blank: &blank,
            ..BLANK
        };
        assert_eq!(machine.look(0, &reads).unwrap(), "Changing");
        let why = "no data disk, and one that cannot be read";
        assert_eq!(machine.look(10, &reads).unwrap(), why);
        assert_eq!(machine.look(11, &reads).unwrap(), "Changing");
        let node = machine.places.dev.join("sdc");
        let found = |_: &Path, _: &Path| {
            let disk = Found {
                device: node.clone(),
                uuid: UUID,
                kind: Kind::Btrfs,
                member: Some((1, 1)),
            };
            (vec![disk], Vec::new())
        };
        let reads = Reads {
            scan: &found,
            ..reads
        };
        tried(machine.look(12, &reads), "mount");
        // One that is another's is a disk with something on it.
        let other = is_empty(&File::open(&volume).unwrap(), Uuid([8; 16]), true);
        assert!(!other.unwrap());
    }

    #[test]
    fn a_disk_on_usb_is_not_looked_at() {
        let machine = Machine::new(&["sdb"]);
        let usb = machine.dir.path().join("usb2/sdc");
        fs::create_dir_all(&usb).unwrap();
        std::os::unix::fs::symlink(&usb, machine.places.sys.join("sdc")).unwrap();
        let (_, notes) = scan(&machine.places.sys, &machine.places.dev);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes.concat().starts_with("sdb: "), "{notes:?}");
        let sdc = machine.places.sys.join("sdc");
        assert!(!is_blank(&sdc, Path::new("none"), "sdc", UUID).unwrap());
    }

    /// Real looks, at a machine without any disk and at one with a blank one.
    #[test]
    fn a_disk_that_does_not_come_after_formatting_is_not_formatted_again() {
        let mut machine = Machine::new(&[]);
        assert_eq!(machine.look(0, &READS).unwrap(), "Changing");
        let why = "no data disk: it must be this server's or blank";
        assert_eq!(machine.look(10, &READS).unwrap(), why);
        machine.add("sdb");
        let data = Data {
            uuid: UUID,
            at: &machine.at,
            owner: 0,
        };
        let look = data.look(&machine.places, None, &BLANK).unwrap();
        let why = "the new filesystem is not there";
        assert!(matches!(look, Look::Not(said) if said == why), "{look:?}");
    }

    #[test]
    fn only_a_large_disk_that_is_zero_at_both_ends_is_blank() {
        let dir = td_fs::TempDir::new("td-disks-blank").unwrap();
        let path = dir.path().join("disk");
        let disk = File::create_new(&path).unwrap();
        let empty = || is_empty(&File::open(&path).unwrap(), UUID, true);
        assert!(empty().is_err(), "no size");
        disk.set_len(SMALLEST - 1).unwrap();
        assert!(!empty().unwrap(), "too small");
        disk.set_len(SMALLEST).unwrap();
        assert!(empty().unwrap());
        for at in [0, 510, 65_600, 64 << 20, SMALLEST - 512, SMALLEST - 1] {
            disk.write_all_at(&[1], at).unwrap();
            assert!(!empty().unwrap(), "{at}");
            disk.write_all_at(&[0], at).unwrap();
        }
        assert!(empty().unwrap());
        let part = is_empty(&File::open(&path).unwrap(), UUID, false);
        assert!(!part.unwrap(), "a disk with partitions");
        // A header that is damaged is one that cannot be read.
        disk.write_all_at(b"_BHRfS_M", 65_600).unwrap();
        assert!(empty().is_err());
    }
}
