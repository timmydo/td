//! The clean check that has the machine to itself, from the worker's look to
//! the note it leaves. The forge is a script that writes down what it is
//! asked, and the guest one that fails, or runs until it is stopped.
use super::ready::{expect_off, managed, wait_for};
use super::*;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

const SILENT: &str = "td-forge: a clean check of main ended without a verdict";

/// A machine whose last clean check that passed is long ago.
struct Machine {
    f: Fixture,
    _guard: TempDir,
    scratch: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let f = Fixture::new("sha1");
        let (guard, mut paths) = ready::inputs(&f);
        for path in [&paths[4], &paths[5]] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let machine = Self {
            scratch: Path::new(&paths[4]).canonicalize().unwrap(),
            _guard: guard,
            f,
        };
        let at = |name: &str| machine.f.scratch.join(name);
        let text = |name: &str| at(name).to_str().unwrap().to_owned();
        mirror::bare(&machine.f, "trusted", "sha1");
        let origin = text("");
        machine
            .f
            .git(&["-C", "trusted", "remote", "add", "origin", &origin]);
        for dir in ["checker", "checker/tools"] {
            td_fs::private_dir(&at(dir)).unwrap();
        }
        for dir in [
            "tools",
            "tools/bin",
            "kit",
            "kit/bin",
            "kit/lib",
            "kit/td",
            "kit/td/store",
        ] {
            fs::create_dir(at(dir)).unwrap();
        }
        fs::write(at("kit/bzImage"), "kernel").unwrap();
        machine.script("tools/bin/rustc", "exit 1");
        machine.script("tools/bin/cargo", "exit 1");
        machine.script(
            "kit/td-vmm",
            &format!(
                "[ \"$1\" = --limits ] && exit 1\n: > {}\n[ -e {} ] || exit 1\nexec /bin/sleep 300",
                text("booted"),
                text("hold")
            ),
        );
        // Work is never offered: the connection ends at once.
        machine.script(
            "forge",
            &format!(
                "IFS= read -r ask\ncase $ask in\n\
                 'td-forge check 9') echo work >> {0} ;;\n\
                 'td-forge check 6') echo full >> {0}; cat > /dev/null ;;\n\
                 'td-forge check 7') head -c 34 > /dev/null; IFS= read -r found\n\
                 echo \"$found\" >> {0}; cat > /dev/null ;;\nesac",
                text("asked")
            ),
        );
        fs::write(at("asked"), "").unwrap();
        fs::write(machine.scratch.join("clean-passed"), "1000\n").unwrap();
        [paths[0], paths[3]] = [text("checker"), text("tools")];
        paths[1] = text("trusted/objects");
        let mut cmd = managed(&machine.f, "enable");
        cmd.args(["1", SUITE]).args(&paths);
        cmd.args(["--kvm", &text("kit"), "--connect", &text("forge")]);
        let enabled = cmd.output().unwrap();
        assert!(enabled.status.success(), "{enabled:?}");
        machine
    }

    /// Written by another process, as one that this one has open for writing
    /// cannot be run.
    fn script(&self, name: &str, text: &str) {
        let write = "printf '#!/bin/sh\\n%s\\n' \"$2\" > \"$1\" && chmod 700 \"$1\"";
        let written = Command::new("/bin/sh")
            .args(["-c", write, "sh"])
            .arg(self.f.scratch.join(name))
            .arg(text)
            .status()
            .unwrap();
        assert!(written.success());
    }

    /// Main moves on, to a commit whose parent has its check tool.
    fn advance(&self) -> String {
        let parent = self.f.git(&["rev-parse", MAIN]);
        self.script(&format!("checker/tools/{parent}"), "exit 1");
        self.f.git(&["commit", "-q", "--allow-empty", "-m", "next"]);
        self.f.git(&["rev-parse", MAIN])
    }

    fn start(&self) -> schedule::Service {
        let said = File::create(self.f.scratch.join("said")).unwrap();
        let mut cmd = ready::simulated_worker(&self.f);
        schedule::Service(cmd.stderr(said).spawn().unwrap())
    }

    fn disable(&self, worker: schedule::Service) {
        assert!(managed(&self.f, "disable").status().unwrap().success());
        expect_off(worker);
    }

    fn count(&self, name: &str, line: &str) -> usize {
        let text = fs::read_to_string(self.f.scratch.join(name)).unwrap();
        text.lines().filter(|l| *l == line).count()
    }

    fn asked(&self, line: &str) -> usize {
        self.count("asked", line)
    }

    /// The marker of a job in another slot.
    fn marker(&self) -> PathBuf {
        self.f.scratch.join(".td-forge-worker/slot-3")
    }

    fn note(&self) -> Option<String> {
        fs::read_to_string(self.scratch.join("clean")).ok()
    }
}

/// Without a main there is nothing to check. It says so once, waits for no
/// job, and asks for work as ever.
#[test]
#[ignore = "requires host Git and a private KVM test root"]
fn one_that_cannot_begin_is_told_once_and_holds_nothing_up() {
    let m = Machine::new();
    m.f.git(&["-C", "trusted", "remote", "set-url", "origin", "/none"]);
    fs::write(m.marker(), "unknown").unwrap();
    let worker = m.start();
    wait_for(|| m.asked("work") >= 4);
    assert_eq!(m.count("said", SILENT), 1);
    let asked = fs::read_to_string(m.f.scratch.join("asked")).unwrap();
    assert!(asked.lines().all(|line| line == "work"), "{asked}");
    assert_eq!(m.note(), None);
    m.disable(worker);
}

#[test]
#[ignore = "requires host Git and a private KVM test root"]
fn one_that_fails_after_it_began_is_told_and_waits_its_day() {
    let m = Machine::new();
    let tip = m.advance();
    let worker = m.start();
    wait_for(|| m.asked("work") >= 3);
    assert!(m.f.scratch.join("booted").exists());
    assert_eq!(m.asked(&format!("{tip} run 0")), 1);
    assert_eq!(m.asked(&format!("{tip} none 0 off")), 1);
    assert_eq!(m.count("said", SILENT), 1);
    let note = m.note().unwrap();
    assert!(
        note.ends_with(&format!(" told\n{tip} none 0 off\n")),
        "{note}"
    );
    m.disable(worker);
}

#[test]
#[ignore = "requires host Git and a private KVM test root"]
fn a_worker_disabled_before_it_began_takes_no_job() {
    let m = Machine::new();
    let tip = m.advance();
    fs::write(m.marker(), "unknown").unwrap();
    let worker = m.start();
    wait_for(|| m.asked(&format!("{tip} run 0")) == 1);
    m.disable(worker);
    assert_eq!((m.asked("work"), m.count("said", SILENT)), (0, 0));
    assert!(m.note().is_none() && !m.f.scratch.join("booted").exists());
}

/// The forge knows again what the last one found, whether the worker is
/// disabled while others end their jobs or there is no main after that.
#[test]
#[ignore = "requires host Git and a private KVM test root"]
fn one_that_never_began_leaves_the_last_finding_on_the_forge() {
    for disabled in [true, false] {
        let m = Machine::new();
        let old = m.advance();
        let before = format!("1000 told\n{old} fail 1 off\ntd-c#1\n");
        fs::write(m.scratch.join("clean"), &before).unwrap();
        fs::write(m.marker(), "unknown").unwrap();
        let worker = m.start();
        wait_for(|| m.asked(&format!("{old} run 0 off")) == 1);
        if disabled {
            m.disable(worker);
            assert_eq!(m.asked("work"), 0);
        } else {
            m.f.git(&["-C", "trusted", "remote", "set-url", "origin", "/none"]);
            m.f.git(&["-C", "trusted", "update-ref", "-d", MAIN]);
            fs::remove_file(m.marker()).unwrap();
            wait_for(|| m.asked("work") >= 1);
            m.disable(worker);
            assert_eq!(m.count("said", SILENT), 1);
        }
        assert_eq!(m.asked(&format!("{old} fail 1 off")), 1, "{disabled}");
        assert_eq!(m.note().unwrap(), before);
        assert!(!m.f.scratch.join("booted").exists());
    }
}

/// Main moves while the others end their jobs. What it checks is the main of
/// its start, and disabling the worker leaves the note as it was.
#[test]
#[ignore = "requires host Git and a private KVM test root"]
fn a_worker_disabled_while_it_runs_takes_no_job_and_forgets_it() {
    let m = Machine::new();
    let old = m.advance();
    let before = format!("1000 told\n{old} fail 1\ntd-c#1\n");
    fs::write(m.scratch.join("clean"), &before).unwrap();
    fs::write(m.f.scratch.join("hold"), "").unwrap();
    fs::write(m.marker(), "unknown").unwrap();
    let worker = m.start();
    wait_for(|| m.asked(&format!("{old} run 0")) == 1);
    let new = m.advance();
    fs::remove_file(m.marker()).unwrap();
    wait_for(|| m.f.scratch.join("booted").exists());
    let note = m.note().unwrap();
    assert!(
        note.ends_with(&format!(" new\n{new} none 0 off\n")),
        "{note}"
    );
    // Main moves on again, and the forge is told what is checked.
    m.advance();
    m.f.git(&["-C", "trusted", "fetch", "-q", "origin", "main:main"]);
    wait_for(|| m.asked(&format!("{new} run 0")) == 1);
    m.disable(worker);
    assert_eq!((m.asked("work"), m.count("said", SILENT)), (0, 0));
    // The page is told again what it knew before.
    assert_eq!(m.asked(&format!("{old} fail 1")), 1);
    assert_eq!(m.note().unwrap(), before);
}

/// The disk is too full by the folder of a landed branch. That goes, before
/// anything a check could use, and the worker asks for work. Where it is not
/// enough, the forge hears of it after the cleanup.
#[test]
#[ignore = "requires host Git and a private KVM test root"]
fn a_full_machine_clears_landed_branches_and_then_asks_for_work() {
    let m = Machine::new();
    let clone = ready::clone_with_landed_work(&m.f);
    let (landed, open) = (clone.join("landed/target"), clone.join("open/target"));
    let id = "a".repeat(40);
    fs::write(m.f.scratch.join("checker/latest"), &id).unwrap();
    m.script(&format!("checker/tools/{id}"), ready::CLEARS);
    let images = m.scratch.join("guest-image");
    td_fs::private_dir(&images).unwrap();
    fs::create_dir(images.join("old")).unwrap();
    let start = |stat: &str| {
        let _ = fs::remove_dir_all(m.f.scratch.join("worker-bin"));
        let said = File::create(m.f.scratch.join("said")).unwrap();
        let mut cmd = ready::simulated_worker(&m.f);
        m.script("worker-bin/stat", stat);
        schedule::Service(cmd.stderr(said).spawn().unwrap())
    };
    let passes = || fs::metadata(clone.join("ran")).map_or(0, |ran| ran.len());

    let folder = landed.display();
    let gib = 1u64 << 30;
    let worker = start(&format!(
        "if [ -e {folder} ]; then echo 31 {gib}; else echo 32 {gib}; fi"
    ));
    wait_for(|| m.asked("work") > 0);
    assert!(!landed.exists() && open.exists() && images.join("old").exists());
    assert_eq!((passes(), m.asked("full")), (1, 0));
    let said = fs::read_to_string(m.f.scratch.join("said")).unwrap();
    assert!(!said.contains("no room"), "{said}");
    m.disable(worker);

    fs::write(m.f.scratch.join("asked"), "").unwrap();
    fs::create_dir(&landed).unwrap();
    assert!(managed(&m.f, "enable").status().unwrap().success());
    let worker = start(&format!("echo 9 {gib}"));
    wait_for(|| m.asked("full") > 0);
    assert!(!landed.exists() && open.exists() && !images.join("old").exists());
    assert_eq!((passes(), m.asked("work")), (2, 0));
    m.disable(worker);
}
