use super::*;
use std::collections::BTreeMap;
use std::path::PathBuf;

const TOPIC: &str = "refs/heads/work/topic";
const MAIN: &str = "refs/heads/main";

#[test]
fn check_syntax_precedes_database_access() {
    let pin = format!("1:{}", "b".repeat(40));
    let context = "c".repeat(64);
    for args in [
        &[
            "start-check",
            "repo",
            TOPIC,
            &pin,
            &context,
            "18446744073709551615",
        ][..],
        &[
            "finish-check",
            "repo",
            TOPIC,
            &pin,
            &context,
            "01",
            "fail",
            &context,
        ],
        &[
            "finish-check",
            "repo",
            TOPIC,
            &pin,
            &context,
            "1",
            "pass",
            "-",
        ],
        &["check-status", "repo", TOPIC, &pin, &context, "extra"],
        &["check-log", "repo", TOPIC, &pin, &context, "extra"],
        &["triage", "repo", "bad"],
        &[
            "mark-review",
            "repo",
            TOPIC,
            &pin,
            "18446744073709551615",
            "changes",
        ],
        &["mark-review", "repo", TOPIC, &pin, "01", "changes"],
        &["mark-review", "repo", TOPIC, &pin, "0", "approve"],
        &["mark-review", "repo", TOPIC, &pin, "0", "changes", "extra"],
        &["review-log", "repo", TOPIC, "bad"],
        &["review-log", "repo", TOPIC, &pin, "extra"],
    ] {
        let r = Command::new(SERVER)
            .env_remove("TD_FORGE_RUN")
            .args(args)
            .output()
            .unwrap();
        assert!(!r.status.success());
        assert!(r.stderr.starts_with(b"usage:"));
    }
}

struct Fixture {
    db: Database,
    scratch: TempDir,
}

/// Every file under `dir`, by name, with its bytes.
fn files(dir: &Path, all: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let kind = path.symlink_metadata().unwrap().file_type();
        if kind.is_dir() {
            files(&path, all);
        } else if kind.is_file() {
            let bytes = fs::read(&path).unwrap();
            all.insert(path, bytes);
        }
    }
}

impl Fixture {
    /// The store and the repository, as their files hold them.
    fn held(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut all = BTreeMap::new();
        files(self.db.store(), &mut all);
        files(&self.scratch.join("repo"), &mut all);
        assert!(all.values().any(|bytes| !bytes.is_empty()));
        all
    }

    fn race(&self, args: &[&str]) {
        use std::process::Stdio;
        let spawn = || {
            self.command(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let contenders = [spawn(), spawn()];
        let replies = contenders.map(|p| p.wait_with_output().unwrap());
        assert_eq!(replies.iter().filter(|r| r.status.success()).count(), 1);
        assert!(replies
            .iter()
            .any(|r| String::from_utf8_lossy(&r.stderr).contains("Stale")));
    }

    fn new(format: &str) -> Self {
        let fixture = Self {
            db: Database::start(),
            scratch: TempDir::new("forge-inbox").unwrap(),
        };
        fixture.run(&["init", "repo", format]);
        fixture.git(&["init", &format!("--object-format={format}"), "-b", "main"]);
        fixture.git(&["commit", "--allow-empty", "-m", "base"]);
        fixture.git(&["bundle", "create", "base.bundle", MAIN]);
        fixture.run(&["update-refs", "repo", MAIN, "-", "base.bundle"]);
        fixture
    }

    fn git(&self, args: &[&str]) -> String {
        git(self.scratch.path(), args).trim_end().to_owned()
    }

    /// td-admin's file, on a machine that a test has restarted by it.
    fn restart(&self) -> Option<(&str, std::path::PathBuf)> {
        let restart = self.scratch.path().join("td-restart");
        restart
            .is_dir()
            .then(|| ("TD_FORGE_RESTART", restart.join("state")))
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(SERVER);
        cmd.env("TD_FORGE_RUN", self.db.run())
            .current_dir(self.scratch.path())
            .args(args);
        cmd.envs(self.restart());
        cmd
    }

    fn run(&self, args: &[&str]) -> String {
        let r = self.command(args).output().unwrap();
        assert!(
            r.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&r.stderr)
        );
        String::from_utf8(r.stdout).unwrap()
    }

    fn reject(&self, args: &[&str]) {
        let r = self.command(args).output().unwrap();
        assert!(!r.status.success() && r.stdout.is_empty(), "{args:?}");
    }

    /// A landing retires the branch it fully lands. Start it again from
    /// main, as an agent's next push does.
    fn reopen(&self) {
        let refs = self.run(&["show-ref", "repo"]);
        assert!(!refs.contains(&format!(" {TOPIC}\n")));
        let main = refs
            .lines()
            .find_map(|l| l.strip_suffix(&format!(" {MAIN}")))
            .unwrap();
        self.run(&["fork-ref", "repo", MAIN, main, TOPIC]);
    }

    fn push(&self) -> String {
        let root = self.scratch.path();
        let url = format!("file://{}/repo", root.display());
        git_run(
            root,
            &["push", RECEIVE, &url, &format!("HEAD:{TOPIC}")],
            self.db.run(),
        );
        self.git(&["rev-parse", "HEAD"])
    }

    fn submit(&self, message: &str) -> String {
        self.git(&["commit", "--allow-empty", "-m", message]);
        self.push()
    }
}

#[test]
#[ignore = "requires host Git"]
fn submissions_follow_received_tips_only() {
    for format in ["sha1", "sha256"] {
        let f = Fixture::new(format);
        let base = f.git(&["rev-parse", "HEAD"]);
        let inbox = || f.run(&["inbox", "repo"]);
        let log = || f.run(&["submission-log", "repo", TOPIC]);
        f.run(&["fork-ref", "repo", MAIN, &base, TOPIC]);
        f.push();
        assert_eq!(inbox(), "");
        assert_eq!(log(), "");
        let one = f.submit("first");
        assert_eq!(inbox(), format!("3 {TOPIC} {one}\n"));
        f.push();
        let two = f.submit("second");
        let history = format!("3 {base} {one}\n4 {one} {two}\n");
        assert_eq!(log(), history);
        assert_eq!(inbox(), format!("4 {TOPIC} {two}\n"));
        f.reject(&["update-refs", "repo", TOPIC, &one, "-"]);
        assert_eq!(inbox(), format!("4 {TOPIC} {two}\n"));
        f.run(&["update-refs", "repo", TOPIC, &two, "-"]);
        assert_eq!(inbox(), "");
        assert_eq!(log(), history);
        f.push();
        assert_eq!(inbox(), format!("6 {TOPIC} {two}\n"));
        f.git(&["branch", "work/topic", &one]);
        f.git(&["bundle", "create", "one.bundle", TOPIC]);
        f.run(&["update-refs", "repo", TOPIC, &two, "one.bundle"]);
        assert_eq!(inbox(), "");
        assert_eq!(log(), format!("{history}6 - {two}\n"));
        f.reject(&["submission-log", "repo", MAIN]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn inspect_superseded_submissions() {
    for format in ["sha1", "sha256"] {
        let f = Fixture::new(format);
        let root = f.scratch.path();
        let base = f.git(&["rev-parse", "HEAD"]);
        let path = root.join("file");
        let submit = |body: &str| {
            fs::write(&path, body).unwrap();
            f.git(&["add", "file"]);
            f.submit(body)
        };
        let first = submit("one");
        let second = submit("two");
        let pinned = format!("3:{second}");
        let blob = f.git(&["rev-parse", "HEAD:file"]);
        let series = f.run(&["series", "repo", TOPIC, &second, &base]);
        let third = submit("three");
        let later = f.git(&["rev-parse", "HEAD:file"]);
        let read = |pin: &str| f.run(&["cat-path", "repo", TOPIC, pin, "file"]);
        assert_eq!(read(&format!("2:{first}")), "one");
        assert_eq!(read(&pinned), "two");
        assert_eq!(read(&third), "three");
        f.reject(&["cat-path", "repo", TOPIC, &second, "file"]);
        f.reject(&["cat-blobs", "repo", TOPIC, &pinned, &later]);
        assert_eq!(
            f.run(&["cat-blobs", "repo", TOPIC, &pinned, &blob]),
            format!("{blob} blob 3\ntwo\n")
        );
        for command in ["review-base", "review-overlap"] {
            f.reject(&[command, "repo", TOPIC, &format!("4:{third}"), MAIN, &base]);
        }
        f.reject(&["fsck", "repo", TOPIC, &format!("4:{third}")]);
        f.reject(&[
            "fork-ref",
            "repo",
            TOPIC,
            &format!("4:{third}"),
            "refs/heads/fork",
        ]);
        f.reject(&["series", "repo", MAIN, &format!("1:{base}"), &base]);
        f.reject(&["series", "repo", "refs/heads/other", &pinned, &base]);
        for rev in ["0", "03", "+3", "", "18446744073709551616", "2", "5"] {
            f.reject(&[
                "cat-path",
                "repo",
                TOPIC,
                &format!("{rev}:{second}"),
                "file",
            ]);
        }
        let fork = "refs/heads/fork";
        f.run(&["fork-ref", "repo", TOPIC, &third, fork]);
        f.run(&["update-refs", "repo", TOPIC, &third, "-"]);
        let wrong = f
            .command(&["cat-path", "repo", TOPIC, &format!("3:{first}"), "file"])
            .output()
            .unwrap();
        assert!(!wrong.status.success());
        assert!(String::from_utf8_lossy(&wrong.stderr).contains("submission not found"));
        assert_eq!(read(&pinned), "two");
        assert_eq!(f.run(&["series", "repo", TOPIC, &pinned, &base]), series);
        let diff = f
            .command(&["diff-series", "repo", TOPIC, &pinned, &base])
            .output()
            .unwrap();
        assert!(diff.status.success());
        assert_eq!(diff.stdout, git_diff_series(root, &base, &second));
        f.run(&["fork-ref", "repo", fork, &third, TOPIC]);
        f.reject(&["cat-path", "repo", TOPIC, &format!("7:{third}"), "file"]);
        let fourth = submit("four");
        submit("five");
        let pin = format!("8:{fourth}");
        assert_eq!(read(&pin), "four");
        assert_eq!(
            f.run(&["series", "repo", TOPIC, &pin, &second]).as_bytes(),
            git_series(root, &second, &fourth)
        );
    }
}

#[test]
#[ignore = "requires host Git"]
fn reuse_checks_only_within_their_submission_and_context() {
    for format in ["sha1", "sha256"] {
        let mut f = Fixture::new(format);
        let base = f.git(&["rev-parse", "HEAD"]);
        let tip = f.submit("one");
        let pin = format!("2:{tip}");
        let context = &"ab".repeat(32);
        let other = &"cd".repeat(32);
        let proof = &"34".repeat(32);
        let start = ["start-check", "repo", TOPIC, &pin, context, "0"];
        let finish = [
            "finish-check",
            "repo",
            TOPIC,
            &pin,
            context,
            "1",
            "pass",
            proof,
        ];
        let log = ["check-log", "repo", TOPIC, &pin, context];
        let status = ["check-status", "repo", TOPIC, &pin, context];
        assert_eq!(f.run(&status), "unchecked\n");
        assert_eq!(f.run(&log), "");
        f.reject(&finish);
        f.reject(&["start-check", "repo", TOPIC, &pin, context, "1"]);
        assert_eq!(f.run(&start), "1\n");
        f.reject(&start);
        assert_eq!(f.run(&status), "1 running -\n");
        for bad in ["", "0", "01", "+2", "18446744073709551616"] {
            f.reject(&[
                "finish-check",
                "repo",
                TOPIC,
                &pin,
                context,
                bad,
                "pass",
                proof,
            ]);
        }
        f.reject(&[
            "finish-check",
            "repo",
            TOPIC,
            &pin,
            context,
            "1",
            "pass",
            &"0".repeat(64),
        ]);
        f.reject(&[
            "finish-check",
            "repo",
            TOPIC,
            &pin,
            context,
            "1",
            "PASS",
            proof,
        ]);
        f.run(&finish);
        f.reject(&finish);
        f.db.restart();
        let first = format!("1 pass {proof}\n");
        assert_eq!(f.run(&status), first);
        assert_eq!(
            f.run(&["check-status", "repo", TOPIC, &pin, other]),
            "unchecked\n"
        );
        f.git(&["checkout", "-b", "target", &base]);
        f.git(&["commit", "--allow-empty", "-m", "target moved"]);
        f.git(&["branch", "-f", "main"]);
        f.git(&["bundle", "create", "target.bundle", MAIN]);
        f.run(&["update-refs", "repo", MAIN, &base, "target.bundle"]);
        assert_eq!(f.run(&status), first);
        f.reject(&start);
        let retry = |prev: &str| f.run(&["start-check", "repo", TOPIC, &pin, context, prev]);
        assert_eq!(retry("1"), "2\n");
        assert_eq!(f.run(&status), "2 running -\n");
        assert_eq!(retry("2"), "3\n");
        f.reject(&[
            "finish-check",
            "repo",
            TOPIC,
            &pin,
            context,
            "2",
            "pass",
            proof,
        ]);
        f.run(&[
            "finish-check",
            "repo",
            TOPIC,
            &pin,
            context,
            "3",
            "fail",
            other,
        ]);
        assert_eq!(f.run(&status), format!("3 fail {other}\n"));
        let history = format!("{first}2 superseded -\n3 fail {other}\n");
        assert_eq!(f.run(&log), history);
        f.run(&["update-refs", "repo", TOPIC, &tip, "-"]);
        f.git(&["checkout", "--detach", &tip]);
        f.push();
        f.reject(&status);
        f.reject(&["start-check", "repo", TOPIC, &pin, context, "3"]);
        assert_eq!(f.run(&log), history);
        assert_eq!(
            f.run(&["check-status", "repo", TOPIC, &format!("5:{tip}"), context]),
            "unchecked\n"
        );
    }
}

#[test]
#[ignore = "requires host Git"]
fn check_attempts_are_serialized_and_pinned() {
    let f = Fixture::new("sha1");
    let tip = f.submit("first");
    let pin = format!("2:{tip}");
    let context = &"aa".repeat(32);
    let proof = &"ff".repeat(32);
    let start = ["start-check", "repo", TOPIC, &pin, context, "0"];
    let finish = [
        "finish-check",
        "repo",
        TOPIC,
        &pin,
        context,
        "1",
        "pass",
        proof,
    ];
    for bad in ["", "deadbeef", &"AA".repeat(32), &"0".repeat(64)] {
        f.reject(&["start-check", "repo", TOPIC, &pin, bad, "0"]);
    }
    f.race(&start);
    f.race(&finish);
    f.reject(&[
        "check-log",
        "repo",
        TOPIC,
        &format!("2:{}", "a".repeat(40)),
        context,
    ]);
    f.reject(&["check-log", "repo", "refs/heads/another", &pin, context]);
    f.reject(&[
        "start-check",
        "repo",
        TOPIC,
        &format!("2:{}", "a".repeat(40)),
        context,
        "1",
    ]);
    let failed = f
        .command(&["start-check", "repo", TOPIC, &pin, context, "1"])
        .stdout(
            fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        )
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("check-log"));
    assert_eq!(
        f.run(&["check-status", "repo", TOPIC, &pin, context]),
        "2 running -\n"
    );
    for previous in 2..65 {
        f.run(&[
            "start-check",
            "repo",
            TOPIC,
            &pin,
            context,
            &previous.to_string(),
        ]);
    }
    let next = f.submit("next");
    let mut history = format!("1 pass {proof}\n");
    for n in 2..65 {
        history.push_str(&format!("{n} superseded -\n"));
    }
    history.push_str("65 canceled -\n");
    assert_eq!(f.run(&["check-log", "repo", TOPIC, &pin, context]), history);
    f.reject(&[
        "finish-check",
        "repo",
        TOPIC,
        &pin,
        context,
        "2",
        "pass",
        proof,
    ]);
    f.reject(&[
        "finish-check",
        "repo",
        TOPIC,
        &pin,
        context,
        "65",
        "pass",
        proof,
    ]);
    f.reject(&["check-status", "repo", TOPIC, &pin, context]);
    assert_eq!(
        f.run(&["check-status", "repo", TOPIC, &format!("3:{next}"), context]),
        "unchecked\n"
    );
}

#[test]
#[ignore = "requires host Git"]
fn triage_one_received_revision_at_a_time() {
    let mut f = Fixture::new("sha1");
    let tip = f.submit("one");
    let pin = format!("2:{tip}");
    let context = &"12".repeat(32);
    let other = &"23".repeat(32);
    let view = ["triage", "repo", context];
    let history = ["review-log", "repo", TOPIC, &pin];
    let prefix = format!("2 {TOPIC} {tip}");
    assert_eq!(f.run(&view), format!("{prefix} 0 pending unchecked\n"));
    assert_eq!(f.run(&history), "");
    let mark = ["mark-review", "repo", TOPIC, &pin, "0", "deferred"];
    f.reject(&["mark-review", "repo", TOPIC, &pin, "0", "approved"]);
    f.reject(&["mark-review", "repo", TOPIC, &pin, "0", "pending"]);
    f.race(&mark);
    f.reject(&mark);
    check_full(&f.db, f.scratch.path(), &view);
    check_full(&f.db, f.scratch.path(), &history);
    f.run(&["start-check", "repo", TOPIC, &pin, context, "0"]);
    assert_eq!(f.run(&view), format!("{prefix} 1 deferred running\n"));
    f.run(&[
        "finish-check",
        "repo",
        TOPIC,
        &pin,
        context,
        "1",
        "pass",
        other,
    ]);
    f.db.restart();
    assert_eq!(f.run(&view), format!("{prefix} 1 deferred pass\n"));
    assert_eq!(
        f.run(&["triage", "repo", other]),
        format!("{prefix} 1 deferred unchecked\n")
    );
    for (previous, state) in [("1", "changes"), ("2", "rejected"), ("3", "pending")] {
        f.run(&["mark-review", "repo", TOPIC, &pin, previous, state]);
    }
    f.reject(&mark);
    f.run(&["start-check", "repo", TOPIC, &pin, context, "1"]);
    assert_eq!(f.run(&view), format!("{prefix} 4 pending running\n"));
    f.run(&[
        "finish-check",
        "repo",
        TOPIC,
        &pin,
        context,
        "2",
        "fail",
        other,
    ]);
    assert_eq!(f.run(&view), format!("{prefix} 4 pending fail\n"));
    f.run(&["mark-review", "repo", TOPIC, &pin, "4", "changes"]);
    let next = f.submit("two");
    assert_eq!(
        f.run(&view),
        format!("3 {TOPIC} {next} 0 pending unchecked\n")
    );
    f.reject(&["mark-review", "repo", TOPIC, &pin, "5", "deferred"]);
    assert_eq!(
        f.run(&history),
        "1 deferred\n2 changes\n3 rejected\n4 pending\n5 changes\n"
    );
    f.reject(&["review-log", "repo", TOPIC, &format!("2:{next}")]);
    let current = format!("3:{next}");
    f.run(&["mark-review", "repo", TOPIC, &current, "0", "rejected"]);
    f.git(&["branch", "work/topic", &tip]);
    f.git(&["bundle", "create", "older.bundle", TOPIC]);
    f.run(&["update-refs", "repo", TOPIC, &next, "older.bundle"]);
    assert_eq!(f.run(&view), "");
    assert_eq!(
        f.run(&["review-log", "repo", TOPIC, &current]),
        "1 rejected\n"
    );
    f.push();
    assert_eq!(
        f.run(&view),
        format!("5 {TOPIC} {next} 0 pending unchecked\n")
    );
}

#[test]
#[ignore = "requires host Git"]
fn independently_page_review_decisions_for_same_tip() {
    let f = Fixture::new("sha256");
    let tip = f.submit("one");
    let pin = format!("2:{tip}");
    let root = f.scratch.path();
    let url = format!("file://{}/repo", root.display());
    git_run(
        root,
        &[
            "push",
            r#"--receive-pack="$TD_FORGE_TEST" receive-pack refs/heads/work/fork"#,
            &url,
            "HEAD:refs/heads/work/fork",
        ],
        f.db.run(),
    );
    let fork = "refs/heads/work/fork";
    let context = &"57".repeat(32);
    let mut expected = String::new();
    for i in 0..65 {
        let state = if i % 2 == 0 { "changes" } else { "pending" };
        f.run(&["mark-review", "repo", TOPIC, &pin, &i.to_string(), state]);
        expected.push_str(&format!("{} {state}\n", i + 1));
    }
    f.run(&["start-check", "repo", TOPIC, &pin, context, "0"]);
    f.reject(&["mark-review", "repo", fork, &pin, "0", "changes"]);
    f.reject(&[
        "mark-review",
        "repo",
        TOPIC,
        &format!("2:{}", "a".repeat(64)),
        "65",
        "deferred",
    ]);
    assert_eq!(
        f.run(&["triage", "repo", context]),
        format!("3 {fork} {tip} 0 pending unchecked\n2 {TOPIC} {tip} 65 changes running\n")
    );
    f.run(&["update-refs", "repo", TOPIC, &tip, "-"]);
    assert_eq!(f.run(&["review-log", "repo", TOPIC, &pin]), expected);
    assert_eq!(
        f.run(&["review-log", "repo", fork, &format!("3:{tip}")]),
        ""
    );
}

#[path = "landing.rs"]
mod landing;

#[path = "integrate.rs"]
mod integrate;
