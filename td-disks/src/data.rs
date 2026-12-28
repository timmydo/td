//! The data disk of a server that keeps its state apart from the disk its
//! image is on (DESIGN.md, "A server's data disk").
use crate::probe;
use crate::runtime::{self, Places};
use crate::setting::{Kind, Mode, Uuid};
use crate::table::Row;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{chown, FileExt, MetadataExt, PermissionsExt};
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

/// What one look at the disks came to.
#[derive(Debug)]
enum Look {
    Mounted,
    /// The filesystem was made, and the kernel may not show it yet.
    Formatted,
    /// This may change by waiting.
    Not(&'static str),
}

/// Look until the disk is mounted, for up to `patience`. One that comes late
/// and is formatted gets all of it again, once.
fn wait(patience: Duration, mut look: impl FnMut() -> Result<Look, String>) -> Result<(), String> {
    let mut until = Instant::now() + patience;
    let mut formatted = false;
    loop {
        let why = match look()? {
            Look::Mounted => return Ok(()),
            Look::Formatted if !formatted => {
                formatted = true;
                until = Instant::now() + patience;
                continue;
            }
            Look::Formatted => "the new filesystem is not there",
            Look::Not(why) => why,
        };
        if Instant::now() >= until {
            return Err(why.into());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// What the unit names: the filesystem, where it goes and whose it is.
pub struct Data<'a> {
    pub uuid: Uuid,
    pub at: &'a Path,
    pub owner: u32,
}

impl Data<'_> {
    /// Mount the disk, and format it before if it is blank.
    pub fn mount(&self, places: &Places) -> Result<(), String> {
        wait(WAIT, || self.look(places))
    }

    fn look(&self, places: &Places) -> Result<Look, String> {
        let mounts = crate::mounts(&places.mounts, Vec::new())?;
        if !mounts.iter().any(|(_, at)| Path::new(at) == self.at) {
            let (found, notes) = probe::scan(&places.sys, &places.dev);
            for note in notes {
                let _ = writeln!(io::stderr(), "td-disks: {note}");
            }
            let (members, complete) = probe::members(&found, self.uuid, Kind::Btrfs);
            if members.is_empty() {
                let blank = blank_disks(&places.sys, &places.dev)?;
                let [disk] = blank.as_slice() else {
                    return Ok(Look::Not(if blank.is_empty() {
                        "no data disk: it must be this server's or blank"
                    } else {
                        "more than one blank disk: attach only the data disk"
                    }));
                };
                self.format(places, disk)?;
                return Ok(Look::Formatted);
            }
            if !complete {
                return Err("more than one disk says that it is the data disk".into());
            }
            let row = Row {
                name: String::new(),
                uuid: self.uuid,
                kind: Kind::Btrfs,
                mode: Mode::Data,
            };
            let args = runtime::mount_args(&row, &members, self.at).ok_or("no member")?;
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            runtime::run(&places.mount, &args)?;
        }
        self.own()
            .map_err(|e| format!("{}: {e}", self.at.display()))?;
        Ok(Look::Mounted)
    }

    fn format(&self, places: &Places, disk: &Path) -> Result<(), String> {
        let _ = writeln!(
            io::stdout(),
            "td-disks: {} is blank and becomes the data disk",
            disk.display()
        );
        let uuid = self.uuid.to_string();
        let args = ["--quiet", "--uuid", &uuid, "--label", "td-data"];
        let disk = disk.to_string_lossy();
        runtime::run(&places.mkfs, &[&args[..], &[&disk]].concat())
    }

    /// The new filesystem's directory is root's.
    fn own(&self) -> io::Result<()> {
        let meta = fs::symlink_metadata(self.at)?;
        if meta.uid() != self.owner || meta.gid() != self.owner {
            chown(self.at, Some(self.owner), Some(self.owner))?;
        }
        fs::set_permissions(self.at, fs::Permissions::from_mode(0o700))
    }
}

/// Every whole disk with nothing on it.
fn blank_disks(sys: &Path, dev: &Path) -> Result<Vec<PathBuf>, String> {
    let mut blank = Vec::new();
    for name in probe::names(sys).map_err(|e| format!("{}: {e}", sys.display()))? {
        let entry = sys.join(&name);
        let node = dev.join(&name);
        if entry.join("partition").exists() {
            continue;
        }
        let is = probe::open(&entry, &node, &name).and_then(|disk| match disk {
            Some(disk) => is_blank(&disk),
            None => Ok(false),
        });
        match is {
            Ok(true) => blank.push(node),
            Ok(false) => {}
            // A disk that cannot be read is not blank.
            Err(e) => {
                let _ = writeln!(io::stderr(), "td-disks: {name}: {e}");
            }
        }
    }
    Ok(blank)
}

fn is_blank(disk: &File) -> io::Result<bool> {
    let size = io::Seek::seek(&mut &*disk, io::SeekFrom::End(0))?;
    if size < SMALLEST {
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
        let run = |looks: Vec<Look>| {
            let mut looks = looks.into_iter();
            let result = wait(Duration::ZERO, || Ok(looks.next().unwrap()));
            (result, looks.len())
        };
        assert_eq!(run(vec![Look::Formatted, Look::Mounted]), (Ok(()), 0));
        let refused = |why: &str| Err(why.to_owned());
        let looks = vec![Look::Not("no data disk"), Look::Mounted];
        assert_eq!(run(looks), (refused("no data disk"), 1));
        let looks = vec![Look::Formatted, Look::Formatted, Look::Mounted];
        assert_eq!(run(looks), (refused("the new filesystem is not there"), 1));
    }

    #[test]
    fn only_a_large_disk_that_is_zero_at_both_ends_is_blank() {
        let dir = td_fs::TempDir::new("td-disks-blank").unwrap();
        let path = dir.path().join("disk");
        let disk = File::create_new(&path).unwrap();
        let open = || File::open(&path).unwrap();
        disk.set_len(SMALLEST - 1).unwrap();
        assert!(!is_blank(&open()).unwrap(), "too small");
        disk.set_len(SMALLEST).unwrap();
        assert!(is_blank(&open()).unwrap());
        for at in [0, 510, 65_600, 64 << 20, SMALLEST - 512, SMALLEST - 1] {
            disk.write_all_at(&[1], at).unwrap();
            assert!(!is_blank(&open()).unwrap(), "{at}");
            disk.write_all_at(&[0], at).unwrap();
        }
        assert!(is_blank(&open()).unwrap());
    }
}
