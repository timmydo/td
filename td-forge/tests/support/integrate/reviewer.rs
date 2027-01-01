//! The program that serves the reviews, with a script for a CLI and
//! another for `ssh`. No model is asked.
use super::wanted::{stands, AUTO};
use super::*;
use std::io::{BufRead, Read};
use std::os::unix::fs::PermissionsExt;
use std::process::Child;

fn builder() -> std::path::PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    root.join("target/release/td-builder")
        .canonicalize()
        .unwrap()
}

fn script(path: &Path, text: &str) {
    machines::executable(path, &format!("#!/bin/sh\n{text}"));
}

/// An account that reviews for `f`, its CLI running `cli`.
struct Account {
    home: TempDir,
}

impl Account {
    fn new(f: &Fixture, cli: &str) -> Self {
        // Not below /tmp, which the sandbox replaces, nor beside the builder,
        // which a check guest keeps in memory: the sandbox needs a disk.
        let home =
            TempDir::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")), "reviewer-test").unwrap();
        for dir in ["bin", ".ssh", ".agy", "other", "reviewer"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(home.join(dir))
                .unwrap();
        }
        for file in [".ssh/key", ".agy/login", "other/secret"] {
            fs::write(home.join(file), format!("{file}\n")).unwrap();
            fs::set_permissions(home.join(file), fs::Permissions::from_mode(0o600)).unwrap();
        }
        // Runs what the forge's forced command would, once `hook` ran.
        script(
            &home.join("bin/ssh"),
            &format!(
                "for last; do :; done\n\
                 if [ -e {home}/hook ]; then case $last in review-bundle*)\n\
                 mv {home}/hook {home}/ran; . {home}/ran;; esac; fi\n\
                 export TD_FORGE_RUN={run} SSH_ORIGINAL_COMMAND=\"$last\"\n\
                 exec {SERVER} ssh-reviewer {repo} td.git critic\n",
                home = home.path().display(),
                run = f.db.run().display(),
                repo = f.scratch.join("repo").display(),
            ),
        );
        script(&home.join("bin/agy"), cli);
        let account = Self { home };
        account.configure("", "");
        account
    }

    /// Write the configuration, with one part of it replaced.
    fn configure(&self, from: &str, to: &str) {
        let home = self.home.path().display();
        let good = format!(
            "forge git@forge.test\nproject td.git\nkey {home}/.ssh/key\nbuilder {}\n\
             command agy --model {{model}} --effort {{effort}} -p {{prompt}}\n\
             state .agy\nmodel neon-1\neffort high\ntimeout 60\n",
            builder().display()
        );
        assert!(good.contains(from), "{from}");
        fs::write(
            self.home.join("reviewer/reviewer.conf"),
            good.replacen(from, to, 1),
        )
        .unwrap();
    }

    /// Whether it worked, and what it said of it.
    fn run(&self, args: &[&str]) -> (bool, String) {
        let (op, rest) = args.split_first().unwrap();
        let path = std::env::var("PATH").unwrap();
        let out = Command::new(SERVER)
            .args(["reviewer", op])
            .arg(self.home.join("reviewer"))
            .args(rest)
            .env("PATH", format!("{}/bin:{path}", self.home.path().display()))
            .env("HOME", self.home.path())
            .env("TD_REVIEWER_SECRET", "x")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let mut said = String::from_utf8(out.stdout).unwrap();
        said.push_str(std::str::from_utf8(&out.stderr).unwrap());
        (out.status.success(), said)
    }

    fn once(&self) -> (bool, String) {
        self.run(&["serve", "once"])
    }

    fn state(&self, name: &str) -> String {
        fs::read_to_string(self.home.join(".agy").join(name)).unwrap()
    }
}

fn wanted() -> (Fixture, String) {
    let (f, base) = world("branch", RULES);
    f.run(AUTO);
    change(&f);
    ready(&f);
    (f, base)
}

/// What the command finds in the sandbox, written to its own state.
const LOOK: &str = r#"
exec 2>&1
{
  pwd; echo "home $HOME"
  git rev-parse HEAD refs/heads/main
  git for-each-ref --format='%(refname)'
  git remote; git log --format=%s refs/heads/main..HEAD
  cat a/x.rs | wc -l
} > "$HOME/.agy/saw"
readlink /proc/self/ns/net > "$HOME/.agy/network"
cat "$HOME/.agy/login" > "$HOME/.agy/used"
env > "$HOME/.agy/env"
ls -A "$HOME" / /etc > "$HOME/.agy/list"
for path in $PATHS; do [ -e "$path" ] && echo "$path"; done > "$HOME/.agy/leaked"
echo x > /tools/cli/agy && echo wrote >> "$HOME/.agy/leaked"
shift 5; printf '%s' "$1" > "$HOME/.agy/prompt"
echo 'Medium: a/x.rs:10: one line too many.'
echo
echo 'VERDICT comment'
"#;

#[test]
#[ignore = "requires host Git"]
fn a_review_is_run_on_the_exact_commits_and_posted() {
    let (f, base) = wanted();
    let tip = f.git(&["rev-parse", "HEAD"]);
    let account = Account::new(&f, "");
    let home = account.home.path().display();
    let paths = format!(
        "PATHS='{home}/.ssh {home}/.ssh/key {home}/other {home}/reviewer/reviewer.conf {home}/bin {} {}'",
        f.scratch.path().display(),
        f.db.run().display()
    );
    script(&account.home.join("bin/agy"), &(paths + LOOK));
    let (good, said) = account.once();
    assert!(good, "{said}");
    assert!(said.contains(&format!("comment {TOPIC} {tip}")), "{said}");
    let saw = account.state("saw");
    let want = format!(
        "/job/repo\nhome /job/home\n{tip}\n{base}\nrefs/heads/main\nrefs/heads/review\na/x.rs\n10\n"
    );
    assert_eq!(saw, want);
    // Its login is its own; nothing else of the account is there.
    assert_eq!(account.state("used"), ".agy/login\n");
    assert_eq!(account.state("leaked"), "");
    let listed = account.state("list");
    assert!(
        !listed.contains(".ssh") && !listed.contains("shadow"),
        "{listed}"
    );
    let env = account.state("env");
    assert!(
        !env.contains("TD_REVIEWER_SECRET") && !env.contains("SSH"),
        "{env}"
    );
    // The model is reached over the account's own network.
    let net = fs::read_link("/proc/self/ns/net").unwrap();
    assert_eq!(account.state("network").trim_end(), net.to_str().unwrap());
    assert!(account
        .state("prompt")
        .contains(&format!("git diff {base} {tip}")));
    // The author reads what it said, without the line that decides.
    let shown = reviews(&f);
    assert!(shown.contains("comment critic neon-1 high "), "{shown}");
    assert!(shown.contains("    Medium: a/x.rs:10"), "{shown}");
    assert!(!shown.contains("VERDICT"), "{shown}");
    assert_eq!(stands(&f), "none");
    // Nothing of it stays, and a second run has nothing to do.
    let left = fs::read_dir(account.home.join("reviewer/work")).unwrap();
    assert_eq!(left.count(), 0);
    assert_eq!(account.once(), (true, String::new()));
}

#[test]
#[ignore = "requires host Git"]
fn what_the_forge_merged_is_what_is_reviewed() {
    let (f, base) = wanted();
    let theirs = MERGED.to_owned() + &lines("a/x.rs", 9);
    let onto = land_other(&f, &base, "a/x.rs", &theirs);
    let p = ready(&f);
    let cli = "{ git rev-parse HEAD HEAD^; cat a/x.rs; } > \"$HOME/.agy/saw\"\n\
               echo Fine.; echo VERDICT approve";
    let account = Account::new(&f, cli);
    // The author and the reviewer have different commits.
    let result = schedule::latest(&f, &pin(&f)).tip;
    assert_ne!(result, f.git(&["rev-parse", "HEAD"]));
    assert_eq!(result, p.tip);
    let (good, said) = account.once();
    assert!(good, "{said}");
    let merged = MERGED.to_owned() + &lines("a/x.rs", 10);
    assert_eq!(account.state("saw"), format!("{result}\n{onto}\n{merged}"));
    assert!(reviews(&f).contains(" 1 none\n"));
}

#[test]
#[ignore = "requires host Git"]
fn a_pr_on_another_is_reviewed_on_top_of_it() {
    let (f, base) = wanted();
    let upper = "refs/heads/work/upper";
    f.git(&["branch", "my-upper", "HEAD"]);
    group::push_on(&f, &base, upper, "b/y.rs", "other\n");
    f.run(PREPARE);
    let cli = "{ git rev-parse refs/heads/main; git log --format=%s refs/heads/main..HEAD; }\\\n\
               > \"$HOME/.agy/saw\"\n\
               shift 5; printf '%s' \"$1\" > \"$HOME/.agy/prompt\"\n\
               echo Fine.; echo VERDICT approve";
    let account = Account::new(&f, cli);
    let (good, said) = account.once();
    assert!(good && said.contains(TOPIC), "{said}");
    assert_eq!(account.state("saw"), format!("{base}\na/x.rs\n"));
    // The same program gets the commits below too, and is told whose they are.
    let (good, said) = account.once();
    assert!(good && said.contains(&format!("approve {upper}")), "{said}");
    let saw = format!("{base}\n{upper} b/y.rs\na/x.rs\n");
    assert_eq!(account.state("saw"), saw);
    let below = f.git(&["rev-parse", "HEAD"]);
    let own = format!("git diff {below} ");
    assert!(account.state("prompt").contains(&own));
    let said = f.run(&["reviews", "repo", upper]);
    assert!(said.contains(" 1 none\n"), "{said}");
}

#[test]
#[ignore = "requires host Git"]
fn only_a_verdict_in_time_is_a_review() {
    let cases = [
        ("echo Fine.", "", "last line"),
        ("echo Fine.; echo 'I say VERDICT approve'", "", "last line"),
        ("echo Fine.; echo VERDICT approve; exit 3", "", "command failed"),
        ("echo no login >&2; exit 1", "", "no login"),
        ("echo Fine.; echo VERDICT approve; exec sleep 60", "timeout 1", "in time"),
        (
            "i=0; while [ $i -lt 1100 ]; do echo 0123456789012345678901234567890123456789012345678901234567890123; i=$((i+1)); done; echo VERDICT approve",
            "",
            "longer than",
        ),
    ];
    let (f, _) = wanted();
    let account = Account::new(&f, "");
    for (cli, timeout, why) in cases {
        script(&account.home.join("bin/agy"), cli);
        account.configure(
            "timeout 60",
            if timeout.is_empty() {
                "timeout 60"
            } else {
                timeout
            },
        );
        // Once more, and then it is shown as failed.
        for left in ["wanted", "failed"] {
            let (good, said) = account.once();
            assert!(!good && said.contains(why), "{cli}: {said}");
            assert_eq!(stands(&f), "reviewing");
            // The next request for work says that this run is over.
            let probe = ask(&f, "critic", "review-next td.git test", b"");
            assert!(probe.status.success());
            if left == "failed" {
                assert_eq!(account.once(), (true, String::new()));
                assert_eq!(stands(&f), left);
            }
        }
        assert!(reviews(&f).contains(" 0 failed\n"), "{cli}");
        f.run(&["review-request", "repo", TOPIC]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn a_branch_that_moved_is_not_reviewed_in_place_of_another() {
    let (f, _) = wanted();
    let old = f.git(&["rev-parse", "HEAD"]);
    let account = Account::new(&f, "echo Fine.; echo VERDICT approve");
    fs::write(f.scratch.join("a/x.rs"), lines("a/x.rs", 11)).unwrap();
    f.git(&["commit", "-am", "later"]);
    let new = f.git(&["rev-parse", "HEAD"]);
    f.git(&["checkout", "--detach"]);
    f.git(&["branch", "-D", "work"]);
    f.git(&["update-ref", TOPIC, "HEAD"]);
    f.git(&["bundle", "create", "later.bundle", TOPIC]);
    // The branch moves between the offer and the fetch.
    fs::write(
        account.home.join("hook"),
        format!(
            "(cd {} && TD_FORGE_RUN={} {SERVER} update-refs repo {TOPIC} {old} later.bundle) >&2\n",
            f.scratch.path().display(),
            f.db.run().display()
        ),
    )
    .unwrap();
    let (good, said) = account.once();
    assert!(!good && said.contains("moved on"), "{said}");
    assert!(account.home.join("ran").exists());
    assert!(f
        .run(&["show-ref", "repo"])
        .contains(&format!("{new} {TOPIC}\n")));
    assert!(reviews(&f).lines().count() == 1);
}

#[test]
#[ignore = "requires host Git"]
fn a_setup_is_checked_without_taking_or_running_anything() {
    let (f, _) = wanted();
    // It is asked for its version alone, which every CLI answers for free.
    let cli = "[ \"$*\" = --version ] || echo ran > \"$HOME/.agy/ran\"";
    let account = Account::new(&f, cli);
    let (good, said) = account.run(&["check"]);
    assert!(good, "{said}");
    for part in ["configuration: ok", "sandbox: ok", "forge: ok", "Not tried"] {
        assert!(said.contains(part), "{said}");
    }
    assert!(!account.home.join(".agy/ran").exists());
    assert_eq!(stands(&f), "offline");
    let home = account.home.path().display().to_string();
    for (from, to, why) in [
        ("state .agy", "state .none", "no directory"),
        ("state .agy", "state reviewer", "holds the key"),
        ("state .agy", "state .ssh", "never .ssh"),
        ("/.ssh/key", "/.agy/login", "holds the key"),
        ("command agy", "command none", "no program"),
        (
            "command agy",
            &format!("command {home}/other/secret"),
            "no program",
        ),
        ("model neon-1\n", "", "all needed"),
    ] {
        account.configure(from, to);
        for op in ["check", "serve"] {
            let (good, said) = account.run(&[op]);
            assert!(!good && said.contains(why), "{to}: {said}");
        }
    }
    // Links do not lead out of what may be shown.
    for (link, to) in [("all", "."), ("keys", ".ssh"), ("out", "../..")] {
        std::os::unix::fs::symlink(to, account.home.join(link)).unwrap();
        account.configure("state .agy", &format!("state {link}"));
        let (good, said) = account.run(&["check"]);
        assert!(!good && said.contains("no directory"), "{to}: {said}");
    }
    // A CLI that cannot load, a builder without the sandbox it needs, and a
    // forge that is away.
    account.configure("", "");
    let refused = "did not start in the sandbox";
    script(&account.home.join("bin/agy"), "exit 127");
    assert!(account.run(&["check"]).1.contains(refused));
    script(&account.home.join("bin/agy"), cli);
    assert!(account.run(&["check"]).0);
    account.configure(&builder().display().to_string(), "/bin/false");
    assert!(account.run(&["check"]).1.contains(refused));
    account.configure("", "");
    script(&account.home.join("bin/ssh"), "exit 255");
    assert!(account.run(&["check"]).1.contains("forge did not answer"));
    let key = account.home.join(".ssh/key");
    fs::set_permissions(key, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(account.run(&["check"]).1.contains("only this account"));
    let dir = account.home.join("reviewer");
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!account.run(&["check"]).0);
    assert_eq!(stands(&f), "offline");
}

/// How a td devbox's supervisor runs it.
#[test]
#[ignore = "requires host Git"]
fn as_a_service_it_waits_its_turn_and_ends_without_a_setup() {
    let (f, _) = wanted();
    let account = Account::new(&f, "echo Fine.; echo VERDICT approve");
    let home = &account.home;
    let path = format!("{}/bin:/bin:/usr/bin", home.path().display());
    let service = || {
        let mut cmd = Command::new(SERVER);
        cmd.args(["reviewer", "serve"])
            .env("PATH", &path)
            .env("HOME", home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        cmd
    };
    // Nobody set it up, or not to the end: that is no failure.
    let own = home.join(".config/td-reviewer");
    for dir in [None, Some(&own)] {
        if let Some(dir) = dir {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .unwrap();
        }
        let out = service().output().unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    }
    // The CLI is where its installer put it, which PATH does not name.
    fs::create_dir_all(home.join(".local/bin")).unwrap();
    fs::rename(home.join("bin/agy"), home.join(".local/bin/agy")).unwrap();
    let conf = own.join("reviewer.conf");
    fs::copy(home.join("reviewer/reviewer.conf"), &conf).unwrap();
    // It is switched off during its first review.
    let off = format!("mv {0} {0}.off\n", conf.display());
    fs::write(home.join("hook"), off).unwrap();
    let by_hand = fs::File::open(&own).unwrap();
    by_hand.lock().unwrap();
    let mut child = service().spawn().unwrap();
    let mut said = std::io::BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    said.read_line(&mut line).unwrap();
    assert!(line.contains("waiting"), "{line}");
    assert_eq!(stands(&f), "offline");
    by_hand.unlock().unwrap();
    assert!(child.wait().unwrap().success());
    line.clear();
    said.read_to_string(&mut line).unwrap();
    assert!(line.contains(&format!("approve {TOPIC}")), "{line}");
    assert!(reviews(&f).contains("approve critic neon-1 high "));
}

/// It asks every 30 seconds, so this takes as long.
#[test]
#[ignore = "requires host Git"]
fn a_review_of_a_replaced_push_is_stopped_with_its_children() {
    let (f, _) = wanted();
    let old = f.git(&["rev-parse", "HEAD"]);
    let account = Account::new(
        &f,
        "(while :; do echo x >> \"$HOME/.agy/beat\"; sleep 0.1; done) &\nsleep 300",
    );
    let beat = account.home.join(".agy/beat");
    let (good, said) = std::thread::scope(|scope| {
        let run = scope.spawn(|| account.once());
        while !beat.exists() && !run.is_finished() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        edit(&f, "a/x.rs", lines("a/x.rs", 11));
        ready(&f);
        run.join().unwrap()
    });
    assert!(
        good && said.contains(&format!("stopped {TOPIC} {old}")),
        "{said}"
    );
    let beats = fs::metadata(&beat).unwrap().len();
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(fs::metadata(&beat).unwrap().len(), beats);
    // The newer push is next, and nothing failed.
    script(
        &account.home.join("bin/agy"),
        "echo Fine.; echo VERDICT approve",
    );
    let (good, said) = account.once();
    let new = f.git(&["rev-parse", "HEAD"]);
    assert!(
        good && said.contains(&format!("approve {TOPIC} {new}")),
        "{said}"
    );
}

/// Nor does a forge that does not know the question.
#[test]
#[ignore = "requires host Git"]
fn a_lost_connection_stops_no_review() {
    let (f, _) = wanted();
    let account = Account::new(&f, "sleep 35; echo Fine.; echo VERDICT approve");
    let ssh = account.home.join("bin/ssh");
    let real = account.home.join("bin/ssh.real");
    fs::rename(&ssh, &real).unwrap();
    script(
        &ssh,
        &format!(
            "for last; do :; done\n\
             case $last in review-stands*) echo ended; echo x > {}/asked; exit 255;; esac\n\
             exec {} \"$@\"\n",
            account.home.path().display(),
            real.display()
        ),
    );
    let (good, said) = account.once();
    assert!(good && said.contains(&format!("approve {TOPIC}")), "{said}");
    assert!(account.home.join("asked").exists());
}

/// A finished review that the forge has no room for is handed in again, until
/// it is taken or its push needs it no more.
#[test]
#[ignore = "requires host Git"]
fn a_finished_review_waits_for_the_forge() {
    let (f, _) = wanted();
    let account = Account::new(&f, "echo Fine.; echo VERDICT approve");
    let ssh = account.home.join("bin/ssh");
    let real = account.home.join("bin/ssh.real");
    fs::rename(&ssh, &real).unwrap();
    let home = account.home.path().display();
    let with = |first: &str| {
        script(
            &ssh,
            &format!(
                "for last; do :; done\n\
                 case $last in\n\
                 'review '*) echo x >> {home}/tries; {first} exit 75;;\n\
                 review-stands*) [ ! -e {home}/over ] || {{ echo ended; exit 0; }};;\n\
                 esac\n\
                 exec {} \"$@\"\n",
                real.display()
            ),
        );
    };
    // Its push is not wanted any more when it is handed in.
    with(&format!("echo x > {home}/over;"));
    let (good, said) = account.once();
    assert!(
        good && said.contains("it is kept and handed in again"),
        "{said}"
    );
    assert!(said.contains("needs no review any more"), "{said}");
    fs::remove_file(account.home.join("over")).unwrap();
    fs::remove_file(account.home.join("tries")).unwrap();

    with(&format!(
        "[ $(wc -l < {home}/tries) -lt 3 ] || exec {} \"$@\";",
        real.display()
    ));
    let (good, said) = account.once();
    assert!(good && said.contains(&format!("approve {TOPIC}")), "{said}");
    assert_eq!(said.matches("handed in again").count(), 1, "{said}");
    let tries = fs::read_to_string(account.home.join("tries")).unwrap();
    assert_eq!(tries.lines().count(), 3);
}

/// Wait for what a program does by itself.
fn until(what: &str, done: impl FnMut() -> bool) {
    assert!(comes(done), "{what}");
}

/// A program that serves until it is stopped, its log in the home.
struct Serving(Child);

impl Serving {
    fn start(account: &Account) -> Self {
        Self::with(account, &[])
    }

    fn with(account: &Account, env: &[(&str, &str)]) -> Self {
        let home = account.home.path();
        let path = std::env::var("PATH").unwrap();
        let log = fs::File::options()
            .create(true)
            .append(true)
            .open(home.join("log"))
            .unwrap();
        let child = Command::new(SERVER)
            .args(["reviewer", "serve"])
            .arg(home.join("reviewer"))
            .env("PATH", format!("{}/bin:{path}", home.display()))
            .env("HOME", home)
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn();
        Self(child.unwrap())
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Notes each start, and ends once it may.
const HELD: &str = "n=$(git log -1 --format=%s | tr -dc 0-9)\n\
    echo x >> \"$HOME/.agy/on-$n\"\n\
    while [ ! -e \"$HOME/.agy/go-$n\" ]; do sleep 0.1; done\n\
    [ ! -e \"$HOME/.agy/bad-$n\" ] || exit 1\n\
    echo Fine.; echo VERDICT approve";

#[test]
#[ignore = "requires host Git"]
fn one_program_runs_several_reviews_and_a_restart_ends_them() {
    let (f, base) = world("branch", RULES);
    f.run(AUTO);
    let topics = [0, 1, 2].map(|n| wanted::beside(&f, &base, n));
    f.run(PREPARE);
    let account = Account::new(&f, HELD);
    account.configure("timeout 60", "timeout 90\nparallel 2");
    let agy = account.home.join(".agy");
    let starts = |n: usize| {
        fs::read_to_string(agy.join(format!("on-{n}{n}"))).map_or(0, |said| said.lines().count())
    };
    let go = |n: usize| fs::write(agy.join(format!("go-{n}{n}")), "").unwrap();
    let stand = |n: usize| wanted::stands_of(&f, topics.get(n).unwrap());
    let mut first = Serving::start(&account);
    until("two at once", || starts(0) == 1 && starts(1) == 1);
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert_eq!(starts(2), 0);
    assert_eq!([0, 1, 2].map(stand), ["reviewing", "reviewing", "wanted"]);
    // The place of one that ended is taken, beside the one that still runs.
    go(1);
    until("the third", || starts(2) == 1);
    assert_eq!([0, 1, 2].map(stand), ["reviewing", "none", "reviewing"]);
    assert_eq!((starts(0), starts(1)), (1, 1));
    // Killed and started again, it gives both that ran with it once more.
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    let mut second = Serving::start(&account);
    until("both again", || starts(0) == 2 && starts(2) == 2);
    assert_eq!([0, 1, 2].map(stand), ["reviewing", "none", "reviewing"]);
    // Without its configuration it ends, after its reviews.
    fs::remove_file(account.home.join("reviewer/reviewer.conf")).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(second.0.try_wait().unwrap().is_none());
    go(0);
    go(2);
    assert!(second.0.wait().unwrap().success());
    assert_eq!([0, 1, 2].map(stand), ["none", "none", "none"]);
    let log = fs::read_to_string(account.home.join("log")).unwrap();
    for (n, topic) in topics.iter().enumerate() {
        let begun = format!("td-forge reviewer: begins {topic} ");
        assert_eq!(log.matches(&begun).count(), starts(n), "{log}");
        let ended = format!("td-forge reviewer: approve {topic} ");
        let line = log.lines().find(|l| l.starts_with(&ended)).unwrap();
        let (_, spent) = line.split_once(" after ").unwrap();
        let (seconds, held) = spent.split_once(" s, ").unwrap();
        assert!(seconds.parse::<u64>().is_ok(), "{line}");
        let held = held.strip_suffix(" MiB at its peak").unwrap();
        assert!(held.parse::<u64>().unwrap() > 0, "{line}");
    }
}

/// It rests for 30 seconds and may have asked just before, so this takes as
/// long.
#[test]
#[ignore = "requires host Git"]
fn a_failed_review_rests_beside_one_that_runs() {
    let (f, base) = world("branch", RULES);
    f.run(AUTO);
    let topics = [0, 1].map(|n| wanted::beside(&f, &base, n));
    f.run(PREPARE);
    let account = Account::new(&f, HELD);
    account.configure("timeout 60", "timeout 120\nparallel 2");
    let agy = account.home.join(".agy");
    fs::write(agy.join("bad-00"), "").unwrap();
    fs::write(agy.join("go-00"), "").unwrap();
    let starts = |n: &str| {
        fs::read_to_string(agy.join(format!("on-{n}"))).map_or(0, |said| said.lines().count())
    };
    let log = || fs::read_to_string(account.home.join("log")).unwrap();
    let _serving = Serving::start(&account);
    let [bad, good] = &topics;
    let failed = format!("td-forge reviewer: failed {bad} ");
    until("both", || starts("11") == 1 && log().contains(&failed));
    let why = format!("td-forge reviewer: {bad}: the command failed\n");
    until("its reason", || log().contains(&why));
    // Its push stays with it meanwhile, and is given again after.
    std::thread::sleep(std::time::Duration::from_secs(5));
    assert_eq!(starts("00"), 1);
    assert_eq!(wanted::stands_of(&f, bad), "reviewing");
    until("again", || starts("00") == 2);
    assert_eq!(starts("11"), 1);
    assert_eq!(wanted::stands_of(&f, good), "reviewing");
}

/// The forge counts a review once it is offered, so none is asked for while
/// the program could not begin it.
#[test]
#[ignore = "requires host Git"]
fn a_program_that_can_start_no_review_takes_none() {
    let (f, _) = wanted();
    let account = Account::new(&f, "echo Fine.; echo VERDICT approve");
    let log = || fs::read_to_string(account.home.join("log")).unwrap_or_default();
    // No thread gets a stack of this size.
    let short = Serving::with(&account, &[("RUST_MIN_STACK", "140737488355328")]);
    until("a complaint", || !log().is_empty());
    std::thread::sleep(std::time::Duration::from_secs(8));
    assert_eq!(log().lines().count(), 1, "{}", log());
    // It has not asked, so no try is spent.
    assert_eq!(wanted::stands_of(&f, TOPIC), "offline");
    drop(short);
    let _serving = Serving::start(&account);
    until("a review", || log().contains("reviewer: approve "));
}

/// The machine is reported beside the reviews. A forge from before that
/// refuses it, which is said once and holds up no review.
#[test]
#[ignore = "requires host Git"]
fn a_reviewer_reports_its_machine_and_reviews_where_it_cannot() {
    for old in [false, true] {
        let (f, _) = wanted();
        let account = Account::new(&f, "echo 'Fine.'\necho\necho 'VERDICT approve'\n");
        let ssh = account.home.join("bin/ssh");
        let text = fs::read_to_string(&ssh).unwrap();
        let text = text.strip_prefix("#!/bin/sh\n").unwrap();
        let refusal = "for last; do :; done\ncase $last in machine-report*) exit 1;; esac\n";
        script(&ssh, &format!("{}{text}", if old { refusal } else { "" }));
        let log = f.scratch.join("log");
        let path = std::env::var("PATH").unwrap();
        let mut child = Command::new(SERVER)
            .args(["reviewer", "serve"])
            .arg(account.home.join("reviewer"))
            .args(["--machine", "box2"])
            .env(
                "PATH",
                format!("{}/bin:{path}", account.home.path().display()),
            )
            .env("HOME", account.home.path())
            .stdin(Stdio::null())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let note = f.scratch.join("repo/machine-reviewer-critic");
        let said = || fs::read_to_string(&log).unwrap();
        let start = std::time::Instant::now();
        let told = || match old {
            true => said().contains("the forge does not take the report"),
            false => note.exists(),
        };
        while !(told() && said().contains("reviewer: approve ")) {
            let waits = start.elapsed() < HANG && child.try_wait().unwrap().is_none();
            if !waits {
                let _ = child.kill();
            }
            assert!(waits, "{}", said());
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(note.exists(), !old);
        if !old {
            assert!(fs::read_to_string(&note)
                .unwrap()
                .starts_with("machine box2\n"));
        }
        // Both end once its configuration is gone.
        fs::remove_file(account.home.join("reviewer/reviewer.conf")).unwrap();
        assert!(child.wait().unwrap().success(), "{}", said());
    }
}

/// What the account `home` says and does without naming a directory.
fn own(home: &Path, bin: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(SERVER);
    cmd.arg("reviewer")
        .args(args)
        .env("PATH", format!("{}:/bin:/usr/bin", bin.display()))
        .env("HOME", home)
        .stdin(Stdio::null());
    cmd
}

fn said(cmd: &mut Command) -> (bool, String) {
    let out = cmd.output().unwrap();
    let mut said = String::from_utf8(out.stdout).unwrap();
    said.push_str(std::str::from_utf8(&out.stderr).unwrap());
    (out.status.success(), said)
}

/// A person turns the service on and off, here and in a sandbox, whose home
/// is another and where td-sandbox runs the same program.
#[test]
#[ignore = "requires host Git"]
fn a_person_turns_it_on_and_off_and_sees_how_it_is() {
    for boxed in [false, true] {
        let (f, _) = wanted();
        let account = Account::new(&f, "echo Fine.; echo VERDICT approve");
        let home = account.home.path();
        let bin = home.join("bin");
        let person = match boxed {
            true => home.join("person"),
            false => home.to_path_buf(),
        };
        fs::create_dir_all(&person).unwrap();
        let ask = |args: &[&str]| said(&mut own(&person, &bin, args));
        let runs = home.join("sandboxed");
        script(
            &bin.join("td-sandbox"),
            &format!(
                "echo \"$*\" >> {runs}\n\
                 [ \"$1 $2 $3 $4 $5\" = 'run rev-1 -- /bin/td-forge reviewer' ] || exit 9\n\
                 shift 5\nexport HOME={home}\nexec {SERVER} reviewer \"$@\"\n",
                runs = runs.display(),
                home = home.display(),
            ),
        );
        assert_eq!(ask(&["status"]), (true, "reviewer: not set up\n".into()));
        let on: &[&str] = match boxed {
            true => &["enable", "--sandbox", "rev-1"],
            false => &["enable"],
        };
        // Nothing to turn on, and so nothing that a start would serve.
        let (good, text) = ask(on);
        assert!(!good && text.contains("no reviewer.conf"), "{text}");
        assert_eq!(ask(&["serve"]), (true, String::new()));
        for bad in ["-x", "a/b", "a b", ""] {
            let (good, text) = ask(&["enable", "--sandbox", bad]);
            assert!(!good && text.contains("no name"), "{bad}: {text}");
        }
        let dir = home.join(".config/td-reviewer");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        // One that cannot work is refused, and stays off.
        let conf = dir.join("reviewer.conf.off");
        fs::write(&conf, "forge x\n").unwrap();
        let (good, text) = ask(on);
        assert!(!good && text.contains("all needed"), "{text}");
        assert_eq!(ask(&["serve"]), (true, String::new()));
        fs::copy(home.join("reviewer/reviewer.conf"), &conf).unwrap();
        let (good, text) = ask(on);
        assert!(good && text.starts_with("on"), "{text}");
        let whole = |state: &str, word: &str| {
            let first = if boxed {
                format!("sandbox rev-1: {word}\n")
            } else {
                String::new()
            };
            format!("{first}reviewer: {state}\n")
        };
        assert_eq!(ask(&["status"]), (true, whole("on, not running", "on")));
        // Another one beside it is refused.
        let (good, text) = ask(&["enable", "--sandbox", "other"]);
        assert!(!good && text.contains("disable it first"), "{text}");
        let log = home.join("log");
        let mut child = own(&person, &bin, &["serve", "--machine", "box2"])
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        until("a review", || {
            fs::read_to_string(&log)
                .unwrap()
                .contains("reviewer: approve ")
        });
        let tip = f.git(&["rev-parse", "HEAD"]);
        let (good, text) = ask(&["status"]);
        let begins = whole("on, running", "on") + "last review: 20";
        assert!(good && text.starts_with(&begins), "{text}");
        let review = format!(" UTC approve {TOPIC} {tip} after ");
        assert!(text.contains(&review), "{text}");
        let (good, text) = ask(&["disable"]);
        assert!(good && text.starts_with("off"), "{text}");
        assert!(child.wait().unwrap().success());
        let (_, text) = ask(&["status"]);
        assert!(text.starts_with(&whole("off", "off")), "{text}");
        assert_eq!(ask(&["serve"]), (true, String::new()));
        // It comes back as it was, by its name alone.
        assert!(ask(&["enable"]).0);
        assert!(ask(&["status"]).1.contains("on, not running"));
        assert_eq!(runs.exists(), boxed);
        if boxed {
            let runs = fs::read_to_string(&runs).unwrap();
            assert!(
                runs.contains("reviewer serve --name default --held --machine box2\n"),
                "{runs}"
            );
            // A sandbox that is gone leaves it off all the same.
            fs::remove_file(bin.join("td-sandbox")).unwrap();
            script(&bin.join("td-sandbox"), "exit 1\n");
            let (good, text) = ask(&["disable"]);
            assert!(!good && text.contains("td-sandbox stop"), "{text}");
            assert_eq!(ask(&["serve"]), (true, String::new()));
        }
    }
}

/// What the CLI said last and a forge that does not answer are told too.
#[test]
#[ignore = "requires host Git"]
fn its_status_says_what_went_wrong() {
    let (f, _) = wanted();
    let account = Account::new(&f, "echo 'Sign in again.' >&2; exit 1");
    let home = account.home.path();
    let dir = home.join(".config");
    fs::create_dir(&dir).unwrap();
    fs::rename(home.join("reviewer"), dir.join("td-reviewer")).unwrap();
    let status = || said(&mut own(home, &home.join("bin"), &["status"])).1;
    let served = own(home, &home.join("bin"), &["serve"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _served = Serving(served);
    let failed = format!(" UTC {TOPIC}: the command failed; the CLI's end: Sign in again.\n");
    until("the failure", || status().contains(&failed));
    assert!(!status().contains("last review"), "{}", status());
    assert!(!status().contains("cannot ask"), "{}", status());
    let ssh = home.join("bin/ssh");
    fs::rename(&ssh, home.join("bin/ssh.gone")).unwrap();
    script(&ssh, "exit 255\n");
    until("no forge", || {
        status().contains("cannot ask for work since: 20")
    });
    fs::rename(home.join("bin/ssh.gone"), &ssh).unwrap();
    until("the forge", || !status().contains("cannot ask"));
}

/// Two sandboxes and the setup without one, with a td-sandbox that can fail:
/// `down-NAME` takes one away.
struct Boxes {
    account: Account,
}

impl Boxes {
    fn new(f: &Fixture) -> Self {
        let account = Account::new(f, "echo Fine.; echo VERDICT approve");
        let home = account.home.path();
        fs::create_dir_all(home.join("person/.agy")).unwrap();
        for name in ["one", "two"] {
            let own = home.join(name);
            fs::create_dir_all(own.join(".agy")).unwrap();
            Self::set_up(home, &own);
        }
        script(
            &home.join("bin/td-sandbox"),
            &format!(
                "home={}/$2\n[ -e \"$home\" ] && [ ! -e {}/down-$2 ] || exit 1\n\
                 case $* in *--held*) ;; *) if read -r x; then exit 1; fi;; esac\n\
                 shift 5\nHOME=$home exec {SERVER} reviewer \"$@\"\n",
                home.display(),
                home.display(),
            ),
        );
        Self { account }
    }

    fn set_up(home: &Path, own: &Path) {
        let dir = own.join(".config/td-reviewer");
        let mut make = fs::DirBuilder::new();
        make.recursive(true).mode(0o700).create(&dir).unwrap();
        let from = home.join("reviewer/reviewer.conf");
        fs::copy(from, dir.join("reviewer.conf.off")).unwrap();
    }

    fn at(&self, path: &str) -> std::path::PathBuf {
        self.account.home.join(path)
    }

    fn ask(&self, args: &[&str]) -> (bool, String) {
        said(&mut own(&self.at("person"), &self.at("bin"), args))
    }

    fn good(&self, args: &[&str]) {
        let (good, text) = self.ask(args);
        assert!(good, "{args:?}: {text}");
    }

    fn fails(&self, args: &[&str], why: &str) {
        let (good, text) = self.ask(args);
        assert!(!good && text.contains(why), "{args:?}: {text}");
        assert!(!text.contains("off: it ends"), "{args:?}: {text}");
    }

    fn stands(&self, whole: &str) {
        assert_eq!(self.ask(&["status"]), (true, whole.to_owned()));
    }

    fn down(&self, name: &str, down: bool) {
        let file = self.at(&format!("down-{name}"));
        match down {
            true => fs::write(file, "").unwrap(),
            false => fs::remove_file(file).unwrap(),
        }
    }

    /// Whether the setup in the home `name` is on.
    fn on(&self, name: &str) -> bool {
        self.at(name)
            .join(".config/td-reviewer/reviewer.conf")
            .exists()
    }
}

const ONE_ON: &str = "sandbox one: on\nreviewer: on, not running\n";
const ONE_OFF: &str = "sandbox one: off\nreviewer: off\n";

/// A sandbox that cannot be turned on changes nothing that was there.
#[test]
#[ignore = "requires host Git"]
fn a_sandbox_that_fails_is_not_kept() {
    let (f, _) = wanted();
    let boxes = Boxes::new(&f);
    let missing = &["enable", "--sandbox", "typo"];
    let why = "not turned on in its sandbox";
    boxes.fails(missing, why);
    boxes.stands("reviewer: not set up\n");
    boxes.fails(&["enable"], "no reviewer.conf");
    // Beside a setup of the person's own that is off.
    Boxes::set_up(boxes.account.home.path(), &boxes.at("person"));
    boxes.fails(missing, why);
    boxes.stands("reviewer: off\n");
    boxes.good(&["enable"]);
    boxes.stands("reviewer: on, not running\n");
    boxes.fails(&["enable", "--sandbox", "one"], "disable it first");
    boxes.good(&["disable"]);
    // Beside another sandbox, on or off.
    boxes.good(&["enable", "--sandbox", "one"]);
    boxes.fails(missing, "disable it first");
    boxes.stands(ONE_ON);
    boxes.good(&["disable"]);
    boxes.fails(missing, why);
    boxes.stands(ONE_OFF);
    boxes.good(&["enable"]);
    boxes.stands(ONE_ON);
    // One that is on stays so if it cannot be asked again.
    boxes.down("one", true);
    boxes.fails(&["enable"], why);
    boxes.down("one", false);
    boxes.stands(ONE_ON);
    boxes.good(&["enable"]);
    boxes.good(&["enable", "--sandbox", "one"]);
    boxes.stands(ONE_ON);
}

/// What did not hear that it is off is asked each time, also before another
/// takes its place.
#[test]
#[ignore = "requires host Git"]
fn a_sandbox_that_did_not_answer_is_asked_again() {
    let (f, _) = wanted();
    let boxes = Boxes::new(&f);
    boxes.good(&["enable", "--sandbox", "one"]);
    boxes.down("one", true);
    for _ in 0..2 {
        boxes.fails(&["disable"], "did not answer");
    }
    boxes.fails(&["status"], "did not answer");
    assert_eq!(boxes.ask(&["serve"]), (true, String::new()));
    let two = &["enable", "--sandbox", "two"];
    boxes.fails(two, "sandbox.off");
    assert!(!boxes.on("two"));
    boxes.down("one", false);
    boxes.stands("sandbox one: off\nreviewer: on, not running\n");
    boxes.good(&["disable"]);
    boxes.stands(ONE_OFF);
    boxes.good(&["disable"]);
    // The same again, and then another sandbox.
    boxes.good(&["enable"]);
    boxes.down("one", true);
    boxes.fails(&["disable"], "did not answer");
    boxes.down("one", false);
    assert!(boxes.on("one"));
    boxes.good(two);
    assert!(!boxes.on("one"));
    boxes.stands("sandbox two: on\nreviewer: on, not running\n");
    boxes.good(&["disable"]);
    assert!(!boxes.on("two"));
    // A setup that was put here by hand is turned off as well.
    fs::copy(
        boxes.at("reviewer/reviewer.conf"),
        boxes.at("person/.config/td-reviewer/reviewer.conf"),
    )
    .unwrap();
    boxes.stands("reviewer: on, not running\n");
    boxes.good(&["enable"]);
    boxes.good(&["disable"]);
    assert_eq!(boxes.ask(&["serve"]), (true, String::new()));
}

/// Turned on again too soon it is refused and stays off. A note that lost its
/// text with the machine's power hides nothing else.
#[test]
#[ignore = "requires host Git"]
fn it_is_not_turned_on_while_it_ends() {
    let (f, _) = wanted();
    let boxes = Boxes::new(&f);
    let go = boxes.at("one/.agy/go");
    script(
        &boxes.at("bin/agy"),
        "echo x > \"$HOME/.agy/begun\"\n\
         while [ ! -e \"$HOME/.agy/go\" ]; do sleep 0.1; done\n\
         echo Fine.; echo VERDICT approve",
    );
    boxes.good(&["enable", "--sandbox", "one"]);
    let child = own(&boxes.at("person"), &boxes.at("bin"), &["serve"])
        .stderr(Stdio::null())
        .spawn();
    let mut served = Serving(child.unwrap());
    until("a review", || boxes.at("one/.agy/begun").exists());
    boxes.good(&["enable"]);
    boxes.good(&["disable"]);
    boxes.stands("sandbox one: off\nreviewer: off, ending its last reviews\n");
    boxes.fails(&["enable"], "not turned on in its sandbox");
    boxes.good(&["disable"]);
    fs::write(go, "").unwrap();
    assert!(served.0.wait().unwrap().success());
    let dir = boxes.at("one/.config/td-reviewer");
    fs::write(dir.join("last-failure"), "").unwrap();
    fs::write(dir.join("unasked"), b"\xff\n").unwrap();
    let (good, text) = boxes.ask(&["status"]);
    assert!(good && text.contains("\nlast review: 20"), "{text}");
    let broken = text.matches(": the note cannot be read\n").count();
    assert_eq!(broken, 2, "{text}");
    boxes.good(&["enable"]);
}

#[path = "reviewers.rs"]
mod several;

/// A branch of its own on main. Its commit is a second younger than any
/// other's, so it is known from theirs.
fn apart(f: &Fixture, base: &str, n: usize) -> String {
    std::thread::sleep(std::time::Duration::from_millis(1100));
    wanted::beside(f, base, n)
}

/// An account whose service directory is set up and on, with a CLI that
/// gives no verdict while `broken` is there.
fn signed_out(f: &Fixture) -> Account {
    let cli = "[ ! -e \"$HOME/.agy/broken\" ] || { echo 'Sign in again.' >&2; exit 1; }\n\
               echo Fine.; echo VERDICT approve";
    let account = Account::new(f, cli);
    let home = account.home.path();
    fs::create_dir(home.join(".config")).unwrap();
    fs::rename(home.join("reviewer"), home.join(".config/td-reviewer")).unwrap();
    fs::write(home.join(".agy/broken"), "").unwrap();
    account
}

/// The service of `account`, its log in the home.
fn service(account: &Account) -> Serving {
    let home = account.home.path();
    let log = fs::File::create(home.join("log")).unwrap();
    let child = own(home, &home.join("bin"), &["serve"]).stderr(log).spawn();
    Serving(child.unwrap())
}

/// A CLI that has to sign in again fails on every push. After two of them the
/// program takes no more, posts nothing, says that it needs a person, also
/// after a restart, and goes on once that person was there.
#[test]
#[ignore = "requires host Git"]
fn after_two_different_pushes_in_a_row_it_needs_a_person() {
    let (f, base) = world("branch", RULES);
    f.run(AUTO);
    let topics = [0, 1, 2].map(|n| apart(&f, &base, n));
    f.run(PREPARE);
    let account = signed_out(&f);
    let home = account.home.path();
    let status = || said(&mut own(home, &home.join("bin"), &["status"])).1;
    let machines = || f.run(&["machines", "repo"]);
    let begun = || {
        let log = fs::read_to_string(home.join("log")).unwrap();
        log.matches("reviewer: begins ").count()
    };
    let stand = || topics.each_ref().map(|t| wanted::stands_of(&f, t));
    let first = service(&account);
    until("its word", || status().contains("on, but it needs you"));
    let told = status();
    assert!(told.contains("\npaused: 20"), "{told}");
    assert!(told.contains("the CLI's end: Sign in again."), "{told}");
    until("its forge", || !stand().contains(&"reviewing".to_owned()));
    let tried = begun();
    // Neither counts as reviewed, and the third was not taken.
    let after = stand();
    assert!(!after.contains(&"none".to_owned()), "{after:?}");
    for topic in &topics {
        let said = f.run(&["reviews", "repo", topic]);
        assert_eq!(said.lines().count(), 1, "{said}");
    }
    until("the page's word", || machines().contains("\nneeds-you\n"));
    std::thread::sleep(std::time::Duration::from_secs(5));
    assert_eq!(begun(), tried);
    // By now the forge says that nobody asks for the others.
    until("no reviewer", || {
        stand() == ["failed", "offline", "offline"]
    });
    // Starting it again changes nothing.
    drop(first);
    let _second = service(&account);
    let log = || fs::read_to_string(home.join("log")).unwrap();
    until("its word again", || log().contains("needs you"));
    std::thread::sleep(std::time::Duration::from_secs(5));
    assert_eq!(begun(), 0);
    // It goes on while it runs, and forgets what was.
    fs::remove_file(home.join(".agy/broken")).unwrap();
    let (good, text) = said(&mut own(home, &home.join("bin"), &["enable"]));
    assert!(good, "{text}");
    let [.., third] = &topics;
    let given = format!("reviewer: approve {third} ");
    until("a review", || log().contains(&given));
    let told = status();
    assert!(told.starts_with("reviewer: on, running\n"), "{told}");
    assert!(!told.contains("paused"), "{told}");
    assert!(!home.join(".config/td-reviewer/failing").exists());
}

/// What shares a commit is one push for this: pushed again after an amend or
/// a rebase, or stacked on the one that failed.
#[test]
#[ignore = "requires host Git"]
fn one_bad_commit_alone_never_stops_it() {
    let (f, base) = world("branch", RULES);
    f.run(AUTO);
    let account = signed_out(&f);
    let home = account.home.path();
    let dir = home.join(".config/td-reviewer");
    let once = || {
        let mut cmd = own(home, &home.join("bin"), &["serve"]);
        said(cmd.arg(&dir).arg("once"))
    };
    let fails = |topic: &str| {
        f.run(PREPARE);
        let (good, text) = once();
        assert!(!good, "{text}");
        assert!(text.contains(&format!("failed {topic} ")), "{text}");
    };
    let paused = || dir.join("paused").exists();
    let bad = apart(&f, &base, 0);
    fails(&bad);
    assert!(dir.join("failing").exists() && !paused());
    fails(&bad);
    // The same commit, amended.
    f.git(&["branch", "my-again", "my-beside-0"]);
    f.git(&["checkout", "-q", "my-again"]);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let again = "refs/heads/work/again";
    f.git(&["commit", "-q", "--amend", "-m", "said better"]);
    f.run(&["fork-ref", "repo", MAIN, &base, again]);
    let receive = format!(r#"--receive-pack="$TD_FORGE_TEST" receive-pack {again}"#);
    let url = format!("file://{}/repo", f.scratch.path().display());
    let to = format!("HEAD:{again}");
    git_run(f.scratch.path(), &["push", &receive, &url, &to], f.db.run());
    fails(again);
    fails(again);
    // Another commit on top of it.
    f.git(&["branch", "my-upper", "my-beside-0"]);
    let upper = "refs/heads/work/upper";
    group::push_on(&f, &base, upper, "b/y.rs", "other\n");
    fails(upper);
    fails(upper);
    assert!(!paused());
    // A verdict in between starts the count anew.
    fs::remove_file(home.join(".agy/broken")).unwrap();
    apart(&f, &base, 1);
    f.run(PREPARE);
    let (good, text) = once();
    assert!(good && text.contains("approve "), "{text}");
    assert!(!dir.join("failing").exists());
    fs::write(home.join(".agy/broken"), "").unwrap();
    let last = apart(&f, &base, 2);
    fails(&last);
    assert!(dir.join("failing").exists() && !paused());
    // The next one is another push in a row.
    fails(&last);
    fails(&apart(&f, &base, 3));
    assert!(paused());
}

/// Failures of the forge, the network or Git are no failures of the CLI.
#[test]
#[ignore = "requires host Git"]
fn only_the_cli_counts_for_a_pause() {
    let (f, base) = world("branch", RULES);
    f.run(AUTO);
    for n in [0, 1] {
        apart(&f, &base, n);
    }
    f.run(PREPARE);
    let account = signed_out(&f);
    let home = account.home.path();
    fs::remove_file(home.join(".agy/broken")).unwrap();
    let dir = home.join(".config/td-reviewer");
    let ssh = home.join("bin/ssh");
    let text = fs::read_to_string(&ssh).unwrap();
    let text = text.strip_prefix("#!/bin/sh\n").unwrap();
    let refusal = "for last; do :; done\ncase $last in review-bundle*) exit 1;; esac\n";
    script(&ssh, &format!("{refusal}{text}"));
    for _ in 0..3 {
        let mut cmd = own(home, &home.join("bin"), &["serve"]);
        let (good, text) = said(cmd.arg(&dir).arg("once"));
        assert!(!good && text.contains("did not give the commits"), "{text}");
    }
    assert!(!dir.join("failing").exists() && !dir.join("paused").exists());
}

/// The first failure is kept over a file that has no commits, as one that
/// lost its text with the machine's power, so that the second one counts.
#[test]
#[ignore = "requires host Git"]
fn an_empty_record_of_failures_starts_anew() {
    let (f, base) = world("branch", RULES);
    f.run(AUTO);
    let account = signed_out(&f);
    let home = account.home.path();
    let dir = home.join(".config/td-reviewer");
    fs::write(dir.join("failing"), "").unwrap();
    for n in [0, 1] {
        assert!(!dir.join("paused").exists());
        let topic = apart(&f, &base, n);
        f.run(PREPARE);
        // Both its tries, so that the next one is offered after it.
        for _ in 0..2 {
            let mut cmd = own(home, &home.join("bin"), &["serve"]);
            let (good, text) = said(cmd.arg(&dir).arg("once"));
            assert!(
                !good && text.contains(&format!("failed {topic} ")),
                "{text}"
            );
        }
    }
    assert!(dir.join("paused").exists());
}

/// A forge that answers again while no work is taken is no longer said to be
/// away.
#[test]
#[ignore = "requires host Git"]
fn a_forge_that_is_back_is_seen_in_a_pause_too() {
    let (f, _) = wanted();
    let account = signed_out(&f);
    let home = account.home.path();
    let dir = home.join(".config/td-reviewer");
    script(
        &home.join("bin/agy"),
        "echo x > \"$HOME/.agy/begun\"\n\
         while [ ! -e \"$HOME/.agy/go\" ]; do sleep 0.1; done\nexit 1",
    );
    let conf = fs::read_to_string(dir.join("reviewer.conf")).unwrap();
    let conf = conf.replace("timeout 60", "timeout 300\nparallel 2");
    fs::write(dir.join("reviewer.conf"), conf).unwrap();
    // Another push failed before.
    fs::write(dir.join("failing"), "1 other@example.test\n").unwrap();
    let _serving = service(&account);
    until("a run", || home.join(".agy/begun").exists());
    let (ssh, gone) = (home.join("bin/ssh"), home.join("bin/ssh.gone"));
    fs::rename(&ssh, &gone).unwrap();
    script(&ssh, "exit 255\n");
    let status = || said(&mut own(home, &home.join("bin"), &["status"])).1;
    until("no forge", || status().contains("cannot ask for work"));
    fs::write(home.join(".agy/go"), "").unwrap();
    until("the pause", || status().contains("it needs you"));
    assert!(status().contains("cannot ask for work"), "{}", status());
    fs::rename(&gone, &ssh).unwrap();
    until("the forge", || !status().contains("cannot ask for work"));
    assert!(status().contains("it needs you"), "{}", status());
}
