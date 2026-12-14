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
