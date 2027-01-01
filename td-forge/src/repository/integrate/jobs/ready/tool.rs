//! The trusted td-builder of one check: a fixed program, or the one this
//! worker builds from the main commit the claim is checked against.
use super::*;
use std::fs;
use std::process::{Command, Stdio};
use std::time::Duration;

/// The directory's own name, so no other private one passes for it.
pub(super) const BENCH: &str = "checker";
const TOOLS: &str = "tools";
const LATEST: &str = "latest";
/// Long past any check that still reads one.
const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Where a worker builds the check tool, and what from.
pub(super) struct Bench<'a> {
    /// Private directory with the checked-out tree, its Cargo output and
    /// the finished tools, one per main commit.
    pub root: &'a Path,
    /// Bare mirror of trusted main.
    pub mirror: &'a Path,
    /// Rust sysroot.
    pub rust: &'a Path,
}

/// Refuse a directory that is not this worker's own, or that a job's
/// scratch shares.
pub(super) fn check_bench(root: &Path, scratch: &Path) -> Result<(), Failure> {
    let real = fs::canonicalize(root)?;
    // The real name too: a trailing slash follows a link of that name.
    let name = Some(std::ffi::OsStr::new(BENCH));
    if root.file_name() != name
        || real.file_name() != name
        || real.starts_with(scratch)
        || scratch.starts_with(&real)
    {
        return Err(Failure::Usage);
    }
    td_fs::check_private_dir(root)?;
    Ok(())
}

/// The commit ID that is all of the file at `path`, if there is one.
pub(super) fn read_id(path: &Path, format: td_git::Format) -> io::Result<Option<Id>> {
    let mut file = match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let mut text = [0; 64];
    let len = usize::try_from(file.metadata()?.len()).map_err(|_| invalid())?;
    let text = text.get_mut(..len).ok_or_else(invalid)?;
    file.read_exact(text)?;
    let id = std::str::from_utf8(text).ok();
    let id = id.and_then(|s| Id::from_hex(format, s));
    Ok(Some(id.ok_or_else(invalid)?))
}

/// The last tool that was built below `root`, if any was. It never expires.
pub(super) fn latest<'a>(root: &Path, buf: &'a mut [u8; 4096]) -> io::Result<Option<&'a Path>> {
    let mut leaf = [0; 4096];
    let leaf = child_path(root, LATEST, &mut leaf)?;
    let id = match read_id(leaf, td_git::Format::Sha1) {
        Err(e) if e.kind() == io::ErrorKind::InvalidData => read_id(leaf, td_git::Format::Sha256)?,
        id => id?,
    };
    id.map(|id| name(root, &id, buf)).transpose()
}

fn name<'a>(root: &Path, id: &Id, buf: &'a mut [u8; 4096]) -> io::Result<&'a Path> {
    let mut leaf = [0; 80];
    let leaf = format_into(&mut leaf, format_args!("{TOOLS}/{id}")).map_err(|_| invalid())?;
    child_path(root, leaf, buf)
}

impl Bench<'_> {
    /// The tool of main commit `against`, else of the last one that built.
    /// The commit is the one it came from.
    pub(super) fn tool<'a>(
        &self,
        format: td_git::Format,
        against: &str,
        buf: &'a mut [u8; 4096],
    ) -> Result<(&'a Path, Id), Failure> {
        let want = Id::from_hex(format, against).ok_or_else(invalid)?;
        // One build at a time; unlocked before the close, as sibling slots
        // spawn children.
        let lock = directory(self.root)?;
        lock.lock()?;
        let _lock = td_fs::HeldLock::new(lock);
        let mut id = want;
        if !name(self.root, &want, buf)?.try_exists()? && !self.build(format, &want)? {
            // A branch that repairs main's tool must still be checked.
            let _ = writeln!(
                io::stderr().lock(),
                "td-forge: td-builder of main {want} does not build"
            );
            let none = || io::Error::other("no td-builder of main has built");
            id = self.latest(format)?.ok_or_else(none)?;
        }
        let path = name(self.root, &id, buf)?;
        // Handed out now, so another slot's expiry leaves it to this check.
        File::open(path)?.set_modified(std::time::SystemTime::now())?;
        managed::executable(path)?;
        Ok((path, id))
    }

    fn latest(&self, format: td_git::Format) -> io::Result<Option<Id>> {
        read_id(child_path(self.root, LATEST, &mut [0; 4096])?, format)
    }

    /// Replace `leaf` whole, so an interrupted write is never read.
    fn publish(&self, leaf: &Path, write: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
        let mut buf = [0; 4096];
        let part = child_path(self.root, "part", &mut buf)?;
        // One an interrupted build left keeps its mode when overwritten.
        gone(fs::remove_file(part))?;
        write(part)?;
        File::open(part)?.sync_all()?;
        fs::rename(part, leaf)?;
        directory(leaf.parent().ok_or_else(invalid)?)
            .map_err(|_| invalid())?
            .sync_all()
    }

    fn git(&self) -> io::Result<Command> {
        let mut cmd = Command::new("git");
        cmd.current_dir(self.mirror)
            .env_clear()
            .envs(std::env::var_os("PATH").map(|v| ("PATH", v)))
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env(
                "GIT_INDEX_FILE",
                child_path(self.root, "index", &mut [0; 4096])?,
            )
            .args(["--git-dir=.", "-c", "core.hooksPath=/dev/null"])
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        Ok(cmd)
    }

    /// Make `src` hold exactly `commit`, whatever an earlier one left.
    fn checkout(&self, src: &Path, commit: &str) -> io::Result<()> {
        let mut buf = [0; 4096];
        let mut mark = [0; 4096];
        let mark = child_path(self.root, "checkout", &mut mark)?;
        // Files of an interrupted checkout are in no index, and the build
        // takes in every source file it finds: start again from nothing.
        if mark.try_exists()? {
            gone(fs::remove_dir_all(src))?;
            for name in ["index", "index.lock"] {
                gone(fs::remove_file(child_path(self.root, name, &mut buf)?))?;
            }
        }
        File::create(mark)?.sync_all()?;
        directory(self.root).map_err(|_| invalid())?.sync_all()?;
        td_fs::private_dir(src)?;
        // An index of its own leaves the shared mirror untouched, and an
        // unchanged file keeps its time, so Cargo rebuilds only what moved.
        let mut cmd = self.git()?;
        cmd.arg("--work-tree").arg(src);
        if !cmd
            .args(["read-tree", "--reset", "-u", commit])
            .status()?
            .success()
        {
            return Err(io::Error::other("checking out main"));
        }
        fs::remove_file(mark)
    }

    /// Whether `commit`'s td-builder compiled; anything else that fails
    /// is this machine's and no verdict on main.
    fn build(&self, format: td_git::Format, commit: &Id) -> io::Result<bool> {
        let mut buf = [0; 4096];
        td_fs::private_dir(child_path(self.root, TOOLS, &mut buf)?)?;
        let mut src = [0; 4096];
        let src = child_path(self.root, "src", &mut src)?;
        let mut hex = [0; 64];
        let hex = commit_arg(commit, &mut hex)?;
        self.checkout(src, hex)?;
        let mut rustc = [0; 4096];
        let mut cargo = [0; 4096];
        let mut home = [0; 4096];
        let built = Command::new(child_path(self.rust, "bin/cargo", &mut cargo)?)
            .current_dir(src)
            .env_clear()
            .envs(
                ["PATH", "TMPDIR"]
                    .into_iter()
                    .filter_map(|k| Some((k, std::env::var_os(k)?))),
            )
            .env("CARGO_HOME", child_path(self.root, "cargo", &mut home)?)
            .env("RUSTC", child_path(self.rust, "bin/rustc", &mut rustc)?)
            .args(["build", "--release", "--locked", "--offline", "--quiet"])
            .args(["--manifest-path", "builder/Cargo.toml"])
            .args(["--package", "td-builder", "--target-dir"])
            .arg(child_path(self.root, "target", &mut buf)?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()?;
        match built.code() {
            Some(0) => {}
            Some(_) => return Ok(false),
            None => return Err(io::Error::other("the build of td-builder was killed")),
        }
        let built = child_path(self.root, "target/release/td-builder", &mut buf)?;
        let mut dest = [0; 4096];
        self.publish(name(self.root, commit, &mut dest)?, |part| {
            copy_program(built, part)
        })?;
        // A branch can be based on an older main than the last one built.
        let mut newest = *commit;
        if let Some(last) = self.latest(format)? {
            let mut hex = [0; 64];
            let last_hex = commit_arg(&last, &mut hex)?;
            let mut cmd = self.git()?;
            cmd.args(["merge-base", "--is-ancestor"]);
            cmd.arg(commit_arg(commit, &mut [0; 64])?).arg(last_hex);
            match cmd.status()?.code() {
                Some(0) => newest = last,
                Some(1) => {}
                _ => return Err(io::Error::other("comparing main commits")),
            }
        }
        let mut hex = [0; 64];
        let hex = commit_arg(&newest, &mut hex)?;
        self.publish(child_path(self.root, LATEST, &mut dest)?, |part| {
            fs::write(part, hex)
        })?;
        self.expire(hex)?;
        Ok(true)
    }

    fn expire(&self, latest: &str) -> io::Result<()> {
        let mut buf = [0; 4096];
        for entry in fs::read_dir(child_path(self.root, TOOLS, &mut buf)?)? {
            let entry = entry?;
            let age = entry.metadata()?.modified()?.elapsed().unwrap_or_default();
            if age > KEEP && entry.file_name() != latest {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }
}

/// Copies the program `from` to `to`. Another process writes it: one open for
/// writing here is copied into each child that another slot is starting, and
/// until that child runs its own program Linux refuses to run this one
/// (ETXTBSY).
fn copy_program(from: &Path, to: &Path) -> io::Result<()> {
    let copied = Command::new("cp")
        .env_clear()
        .envs(std::env::var_os("PATH").map(|v| ("PATH", v)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .args(["--reflink=auto", "--"])
        .arg(from)
        .arg(to)
        .status()?;
    if !copied.success() {
        return Err(io::Error::other("copying td-builder"));
    }
    Ok(())
}

fn commit_arg<'a>(id: &Id, buf: &'a mut [u8; 64]) -> io::Result<&'a str> {
    format_into(buf, format_args!("{id}")).map_err(|_| invalid())
}

/// Success also where there was nothing to remove.
pub(super) fn gone(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// The line near the end of a check's output, naming the commit its tool is from.
pub(super) fn note<'a>(built: &Id, against: &str, buf: &'a mut [u8; 256]) -> io::Result<&'a [u8]> {
    let mut hex = [0; 64];
    let hex = commit_arg(built, &mut hex)?;
    let text = if hex == against {
        format_into(
            buf,
            format_args!("\ntd-forge: checked with main's td-builder at {built}\n"),
        )
    } else {
        format_into(
            buf,
            format_args!(
                "\ntd-forge: checked with the older td-builder of {built}, since that of main {against} does not build\n"
            ),
        )
    };
    Ok(text.map_err(|_| invalid())?.as_bytes())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_a_private_directory_of_the_right_name_is_a_bench() {
        let temp = td_fs::TempDir::new("check-bench").unwrap();
        let path = temp.path().canonicalize().unwrap();
        let ok = |root: &str| check_bench(&path.join(root), &path.join("scratch")).is_ok();
        for dir in ["checker", "other", "scratch", "scratch/checker"] {
            td_fs::private_dir(&path.join(dir)).unwrap();
        }
        fs::create_dir(path.join("links")).unwrap();
        std::os::unix::fs::symlink(path.join("other"), path.join("links/checker")).unwrap();
        assert!(ok("checker"));
        for bad in [
            "other",
            "scratch/checker",
            "links/checker",
            "links/checker/",
        ] {
            assert!(!ok(bad), "{bad}");
        }
        let file = path.join("id");
        let read = || read_id(&file, td_git::Format::Sha1);
        assert!(matches!(read(), Ok(None)));
        let id = "a".repeat(40);
        for (text, good) in [
            (id.clone(), true),
            (format!("{id}\n"), false),
            ("a".repeat(65), false),
        ] {
            fs::write(&file, text).unwrap();
            assert_eq!(read().is_ok(), good);
        }
    }

    #[test]
    #[ignore = "requires host Git and Cargo"]
    fn a_check_runs_the_tool_of_its_main_or_the_last_that_built() {
        let temp = td_fs::TempDir::new("check-tool").unwrap();
        let path = temp.path();
        let repo = path.join("repo");
        fs::create_dir_all(repo.join("builder/src")).unwrap();
        td_fs::private_dir(&path.join("bench")).unwrap();
        fs::write(
            repo.join("builder/Cargo.toml"),
            "[package]\nname='td-builder'\nversion='0.1.0'\nedition='2021'\n[workspace]\n",
        )
        .unwrap();
        fs::write(
            repo.join("builder/Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"td-builder\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        let commit = |main: &str| {
            fs::write(repo.join("builder/src/main.rs"), main).unwrap();
            git(&["add", "."]);
            git(&["commit", "-q", "-m", "tool"]);
            git(&["rev-parse", "HEAD"])
        };
        let rust = Command::new("rustc")
            .args(["--print", "sysroot"])
            .output()
            .unwrap();
        let rust = String::from_utf8(rust.stdout).unwrap();
        let broken = commit("fn main() {");
        let one = commit("fn main() { print!(\"one\") }");
        let two = commit("fn main() { print!(\"two\") }");
        git(&["clone", "-q", "--bare", ".", "../main.git"]);
        let root = path.join("bench");
        let bench = Bench {
            root: &root,
            mirror: &path.join("main.git"),
            rust: Path::new(rust.trim()),
        };
        let says = |against: &str| {
            let mut buf = [0; 4096];
            let (tool, id) = bench
                .tool(td_git::Format::Sha1, against, &mut buf)
                .map_err(|_| "tool")?;
            let out = Command::new(tool).output().unwrap();
            Ok::<_, &str>((String::from_utf8(out.stdout).unwrap(), id.to_string()))
        };
        assert_eq!(says(&broken), Err("tool"));
        assert_eq!(says(&two), Ok(("two".into(), two.clone())));
        // What an interrupted checkout left neither stops nor enters a build.
        for name in ["checkout", "index.lock", "src/builder/build.rs"] {
            fs::write(root.join(name), "not Rust").unwrap();
        }
        assert_eq!(says(&one), Ok(("one".into(), one.clone())));
        // An older main's tool does not become the fallback.
        assert_eq!(says(&broken), Ok(("two".into(), two.clone())));
        // A fault of this machine is not taken for one of main.
        let objects = path.join("main.git/objects");
        fs::rename(&objects, path.join("gone")).unwrap();
        assert_eq!(says(&broken), Err("tool"));
        fs::rename(path.join("gone"), &objects).unwrap();
        // One in use is young again, however long ago it was built.
        let old = std::time::SystemTime::now() - 2 * KEEP;
        let age = |commit: &str| {
            let file = File::open(root.join("tools").join(commit)).unwrap();
            file.set_modified(old).unwrap();
        };
        age(&one);
        age(&two);
        assert!(says(&one).is_ok());
        bench.expire(&broken).unwrap();
        assert!(root.join("tools").join(&one).exists());
        assert!(!root.join("tools").join(&two).exists());
        let id = Id::from_hex(td_git::Format::Sha1, &two).unwrap();
        let mut buf = [0; 256];
        let same = note(&id, &two, &mut buf).unwrap();
        assert!(!same.windows(5).any(|w| w == b"older"));
        assert!(note(&id, &broken, &mut buf)
            .unwrap()
            .windows(broken.len())
            .any(|w| w == broken.as_bytes()));
    }
}
