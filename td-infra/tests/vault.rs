//! The vault's rules, run by the real td-infra against this same test
//! executable as a stand-in for td-db-server.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const STORE: &str = "0123456789abcdef0123456789abcdef";
const LEFT: Duration = Duration::from_secs(60);

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn private_file(path: &Path, text: &str) {
    let mut options = fs::OpenOptions::new();
    let mut file = options
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

/// The store is one number, its commit, which stands for all its rows.
fn database(state: &Path, args: &[String]) -> ExitCode {
    let flag = |name: &str| {
        let at = args.iter().position(|a| a == name).unwrap();
        Path::new(&args[at + 1])
    };
    let mut calls = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(state.join("calls"))
        .unwrap();
    writeln!(calls, "{}", args[0]).unwrap();
    match args[0].as_str() {
        "export" => {
            let commit = fs::read_to_string(state.join("commit")).unwrap();
            private_file(flag("--out"), &commit);
            println!("export of commit {commit}");
        }
        "verify-export" => {
            let commit: u64 = fs::read_to_string(flag("--in")).unwrap().parse().unwrap();
            println!("export of store {STORE} at commit {commit} version 1: 1 frames, sha256 {commit:064x}");
        }
        "copy-objects" => {
            let out = flag("--out");
            private_dir(out);
            if state.join("hang").exists() {
                private_file(&state.join("hanging"), "");
                let start = Instant::now();
                while state.join("hang").exists() && start.elapsed() < LEFT {
                    std::thread::sleep(Duration::from_millis(5));
                }
                return ExitCode::FAILURE;
            }
            for entry in fs::read_dir(flag("--dir")).unwrap() {
                let entry = entry.unwrap();
                fs::copy(entry.path(), out.join(entry.file_name())).unwrap();
            }
            println!("objects copied");
        }
        "verify-objects" => {
            let count = fs::read_dir(flag("--dir")).unwrap().count();
            println!("{count} external objects verified");
        }
        other => {
            eprintln!("unexpected {other}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

struct Vault {
    dir: td_fs::TempDir,
}

impl Vault {
    fn new() -> Self {
        let dir = td_fs::TempDir::new("td-infra-vault").unwrap();
        for name in ["state", "run", "vault"] {
            private_dir(&dir.join(name));
        }
        let objects = dir.join(format!("objects-{STORE}"));
        private_dir(&objects);
        private_file(&objects.join("a".repeat(64)), "object");
        symlink(
            std::env::current_exe().unwrap(),
            dir.join("state/td-db-server"),
        )
        .unwrap();
        let vault = Self { dir };
        vault.commit(1);
        vault
    }

    fn state(&self, name: &str) -> PathBuf {
        self.dir.join("state").join(name)
    }

    fn commit(&self, n: u64) {
        fs::write(self.state("commit"), n.to_string()).unwrap();
    }

    fn command(&self, extra: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-infra"));
        cmd.args(["backup", "--apply"])
            .arg(self.state("td-db-server"))
            .arg(self.dir.join("run"))
            .arg(self.dir.join(format!("objects-{STORE}")))
            .arg(self.dir.join("vault"))
            .args(extra);
        cmd
    }

    fn run(&self, extra: &[&str]) -> Output {
        self.command(extra).output().unwrap()
    }

    /// The receipt's status and copy name.
    fn done(&self, extra: &[&str]) -> (String, String) {
        let out = self.run(extra);
        assert!(out.status.success(), "{extra:?} {out:?}");
        let receipt = std::str::from_utf8(&out.stdout).unwrap();
        let receipt = td_json::parse(receipt.trim()).unwrap();
        let word = |name: &str| receipt[name].as_str().unwrap().to_owned();
        (word("status"), word("copy"))
    }

    fn refused(&self, extra: &[&str], why: &str) {
        let out = self.run(extra);
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(text.contains(why), "{text}");
    }

    /// Every name in the vault, oldest copy first.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.dir.join("vault"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn calls(&self) -> usize {
        fs::read_to_string(self.state("calls"))
            .unwrap()
            .lines()
            .count()
    }
}

fn an_interrupted_copy_does_not_block_the_next() {
    let vault = Vault::new();
    let (_, first) = vault.done(&[]);
    private_file(&vault.state("hang"), "");
    let mut child = vault
        .command(&[])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !vault.state("hanging").exists() {
        assert!(start.elapsed() < LEFT && child.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(5));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(vault.names(), [".td-infra-export", &first]);
    // The killed run's helper still writes there, so nobody may clear it.
    vault.refused(&[], "vault busy");
    assert_eq!(vault.names(), [".td-infra-export", &first]);
    fs::remove_file(vault.state("hang")).unwrap();
    // The helper leaves by itself, and takes its hold on the vault along.
    let start = Instant::now();
    let second = loop {
        let out = vault.run(&[]);
        if out.status.success() {
            break vault.names().pop().unwrap();
        }
        assert!(start.elapsed() < LEFT, "{out:?}");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(vault.names(), [first, second]);
}

fn an_interrupted_deletion_is_finished() {
    let vault = Vault::new();
    let (_, first) = vault.done(&[]);
    let retired = vault.dir.join("vault/.td-infra-retired");
    private_dir(&retired);
    private_file(&retired.join("metadata.export"), "1");
    let (_, second) = vault.done(&[]);
    assert_eq!(vault.names(), [first, second]);
}

fn only_a_directory_is_taken_for_a_leftover() {
    let vault = Vault::new();
    let path = vault.dir.join("vault/.td-infra-export");
    private_file(&path, "not ours");
    vault.refused(&[], "");
    assert_eq!(fs::read_to_string(path).unwrap(), "not ours");
}

fn a_leftover_stays_while_the_newest_copy_is_damaged() {
    let vault = Vault::new();
    let (_, first) = vault.done(&[]);
    let retired = vault.dir.join("vault/.td-infra-retired");
    private_dir(&retired);
    fs::write(
        vault.dir.join("vault").join(&first).join("metadata.export"),
        "7",
    )
    .unwrap();
    vault.refused(&[], "invalid backup");
    assert_eq!(vault.names(), [".td-infra-retired", &first]);
}

fn a_run_that_is_not_due_reads_no_copy() {
    let vault = Vault::new();
    let (_, first) = vault.done(&[]);
    let calls = vault.calls();
    assert_eq!(
        vault.done(&["--every", "86400"]),
        ("current".to_owned(), first)
    );
    assert_eq!(vault.calls(), calls, "the newest copy was read again");
}

fn a_copy_dated_ahead_of_the_clock_stops_the_run_and_deletes_nothing() {
    let vault = Vault::new();
    let (_, first) = vault.done(&[]);
    let day = Duration::from_secs(86400);
    let ahead = SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + day;
    let digest = first.rsplit('-').next().unwrap();
    let later = format!("td-forge-{STORE}-{}-{digest}", ahead.as_millis());
    let dir = vault.dir.join("vault");
    fs::rename(dir.join(&first), dir.join(&later)).unwrap();
    for extra in [&[][..], &["--every", "60"]] {
        vault.refused(extra, "dated later than this clock");
    }
    assert_eq!(vault.names(), [later]);
}

fn copies_go_only_when_asked_and_only_above_the_counts() {
    let vault = Vault::new();
    let day = 86_400_000;
    let dir = vault.dir.join("vault");
    let today = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let today = u64::try_from(today.as_millis()).unwrap() / day;
    // One copy on each of twenty days, the last of them yesterday.
    for n in 1..=20 {
        vault.commit(n);
        let (_, copy) = vault.done(&[]);
        let digest = copy.rsplit('-').next().unwrap();
        let ms = (today - 21 + n) * day;
        let dated = format!("td-forge-{STORE}-{ms}-{digest}");
        fs::rename(dir.join(copy), dir.join(dated)).unwrap();
    }
    assert_eq!(vault.names().len(), 20);
    vault.commit(21);
    let before = vault.names();
    vault.done(&["--prune", "--daily", "9", "--weekly", "12"]);
    let after = vault.names();
    assert_eq!((after.len(), &after[..20]), (21, &before[..]));
    vault.commit(22);
    vault.done(&["--prune"]);
    let left = vault.names();
    assert_eq!(left.len(), 15);
    // Both of today's copies and the five days before are the seven daily.
    assert_eq!(left[8..14], after[15..]);
    // A copy with a file nobody expects is not deleted.
    let notes = dir.join(&left[0]).join("notes");
    fs::write(&notes, "keep").unwrap();
    vault.commit(23);
    vault.refused(
        &["--prune", "--daily", "2", "--weekly", "0"],
        "retention incomplete",
    );
    assert!(notes.exists());
}

fn main() -> ExitCode {
    let mut args = std::env::args();
    let program = args.next().unwrap();
    let args: Vec<_> = args.collect();
    // td-infra clears the environment, so the link's place says whose it is.
    if program.ends_with("/state/td-db-server") {
        return database(Path::new(&program).parent().unwrap(), &args);
    }
    let cases: &[(&str, fn())] = &[
        (
            "an_interrupted_copy_does_not_block_the_next",
            an_interrupted_copy_does_not_block_the_next,
        ),
        (
            "an_interrupted_deletion_is_finished",
            an_interrupted_deletion_is_finished,
        ),
        (
            "only_a_directory_is_taken_for_a_leftover",
            only_a_directory_is_taken_for_a_leftover,
        ),
        (
            "a_leftover_stays_while_the_newest_copy_is_damaged",
            a_leftover_stays_while_the_newest_copy_is_damaged,
        ),
        (
            "a_run_that_is_not_due_reads_no_copy",
            a_run_that_is_not_due_reads_no_copy,
        ),
        (
            "a_copy_dated_ahead_of_the_clock_stops_the_run_and_deletes_nothing",
            a_copy_dated_ahead_of_the_clock_stops_the_run_and_deletes_nothing,
        ),
        (
            "copies_go_only_when_asked_and_only_above_the_counts",
            copies_go_only_when_asked_and_only_above_the_counts,
        ),
    ];
    let mut failed = false;
    for (name, case) in cases {
        let ok = std::panic::catch_unwind(case).is_ok();
        println!("{name} ... {}", if ok { "ok" } else { "FAILED" });
        failed |= !ok;
    }
    ExitCode::from(u8::from(failed))
}
