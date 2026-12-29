//! Build folders of landed branches in the clones of the account that runs
//! the worker (DESIGN.md, "Room on the disk"). td-builder's own cleanup says
//! what may go; this says where and when it runs.
use super::*;
use machine::{FOLDERS, FOLDER_NAME};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use td_alloc::SmallText;

/// In the worker's private directory: the folder of a clone on each line.
/// A file of its own, so a worker from before it reads its profile as ever.
const CLONES: &str = "./worktrees";
const LIST: u64 = 48 * 1024;
const EVERY: Duration = Duration::from_secs(60 * 60);
/// The same without room for a check, when the slots look twice a minute.
const SHORT: Duration = Duration::from_secs(5 * 60);
/// One that hangs, in Git or on a dead disk, gives the slot back.
const LONGEST: Duration = Duration::from_secs(30 * 60);

static SWEEPER: Sweeper = Sweeper::new();

/// What the build folders of one branch take.
#[derive(Clone, Copy)]
pub(in crate::repository::integrate) struct Folder {
    pub mib: u64,
    pub name: SmallText<FOLDER_NAME>,
}

/// The largest first.
type Largest = [Option<Folder>; FOLDERS];

impl Folder {
    /// A line of td-builder, a long name cut.
    fn parse(line: &[u8]) -> Option<Self> {
        let line = std::str::from_utf8(line).ok()?;
        let (mib, name) = line.strip_prefix("build-folders ")?.split_once(' ')?;
        let mib = mib.parse().ok()?;
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        let mut cut = [0; FOLDER_NAME];
        let name = match name.get(..FOLDER_NAME.saturating_sub(3)) {
            Some(start) if name.len() > FOLDER_NAME => {
                td_alloc::format_into(&mut cut, format_args!("{start}...")).ok()?
            }
            _ => name,
        };
        let name = SmallText::copy(name)?;
        Some(Self { mib, name })
    }

    /// Puts it in its place among the largest, if it is one.
    fn rank(mut self, largest: &mut Largest) {
        for slot in largest {
            match slot {
                Some(other) if other.mib >= self.mib => (),
                Some(other) => std::mem::swap(other, &mut self),
                None => {
                    *slot = Some(self);
                    return;
                }
            }
        }
    }
}

/// Runs one pass at a time, whichever slot asks for it.
struct Sweeper {
    /// When the last pass ended. Locked while one runs.
    ended: Mutex<Option<Instant>>,
    /// What the last pass left. Never locked for long: who reports the
    /// machine waits for no pass.
    largest: Mutex<Largest>,
}

impl Sweeper {
    const fn new() -> Self {
        Self {
            ended: Mutex::new(None),
            largest: Mutex::new([None; FOLDERS]),
        }
    }

    /// Waits for a pass that runs, and begins one if the last ended `due` ago.
    /// Whether any clone is named.
    fn clear(
        &self,
        clones: &Path,
        builder: &Path,
        due: Duration,
        over: &impl Fn() -> bool,
    ) -> bool {
        let mut ended = self.ended.lock().unwrap_or_else(PoisonError::into_inner);
        if ended.is_some_and(|at| at.elapsed() < due) {
            return true;
        }
        let list = match td_fs::read_bounded_real_file(clones, "list of clones", LIST) {
            // Looked for again at the next call: it may be new then.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.keep([None; FOLDERS]);
                return false;
            }
            list => list,
        };
        let mut largest = [None; FOLDERS];
        if let Err(e) = list.and_then(|list| pass(&list, builder, over, &mut largest)) {
            let _ = writeln!(
                io::stderr().lock(),
                "td-forge: cannot clear build folders of landed branches: {e}"
            );
        }
        self.keep(largest);
        *ended = Some(Instant::now());
        true
    }

    fn keep(&self, largest: Largest) {
        *self.largest.lock().unwrap_or_else(PoisonError::into_inner) = largest;
    }

    fn largest(&self) -> Largest {
        *self.largest.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn pass(
    list: &[u8],
    builder: &Path,
    over: &impl Fn() -> bool,
    largest: &mut Largest,
) -> io::Result<()> {
    let list = std::str::from_utf8(list).map_err(|_| invalid())?;
    let mut buf = [0; 4096];
    let builder = if builder.is_dir() {
        tool::latest(builder, &mut buf)?
            .ok_or_else(|| io::Error::other("no td-builder of main has been built here yet"))?
    } else {
        builder
    };
    for clone in list.lines().filter(|line| !line.is_empty()) {
        if over() {
            break;
        }
        if let Err(e) = sweep(Path::new(clone), builder, over, largest) {
            let _ = writeln!(
                io::stderr().lock(),
                "td-forge: cannot clear build folders of landed branches in {clone:?}: {e}"
            );
        }
    }
    Ok(())
}

/// td-builder says on stderr, this worker's log, what it did or why not, and on
/// stdout what stays.
fn sweep(
    clone: &Path,
    builder: &Path,
    over: &impl Fn() -> bool,
    largest: &mut Largest,
) -> io::Result<()> {
    if !clone.is_absolute() || !clone.is_dir() {
        return Err(io::Error::other("it is not the absolute path of a folder"));
    }
    let mut child = Command::new(builder)
        .args(["worktree-gc", "--landed-caches"])
        .current_dir(clone)
        .env_clear()
        .envs(
            ["PATH", "HOME"]
                .into_iter()
                .filter_map(|k| Some((k, std::env::var_os(k)?))),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let said = child.stdout.take();
    // Read while it runs, or a full pipe would keep it from its end.
    let ended = std::thread::scope(|scope| {
        scope.spawn(|| said.map(|said| listed(said, largest)));
        machine::ended(&mut child, LONGEST, over)
    });
    // Stopped halfway, it leaves a folder that the next pass removes.
    if !ended && !over() {
        return Err(io::Error::other("td-builder failed or did not end"));
    }
    Ok(())
}

/// Takes the build folders from what td-builder says, to its end. Of a line
/// that is too long only the end of the name is missing.
fn listed(mut said: impl Read, largest: &mut Largest) {
    let (mut chunk, mut line, mut len) = ([0; 4096], [0; 512], 0);
    loop {
        let read = match said.read(&mut chunk) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        for &byte in chunk.get(..read).unwrap_or_default() {
            if byte == b'\n' {
                if let Some(folder) = line.get(..len).and_then(Folder::parse) {
                    folder.rank(largest);
                }
                len = 0;
            } else if let Some(slot) = line.get_mut(len) {
                *slot = byte;
                len += 1;
            }
        }
    }
}

/// The build folders that the last pass found largest, if clones are named.
pub(in crate::repository::integrate) fn largest() -> Largest {
    SWEEPER.largest()
}

/// For a slot without room: whether there may be more, once the disk has
/// taken note of what went.
pub(super) fn make_room(builder: &Path, over: &impl Fn() -> bool) -> bool {
    SWEEPER.clear(Path::new(CLONES), builder, SHORT, over)
}

/// A pass each hour until `over`, beside the slots and their checks. It looks
/// each minute, as the list may be new or a slot have had one meanwhile.
pub(in crate::repository::integrate::jobs) fn keep_clear(builder: &Path, over: impl Fn() -> bool) {
    while !over() {
        SWEEPER.clear(Path::new(CLONES), builder, EVERY, &over);
        for _ in 0..60 {
            if over() {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;

    /// Clones `one` and `two`, each with a landed and an unlanded branch's
    /// folder, their list, and a td-builder that knows the landed one.
    struct Made {
        dir: td_fs::TempDir,
        list: std::path::PathBuf,
        builder: std::path::PathBuf,
    }

    impl Made {
        fn new(then: &str) -> Self {
            let dir = td_fs::TempDir::new("forge-clones").unwrap();
            for clone in ["one", "two"] {
                for branch in ["landed", "open"] {
                    fs::create_dir_all(dir.join(clone).join(branch).join("target")).unwrap();
                }
            }
            let list = dir.join("worktrees");
            let root = dir.path().display();
            fs::write(
                &list,
                format!("{root}/one\n\nrelative\n{root}/gone\n{root}/two\n"),
            )
            .unwrap();
            let builder = dir.join("td-builder");
            script(
                &builder,
                &format!(
                    "[ \"$*\" = 'worktree-gc --landed-caches' ] || exit 1\n\
                     echo >> ran\n{then}\nrm -r landed/target\n"
                ),
            );
            Self { dir, list, builder }
        }

        fn has(&self, name: &str) -> bool {
            self.dir.join(name).exists()
        }

        fn runs(&self) -> u64 {
            fs::metadata(self.dir.join("one/ran")).map_or(0, |meta| meta.len())
        }
    }

    /// A child writes it, so no other test's child holds it open for writing.
    fn script(path: &Path, text: &str) {
        let written = Command::new("/bin/sh")
            .args([
                "-c",
                "printf '#!/bin/sh\\n%s' \"$2\" > \"$1\" && chmod 700 \"$1\"",
                "sh",
            ])
            .arg(path)
            .arg(text)
            .status()
            .unwrap();
        assert!(written.success());
    }

    #[test]
    fn a_pass_goes_through_the_named_clones_when_it_is_due() {
        let made = Made::new("");
        let sweeper = Sweeper::new();
        let clear = |due| sweeper.clear(&made.list, &made.builder, due, &|| false);
        assert!(clear(EVERY));
        for clone in ["one", "two"] {
            assert!(!made.has(&format!("{clone}/landed/target")), "{clone}");
            assert!(made.has(&format!("{clone}/open/target")), "{clone}");
        }
        clear(SHORT);
        assert_eq!(made.runs(), 1);
        assert!(clear(Duration::ZERO));
        assert_eq!(made.runs(), 2);
    }

    #[test]
    fn without_a_list_nothing_runs_and_a_new_one_is_taken_at_once() {
        let made = Made::new("");
        let sweeper = Sweeper::new();
        let aside = made.dir.join("aside");
        fs::rename(&made.list, &aside).unwrap();
        assert!(!sweeper.clear(&made.list, &made.builder, EVERY, &|| false));
        assert_eq!(made.runs(), 0);
        fs::rename(&aside, &made.list).unwrap();
        assert!(sweeper.clear(&made.list, &made.builder, EVERY, &|| false));
        assert_eq!(made.runs(), 1);
    }

    #[test]
    fn who_asks_during_a_pass_waits_for_that_one() {
        let made = Made::new("until [ -e ../go ]; do sleep 0.01; done");
        let sweeper = Sweeper::new();
        let clear = || sweeper.clear(&made.list, &made.builder, SHORT, &|| false);
        std::thread::scope(|scope| {
            let first = scope.spawn(clear);
            while made.runs() == 0 && !first.is_finished() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let second = scope.spawn(clear);
            std::thread::sleep(Duration::from_millis(100));
            assert!(!first.is_finished() && !second.is_finished());
            fs::write(made.dir.join("go"), "").unwrap();
            assert!(first.join().unwrap() && second.join().unwrap());
        });
        assert_eq!(made.runs(), 1);
    }

    #[test]
    fn a_worker_that_stops_ends_its_pass() {
        let made = Made::new("exec sleep 60");
        let asked = Cell::new(0);
        // Not before td-builder runs.
        let over = || {
            asked.set(asked.get() + 1);
            made.runs() > 0
        };
        let started = Instant::now();
        Sweeper::new().clear(&made.list, &made.builder, EVERY, &over);
        assert!(started.elapsed() < Duration::from_secs(50) && asked.get() > 1);
        assert!(made.has("one/landed/target") && !made.has("two/ran"));
    }

    #[test]
    fn the_worker_s_own_bench_supplies_the_last_td_builder() {
        let made = Made::new("");
        let bench = made.dir.join("checker");
        fs::create_dir_all(bench.join("tools")).unwrap();
        assert!(pass(b"", &bench, &|| false, &mut [None; FOLDERS]).is_err());
        for id in ["a".repeat(40), "b".repeat(64)] {
            fs::write(bench.join("latest"), &id).unwrap();
            let mut buf = [0; 4096];
            let path = tool::latest(&bench, &mut buf).unwrap().unwrap();
            assert_eq!(path, bench.join("tools").join(id));
        }
        fs::rename(&made.builder, bench.join("tools").join("b".repeat(64))).unwrap();
        assert!(Sweeper::new().clear(&made.list, &bench, EVERY, &|| false));
        assert!(!made.has("one/landed/target"));
    }

    fn names(largest: &Largest) -> Vec<(u64, String)> {
        let found = largest.iter().flatten();
        found.map(|f| (f.mib, f.name.as_str().to_owned())).collect()
    }

    #[test]
    fn a_pass_keeps_the_largest_folders_of_all_clones() {
        // More than a pipe holds, which would stop a td-builder not read.
        let made = Made::new(
            "head -c 200000 /dev/zero; echo\n\
             if [ ! -e ../first ]; then : > ../first\n\
             echo 'build-folders 7 small'; echo 'build-folders 900 work/big'\n\
             else echo 'build-folders 70 other'; fi",
        );
        let sweeper = Sweeper::new();
        sweeper.clear(&made.list, &made.builder, EVERY, &|| false);
        let all = [(900, "work/big"), (70, "other"), (7, "small")];
        assert_eq!(
            names(&sweeper.largest()),
            all.map(|(n, s)| (n, s.to_owned()))
        );
        // No list, no names.
        fs::remove_file(&made.list).unwrap();
        sweeper.clear(&made.list, &made.builder, Duration::ZERO, &|| false);
        assert!(names(&sweeper.largest()).is_empty());
    }

    #[test]
    fn only_whole_lines_of_folders_are_taken() {
        let long = "y".repeat(600);
        let mut said = format!(
            "keep /a: no\nbuild-folders x a\nbuild-folders 1\nbuild-folders 1 \n\
             build-folders 1 a b\nbuild-folders 1 \x1b[1m\nbuild-folders 9999 {long}\n"
        );
        for n in 0..20 {
            said += &format!("build-folders {n} b{n}\n");
        }
        said += "build-folders 5000 cut-off";
        let mut largest = [None; FOLDERS];
        listed(said.as_bytes(), &mut largest);
        let found = names(&largest);
        assert_eq!(found.len(), FOLDERS);
        assert_eq!(found.first().unwrap(), &(9999, "y".repeat(97) + "..."));
        let sizes: Vec<_> = found.iter().skip(1).map(|f| f.0).collect();
        assert_eq!(sizes, (11..=19).rev().collect::<Vec<_>>());
    }

    #[test]
    fn the_machine_s_report_names_them() {
        let folder = |line: &str| Folder::parse(line.as_bytes());
        let mut largest = [None; FOLDERS];
        for (slot, line) in largest
            .iter_mut()
            .zip(["build-folders 900 work/big", "build-folders 7 small"])
        {
            *slot = folder(line);
        }
        // No other test looks at this one.
        SWEEPER.keep(largest);
        let mut report = Vec::new();
        let dir = std::iter::once(".".into());
        assert!(machine::run("report", dir, &mut report).is_ok());
        let report = String::from_utf8(report).unwrap();
        let lines = "\nbuild-folders 900 work/big\nbuild-folders 7 small\n";
        assert!(report.contains(lines), "{report}");
    }
}
