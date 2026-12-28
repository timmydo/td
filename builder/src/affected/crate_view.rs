//! The checkout as one crate's step sees it: copies of the files its key
//! holds, and no others (CHECKS.md, "What a step sees"). A read the
//! reader graph missed then fails the step or finds nothing, where in the
//! whole checkout it would pass and be missing from the key.
//!
//! The views lie outside the checkout, so no way up from one leads to the
//! other files or to `.git`.

use super::*;
use std::fs::{self, DirBuilder, File, Permissions};
use std::io;
use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};

/// Beside the host's pass journal.
const PLACE: &str = "crate-views";

/// What a crate's tests start: Cargo's runner for every test program
/// (`.cargo/config.toml`), and td-builder itself for a coupled crate.
const RUNNER: &str = "target/release/td-builder";

/// The views of one run, which holds its checkout's directory of them.
pub(super) struct Views {
    dir: PathBuf,
    _lock: File,
}

fn join(admission: &allocation::Alloc, dir: &Path, name: &str) -> io::Result<PathBuf> {
    allocation::format_in(admission, format_args!("{}/{name}", dir.display()))
        .map(PathBuf::from)
        .map_err(|_| io::ErrorKind::OutOfMemory.into())
}

fn private(dir: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).recursive(true).create(dir)
}

fn gone(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Removes the views that `lock` is of, unless a run holds it. The lock is
/// held until they are gone, as their checkout's next run may start now. What
/// cannot be removed is said: it is in the way of that checkout alone.
fn clear(lock: &Path, remove: impl FnOnce(&Path) -> io::Result<()>) {
    let Ok(held) = File::open(lock) else { return };
    if held.try_lock().is_err() {
        return;
    }
    let dir = lock.with_extension("");
    if let Err(e) = gone(remove(&dir)) {
        eprintln!("affected-checks: {} stays: {e}", dir.display());
    }
    drop(held);
}

impl Views {
    /// `journal` is the host's pass journal. Whatever a stopped run left,
    /// of this checkout or another, goes: a run holds its directory's lock.
    pub(super) fn open(
        admission: &allocation::Alloc,
        journal: &Path,
        root: &Path,
    ) -> io::Result<Self> {
        let home = journal.parent().ok_or(io::ErrorKind::InvalidInput)?;
        private(home)?;
        let all = join(admission, &fs::canonicalize(home)?, PLACE)?;
        private(&all)?;
        let mut id = crate::sha256::Sha256::new();
        id.update(fs::canonicalize(root)?.as_os_str().as_encoded_bytes());
        let id = crate::sha256::to_base16(&id.finalize());
        let id = id.get(..16).unwrap_or(&id);
        for entry in fs::read_dir(&all)? {
            let path = entry?.path();
            let locked = path.extension().is_some_and(|e| e == "lock");
            if locked && path.file_stem().is_some_and(|name| name != id) {
                clear(&path, |dir| fs::remove_dir_all(dir));
            }
        }
        let dir = join(admission, &all, id)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.with_extension("lock"))?;
        lock.lock()?;
        gone(fs::remove_dir_all(&dir))?;
        private(&dir)?;
        Ok(Self { dir, _lock: lock })
    }

    /// Where a run keeps what its views share, and no checkout is.
    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Copies `files` of `root`, and td-builder, to where `name`'s steps run.
    pub(super) fn view<'a>(
        &self,
        admission: &allocation::Alloc,
        root: &Path,
        name: &str,
        files: impl Iterator<Item = &'a str>,
    ) -> io::Result<View> {
        let view = View(join(admission, &self.dir, name)?);
        private(&view.0)?;
        let parent = |path: &Path| path.parent().map_or(Ok(()), fs::create_dir_all);
        for path in files {
            let (from, to) = (
                join(admission, root, path)?,
                join(admission, &view.0, path)?,
            );
            let kind = fs::symlink_metadata(&from)?.file_type();
            parent(&to)?;
            if kind.is_symlink() {
                symlink(fs::read_link(&from)?, &to)?;
            } else if kind.is_file() {
                // A copy shares its blocks where the file system can.
                fs::copy(&from, &to)?;
                let mode = fs::metadata(&to)?.permissions().mode();
                fs::set_permissions(&to, Permissions::from_mode(mode & 0o555))?;
            }
        }
        let runner = join(admission, root, RUNNER)?;
        if runner.is_file() {
            let to = join(admission, &view.0, RUNNER)?;
            parent(&to)?;
            fs::copy(runner, to)?;
        }
        Ok(view)
    }
}

impl Drop for Views {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub(super) struct View(PathBuf);

impl View {
    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The path of the checkout that `token` of a step's output names, seen from
/// the crate or a directory of it, or by its place in the view.
fn named<'a>(view: &Path, token: &'a str) -> &'a str {
    let view = view.to_str().unwrap_or("");
    let mut rest = match token.split_once(view) {
        Some((_, rest)) if !view.is_empty() => rest.trim_start_matches('/'),
        _ => token,
    };
    // `td-x/src/../../engine/y` and `../../engine/y`.
    if let Some((_, after)) = rest.rsplit_once("../") {
        rest = after;
    }
    rest
}

/// What to tell of a step that failed in `view`, if a file its crate's reads
/// do not name may be the reason: `hidden` are the others, in order.
pub(super) fn hint(
    admission: &allocation::Alloc,
    name: &str,
    view: &Path,
    output: &[u8],
    hidden: &[&str],
) -> Option<String> {
    const MISSING: &[&str] = &["No such file or directory", "NotFound", "couldn't read"];
    let output = String::from_utf8_lossy(output);
    let missing = output.is_empty() || MISSING.iter().any(|word| output.contains(word));
    let part = |c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'));
    let file = output
        .split(part)
        .filter(|token| token.contains('/'))
        .map(|token| named(view, token.trim_end_matches('.')))
        .find(|path| hidden.binary_search(path).is_ok());
    let how = "A step sees only the files its crate names: put the path from the top of the \
               repository, or `../` to it, into a string literal of the crate (CHECKS.md, \
               \"What a step sees\")";
    match (file, missing) {
        (Some(file), _) => allocation::format_in(
            admission,
            format_args!("td-builder: {file} is not in what {name} reads. {how}"),
        ),
        (None, true) => allocation::format_in(
            admission,
            format_args!("td-builder: a file may not be in what {name} reads. {how}"),
        ),
        (None, false) => return None,
    }
    .ok()
}

/// The result of tests that passed in their view and ran on the `whole`
/// checkout: a failure if they fail there, or not as many pass or are ignored.
pub(super) fn compare(
    admission: &allocation::Alloc,
    mut output: Vec<u8>,
    whole: (i32, Vec<u8>),
) -> (i32, Vec<u8>) {
    let (status, other) = whole;
    let (seen, all) = (counts(&output), counts(&other));
    if status == 0 && seen == all {
        return (0, output);
    }
    let told = match status {
        0 => allocation::format_in(
            admission,
            format_args!(
                "\ntd-builder: on the whole checkout {} tests passed and {} were ignored; with only \
                 the files their crate names, {} and {}. A test that passes without a file it looks \
                 for checks nothing (CHECKS.md, \"What a step sees\"). The run on the whole \
                 checkout:\n",
                all.0, all.1, seen.0, seen.1
            ),
        ),
        _ => allocation::format_in(
            admission,
            format_args!(
                "\ntd-builder: these tests passed with only the files their crate names, and ended \
                 with {status} on the whole checkout. The run there:\n"
            ),
        ),
    };
    for part in [told.unwrap_or_default().as_bytes(), &other] {
        if allocation::extend_from_slice_in(admission, &mut output, part).is_err() {
            break;
        }
    }
    (status.max(1), output)
}

/// The passed and ignored tests of a Cargo test command's output.
fn counts(output: &[u8]) -> (u64, u64) {
    let mut sum = (0u64, 0u64);
    for line in output.split(|b| *b == b'\n') {
        let line = std::str::from_utf8(line).unwrap_or("");
        let Some(fields) = line.strip_prefix("test result: ok. ") else {
            continue;
        };
        for field in fields.split("; ") {
            let Some((count, what)) = field.split_once(' ') else {
                continue;
            };
            let count = count.parse::<u64>().unwrap_or(0);
            match what {
                "passed" => sum.0 = sum.0.saturating_add(count),
                "ignored" => sum.1 = sum.1.saturating_add(count),
                _ => {}
            }
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::super::tests::fixture_legs;
    use super::*;

    const ALLOC: allocation::Alloc = allocation::Alloc::UNLIMITED;

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn a_view_holds_copies_of_its_files_and_nothing_else() {
        let tmp = crate::test_temp::TempDir::new("crate-view").unwrap();
        let (root, journal) = (tmp.join("repo"), tmp.join("home/passes"));
        for path in ["td-a/src/lib.rs", "td-a/run", "td-b/src/lib.rs", RUNNER] {
            write(&root, path, path);
        }
        fs::set_permissions(root.join("td-a/run"), Permissions::from_mode(0o755)).unwrap();
        symlink("run", root.join("td-a/link")).unwrap();
        let views = Views::open(&ALLOC, &journal, &root).unwrap();
        assert!(!views.dir().starts_with(&root));
        let mine = ["td-a/link", "td-a/run", "td-a/src/lib.rs"];
        let view = views.view(&ALLOC, &root, "td-a", mine.into_iter()).unwrap();
        let place = view.path().to_path_buf();
        for path in ["td-a/run", "td-a/src/lib.rs", RUNNER] {
            assert_eq!(fs::read_to_string(place.join(path)).unwrap(), path);
        }
        assert_eq!(
            fs::read_link(place.join("td-a/link")).unwrap(),
            Path::new("run")
        );
        assert!(!place.join("td-b").exists());
        let mode =
            |path: &str| fs::metadata(place.join(path)).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            (mode("td-a/src/lib.rs") & 0o333, mode("td-a/run") & 0o111),
            (0, 0o111)
        );
        // A test that insists on writing reaches its own copy only.
        let copy = place.join("td-a/src/lib.rs");
        fs::set_permissions(&copy, Permissions::from_mode(0o644)).unwrap();
        fs::write(&copy, "changed").unwrap();
        let other = views.view(&ALLOC, &root, "td-b", mine.into_iter()).unwrap();
        for dir in [root.as_path(), other.path()] {
            assert_eq!(fs::read_to_string(dir.join(mine[2])).unwrap(), mine[2]);
        }
        drop((view, other));
        assert_eq!(fs::read_dir(views.dir()).unwrap().count(), 0);
        // A file that is gone since the run began is no view without it.
        let gone = views.view(&ALLOC, &root, "td-a", ["td-a/gone"].into_iter());
        assert!(gone.is_err());
    }

    /// Asks until `done`. A lock that was just given back can stay held for a
    /// moment: a process that another test starts has it until its exec.
    fn soon(mut done: impl FnMut() -> bool) {
        for _ in 0..600 {
            if done() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("not within a minute");
    }

    #[test]
    fn a_run_removes_what_stopped_ones_left_and_no_running_ones() {
        let tmp = crate::test_temp::TempDir::new("crate-view-left").unwrap();
        let journal = tmp.join("passes");
        let open = |name: &str| {
            fs::create_dir_all(tmp.join(name)).unwrap();
            Views::open(&ALLOC, &journal, &tmp.join(name)).unwrap()
        };
        let running = open("one");
        write(running.dir(), "td-a/x", "");
        let stopped = open("two").dir().to_path_buf();
        write(&stopped, "td-a/x", "");
        let mine = open("three").dir().to_path_buf();
        write(&mine, "td-a/x", "");
        let again = open("three");
        assert_eq!(again.dir(), mine);
        assert_eq!(fs::read_dir(&mine).unwrap().count(), 0);
        drop(again);
        soon(|| {
            open("three");
            !stopped.exists()
        });
        assert!(running.dir().join("td-a/x").exists());
    }

    /// The checkout whose leftovers go starts a run just as they do.
    #[test]
    fn a_run_that_starts_as_its_leftovers_go_keeps_its_views() {
        let tmp = crate::test_temp::TempDir::new("crate-view-race").unwrap();
        let (root, journal) = (tmp.join("one"), tmp.join("passes"));
        fs::create_dir_all(&root).unwrap();
        let left = Views::open(&ALLOC, &journal, &root).unwrap();
        let dir = left.dir().to_path_buf();
        drop(left);
        write(&dir, "td-a/x", "left");
        let (tell, started) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let mut other = None;
            soon(|| {
                clear(&dir.with_extension("lock"), |dir| {
                    other = Some(scope.spawn(|| {
                        let views = Views::open(&ALLOC, &journal, &root).unwrap();
                        write(views.dir(), "td-a/x", "mine");
                        tell.send(()).unwrap();
                        views
                    }));
                    // It has to wait. Where it does not, it is through long before.
                    let through = started.recv_timeout(std::time::Duration::from_secs(1));
                    assert!(through.is_err());
                    fs::remove_dir_all(dir)
                });
                other.is_some()
            });
            let views = other.unwrap().join().unwrap();
            assert_eq!(
                fs::read_to_string(views.dir().join("td-a/x")).unwrap(),
                "mine"
            );
        });
    }

    #[test]
    fn what_another_checkout_left_and_cannot_go_ends_no_run() {
        let tmp = crate::test_temp::TempDir::new("crate-view-stays").unwrap();
        let journal = tmp.join("passes");
        for name in ["one", "two"] {
            fs::create_dir_all(tmp.join(name)).unwrap();
        }
        let left = Views::open(&ALLOC, &journal, &tmp.join("one")).unwrap();
        let dir = left.dir().to_path_buf();
        drop(left);
        // No directory, so not to be removed as one.
        fs::write(&dir, "").unwrap();
        let views = Views::open(&ALLOC, &journal, &tmp.join("two")).unwrap();
        assert!(dir.exists() && views.dir().exists());
    }

    #[test]
    fn a_missing_file_is_named_with_how_to_give_it() {
        let hidden = ["engine/src/json.rs", "td-b/data/x.txt"];
        let view = Path::new("/home/a/.td/crate-views/0123/td-a");
        let told = |output: &str| hint(&ALLOC, "td-a", view, output.as_bytes(), &hidden);
        for output in [
            "error: couldn't read `td-a/src/../../engine/src/json.rs`: No such file or directory",
            "at '/home/a/.td/crate-views/0123/td-a/engine/src/json.rs' (os error 2)",
            "error: couldn't read ../engine/src/json.rs.",
        ] {
            let told = told(output).unwrap();
            assert!(told.starts_with("td-builder: engine/src/json.rs is not in what td-a reads."));
            assert!(told.contains("CHECKS.md") && !told.contains('\n'), "{told}");
        }
        let unnamed = "called `Result::unwrap()` on an `Err` value: Os { code: 2, kind: NotFound }";
        for output in [unnamed, ""] {
            let told = told(output).unwrap();
            assert!(told.starts_with("td-builder: a file may not be in what td-a reads."));
        }
        assert_eq!(told("assertion failed: 1 == 2 at td-a/src/lib.rs:3"), None);
    }

    #[test]
    fn tests_must_count_the_same_on_the_whole_checkout() {
        let output = |passed: u64, ignored: u64| {
            let text = format!(
                "running 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured\n\
                 test result: ok. {passed} passed; 0 failed; {ignored} ignored; 0 measured; \
                 0 filtered out; finished in 0.00s\n"
            );
            text.into_bytes()
        };
        assert_eq!(counts(&output(5, 2)), (6, 2));
        let same = compare(&ALLOC, output(5, 2), (0, output(5, 2)));
        assert_eq!(same, (0, output(5, 2)));
        for (whole, status, said) in [
            ((0, output(6, 2)), 1, "7 tests passed and 2 were ignored"),
            ((0, output(5, 1)), 1, "6 tests passed and 1 were ignored"),
            ((101, output(5, 2)), 101, "ended with 101 on the whole"),
        ] {
            let (code, text) = compare(&ALLOC, output(5, 2), whole);
            assert_eq!(code, status);
            let text = String::from_utf8(text).unwrap();
            assert!(text.contains(said), "{text}");
        }
    }

    fn step(root: &Path, name: &str, journal: Option<&Path>, mode: Mode) -> i32 {
        let line = format!("cargo test --frozen --manifest-path {name}/Cargo.toml");
        let legs = fixture_legs(&[line]);
        run_cargo_groups_on(&ALLOC, root, &legs, mode, journal, None, None)
    }

    /// A crate whose tests look for the checkout every way they are told of
    /// one, and one whose test reads a file nothing in its sources names.
    #[test]
    fn a_step_finds_neither_the_checkout_nor_a_file_its_crate_does_not_name() {
        const NAME: &str = "affected::crate_view::tests::\
             a_step_finds_neither_the_checkout_nor_a_file_its_crate_does_not_name";
        const CHILD: &str = "TD_TEST_NO_VIEW";
        // The steps print past a test's capture, and some are to fail: a
        // report would name them as failed tests.
        const QUIET: &str = "TD_TEST_VIEW_QUIET";
        if std::env::var_os(QUIET).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture", NAME])
                .env(QUIET, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        if let Some(root) = std::env::var_os(CHILD) {
            let journal = Path::new(&root).with_file_name("passes");
            let mode = false.into();
            assert_eq!(step(Path::new(&root), "td-other", Some(&journal), mode), 1);
            return;
        }
        let tmp = crate::test_temp::TempDir::new("crate-view-probe").unwrap();
        let (root, journal) = (
            fs::canonicalize(&*tmp).unwrap().join("repo"),
            tmp.join("passes"),
        );
        let seen = tmp.join("seen");
        fs::create_dir_all(&seen).unwrap();
        write(&root, ".gitignore", "target/\n.td-build-cache/\n");
        write(&root, ".cargo/config.toml", "");
        write(&root, RUNNER, "one\n");
        write(&root, "td-other/data", "found");
        write(&root, "td-probe/src/note", "kept");
        // Joined where it runs, as no scan of the sources can.
        let other = "[\"..\", &[\"td\", \"other\"].join(\"-\"), \"data\"].iter()\
                     .collect::<std::path::PathBuf>()";
        let away = format!(
            "concat!({:?}, {:?})",
            &root.to_str().unwrap()[..9],
            &root.to_str().unwrap()[9..]
        );
        let seen = seen.display();
        write(
            &root,
            "td-probe/src/lib.rs",
            &format!(
                "#[test] fn finds_no_checkout() {{
                    let away = {away};
                    for (key, value) in std::env::vars() {{
                        assert!(!value.contains(away), \"{{key}}={{value}}\");
                    }}
                    assert!(!env!(\"CARGO_MANIFEST_DIR\").contains(away));
                    assert!(!file!().contains(away));
                    let here = std::env::current_dir().unwrap();
                    assert!(!here.to_str().unwrap().contains(away));
                    let git = std::process::Command::new(\"git\").arg(\"rev-parse\").output();
                    assert!(!git.unwrap().status.success());
                    assert_eq!(std::env::var(\"TD_VIEW_PROBE_LIST\").unwrap(), \"/a:/b\");
                    assert!(std::env::var_os(\"TD_VIEW_PROBE_ONE\").is_none());
                    std::fs::write(\"{seen}/checkout\", \"\").unwrap();
                }}
                #[test] fn writes_its_source() {{
                    let me = concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/note\");
                    let mut own = std::fs::metadata(me).unwrap().permissions();
                    own.set_readonly(false);
                    std::fs::set_permissions(me, own).unwrap();
                    std::fs::write(me, \"gone\").unwrap();
                }}\n"
            ),
        );
        write(
            &root,
            "td-reads/src/lib.rs",
            &format!(
                "#[test] fn reads() {{
                    let text = std::fs::read_to_string({other});
                    if std::path::Path::new(\"{seen}/skip\").exists() {{
                        assert!(text.is_err(), \"on the whole checkout\");
                        return;
                    }}
                    let text = text.unwrap_or_else(|_| panic!(\"{{}}\", {other}.display()));
                    assert_eq!(text, \"found\");
                }}\n"
            ),
        );
        write(
            &root,
            "td-other/src/lib.rs",
            &format!(
                "#[test] fn runs() {{
                    let mut out = std::fs::OpenOptions::new();
                    let mut out = out.create(true).append(true).open(\"{seen}/runs\").unwrap();
                    std::io::Write::write_all(&mut out, b\"x\").unwrap();
                }}\n"
            ),
        );
        for name in ["td-other", "td-probe", "td-reads"] {
            let manifest =
                format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n[workspace]\n");
            write(&root, &format!("{name}/Cargo.toml"), &manifest);
            let lock =
                format!("version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
            write(&root, &format!("{name}/Cargo.lock"), &lock);
        }
        // The views lie in a repository too, as in a home that is one.
        if !git_ok(&tmp, &["init", "-q"])
            || !git_ok(&root, &["init", "-q"])
            || preflight_host(&root).is_none()
        {
            eprintln!("SKIP: missing git or host toolchain");
            return;
        }
        assert!(git_ok(&root, &["add", "."]));
        let list = format!("/a:{0}/x:/b:{0}", root.display());
        std::env::set_var("TD_VIEW_PROBE_LIST", list);
        std::env::set_var("TD_VIEW_PROBE_ONE", &root);
        let run_in = |name: &str, journal: Option<&Path>, mode| step(&root, name, journal, mode);
        let run = |name: &str, journal: Option<&Path>, compare: bool| {
            let reuse = false;
            run_in(name, journal, Mode { reuse, compare })
        };
        let source = fs::read_to_string(root.join("td-probe/src/note")).unwrap();
        assert_eq!(run("td-probe", Some(&journal), false), 0);
        assert!(tmp.join("seen/checkout").exists());
        let after = fs::read_to_string(root.join("td-probe/src/note")).unwrap();
        assert!(after == source);
        // Without a journal there is no view, and the same reads succeed.
        assert_eq!(run("td-reads", None, false), 0);
        assert_ne!(run("td-reads", Some(&journal), false), 0);
        // What passes only for want of the file fails where that is compared.
        fs::write(tmp.join("seen/skip"), "").unwrap();
        assert_eq!(run("td-reads", Some(&journal), false), 0);
        assert_ne!(run("td-reads", Some(&journal), true), 0);
        assert_eq!(fs::read_dir(tmp.join(PLACE)).unwrap().count(), 1);
        // A pass is reused, but a run that found no place for a view leaves none.
        let runs = || {
            assert_eq!(run_in("td-other", Some(&journal), true.into()), 0);
            fs::read(tmp.join("seen/runs")).unwrap().len()
        };
        assert_eq!((runs(), runs()), (1, 1));
        write(&root, "td-other/src/more.rs", "");
        fs::remove_dir_all(tmp.join(PLACE)).unwrap();
        fs::write(tmp.join(PLACE), "").unwrap();
        assert_eq!((runs(), runs()), (2, 3));
        fs::remove_file(tmp.join(PLACE)).unwrap();
        assert_eq!((runs(), runs()), (4, 4));
        // One that cannot be made says why, also where steps print themselves:
        // git still lists this file.
        let gone = "td-other/src/more.rs";
        assert!(git_ok(&root, &["add", gone]));
        assert!(git_ok(&root, &["update-index", "--assume-unchanged", gone]));
        fs::remove_file(root.join(gone)).unwrap();
        for live in ["0", "1"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture", NAME])
                .env(CHILD, &root)
                .env("TD_CHECK_FORGE_LIVE_LOG", live)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{output:?}");
            assert_eq!(text.matches("the view of td-other: ").count(), 1, "{text}");
        }
    }
}
