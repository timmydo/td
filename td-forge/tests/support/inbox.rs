use super::*;

const TOPIC: &str = "refs/heads/work/topic";
const MAIN: &str = "refs/heads/main";

struct Fixture {
    db: Database,
    scratch: TempDir,
}

impl Fixture {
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

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(SERVER);
        cmd.env("TD_FORGE_RUN", self.db.run())
            .current_dir(self.scratch.path())
            .args(args);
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
