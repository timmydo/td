//! Opt-in qualification against a committed td tree and stock Git peers.
use super::*;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

const HOST: &str = "tester@127.0.0.1";
const URL: &str = "tester@127.0.0.1:td.git";

fn seed(f: &Fixture) -> String {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let old = f.git(&["rev-parse", MAIN]);
    // Copy just the committed tree into a disposable history.
    f.git(&[
        "fetch",
        "--depth=1",
        "--no-tags",
        source.to_str().unwrap(),
        "HEAD",
    ]);
    f.git(&["read-tree", "--reset", "FETCH_HEAD"]);
    f.git(&["commit", "-m", "td snapshot"]);
    assert_eq!(
        f.git(&["rev-parse", "HEAD^{tree}"]),
        f.git(&["rev-parse", "FETCH_HEAD^{tree}"])
    );
    let base = f.git(&["rev-parse", MAIN]);
    f.git(&["bundle", "create", "main.bundle", MAIN]);
    f.run(&["update-refs", "repo", MAIN, &old, "main.bundle"]);
    f.run(&["protect-main", "repo", &base, "0", "split", SUITE]);
    f.run(&["set-agent", "repo", "alpha", "0", TOPIC, "trusted-sha1"]);
    f.run(&["set-builder", "repo", "laptop", "0", "20", "1"]);
    base
}

fn endpoint(f: &Fixture) -> ssh::Loopback {
    let bin = std::env::var_os("TD_FORGE_SSH_BIN").unwrap();
    let canonical = f.scratch.path().canonicalize().unwrap();
    let root = canonical.display();
    let repo = format!("{root}/repo");
    let forge = ssh::forced(f);
    let agents = f.run(&["agents", "repo"]);
    let grant = agents.split_whitespace().nth(1).unwrap();
    let receive = receiver();
    assert!(receive
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"/-_.".contains(&c)));
    ssh::loopback(
        f,
        Path::new(&bin),
        &[
            ("agent", format!("{forge} ssh {repo} td.git alpha {grant}")),
            (
                "worker-key",
                format!("{forge} serve-ready {repo} laptop 'Scheduler <s@example.test>' {SUITE}"),
            ),
            ("reader", format!("{forge} upload-ref {MAIN} {repo}")),
            ("primary", format!("{receive} {root}/primary.git")),
            ("backup", format!("{receive} {root}/backup.git")),
        ],
    )
}

fn submit(f: &Fixture, host: &ssh::Loopback) -> String {
    let remote = |args: &[&str]| {
        let reply = git_command(f.scratch.path(), f.db.run())
            .args(args)
            .env("GIT_SSH_COMMAND", host.command("agent").join(" "))
            .env("GIT_SSH_VARIANT", "simple")
            .output()
            .unwrap();
        assert!(reply.status.success(), "{reply:?} {}", host.log());
    };
    remote(&["clone", URL, "checkout"]);
    f.git(&["-C", "checkout", "switch", "-c", "work/topic"]);
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(f.scratch.join("checkout/tests/start.sh"))
        .unwrap();
    writeln!(
        file,
        "\n# Exercise the real bootstrap preflight in the disposable repository."
    )
    .unwrap();
    f.git(&["-C","checkout","commit","-m","Qualification fixture\n\nReviewed-by: agy/gemini-4-neon-high\nReview-effort: high\nChecks: synthetic review record","--","tests/start.sh"]);
    let tip = f.git(&["-C", "checkout", "rev-parse", "HEAD"]);
    remote(&["-C", "checkout", "push", "origin", "HEAD"]);
    assert_eq!(f.run(&["inbox", "repo"]), format!("4 {TOPIC} {tip}\n"));
    format!("4:{tip}")
}

fn check(
    f: &Fixture,
    host: &ssh::Loopback,
    base: &str,
    pin: &str,
) -> (Plan, [(String, String); 2]) {
    let (_scratch, mut paths) = inputs(f);
    for dir in [&paths[4], &paths[5]] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    mirror::bare(f, "trusted", "sha1");
    f.git(&["-C", "trusted", "remote", "add", "origin", URL]);
    f.git(&[
        "-C",
        "trusted",
        "config",
        "core.sshCommand",
        &host.command("reader").join(" "),
    ]);
    f.git(&["-C", "trusted", "config", "ssh.variant", "simple"]);
    paths[1] = f
        .scratch
        .join("trusted/objects")
        .to_str()
        .unwrap()
        .to_owned();
    let worker = |op: &str| {
        let mut cmd = f.command(&["worker", op]);
        cmd.env("HOME", f.scratch.path()).env_remove("TD_FORGE_RUN");
        cmd
    };
    assert!(worker("enable")
        .args(["1", SUITE])
        .args(&paths)
        .arg("--connect")
        .args(host.command("worker-key"))
        .args([HOST, "ready"])
        .status()
        .unwrap()
        .success());
    let _service = schedule::Service(worker("serve").spawn().unwrap());
    wait_for(|| !f.run(&["candidate-log", "repo", TOPIC, pin]).is_empty());
    let plan = schedule::latest(f, pin);
    let report = |context: &str, needle: &str| {
        let mut receipt = None;
        wait_for(|| {
            let log = f.run(&["job-log", "repo", TOPIC, pin, context]);
            let fields = log.split_whitespace().collect::<Vec<_>>();
            let [_, job, _, _, state, evidence] = fields.as_slice() else {
                return false;
            };
            if *state == "running" {
                return false;
            }
            let report = f.run(&["check-report", "repo", job]);
            assert!(
                *state == "pass" && report.contains(needle),
                "{log}\n{report}"
            );
            assert_eq!(
                report.as_bytes(),
                fs::read(Path::new(&paths[5]).join(evidence)).unwrap()
            );
            if context == plan.context {
                assert!(report.contains("PASS: publish bootstraps"), "{report}");
            }
            receipt = Some(((*job).to_owned(), (*evidence).to_owned()));
            true
        });
        receipt.unwrap()
    };
    let full = report(&plan.context, "READY:");
    let record = report(&plan.ticket, "RECORD OK:");
    assert!(worker("disable").status().unwrap().success());
    wait_for(|| worker("status").output().unwrap().stdout == b"disabled\n");
    assert_eq!(f.git(&["-C", "trusted", "rev-parse", MAIN]), base);
    f.reject(&plan.land());
    f.run(&[
        "approve",
        "repo",
        &plan.ticket,
        &plan.tip,
        "1",
        &full.1,
        "1",
        &record.1,
    ]);
    f.run(&plan.land());
    (plan, [full, record])
}

#[test]
#[ignore = "set TD_FORGE_QUALIFY=1 and TD_FORGE_SSH_BIN on a td checkout"]
fn qualify_td() {
    if std::env::var_os("TD_FORGE_QUALIFY").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    let mut f = Fixture::new("sha1");
    let base = seed(&f);
    let host = endpoint(&f);
    let pin = submit(&f, &host);
    let (plan, receipts) = check(&f, &host, &base, &pin);
    let publish = |f: &Fixture, name: &str, operation: &[&str], ok: bool| {
        let result = f
            .command(operation)
            .arg("--")
            .args(host.command(name))
            .args([HOST, "publish"])
            .output()
            .unwrap();
        assert_eq!(
            result.status.success(),
            ok,
            "{operation:?} {result:?} {}",
            host.log()
        );
    };
    for name in ["primary", "backup"] {
        publish(
            &f,
            name,
            &["add-mirror", "repo", name, &plan.ticket, &plan.tip, "-"],
            true,
        );
    }
    mirror::bare(&f, "primary.git", "sha1");
    publish(&f, "backup", &["publish-queue", "repo", "backup"], false);
    assert!(f
        .run(&["mirror-status", "repo", "backup"])
        .contains(" retry "));
    publish(&f, "primary", &["publish-queue", "repo", "primary"], true);
    assert_eq!(f.git(&["-C", "primary.git", "rev-parse", MAIN]), plan.tip);
    f.db.restore(f.scratch.path());
    for (job, digest) in receipts {
        let bytes = f.command(&["check-report", "repo", &job]).output().unwrap();
        assert!(bytes.status.success());
        assert_eq!(
            Id::Sha256(Sha256::digest(&bytes.stdout)).to_string(),
            digest
        );
    }
    mirror::bare(&f, "backup.git", "sha1");
    for name in ["primary", "backup"] {
        let cmd = ["publish-queue", "repo", name];
        publish(&f, name, &cmd, false);
        let row = f.run(&["mirror-status", "repo", name]);
        assert!(row.starts_with(&format!("{name} restore ")));
        let token = row.split_whitespace().last().unwrap();
        publish(&f, name, &["resume-mirror", "repo", name, token], true);
        let status = || f.run(&["mirror-status", "repo", name]);
        let before = status();
        assert!(
            before.starts_with(if name == "primary" {
                "primary current "
            } else {
                "backup retry "
            }),
            "{before}"
        );
        publish(&f, name, &cmd, true);
        let after = status();
        assert!(
            after.starts_with(&format!("{name} current "))
                && after.split_whitespace().nth(3) == Some(plan.tip.as_str()),
            "{after}"
        );
        let repo = format!("{name}.git");
        assert_eq!(f.git(&["-C", &repo, "rev-parse", MAIN]), plan.tip);
        f.git(&["-C", &repo, "fsck", "--strict"]);
    }
}
