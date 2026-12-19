//! Opt-in qualification against a committed td tree and stock Git peers.
use super::*;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;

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
    f.run(&["set-builder", "repo", "workstation", "0", "30", "1"]);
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
                "laptop-key",
                format!("{forge} serve-ready {repo} laptop 'Scheduler <s@example.test>' {SUITE}"),
            ),
            (
                "workstation-key",
                format!(
                    "{forge} serve-ready {repo} workstation 'Scheduler <s@example.test>' {SUITE}"
                ),
            ),
            ("laptop-reader", format!("{forge} upload-ref {MAIN} {repo}")),
            (
                "workstation-reader",
                format!("{forge} upload-ref {MAIN} {repo}"),
            ),
            ("primary", format!("{receive} {root}/primary.git")),
            ("backup", format!("{receive} {root}/backup.git")),
        ],
    )
}

fn build_changes(f: &Fixture) {
    // These paths describe the sample submission, not crate dependencies.
    for entry in include_str!("qualify-build.txt")
        .trim_end()
        .split("\n---\n")
    {
        let (path, test) = entry.split_once('\n').unwrap();
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(f.scratch.join("checkout").join(path))
            .unwrap();
        writeln!(file, "{test}").unwrap();
    }
}

fn bootstrap(f: &Fixture) {
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(f.scratch.join("checkout/tests/start.sh"))
        .unwrap();
    writeln!(
        file,
        "\n# Exercise the real bootstrap preflight in the disposable repository."
    )
    .unwrap();
    if std::env::var_os("TD_FORGE_KVM").is_some() {
        file.write_all(br#"
grep -qx ID=td /etc/os-release
grep -qx td-ready /proc/sys/kernel/hostname
echo "guest hostname verified"
test ! -e /usr
test ! -e /dev/kvm
printf '%s\n' 'fn main() {
    let line = "~".repeat(4095);
    for _ in 0..512 { println!("{line}"); }
    println!("native guest toolchain ok");
}' > "$work/probe.rs"
/toolchain/bin/rustc --target x86_64-unknown-linux-gnu -C linker=/bin/cc "$work/probe.rs" -o "$work/probe"
"$work/probe"
(cd "$root" && /tools/td-builder check list-gates > "$work/gates")
test -s "$work/gates"
echo "native guest builder provisioned"
"#).unwrap();
    }
}

fn submit(f: &Fixture, host: &ssh::Loopback, build: bool) -> String {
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
    if build {
        build_changes(f);
    } else {
        bootstrap(f);
    }
    let message = "Qualification fixture\n\nReviewed-by: agy/gemini-4-neon-high\n\
                   Review-effort: high\nChecks: synthetic review record";
    f.git(&["-C", "checkout", "commit", "-am", message]);
    let tip = f.git(&["-C", "checkout", "rev-parse", "HEAD"]);
    remote(&["-C", "checkout", "push", "origin", "HEAD"]);
    assert_eq!(f.run(&["inbox", "repo"]), format!("4 {TOPIC} {tip}\n"));
    format!("4:{tip}")
}

fn worker(f: &Fixture, name: &str, op: &str) -> Command {
    let mut cmd = f.command(&["worker", op]);
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", f.scratch.join(name));
    cmd
}

fn summary(f: &Fixture, name: &str) -> String {
    let result = worker(f, name, "summary").output().unwrap();
    assert!(result.status.success(), "{result:?}");
    String::from_utf8(result.stdout).unwrap()
}

fn enroll(f: &Fixture, host: &ssh::Loopback, name: &str, paths: &[String; 6]) -> schedule::Service {
    let [builder, _, sources, tools, scratch, _] = paths;
    let home = f.scratch.join(name);
    let reports = home.join("reports");
    let jobs = Path::new(scratch).join(name);
    for dir in [&home, &reports, &jobs] {
        fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    let mirror = format!("{name}/main.git");
    mirror::bare(f, &mirror, "sha1");
    f.git(&["-C", &mirror, "remote", "add", "origin", URL]);
    f.git(&[
        "-C",
        &mirror,
        "config",
        "core.sshCommand",
        &host.command(&format!("{name}-reader")).join(" "),
    ]);
    f.git(&["-C", &mirror, "config", "ssh.variant", "simple"]);
    assert!(worker(f, name, "enable")
        .args(["1", SUITE, builder])
        .arg(home.join("main.git/objects"))
        .args([sources, tools])
        .arg(jobs)
        .arg(reports)
        .args(
            std::env::var_os("TD_FORGE_KVM")
                .into_iter()
                .flat_map(|path| ["--kvm".into(), path])
        )
        .arg("--connect")
        .args(host.command(&format!("{name}-key")))
        .args([HOST, "ready"])
        .status()
        .unwrap()
        .success());
    schedule::Service(worker(f, name, "serve").spawn().unwrap())
}

fn check_report(f: &Fixture, job: &str) -> Vec<u8> {
    let out = f.command(&["check-report", "repo", job]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn check(
    f: &Fixture,
    host: &ssh::Loopback,
    base: &str,
    build: bool,
) -> (Plan, [(String, String); 2]) {
    let (_scratch, mut paths) = inputs(f);
    if build {
        paths[2] = std::env::var("TD_FORGE_SOURCES").unwrap();
    }
    // Start the lower priority machine first. It also wins a tie by name.
    let mut laptop = enroll(f, host, "laptop", &paths);
    let mut desktop = enroll(f, host, "workstation", &paths);
    wait_for(|| f.run(&["builder-status", "repo"]) == "laptop 1 0\nworkstation 1 0\n");

    // Stall the mirror refresh after dispatch so disable reliably drains
    // a live assignment and leaves the next stage for the laptop.
    let lock = File::open(f.scratch.join("workstation/main.git")).unwrap();
    lock.lock().unwrap();
    let pin = submit(f, host, build);
    let marker = f.scratch.join("workstation/.td-forge-worker/slot-1");
    wait_for(|| fs::metadata(&marker).is_ok_and(|m| m.len() == 64));
    let assigned = fs::read_to_string(marker).unwrap();
    assert_eq!(
        summary(f, "workstation"),
        format!("running 1\nslot 1 {assigned}\n")
    );
    assert_eq!(
        f.run(&["job-builder", "repo", &assigned]),
        "workstation 1 1\n"
    );
    assert!(worker(f, "workstation", "disable")
        .status()
        .unwrap()
        .success());
    assert_eq!(
        summary(f, "workstation"),
        format!("draining 1\nslot 1 {assigned}\n")
    );
    drop(lock);
    let plan = schedule::latest(f, &pin);
    let report = |name: &str, context: &str, needle: &str, service: &mut schedule::Service| {
        let mut receipt = None;
        let long = build && context == plan.context;
        let started = std::time::Instant::now();
        wait_for_secs(if long { 2 * 3600 + 300 } else { 300 }, || {
            let exited = service.0.try_wait().unwrap();
            let log = f.run(&["job-log", "repo", TOPIC, &pin, context]);
            let fields = log.split_whitespace().collect::<Vec<_>>();
            let [attempt, job, ticket, stage, state, evidence] = fields.as_slice() else {
                return false;
            };
            assert_eq!(*attempt, "1");
            assert_eq!(*ticket, plan.ticket);
            assert_eq!(
                *stage,
                if context == plan.context {
                    "full"
                } else {
                    "record"
                }
            );
            if *state == "running" {
                assert!(exited.is_none(), "{name} exited before reporting {job}");
                if long {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
                return false;
            }
            let bytes = check_report(f, job);
            let tail = review::get(&mut review::request(f, &format!("log={job}")), 200);
            assert!(
                tail.contains("Stream closed") && tail.contains(needle),
                "{tail}"
            );
            if !long && std::env::var_os("TD_FORGE_KVM").is_some() {
                let boot =
                    review::get(&mut review::request(f, &format!("log={job}&offset=0")), 200);
                assert!(boot.contains("Linux version"), "{boot}");
                assert!(tail.contains("Power down"), "{tail}");
                assert!(!tail.contains("output omitted"), "{tail}");
                if !build && context == plan.context {
                    // Read the entire burst through private review, including
                    // page boundaries, without assuming how SSH grouped it.
                    let mut body = String::new();
                    let mut page = boot;
                    for offset in (32768..=4 << 20).step_by(32768) {
                        let (_, log) = page.rsplit_once("<code>").unwrap();
                        body.push_str(log.split_once("</code>").unwrap().0);
                        if !page.contains(">Later</a>") {
                            break;
                        }
                        let url = format!("log={job}&offset={offset}");
                        page = review::get(&mut review::request(f, &url), 200);
                    }
                    assert!(body.contains("PASS: publish bootstraps"));
                    assert!(body.contains("guest hostname verified"), "{tail}");
                    let burst = "~".repeat(4095);
                    assert_eq!(body.matches(&burst).count(), 512);
                }
            }
            // The bounded tail can start inside a UTF-8 sequence.
            let report = String::from_utf8_lossy(&bytes);
            eprintln!("{name} {stage} {state} after {:?}", started.elapsed());
            assert!(
                *state == "pass" && report.contains(needle),
                "{log}\n{report}"
            );
            assert_eq!(
                bytes,
                fs::read(f.scratch.join(name).join("reports").join(evidence)).unwrap()
            );
            if long {
                // The early Cargo output exceeds the retained tail.
                for check in ["td-update", "td-portal-test"] {
                    let pass = format!("================ recipe-check {check}#1: PASS (");
                    assert!(
                        report.lines().any(|line| line
                            .strip_prefix(&pass)
                            .is_some_and(|span| span.starts_with(|c: char| c.is_ascii_digit()))),
                        "missing fresh {check} verdict\n{report}"
                    );
                }
                assert!(report.contains("PASS: recipe-rs"), "{report}");
            } else if context == plan.context {
                if std::env::var_os("TD_FORGE_KVM").is_some() {
                    assert!(
                        report.contains("native guest builder provisioned"),
                        "{report}"
                    );
                } else {
                    assert!(report.contains("PASS: publish bootstraps"), "{report}");
                }
            }
            receipt = Some(((*job).to_owned(), (*evidence).to_owned()));
            true
        });
        receipt.unwrap()
    };
    let full = report("workstation", &plan.context, "READY:", &mut desktop);
    assert_eq!(full.0, assigned);
    expect_off(desktop);
    let record = report("laptop", &plan.ticket, "RECORD OK:", &mut laptop);
    assert_eq!(f.run(&["job-builder", "repo", &record.0]), "laptop 1 2\n");
    assert_eq!(
        fs::read(f.scratch.join("laptop/reports").join(&full.1)).unwrap(),
        check_report(f, &full.0)
    );
    assert!(worker(f, "laptop", "disable").status().unwrap().success());
    expect_off(laptop);
    for name in ["workstation", "laptop"] {
        assert_eq!(summary(f, name), "disabled 1\n");
        expect_off(schedule::Service(worker(f, name, "serve").spawn().unwrap()));
        assert_eq!(
            f.git(&["-C", &format!("{name}/main.git"), "rev-parse", MAIN]),
            base
        );
    }
    wait_for(|| f.run(&["builder-status", "repo"]) == "laptop 0 0\nworkstation 0 0\n");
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
#[ignore = "set TD_FORGE_QUALIFY=1 or build and TD_FORGE_SSH_BIN on a td checkout"]
fn qualify_td() {
    let build = match std::env::var("TD_FORGE_QUALIFY").as_deref() {
        Ok("1") => false,
        Ok("build") => {
            for input in ["TD_FORGE_KVM", "TD_FORGE_SOURCES"] {
                let path = std::path::PathBuf::from(std::env::var_os(input).unwrap_or_default());
                assert!(path.is_absolute() && path.is_dir(), "invalid {input}");
            }
            true
        }
        _ => return,
    };
    let mut f = Fixture::new("sha1");
    let base = seed(&f);
    let host = endpoint(&f);
    let (plan, receipts) = check(&f, &host, &base, build);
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
        review::get(&mut review::request(&f, &format!("log={job}")), 404);
        let bytes = check_report(&f, &job);
        assert_eq!(Id::Sha256(Sha256::digest(&bytes)).to_string(), digest);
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
