use super::*;

#[path = "qualify.rs"]
mod qualify;

pub(super) fn inputs(f: &Fixture) -> (TempDir, [String; 6]) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let builder = root.join("target/release/td-builder");
    let scratch = TempDir::new_in(&root.join("target/release"), "ready-test").unwrap();
    let builder = builder.canonicalize().unwrap();
    let base = f.scratch.path().join(".git/objects");
    let cache = f.scratch.path().join("sources");
    let reports = f.scratch.path().join("reports");
    fs::create_dir(&cache).unwrap();
    fs::create_dir(&reports).unwrap();
    let rustc = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    assert!(rustc.status.success());
    let tools = std::path::PathBuf::from(String::from_utf8(rustc.stdout).unwrap().trim());
    let alias = scratch.join("link");
    std::os::unix::fs::symlink(scratch.path(), &alias).unwrap();
    let name = "jobs".repeat(32);
    fs::create_dir(scratch.join(&name)).unwrap();
    (
        scratch,
        [builder, base, cache, tools, alias.join(name), reports]
            .map(|p| p.to_str().unwrap().to_string()),
    )
}

/// The guest kit, or a line that the harness does not capture: without one
/// the test passes and has shown nothing.
fn guest_kit() -> Option<String> {
    use std::io::Write as _;
    let kit = std::env::var("TD_FORGE_KVM").ok();
    if kit.is_none() {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("guest test");
        // One write, as other tests report beside it.
        let line = format!("SKIPPED {name}: TD_FORGE_KVM names no guest kit\n");
        std::io::stderr().write_all(line.as_bytes()).unwrap();
    }
    kit
}

/// A push that a small slot leaves to the others.
fn code(f: &Fixture) -> String {
    fs::write(f.scratch.path().join("notes.rs"), "// Notes\n").unwrap();
    f.git(&["add", "notes.rs"]);
    f.git(&["commit", "-m", "notes\n\nChecks: none"]);
    f.push()
}

fn docs(f: &Fixture, pass: bool) -> String {
    fs::write(f.scratch.path().join("notes.md"), "Notes\n").unwrap();
    f.git(&["add", "notes.md"]);
    let msg = if pass {
        "docs: notes\n\nChecks: prose checked"
    } else {
        "missing record"
    };
    f.git(&["commit", "-m", msg]);
    f.push()
}

#[test]
#[ignore = "requires host Git"]
fn isolated_ready_and_record() {
    for (format, pass, tool) in [
        ("sha1", true, false),
        ("sha256", false, false),
        ("sha1", false, true),
    ] {
        let (f, base) = start(format, "split");
        let (_guard, [builder, objects, cache, tools, scratch, reports]) = inputs(&f);
        let seed = f.scratch.join("snapshot");
        fs::create_dir(Path::new(&cache).join("crate-vendor")).unwrap();
        for dir in ["seed-store", "seed-db", "build-cache"] {
            fs::create_dir_all(seed.join(dir)).unwrap();
        }
        if tool {
            submitted_tool(&f, "pass");
        }
        let tip = docs(&f, pass);
        let plan = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
        // run-check clears the transport environment. Configure the
        // worker's tool search path explicitly, as on a remote host.
        let env = td_fs::executable_on_path("env").unwrap();
        let bins = ["git", "cp", "sh"].map(|name| td_fs::executable_on_path(name).unwrap());
        let mut profiles = Vec::new();
        for parent in bins.iter().filter_map(|p| p.parent()) {
            if !profiles.contains(&parent) {
                profiles.push(parent);
            }
        }
        let dirs = std::env::join_paths(profiles).unwrap();
        let path = format!("PATH={}", dirs.to_str().unwrap());
        let cmd = [
            "run-check",
            "repo",
            SUITE,
            "--",
            env.to_str().unwrap(),
            &path,
            SERVER,
            "ready-runner",
            SUITE,
            &builder,
            &objects,
            &cache,
            &tools,
            &scratch,
            &reports,
            "--build-cache",
            seed.to_str().unwrap(),
        ];
        for stage in if pass {
            vec!["full", "record"]
        } else {
            vec!["full"]
        } {
            let result = f.run(&cmd);
            let [id, verdict, digest]: [&str; 3] = result
                .split_whitespace()
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            assert_eq!(verdict, if pass { "pass" } else { "fail" });
            let bytes = fs::read(Path::new(&reports).join(digest)).unwrap();
            assert_eq!(Id::Sha256(Sha256::digest(&bytes)).to_string(), digest);
            let log = String::from_utf8_lossy(&bytes);
            assert_eq!(
                log.contains("this branch changes the check tool"),
                tool && !pass,
                "{log}"
            );
            if tool && !pass {
                assert!(log.contains("builder/src/main.rs"), "{log}");
                assert!(!log.contains("branch td-builder (advisory)"), "{log}");
                assert!(!log.contains("branch_only"), "{log}");
                assert!(!log.contains("advisory manifest"), "{log}");
            }
            assert_eq!(
                log.contains("td-forge: seeded private build cache"),
                stage == "full"
            );
            assert_eq!(
                log.contains("td-forge: seeded private vendor sets"),
                stage == "full"
            );
            assert!(
                log.contains(&format!("{id} {stage} {}", plan.ticket)),
                "{log}"
            );
            assert!(
                log.contains(if !pass {
                    "NOT READY:"
                } else if stage == "full" {
                    "READY:"
                } else {
                    "RECORD OK:"
                }),
                "{log}"
            );
        }
        assert!(f.run(&cmd).is_empty());
        f.reject(&plan.land());
    }
}

fn submitted_tool(f: &Fixture, advisory: &str) {
    let builder = f.scratch.join("builder");
    fs::create_dir_all(builder.join("src")).unwrap();
    fs::write(
        builder.join("Cargo.toml"),
        "[package]\nname = \"td-builder\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        builder.join("Cargo.lock"),
        "version = 4\n[[package]]\nname = \"td-builder\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let source = r#"
        fn main() {
            assert_eq!(std::env::args().skip(1).collect::<Vec<_>>(), ["gate-crates", "recheck"]);
            assert_eq!(std::env::var("TD_CHECK_FORGE").unwrap(), "1");
            assert_eq!(std::env::var("TD_CHECK_FULL").unwrap(), "1");
            assert!(!std::path::Path::new("../main-only").exists());
            assert_eq!(std::fs::read_to_string("../failed").unwrap(),
                "cargo test --frozen --manifest-path td-a/Cargo.toml\n");
            eprintln!("test branch_only ... FAILED");
            std::fs::create_dir_all(".td-build-cache").unwrap();
            std::fs::write(".td-build-cache/forge-answers", "advisory answer").unwrap();
            /* outcome */
        }
    "#;
    let source = match advisory {
        "build failed" => String::from("fn main() {"),
        "fail" => source.replace("/* outcome */", "std::process::exit(1);"),
        _ => source.to_owned(),
    };
    fs::write(builder.join("src/main.rs"), source).unwrap();
    f.git(&["add", "builder"]);
}

#[test]
#[ignore = "requires host Git and Linux host sandbox"]
fn a_solo_second_failure_compares_only_failed_steps() {
    for advisory in ["pass", "fail", "build failed"] {
        let (f, base) = start("sha1", "split");
        let (_guard, mut args) = inputs(&f);
        submitted_tool(&f, advisory);
        let tip = docs(&f, true);
        let plan = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
        let first = f.run(&["claim-check", "repo", SUITE]);
        let line = format!(
            "{} 2 1 {SUITE} alone\n",
            first.trim_end().strip_suffix(" 1 0 -").unwrap()
        );
        let bundle = f
            .command(&["candidate-bundle", "repo", &plan.ticket])
            .output()
            .unwrap();
        assert!(bundle.status.success());

        // Use the normal host sandbox and a small stand-in for main's ready.
        let wrapper = f.scratch.join("main-builder");
        let src = wrapper.with_extension("rs");
        fs::write(
            &src,
            format!(
                r#"
            use std::os::fd::AsFd;
            use std::os::unix::process::CommandExt;
            fn main() {{
                let args: Vec<_> = std::env::args().skip(1).collect();
                if args[0] == "host-sandbox" {{
                    panic!("{{}}", std::process::Command::new({:?}).args(args).exec());
                }}
                assert_eq!(args[0], "ready");
                std::fs::write("../main-only", "private").unwrap();
                let fd = std::io::stdin().as_fd().try_clone_to_owned().unwrap();
                std::io::copy(&mut std::fs::File::open("/sources/manifest").unwrap(),
                    &mut std::fs::File::from(fd)).unwrap();
                std::process::exit(1);
            }}
        "#,
                args[0]
            ),
        )
        .unwrap();
        assert!(Command::new("rustc")
            .arg(&src)
            .arg("-o")
            .arg(&wrapper)
            .status()
            .unwrap()
            .success());
        args[0] = wrapper.to_str().unwrap().to_owned();
        let builder = Id::Sha256(Sha256::digest(&fs::read(&wrapper).unwrap()));
        let tree = line.split(' ').nth(9).unwrap();
        let fail =
            "cargo\tcargo test --frozen --manifest-path td-a/Cargo.toml\tfail\t-\t1\t-\tthis\n";
        let manifest = format!("td-ready-manifest 1\ntree {tree}\nagainst {base}\nbuilder {builder}\nrecorder {SUITE}\n\
            cargo\tcargo test --frozen --workspace\tpass\t-\t1\t-\tthis\n\
            {fail}{fail}preflight\tcargo-test\tfail\t-\t1\t-\tthis\nend 4 0\n");
        fs::write(Path::new(&args[2]).join("manifest"), &manifest).unwrap();
        let output = direct(&f, &args, &line, &bundle.stdout);
        assert!(output.status.success(), "{output:?}");
        let reply = std::str::from_utf8(&output.stdout).unwrap();
        let [_, verdict, digest]: [&str; 3] = reply
            .split_whitespace()
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        assert_eq!(verdict, "fail");
        let log = fs::read_to_string(Path::new(&args[5]).join(digest)).unwrap();
        assert!(log.contains(&manifest), "{log}");
        assert!(
            log.contains(&format!("branch td-builder (advisory): {advisory}")),
            "{log}"
        );
        assert!(!log.contains("branch_only"), "{log}");
    }
}

/// What an agent's list of checks begins with.
const CHECKS: &str = "# branch push:tip state full full-job result result-job place after\n";

fn as_agent(f: &Fixture, actor: &str, line: &str) -> std::process::Output {
    f.command(&["ssh", "repo", "td.git", actor])
        .env("SSH_ORIGINAL_COMMAND", line)
        .output()
        .unwrap()
}

fn agent_reads_its_checks(f: &Fixture, format: &str, pass: bool, tip: &str) {
    let mode = if format == "sha1" {
        "trusted-sha1"
    } else {
        "write"
    };
    f.run(&["set-agent", "repo", "alpha", "0", TOPIC, mode]);
    let other = "refs/heads/work/other";
    f.run(&["set-agent", "repo", "beta", "0", other, mode]);
    let ask = |actor: &str, line: &str| {
        let r = as_agent(f, actor, line);
        assert!(r.status.success(), "{line}: {r:?}");
        String::from_utf8(r.stdout).unwrap()
    };
    let refuse = |actor: &str, line: &str, why: &str| {
        let r = as_agent(f, actor, line);
        let error = String::from_utf8(r.stderr).unwrap();
        assert!(!r.status.success() && r.stdout.is_empty(), "{line}");
        assert!(error.contains(why), "{line}: {error}");
    };
    let list = ask("alpha", "checks td.git");
    let row = list.strip_prefix(CHECKS).unwrap().trim_end_matches('\n');
    let fields: Vec<_> = row.split(' ').collect();
    let [branch, pin, state, full, full_job, record, record_job, place, below]: [&str; 9] =
        fields.try_into().unwrap();
    assert_eq!((branch, pin), (TOPIC, format!("3:{tip}").as_str()));
    assert_eq!((place, below), ("-", "-"));
    let verdict = if pass { "pass" } else { "fail" };
    assert_eq!((state, full), (verdict, verdict));
    let mut jobs = vec![(full_job, "full", if pass { "READY:" } else { "NOT READY:" })];
    if pass {
        assert_eq!(record, "pass");
        jobs.push((record_job, "record", "RECORD OK:"));
    } else {
        assert_eq!((record, record_job), ("unchecked", "-"));
    }
    let missing = "no check output for this job";
    for (job, stage, words) in jobs {
        let line = format!("check-output td.git {job}");
        let held = f.held();
        let output = ask("alpha", &line);
        assert!(f.held() == held, "{line} changed a file");
        let head = format!("{verdict} {stage} {TOPIC} 3:{tip} ");
        assert!(output.starts_with(&head), "{output}");
        assert!(output.contains(words), "{output}");
        // Plain output, retained whole: both lengths are the text's own.
        let (line_one, text) = output.split_once('\n').unwrap();
        let lengths = line_one.strip_prefix(&head).unwrap();
        if !text.contains("\\x") {
            assert_eq!(lengths, format!("{0} {0}", text.len()));
        }
        assert!(output
            .bytes()
            .all(|b| matches!(b, b'\t' | b'\n' | b' '..=b'~')));
        // So does a key that may not write the branch.
        assert_eq!(ask("beta", &line), output);
        refuse("gamma", &line, "access denied");
    }
    assert_eq!(ask("beta", "checks td.git"), CHECKS);
    assert_eq!(ask("beta", "checks td.git all"), list);
    refuse("gamma", "checks td.git", "access denied");
    let unknown = format!("check-output td.git {EVIDENCE}");
    refuse("alpha", &unknown, missing);
    for line in [
        "checks",
        "checks other.git",
        "checks td.git more",
        "check-output td.git",
        "check-output td.git short",
        &format!("{unknown} more"),
        &format!("check-report td.git {full_job}"),
        "queue td.git",
    ] {
        refuse("alpha", line, "usage: ");
    }
    f.run(&["set-agent", "repo", "alpha", "1", TOPIC, "off"]);
    refuse("alpha", "checks td.git", "access denied");
    refuse(
        "alpha",
        &format!("check-output td.git {full_job}"),
        "access denied",
    );
}

#[test]
#[ignore = "requires Linux host sandbox"]
fn profile_provides_env_without_an_fhs_bin_directory() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let scratch = TempDir::new_in(&root.join("target/release"), "guix-job").unwrap();
    let mut cmd = Command::new(root.join("target/release/td-builder"));
    cmd.current_dir(scratch.path())
        .env_clear()
        .args(["host-sandbox", "--job-cwd"]);
    // Keep the loader and libraries, but no /bin or /usr/bin fallback.
    for dir in ["/lib", "/lib64", "/usr/lib", "/usr/lib64", "/td/store"] {
        if Path::new(dir).is_dir() {
            cmd.args(["--store-item-at", dir, dir]);
        }
    }
    let env = td_fs::executable_on_path("env").unwrap();
    let real = env.canonicalize().unwrap();
    let profile = if real.starts_with("/gnu/store") {
        cmd.args(["--store-item-at", "/gnu/store", "/gnu/store"]);
        real.parent().unwrap()
    } else {
        cmd.arg("--store-item-at")
            .arg(env)
            .arg("/gnu/store/test-profile/bin/env");
        Path::new("/gnu/store/test-profile/bin")
    };
    let mut buf = [0; 4096];
    let path = crate::job_runtime::search(&mut buf, std::iter::once(profile)).unwrap();
    assert!(path.ends_with(profile.to_str().unwrap()));
    cmd.env("PATH", path);
    let output = cmd.args(["--", "env"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let vars = String::from_utf8(output.stdout).unwrap();
    assert!(vars.lines().any(|v| v == "HOME=/job/home"), "{vars}");
    assert!(
        vars.lines().any(|v| v.strip_prefix("PATH=") == Some(path)),
        "{vars}"
    );
}

#[test]
#[ignore = "requires Linux host sandbox"]
fn direct_job_sandbox_omits_host_environment() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let scratch = TempDir::new_in(&root.join("target/release"), "job-test").unwrap();
    let mut cmd = Command::new(root.join("target/release/td-builder"));
    cmd.current_dir(scratch.path())
        .env_clear()
        .env("HOME", root)
        .env("TD_CHECK_HOST_RUNTIME", root)
        .args(["host-sandbox", "--job-cwd"]);
    for key in [
        "TERM",
        "USER",
        "LOGNAME",
        "TD_CHECK_TEST",
        "TD_DAEMON_SOCKET",
    ] {
        cmd.env(key, "outside");
    }
    crate::job_runtime::configure(&mut cmd).unwrap();
    let output = cmd.args(["--", "env"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let vars = String::from_utf8(output.stdout).unwrap();
    assert!(vars.lines().any(|v| v == "HOME=/job/home"), "{vars}");
    assert!(vars.lines().any(|v| v == "TMPDIR=/tmp"), "{vars}");
    assert!(!vars.contains("outside"), "{vars}");
}

#[test]
#[ignore = "requires host Git"]
fn selected_code_runs_with_only_private_writes() {
    let (f, base) = start("sha1", "candidate");
    let (_guard, [builder, objects, cache, tools, scratch, reports]) = inputs(&f);
    let root = f.scratch.path();
    f.git(&[
        "clone",
        "--bare",
        "--single-branch",
        "--no-local",
        "-b",
        "main",
        ".",
        "base.git",
    ]);
    let objects = Path::new(&objects)
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("base.git/objects")
        .to_string_lossy()
        .into_owned();
    fs::write(Path::new(&cache).join("input"), "warm").unwrap();
    let vendored = Path::new(&cache).join("crate-vendor/test/vendor");
    fs::create_dir_all(&vendored).unwrap();
    fs::write(vendored.join("input.crate"), "archive").unwrap();
    fs::write(Path::new(&reports).join("private"), "outside").unwrap();
    for d in ["ci", "tests"] {
        fs::create_dir(root.join(d)).unwrap();
    }
    for path in [
        "start",
        "build-vm",
        "build-iso",
        "build-server-image",
        "test-iso",
        "publish",
        "host-preflight.sh",
        "install-fonts",
        "install-apps",
        "ci/check.sh",
        "tests/host-run.sh",
    ] {
        fs::write(root.join(path), "").unwrap();
    }
    let seed = root.join("snapshot");
    for name in ["build-cache", "seed-store", "seed-db", "check-memo"] {
        fs::create_dir_all(seed.join(name)).unwrap();
        fs::write(seed.join(name).join("fixture"), "clean").unwrap();
    }
    let os_release = Path::new("/etc/os-release").exists();
    fs::write(
        root.join("tests/start.sh"),
        format!(
            r#"rustc -C linker-features=-lld --crate-name probe - -o probe <<'RUST' && ./probe
fn main() {{
    if std::env::args().nth(1).as_deref() == Some("nested") {{
        assert_eq!(std::fs::read("/etc/hosts").unwrap(), b"127.0.0.1 localhost\n");
        assert!(std::fs::read_to_string("/etc/passwd").unwrap().starts_with("builder:"));
        return;
    }}
    assert!(std::env::var_os("TD_FORGE_RUN").is_none());
    assert_eq!(std::env::var("HOME").unwrap(), "/job/home");
    let cwd=std::env::current_dir().unwrap();
    std::fs::create_dir(".daemon-budget-scratch").unwrap();
    let _listener=std::os::unix::net::UnixListener::bind(cwd.join(".daemon-budget-scratch/sock")).unwrap();
    assert_eq!(cwd,std::path::Path::new("/job/repo"));
    assert_eq!(std::path::Path::new("/etc/os-release").exists(),{os_release});
    use std::net::ToSocketAddrs;
    let addresses = ("localhost", 443).to_socket_addrs().unwrap().collect::<Vec<_>>();
    assert!(addresses.iter().any(|a| a.ip() == std::net::Ipv4Addr::LOCALHOST));
    assert!(addresses.iter().all(|a| a.ip().is_loopback()));
    assert_eq!(std::fs::read("/etc/hosts").unwrap(), b"127.0.0.1 localhost\n");
    assert!(std::fs::write("/etc/hosts", "changed").is_err());
    assert!(!std::path::Path::new("../hosts").exists());
    assert!(!std::path::Path::new("../passwd").exists());
    assert!(std::fs::write("/etc/passwd", "changed").is_err());
    // The shell test root binds individual /etc files. Use a Cargo test name
    // so run-capped actually requests that root.
    let nested = cwd.join("probe-0123456789abcdef");
    std::fs::hard_link(std::env::current_exe().unwrap(), &nested).unwrap();
    assert!(std::process::Command::new("/tools/td-builder")
        .env("TD_TEST_TRUSTED_ROOT", "shell")
        .arg("run-capped").arg(nested).arg("nested").status().unwrap().success());
    assert!(!std::path::Path::new("../claim").exists());
    assert!(!std::path::Path::new("../candidate.bundle").exists());
    assert!(std::fs::read_to_string(std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".td/sources/input")).is_ok());
    std::fs::write("Cargo.toml","[workspace]\n").unwrap();
    let cargo=std::env::split_paths(&std::env::var_os("PATH").unwrap()).map(|dir|dir.join("cargo")).find(|bin|bin.is_file()).unwrap();
    assert!(std::process::Command::new(cargo).env_clear().args(["locate-project","--workspace"]).status().unwrap().success());
    assert!(!std::path::Path::new("{reports}/private").exists());
    assert_eq!(std::fs::read_to_string("/sources/input").unwrap(),"warm");
    assert!(std::fs::write("/sources/input","changed").is_err());
    let archive = std::path::Path::new(".td-build-cache/crate-vendor/test/vendor/input.crate");
    assert_eq!(std::fs::read_to_string(archive).unwrap(),"archive");
    std::fs::write(archive,"changed").unwrap();
    let source = "/sources/crate-vendor/test/vendor/input.crate";
    assert_eq!(std::fs::read_to_string(source).unwrap(),"archive");
    assert!(std::fs::write(source,"changed").is_err());
    let local=std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".td/build-daemon/ladder-shared-v1");
    let lock=std::fs::File::open(local.with_file_name("ladder-shared-v1.lock")).unwrap();
    assert!(matches!(lock.try_lock(),Err(std::fs::TryLockError::WouldBlock)));
    lock.try_lock_shared().unwrap();
    for name in ["build-cache","seed-store","seed-db"] {{
        let copy=local.join(name).join("fixture");
        assert_eq!(std::fs::read_to_string(&copy).unwrap(),"clean");
        std::fs::write(copy,"private").unwrap();
        let original=std::path::Path::new("/warm").join(name).join("fixture");
        assert!(std::fs::write(&original,"changed").is_err());
        assert_eq!(std::fs::read_to_string(original).unwrap(),"clean");
    }}
    assert!(!local.join("check-memo/fixture").exists());
    assert!(!std::path::Path::new("/warm/check-memo/fixture").exists());
    println!("isolated compiled test passed");
}}
RUST
"#
        ),
    )
    .unwrap();
    f.git(&[
        "add",
        "tests",
        "ci",
        "start",
        "build-vm",
        "build-iso",
        "build-server-image",
        "test-iso",
        "publish",
        "host-preflight.sh",
        "install-fonts",
        "install-apps",
    ]);
    f.git(&[
        "commit",
        "-m",
        "exercise the start preflight\n\nChecks: test fixture",
    ]);
    let tip = f.push();
    prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    f.run(&["set-builder", "repo", "warm", "0", "1", "1"]);
    let line = f.run(&[
        "work-ready",
        SUITE,
        "one",
        &builder,
        &objects,
        &cache,
        &tools,
        &scratch,
        &reports,
        "--build-cache",
        seed.to_str().unwrap(),
        "--connect",
        SERVER,
        "serve-ready",
        "repo",
        "warm",
        "Scheduler <s@example.test>",
        SUITE,
    ]);
    assert_eq!(
        fs::read_to_string(seed.join("build-cache/fixture")).unwrap(),
        "clean"
    );
    assert_eq!(
        fs::read_to_string(vendored.join("input.crate")).unwrap(),
        "archive"
    );
    let log = fs::read_to_string(Path::new(&reports).join(line.split_whitespace().last().unwrap()))
        .unwrap();
    assert!(
        line.contains(" pass ") && log.contains("isolated compiled test passed"),
        "{log}"
    );
}

fn direct(f: &Fixture, args: &[String], line: &str, bundle: &[u8]) -> std::process::Output {
    direct_with(f, args, line, bundle, &std::env::var_os("PATH").unwrap())
}

fn direct_with(
    f: &Fixture,
    args: &[String],
    line: &str,
    bundle: &[u8],
    path: &std::ffi::OsStr,
) -> std::process::Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = f
        .command(&["ready-runner", SUITE])
        .env("PATH", path)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    // A runner that refuses the line ends without reading the bundle, maybe
    // before this thread writes it; its exit and output are the verdict.
    let sent = input
        .write_all(line.as_bytes())
        .and_then(|()| input.write_all(bundle));
    if let Err(e) = sent {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
    }
    drop(input);
    child.wait_with_output().unwrap()
}

#[test]
#[ignore = "requires td and a prepared guest kit"]
fn reuse_ready_image() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Some(kit) = guest_kit() else {
        return;
    };
    let (f, base) = start("sha1", "split");
    let (_guard, mut args) = inputs(&f);
    let scratch = Path::new(&args[4]).canonicalize().unwrap();
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    args[4] = scratch.to_str().unwrap().to_owned();
    let mut args = Vec::from(args);
    args.extend(["--kvm".to_owned(), kit]);
    let tip = docs(&f, true);
    let plan = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    let line = f.run(&["claim-check", "repo", SUITE]);
    let bundle = f
        .command(&["candidate-bundle", "repo", &plan.ticket])
        .output()
        .unwrap();
    assert!(bundle.status.success());
    let run = |claim: &str| direct(&f, &args, claim, &bundle.stdout);
    let image = || {
        let entries = fs::read_dir(scratch.join("guest-image"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(entries.len(), 1);
        entries.first().unwrap().path().join("system.raw")
    };
    let full = run(&line);
    let report = |result: &std::process::Output, state: &str| {
        let log = String::from_utf8_lossy(&result.stderr);
        eprint!("{log}");
        assert!(result.status.success() && log.contains(state), "{result:?}");
        let text = std::str::from_utf8(&result.stdout).unwrap();
        let [id, verdict, digest]: [&str; 3] = text
            .split_whitespace()
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        assert_eq!(verdict, "pass", "{text}");
        f.run(&["complete-check", "repo", id, verdict, digest]);
    };
    report(&full, "image=built");
    let before = image().metadata().unwrap();
    let record = f.run(&["claim-check", "repo", SUITE]);
    report(&run(&record), "image=reuse");
    let after = image().metadata().unwrap();
    assert_eq!(
        (before.ino(), before.modified().unwrap()),
        (after.ino(), after.modified().unwrap())
    );
    // Nothing of a job stays but the image, its disk and the downloads.
    let mut left: Vec<_> = fs::read_dir(&scratch)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["guest-image", "landed", "pinned"]);
    fs::set_permissions(image(), fs::Permissions::from_mode(0o600)).unwrap();
    let bad = run(&line);
    assert!(!bad.status.success() && bad.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("changed guest image"),
        "{bad:?}"
    );
}

/// The guest has no network and the snapshot nothing of what main pins.
#[test]
#[ignore = "requires td and a prepared guest kit"]
fn a_guest_has_the_files_its_commit_pins() {
    use std::os::unix::fs::PermissionsExt;
    let Some(kit) = guest_kit() else {
        return;
    };
    let f = Fixture::new("sha1");
    let root = f.scratch.path();
    let sha = |text: &str| Sha256::digest(text.as_bytes());
    let hex = |text: &str| {
        sha(text)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let write = |name: &str, text: &str| {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(
        "recipes/src/debian-root.lock",
        &format!(
            "layer debian-root-layer layer.tar {} 5 https://up.test/layer.tar\n\
             deb debian-root-held held.deb {} 4 https://up.test/held.deb 1\n\
             deb debian-root-tool tool-cli-2.0.0.crate {} 4 https://up.test/tool-cli-2.0.0.crate 1\n\
             deb debian-root-gone gone.deb {} 4 https://up.test/gone.deb 1\n",
            hex("layer"),
            hex("held"),
            hex("tool"),
            hex("gone")
        ),
    );
    let lock = format!(
        "version = 4\n\n[[package]]\nname = \"tool-cli\"\nversion = \"2.0.0\"\n\n\
         [[package]]\nname = \"dep\"\nversion = \"1.0.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
         checksum = \"{}\"\n",
        hex("crate")
    );
    write("crate/Cargo.lock", &lock);
    write("recipes/locks/tool/Cargo.lock", &lock);
    let old = f.git(&["rev-parse", MAIN]);
    f.git(&["add", "-A"]);
    f.git(&["commit", "-m", "pins"]);
    let base = f.git(&["rev-parse", MAIN]);
    f.git(&["bundle", "create", "main.bundle", MAIN]);
    f.run(&["update-refs", "repo", MAIN, &old, "main.bundle"]);
    f.run(&["protect-main", "repo", &base, "0", "candidate", SUITE]);
    f.run(&["fork-ref", "repo", MAIN, &base, TOPIC]);
    f.git(&["checkout", "-b", "work"]);
    let shell = [
        "start",
        "build-vm",
        "build-iso",
        "build-server-image",
        "test-iso",
        "publish",
        "host-preflight.sh",
        "install-fonts",
        "install-apps",
        "ci/check.sh",
        "tests/host-run.sh",
    ];
    for path in shell {
        write(path, "");
    }
    write(
        "tests/start.sh",
        "set -eu\n\
         repo=$PWD set=.td-build-cache/crate-vendor/tool\n\
         cd \"$HOME/.td\"\n\
         test \"$(cat sources/layer.tar) $(cat sources/held.deb)\" = 'layer held'\n\
         test \"$(cat crates/dep-1.0.0.crate)\" = crate\n\
         test \"$(ls \"$repo/$set/vendor\")\" = dep-1.0.0.crate\n\
         test \"$(cat \"$repo/$set/work/tool-cli-2.0.0.crate\")\" = tool\n\
         TD_ROOT=$repo /bin/td-feed warm crate tool-cli 2.0.0 tool > feed 2>&1\n\
         grep 'already warm' feed\n\
         test ! -e sources/gone.deb\n\
         if echo changed > sources/layer.tar; then exit 1; fi\n\
         echo \"pinned files verified\"\n",
    );
    f.git(&["add", "tests", "ci"]);
    f.git(&[&["add"], &shell[..]].concat());
    f.git(&["commit", "-m", "exercise the start preflight\n\nReviewed-by: agy/gemini-4-neon-high\nReview-effort: high\nChecks: test fixture"]);
    let tip = f.push();
    let inbox = f.run(&["inbox", "repo"]);
    let revision = inbox.split_whitespace().next().unwrap();
    let plan = prepare(&f, &format!("{revision}:{tip}"), &base, &tip, "0");

    let (_guard, mut args) = inputs(&f);
    let scratch = Path::new(&args[4]).canonicalize().unwrap();
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    args[4] = scratch.to_str().unwrap().to_owned();
    // An older file under the pinned name, which the guest must not keep.
    fs::write(Path::new(&args[2]).join("layer.tar"), "older").unwrap();
    fs::write(Path::new(&args[2]).join("held.deb"), "held").unwrap();
    let set = Path::new(&args[2]).join("crate-vendor/tool/vendor");
    fs::create_dir_all(&set).unwrap();
    fs::write(set.join("dep-0.9.0.crate"), "stale").unwrap();
    fs::write(
        set.join(".warm-complete"),
        format!("{}\n1\n", hex("old lock")),
    )
    .unwrap();
    let reports = Path::new(&args[5]).to_owned();
    let mut args = Vec::from(args);
    args.extend(["--kvm".to_owned(), kit]);
    for (name, text) in [
        ("layer.tar", "layer"),
        ("dep-1.0.0.crate", "crate"),
        ("tool-cli-2.0.0.crate", "tool"),
    ] {
        write(&format!("stub/web/{name}"), text);
    }
    write(
        "stub/curl",
        "#!/bin/sh\nwhile [ $# -gt 1 ]; do\n[ \"$1\" = -o ] && out=$2\nshift\ndone\n\
         web=${0%/*}/web/${1##*/}\n\
         [ -e \"$web\" ] || { echo 'no such file' >&2; exit 22; }\ncp \"$web\" \"$out\"\n",
    );
    let stub = root.join("stub");
    fs::set_permissions(stub.join("curl"), fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths([stub].into_iter().chain(std::env::split_paths(&path)));
    let line = f.run(&["claim-check", "repo", SUITE]);
    let bundle = f
        .command(&["candidate-bundle", "repo", &plan.ticket])
        .output()
        .unwrap();
    let result = direct_with(&f, &args, &line, &bundle.stdout, &path.unwrap());
    let said = String::from_utf8_lossy(&result.stdout);
    let evidence = said.split_whitespace().last().unwrap_or_default();
    let report = fs::read(reports.join(evidence)).unwrap_or_default();
    let report = String::from_utf8_lossy(&report);
    assert!(said.contains(" pass "), "{result:?}\n{report}");
    assert!(report.contains("pinned files verified"), "{report}");
    let gone = format!(
        "cannot get gone.deb (sha256 {}) from https://up.test/gone.deb: no such file",
        hex("gone")
    );
    assert!(report.contains(&gone), "{report}");
    assert!(report.contains("downloaded 3 pinned files"), "{report}");
}

/// A copy of `kit` whose monitor ends badly where a file `end` in it says how:
/// `fails` after a whole run, or `killed` while the guest works. It leaves the
/// last sector of the job's disk, with the guest's word on its run, in `last`.
fn kit_that_ends_badly(kit: &str) -> TempDir {
    let made = TempDir::new("forge-kit").unwrap();
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            "set -eu; cp -R -P --reflink=auto -- \"$1/bin\" \"$1/lib\" \"$1/td\" \"$1/bzImage\" \"$2/\"
             cp \"$1/td-vmm\" \"$2/monitor\"
             printf '%s' \"$3\" > \"$2/td-vmm\"; chmod 700 \"$2/td-vmm\"",
            "sh",
            kit,
        ])
        .arg(made.path())
        .arg(
            "#!/bin/sh
kit=${0%/*}; end=
if [ \"$1\" != --limits ] && [ -e \"$kit/end\" ]; then read -r end < \"$kit/end\"; fi
case $end in
fails) \"$kit/monitor\" \"$@\"; /bin/tail -c 512 job.raw > \"$kit/last\"; exit 1 ;;
killed)
    /bin/timeout -s KILL 90 \"$kit/monitor\" \"$@\"
    /bin/tail -c 512 job.raw > \"$kit/last\"; exit 137 ;;
esac
exec \"$kit/monitor\" \"$@\"
",
        )
        .status()
        .unwrap();
    assert!(status.success());
    made
}

/// Each guest counts the outputs it finds and adds one.
#[test]
#[ignore = "requires td and a prepared guest kit"]
fn a_check_starts_from_the_disk_of_the_landed_one() {
    use std::os::unix::fs::{FileExt, PermissionsExt};
    let Some(kit) = guest_kit() else {
        return;
    };
    let f = Fixture::new("sha1");
    let shell = [
        "start",
        "build-vm",
        "build-iso",
        "build-server-image",
        "test-iso",
        "publish",
        "host-preflight.sh",
        "install-fonts",
        "install-apps",
        "ci/check.sh",
        "tests/host-run.sh",
    ];
    let write = |name: &str, text: &str| {
        let path = f.scratch.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let commit = |name: &str| {
        for path in shell {
            write(path, "");
        }
        write(
            "tests/start.sh",
            &format!(
                "set -eu\n\
                 cd \"$HOME/.td/build-daemon/ladder-shared-v1\"\n\
                 mkdir -p build-cache check-memo\n\
                 n=$(ls build-cache | wc -l)\n\
                 echo \"found $n outputs and $(ls check-memo | wc -l) verdicts\"\n\
                 mkdir build-cache/$n\n\
                 echo pass > check-memo/$n\n\
                 echo \"waits: $(grep ' btrfs rw' /proc/mounts | grep -vc nobarrier)\"\n\
                 test {name} != endless || sleep 600\n\
                 test {name} != broken\n"
            ),
        );
        f.git(&["add", "-A", "tests", "ci"]);
        f.git(&[&["add"], &shell[..]].concat());
        f.git(&["commit", "-q", "-m", &format!("change {name}\n\nReviewed-by: agy/gemini-4-neon-high\nReview-effort: high\nChecks: test fixture")]);
        f.git(&["rev-parse", "HEAD"])
    };
    let (_guard, mut args) = inputs(&f);
    let scratch = Path::new(&args[4]).canonicalize().unwrap();
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
    args[4] = scratch.to_str().unwrap().to_owned();
    let reports = Path::new(&args[5]).to_owned();
    let mut args = Vec::from(args);
    let kit = kit_that_ends_badly(&kit);
    args.extend(["--kvm".to_owned(), kit.path().to_str().unwrap().to_owned()]);
    let run = |main: &str, tip: &str| {
        let tree = f.git(&["rev-parse", &format!("{tip}^{{tree}}")]);
        let id = "7".repeat(64);
        let line = format!(
            "{id} full {id} {TOPIC} 1:{tip} {main} {tip} {main} {tip} {tree} candidate {SUITE} {id} 1 0 -\n"
        );
        f.git(&["update-ref", "refs/td/result", tip]);
        f.git(&["update-ref", "refs/td/against", main]);
        f.git(&[
            "bundle",
            "create",
            "job.bundle",
            "refs/td/result",
            &format!("^{main}"),
        ]);
        let made = fs::read(f.scratch.join("job.bundle")).unwrap();
        let at = made.windows(2).position(|w| w == b"\n\n").unwrap() + 2;
        let mut bundle = format!(
            "# v3 git bundle\n@object-format=sha1\n-{main} target\n{tip} refs/heads/candidate\n\n"
        )
        .into_bytes();
        bundle.extend(made.iter().skip(at));
        (tree, direct(&f, &args, &line, &bundle))
    };
    // One check of `tip` against `main`: its verdict and output, and the log.
    let check = |main: &str, tip: &str| {
        let (tree, result) = run(main, tip);
        let log = String::from_utf8_lossy(&result.stderr).into_owned();
        let said = String::from_utf8_lossy(&result.stdout).into_owned();
        let evidence = said.split_whitespace().last().unwrap_or_default();
        let report = fs::read(reports.join(evidence)).unwrap_or_default();
        let report = String::from_utf8_lossy(&report).into_owned();
        assert!(result.status.success(), "{log}\n{report}");
        (tree, said, report, log)
    };
    let kept = || {
        let mut names = fs::read_dir(scratch.join("landed"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let main = f.git(&["rev-parse", MAIN]);
    f.git(&["checkout", "-q", "-b", "work"]);
    let first = commit("one");
    let (landed, said, report, log) = check(&main, &first);
    assert!(said.contains(" pass "), "{report}");
    assert!(
        report.contains("found 0 outputs and 0 verdicts"),
        "{report}"
    );
    // No file system it writes to makes it wait for the host's disk.
    assert!(report.contains("waits: 0"), "{report}");
    assert!(
        log.contains("disk=empty") && log.contains("guest disk kept"),
        "{log}"
    );
    assert_eq!(kept(), std::slice::from_ref(&landed));
    // Main has another tree: the disk waits and nothing starts from it.
    f.git(&["checkout", "-q", "-b", "other", &main]);
    let other = commit("two");
    let (waiting, _, report, log) = check(&main, &other);
    assert!(report.contains("found 0 outputs"), "{report}");
    assert!(log.contains("disk=empty"), "{log}");
    // Main takes the first: later checks start from it, each from a copy.
    f.git(&["checkout", "-q", "-b", "next", &first]);
    let next = commit("three");
    for _ in 0..2 {
        let (_, said, report, log) = check(&first, &next);
        assert!(said.contains(" pass "), "{report}");
        assert!(
            report.contains("found 1 outputs and 0 verdicts"),
            "{report}"
        );
        assert!(log.contains("disk=landed"), "{log}");
    }
    // A check that fails leaves the disks as they are.
    let before = kept();
    assert!(before.len() == 3 && before.contains(&waiting));
    f.git(&["checkout", "-q", "-b", "bad", &first]);
    let bad = commit("broken");
    let (_, said, report, _) = check(&first, &bad);
    assert!(said.contains(" fail "), "{report}");
    assert_eq!(kept(), before);
    // Nor does a guest leave one whose monitor failed, though the guest said
    // that the disk is whole, or was killed.
    f.git(&["checkout", "-q", "-b", "ends", &first]);
    let whole = commit("four");
    let endless = commit("endless");
    for (end, tip) in [("fails", &whole), ("killed", &endless)] {
        fs::write(kit.join("end"), format!("{end}\n")).unwrap();
        let (_, result) = run(&first, tip);
        let log = String::from_utf8_lossy(&result.stderr);
        assert!(!result.status.success(), "{log}");
        let last = fs::read(kit.join("last")).unwrap();
        assert_eq!(last.len(), 512);
        let said_whole = last.starts_with(b"td-forge guest 1\nkeep\n");
        assert_eq!(said_whole, end == "fails", "{log}");
        assert!(!log.contains("guest disk kept"), "{end}: {log}");
        assert_eq!(kept(), before);
    }
    fs::remove_file(kit.join("end")).unwrap();
    // A disk no guest can mount is dropped, and the check builds without it.
    let disk = scratch.join("landed").join(&landed).join("cache.raw");
    fs::set_permissions(&disk, fs::Permissions::from_mode(0o600)).unwrap();
    let file = fs::OpenOptions::new().write(true).open(&disk).unwrap();
    // The superblock and its copy.
    for offset in [64 << 10, 64 << 20] {
        file.write_all_at(&[0; 4096], offset).unwrap();
    }
    drop(file);
    let (_, said, report, log) = check(&first, &next);
    assert!(said.contains(" pass "), "{report}");
    assert!(report.contains("found 0 outputs"), "{report}");
    assert!(log.contains("could not use its copy"), "{log}");
    assert!(!kept().contains(&landed));
}

#[test]
#[ignore = "requires host Git"]
fn refuses_bad_candidate_and_unverifiable_prior() {
    let (f, base) = start("sha1", "split");
    f.reject(&["ready-child"]);
    f.reject(&["ready-child", "extra"]);
    f.reject(&["ready-runner", SUITE]);
    let (_guard, args) = inputs(&f);
    for tail in [
        vec!["--build-cache"],
        vec!["--bad", "/bad"],
        vec!["--build-cache", "relative"],
        vec!["--build-cache", "/bad", "extra"],
    ] {
        let output = f
            .command(&["ready-runner", SUITE])
            .args(&args)
            .args(tail)
            .output()
            .unwrap();
        assert!(!output.status.success() && output.stderr.starts_with(b"usage:"));
    }
    let tip = docs(&f, true);
    let plan = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    let line = f.run(&["claim-check", "repo", SUITE]);
    let output = f
        .command(&["candidate-bundle", "repo", &plan.ticket])
        .output()
        .unwrap();
    assert!(output.status.success());
    let bundle = &output.stdout;
    let tree = f.git(&["rev-parse", "HEAD^{tree}"]);
    let reject = |line: &str, data: &[u8]| {
        let result = direct(&f, &args, line, data);
        assert!(
            !result.status.success() && result.stdout.is_empty(),
            "{line} len {} vs {}: {:?}",
            data.len(),
            bundle.len(),
            result
        );
    };
    reject(&line.replace(SUITE, EVIDENCE), bundle);
    reject(&line.replace(&base, &"a".repeat(40)), bundle);
    reject(&line.replace(&tree, &"f".repeat(40)), bundle);
    reject(&line, bundle.get(..bundle.len() - 8).unwrap());
    let result = direct(&f, &args, &line, bundle);
    assert!(result.status.success());
    let text = String::from_utf8(result.stdout).unwrap();
    let [id, verdict, digest]: [&str; 3] = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    assert_eq!(verdict, "pass");
    f.run(&["complete-check", "repo", id, verdict, digest]);
    let line = f.run(&["claim-check", "repo", SUITE]);
    reject(
        &line.replace(&format!(" 1 {digest}"), &format!(" 2 {digest}")),
        bundle,
    );
    reject(&line.replace(TOPIC, "refs/heads/work/other"), bundle);
    let file = Path::new(&args[5]).join(digest);
    fs::write(&file, b"bad report").unwrap();
    reject(&line, bundle);
    fs::remove_file(&file).unwrap();
    reject(&line, bundle);
    f.reject(&plan.land());
}

pub(super) fn work(
    f: &Fixture,
    paths: &[String; 6],
    name: &str,
    retry: &[&str],
) -> (String, String) {
    let (job, state, digest) = attempt(f, paths, name, retry);
    assert_eq!(state, "pass", "{}", f.run(&["check-report", "repo", &job]));
    (job, digest)
}

fn attempt(
    f: &Fixture,
    paths: &[String; 6],
    name: &str,
    retry: &[&str],
) -> (String, String, String) {
    let [builder, objects, cache, tools, scratch, reports] = paths;
    if retry.is_empty() {
        f.run(&["set-builder", "repo", name, "0", "9", "1"]);
    }
    let mut args = vec![
        "work-ready",
        SUITE,
        "one",
        builder,
        objects,
        cache,
        tools,
        scratch,
        reports,
        "--connect",
        SERVER,
        "serve-ready",
        "repo",
        name,
        "Scheduler <s@example.test>",
        SUITE,
    ];
    args.extend_from_slice(retry);
    let receipt = f.run(&args);
    let [job, state, digest]: [&str; 3] = receipt
        .split_whitespace()
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let report = f.run(&["check-report", "repo", job]);
    assert_eq!(
        report.as_bytes(),
        fs::read(Path::new(reports).join(digest)).unwrap()
    );
    assert!(f.run(&["job-builder", "repo", job]).starts_with(name));
    (job.to_owned(), state.to_owned(), digest.to_owned())
}

#[test]
#[ignore = "requires host Git"]
fn agents_read_a_failed_check() {
    let (f, base) = start("sha256", "split");
    let (_guard, paths) = inputs(&f);
    let tip = docs(&f, false);
    prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    let (_, state, _) = attempt(&f, &paths, "desktop", &[]);
    assert_eq!(state, "fail");
    agent_reads_its_checks(&f, "sha256", false, &tip);
}

#[test]
#[ignore = "requires host Git"]
fn agents_list_unprepared_and_running_checks() {
    let (f, base) = start("sha1", "split");
    let tip = docs(&f, true);
    let pin = format!("3:{tip}");
    let grant = "refs/heads/work/";
    f.run(&["set-agent", "repo", "alpha", "0", grant, "trusted-sha1"]);
    let list = || {
        let r = as_agent(&f, "alpha", "checks td.git");
        assert!(r.status.success(), "{r:?}");
        String::from_utf8(r.stdout).unwrap()
    };
    let none = format!("{CHECKS}{TOPIC} {pin} unprepared - - - - - -\n");
    assert_eq!(list(), none);
    prepare(&f, &pin, &base, &tip, "0");
    let idle = format!(
        "{CHECKS}{TOPIC} {pin} unchecked unchecked - unchecked - - -\n    Waiting for a builder: it is next\n"
    );
    assert_eq!(list(), idle);
    let line = f.run(&["claim-check", "repo", SUITE]);
    let job = line.split(' ').next().unwrap();
    let running = format!("{CHECKS}{TOPIC} {pin} running running {job} unchecked - - -\n");
    assert_eq!(list(), running);
    let output = format!("check-output td.git {job}");
    let r = as_agent(&f, "alpha", &output);
    let error = String::from_utf8(r.stderr).unwrap();
    assert!(!r.status.success() && r.stdout.is_empty());
    assert!(error.contains("no check output for this job"), "{error}");
}

#[test]
#[ignore = "requires host Git"]
fn a_small_slot_takes_a_result_check() {
    let (f, _) = start("sha1", "split");
    let (_guard, paths) = inputs(&f);
    let tip = docs(&f, true);
    work(&f, &paths, "test", &[]);
    let plan = schedule::latest(&f, &format!("3:{tip}"));
    assert!(plan.status(&f).starts_with("await-record "));
    let mut small = standing::order::Peer::new(&f, "test", 8);
    assert!(small.job(30).unwrap().contains(" record "));
}

#[test]
#[ignore = "requires host Git"]
fn record_on_another_machine_after_main_moves() {
    let (mut f, base) = start("sha1", "split");
    let (_guard, mut paths) = inputs(&f);
    let tip = docs(&f, true);
    let pin = format!("3:{tip}");
    let (job, digest) = work(&f, &paths, "desktop", &[]);
    let full = f.run(&["check-report", "repo", &job]);
    assert!(full.contains("READY:"));
    let original = schedule::latest(&f, &pin);
    fs::remove_dir_all(&paths[5]).unwrap();
    let cache = f.scratch.path().join("second");
    fs::create_dir(&cache).unwrap();
    paths[5] = cache.to_str().unwrap().to_string();
    advance_main(&f, &base, 5);
    let (id, proof) = work(&f, &paths, "portable", &[]);
    let replay = schedule::latest(&f, &pin);
    assert_ne!(original.ticket, replay.ticket);
    assert_eq!(original.context, replay.context);
    let record = f.run(&["check-report", "repo", &id]);
    assert!(record.contains("RECORD OK:") && record.contains(&digest));
    assert_eq!(fs::read_to_string(cache.join(&digest)).unwrap(), full);
    assert_ne!(proof, digest);
    assert!(replay.status(&f).contains(&proof));
    f.reject(&replay.land());
    agent_reads_its_checks(&f, "sha1", true, &tip);
    use review::{get, request};
    let recent = get(&mut request(&f, "builders"), 200);
    for report in [&job, &id] {
        assert!(recent.contains(&format!("?report={report}")));
    }
    assert!(recent.contains("Result check") && recent.contains("Full check"));
    for (machine, stage) in [("desktop", "Full checks"), ("portable", "Result checks")] {
        let row = recent
            .split_once(&format!("<h2>{machine}</h2>"))
            .unwrap()
            .1
            .split_once("</section>")
            .unwrap()
            .0;
        assert!(row.contains(&format!(
            "{stage}</strong> &middot; Completed in 24h &middot; 1"
        )));
        assert!(row.contains("Mean queue") && row.contains("Mean run"));
        assert_eq!(row.matches("Completed in 24h").count(), 1);
    }
    let ticket = get(&mut request(&f, &format!("pr={}", replay.ticket)), 200);
    for value in [
        &format!("?report={job}"),
        &format!("?report={id}"),
        "<p>Reused check &middot; ",
        ">Ready report</a>",
        "desktop",
        "portable",
    ] {
        assert!(ticket.contains(value), "{value}");
    }
    let key = format!("report={job}");
    get(request(&f, &key).env_remove("REMOTE_USER"), 403);
    get(&mut request(&f, "report=/"), 400);
    get(&mut request(&f, &format!("report={digest}")), 404);
    let page = get(&mut request(&f, &key), 200);
    for value in [
        "<h1>Full check of <bdi>work/topic</bdi> @ <code>",
        "READY:",
        &digest,
        &original.ticket,
        &base,
        &original.context,
    ] {
        assert!(page.contains(value), "{value}");
    }
    let page = get(&mut request(&f, &format!("report={id}")), 200);
    for value in [
        "<h1>Result check of <bdi>work/topic</bdi> @ <code>",
        "RECORD OK:",
        &proof,
        &digest,
        &replay.ticket,
        &replay.tip,
    ] {
        assert!(page.contains(value), "{value}");
    }
    assert!(!page.contains("<form"));
    f.run(&[
        "approve",
        "repo",
        &replay.ticket,
        &replay.tip,
        "1",
        &digest,
        "1",
        &proof,
    ]);
    let history = get(&mut request(&f, &format!("history={}", replay.ticket)), 200);
    for job in [&job, &id] {
        assert!(history.contains(&format!("?report={job}")));
    }
    f.reject(&["check-report", "repo", &digest]);
    f.db.restore(f.scratch.path());
    // A grant from before a restore reads nothing.
    for line in ["checks td.git", &format!("check-output td.git {id}")] {
        let r = as_agent(&f, "beta", line);
        assert!(!r.status.success() && r.stdout.is_empty());
        assert!(r.stderr.ends_with(b"access denied\n"), "{r:?}");
    }
    assert_eq!(f.run(&["check-report", "repo", &id]), record);
    assert_eq!(f.run(&["check-report", "repo", &job]), full);
    fs::write(
        repo_entry(f.scratch.path(), "objects-").join(&digest),
        b"changed",
    )
    .unwrap();
    f.reject(&["check-report", "repo", &job]);
    get(&mut request(&f, &key), 500);
}

#[test]
#[ignore = "requires host Git"]
fn reject_wrong_bundle_report_and_retry() {
    use std::io::{Read, Write};
    use std::process::Stdio;
    let (f, base) = start("sha256", "candidate");
    let (_guard, paths) = inputs(&f);
    let tip = docs(&f, true);
    let plan = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    f.run(&["set-builder", "repo", "test", "0", "1", "1"]);
    let mut child = f
        .command(&[
            "serve-ready",
            "repo",
            "test",
            "Scheduler <s@example.test>",
            SUITE,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut tx = child.stdin.take().unwrap();
    let mut rx = child.stdout.take().unwrap();
    tx.write_all(b"td-forge check 4\n").unwrap();
    tx.write_all(&[0xaa; 32]).unwrap();
    let mut frame = [0; 19];
    rx.read_exact(&mut frame).unwrap();
    assert_eq!(frame, b"td-forge check 1\n\0\0".as_slice());
    tx.write_all(b"+").unwrap();
    rx.read_exact(&mut frame).unwrap();
    let header_len = u16::from_be_bytes(*frame.last_chunk().unwrap());
    let mut len = [0; 8];
    rx.read_exact(&mut len).unwrap();
    let mut header = vec![0; header_len as usize];
    rx.read_exact(&mut header).unwrap();
    let line = String::from_utf8(header).unwrap();
    let id = line.split_whitespace().next().unwrap();
    let mut body = vec![0; 4 + u64::from_be_bytes(len) as usize];
    rx.read_exact(&mut body).unwrap();
    let query = format!("log={id}");
    let output = b"before verdict\n</pre><script>bad()</script>\r\n";
    tx.write_all(&(0x8000_0000 | output.len() as u32).to_be_bytes())
        .unwrap();
    tx.write_all(output).unwrap();
    wait_for(|| {
        let live = review::get(&mut review::request(&f, &query), 200);
        assert!(live.contains("http-equiv=\"refresh\""));
        assert!(!live.contains("<script>bad()"));
        live.contains("before verdict") && live.contains("&lt;script&gt;")
    });
    // A worker reconciling its marker learns where the job stands.
    let standing = |job: &[u8]| {
        let mut ask = f
            .command(&[
                "serve-ready",
                "repo",
                "test",
                "Scheduler <s@example.test>",
                SUITE,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut request = b"td-forge check 5\n".to_vec();
        request.extend_from_slice(&[0xaa; 32]);
        request.extend_from_slice(job);
        ask.stdin.take().unwrap().write_all(&request).unwrap();
        let mut answer = String::new();
        ask.stdout
            .take()
            .unwrap()
            .read_to_string(&mut answer)
            .unwrap();
        assert!(ask.wait().unwrap().success());
        answer
    };
    let raw: Vec<u8> = (0..32)
        .map(|i| u8::from_str_radix(&id[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    // Its endpoint still holds the slot: recovery keeps the job.
    assert_eq!(standing(&raw), "running\n");
    assert_eq!(standing(&[0x55; 32]), "unknown\n");
    let paused = review::get(&mut review::request(&f, &format!("{query}&offset=0")), 200);
    assert!(paused.contains("Follow live") && !paused.contains("http-equiv=\"refresh\""));
    f.reject(&["check-report", "repo", id]);
    let output = Id::Sha256(Sha256::digest(b""));
    let wrong = format!("td-forge ready 1\n{line}pass {SUITE} {EVIDENCE} {output} 0 1\n");
    tx.write_all(&(wrong.len() as u32).to_be_bytes()).unwrap();
    tx.write_all(wrong.as_bytes()).unwrap();
    drop(tx);
    assert!(!child.wait().unwrap().success());
    // The endpoint refused the report and closed: the job is lost.
    assert!(plan.status(&f).starts_with("canceled "));
    assert_eq!(standing(&raw), "ended\n");
    let stopped = review::get(&mut review::request(&f, &query), 200);
    assert!(stopped.contains("Stream closed") && stopped.contains("before verdict"));
    assert!(!stopped.contains("http-equiv=\"refresh\""));
    f.reject(&["check-report", "repo", id]);
    let pending = review::get(
        &mut review::request(&f, &format!("pr={}", plan.ticket)),
        200,
    );
    assert!(!pending.contains("?report="));
    // With no other endpoint to claim the lost key first, the pinned
    // retry names it.
    let (new, proof) = work(&f, &paths, "test", &[&plan.ticket, id, "canceled"]);
    assert_ne!(id, new);
    let current = review::get(&mut review::request(&f, &format!("log={new}")), 200);
    assert!(current.contains("READY:") && !current.contains("before verdict"));
    // The log is unchanged; only the summary above it shows the new state.
    let log = |page: &str| {
        page.split_once("<summary>Job ID</summary>")
            .unwrap()
            .1
            .to_owned()
    };
    let again = review::get(&mut review::request(&f, &query), 200);
    assert_eq!(log(&again), log(&stopped));
    assert!(stopped.contains("<span class=\"badge\">Canceled</span>"));
    assert!(again.contains("<span class=\"badge\">Canceled</span>"));
    assert!(plan.status(&f).contains(&proof));
    let history = review::view(&f, "builders");
    assert!(history.contains(
        "1 passed &middot; 0 failed &middot; 0 open &middot; 0 superseded &middot; 1 canceled"
    ));
    assert_eq!(history.matches("<br>Waited ").count(), 1);
    assert_eq!(history.matches("Ran for").count(), 1);
    let log = format!("?log={new}\"");
    let retry = history
        .split("<article>")
        .find(|row| row.contains(&log))
        .unwrap();
    assert!(!retry.contains("<br>Waited ") && retry.contains("Ran for"));
    for label in ["Mean queue", "Mean run"] {
        assert!(history
            .split_once(label)
            .unwrap()
            .1
            .split_once(" (")
            .unwrap()
            .1
            .starts_with("1)"));
    }
    f.reject(&["complete-check", "repo", id, "pass", &proof]);
}

/// For steps of a real check, which may take longer than HANG.
fn wait_for_secs(secs: u64, mut predicate: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !predicate() {
        assert!(start.elapsed().as_secs() < secs, "worker timeout");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn live(f: &Fixture, paths: &[String; 6], name: &str, priority: &str) -> schedule::Service {
    f.run(&["set-builder", "repo", name, "0", priority, "1"]);
    let worker = schedule::Service(
        f.command(&["work-ready", SUITE, "live"])
            .args(paths)
            .args([
                "--connect",
                SERVER,
                "serve-ready",
                "repo",
                name,
                "Scheduler <s@example.test>",
                SUITE,
            ])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for(|| {
        f.run(&["builder-status", "repo"])
            .contains(&format!("{name} 1 0"))
    });
    worker
}

#[test]
#[ignore = "requires host Git"]
fn live_skips_manual_evidence_and_reconnects() {
    let (f, base) = start("sha1", "split");
    let (_guard, paths) = inputs(&f);
    let tip = docs(&f, true);
    let pin = format!("3:{tip}");
    let plan = prepare(&f, &pin, &base, &tip, "0");
    plan.pass(&f, &pin, 0);
    let _worker = live(&f, &paths, "test", "10");
    std::thread::sleep(std::time::Duration::from_millis(1400));
    assert!(plan.status(&f).starts_with("await-record "));
    fs::write(f.scratch.path().join("notes.md"), "New notes\n").unwrap();
    f.git(&["commit", "-a", "-m", "docs: follow up\n\nChecks: prose"]);
    let next = f.push();
    let pin = format!("4:{next}");
    wait_for(|| !f.run(&["candidate-log", "repo", TOPIC, &pin]).is_empty());
    let latest = schedule::latest(&f, &pin);
    wait_for(|| {
        let s = latest.status(&f);
        assert!(!s.contains("fail"), "{s}");
        s.starts_with("pass ")
    });
    f.reject(&latest.land());
}

#[test]
#[ignore = "requires host Git"]
fn no_pool_protocol_downgrade() {
    use std::io::Write;
    use std::process::Stdio;
    for (scope, server, version) in [
        ("candidate", "serve-ready", 2),
        ("split", "serve-builder", 3),
        ("branch", "serve-ready", 3),
    ] {
        let (f, _) = start("sha1", scope);
        f.run(&["set-builder", "repo", "test", "0", "3", "1"]);
        let mut cmd = f
            .command(&[server, "repo", "test", "Builder <b@example.test>", SUITE])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut tx = cmd.stdin.take().unwrap();
        let _ = writeln!(tx, "td-forge check {version}");
        let _ = tx.write_all(&[0xaa; 32]);
        drop(tx);
        let output = cmd.wait_with_output().unwrap();
        assert!(!output.status.success() && output.stdout.is_empty());
    }
}

#[test]
#[ignore = "requires host Git and Linux host sandbox"]
fn from_ssh_to_two_mirrors_with_a_reconnecting_builder() {
    use std::os::unix::fs::OpenOptionsExt;
    use std::process::Stdio;
    let (mut f, base) = ssh::fixture("sha1");
    let (_guard, mut paths) = inputs(&f);
    mirror::bare(&f, "trusted", "sha1");
    f.git(&[
        "-C",
        "trusted",
        "remote",
        "add",
        "origin",
        f.scratch.path().to_str().unwrap(),
    ]);
    paths[1] = f
        .scratch
        .join("trusted/objects")
        .to_str()
        .unwrap()
        .to_owned();
    let who = "Scheduler <s@example.test>";
    let logs = f.scratch.join("repo/check-logs");
    td_fs::private_dir(&logs).unwrap();
    let partial = logs.join("0");
    std::fs::File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&partial)
        .unwrap();
    f.reject(&["prepare-live", "repo", who, SUITE, "once"]);
    f.reject(&["prepare-live", "repo", who, &"b".repeat(64), "1"]);
    assert!(partial.exists());
    f.reject(&[
        "publish-live",
        "repo",
        "primary",
        "0",
        "--",
        &receiver(),
        "primary",
    ]);
    let prep = schedule::Service(
        f.command(&["prepare-live", "repo", who, SUITE, "1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for(|| !partial.exists());
    f.git(&["switch", "-c", "work/topic"]);
    fs::write(f.scratch.join("notes.md"), "Notes\n").unwrap();
    f.git(&["add", "notes.md"]);
    f.git(&["commit", "-m", "docs: notes\n\nChecks: prose checked"]);
    let tip = f.git(&["rev-parse", "HEAD"]);
    ssh::git_ssh(&f, &["push", "host:td.git", "HEAD"], true);
    let pin = format!("3:{tip}");
    wait_for(|| !f.run(&["candidate-log", "repo", TOPIC, &pin]).is_empty());
    let plan = schedule::latest(&f, &pin);
    drop(prep);
    f.db.restart();
    let log = f.scratch.join("worker.log");
    let worker = schedule::Service(
        f.command(&["work-ready", SUITE, "daemon"])
            .args(&paths)
            .args([
                "--connect",
                SERVER,
                "serve-ready",
                "repo",
                "laptop",
                who,
                SUITE,
            ])
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    wait_for(|| fs::read_to_string(&log).unwrap().contains("reconnecting"));
    f.run(&["set-builder", "repo", "laptop", "0", "10", "1"]);
    wait_for(|| {
        let s = plan.status(&f);
        assert!(!s.contains("fail"), "{s}");
        s.starts_with("pass ")
    });
    assert_eq!(f.git(&["-C", "trusted", "rev-parse", MAIN]), base);
    assert!(!git_output(
        &f.scratch.join("trusted"),
        &["cat-file", "-e", &tip],
        Path::new("")
    )
    .status
    .success());
    f.reject(&plan.land());
    let status = plan.status(&f);
    let digest = status.split_whitespace().nth(2).unwrap();
    f.run(&["approve", "repo", &plan.ticket, &plan.tip, "1", digest]);
    f.run(&plan.land());
    drop(worker);
    f.db.restart();
    for name in ["primary", "backup"] {
        mirror::register(&f, name, &plan, "-");
    }
    f.reject(&[
        "publish-live",
        "repo",
        "primary",
        "1",
        "--",
        &receiver(),
        "backup",
    ]);
    mirror::bare(&f, "primary", "sha1");
    let publish = |name: &str| {
        schedule::Service(
            f.command(&["publish-live", "repo", name, "1", "--", &receiver(), name])
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    };
    let _a = publish("primary");
    let _b = publish("backup");
    let state = |name: &str| f.run(&["mirror-status", "repo", name]);
    wait_for(|| state("primary").contains(" current ") && state("backup").contains(" retry "));
    mirror::bare(&f, "staged", "sha1");
    fs::rename(f.scratch.join("staged"), f.scratch.join("backup")).unwrap();
    wait_for(|| state("backup").contains(" current "));
    for name in ["primary", "backup"] {
        assert_eq!(f.git(&["-C", name, "rev-parse", MAIN]), plan.tip);
        f.git(&["-C", name, "fsck", "--strict"]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn daemon_rejects_bad_mirrors_and_stops_after_missing_base() {
    let (f, _) = start("sha1", "candidate");
    let (_guard, mut paths) = inputs(&f);
    let cmd = |paths: &[String; 6]| {
        let mut command = f.command(&["work-ready", SUITE, "daemon"]);
        command.args(paths).args([
            "--connect",
            SERVER,
            "serve-ready",
            "repo",
            "laptop",
            "Scheduler <s@example.test>",
            SUITE,
        ]);
        command
    };
    let reject = |paths: &[String; 6]| {
        let output = cmd(paths).output().unwrap();
        assert!(
            !output.status.success() && output.stderr.starts_with(b"usage:"),
            "{output:?}"
        );
    };
    reject(&paths);
    mirror::bare(&f, "trusted", "sha1");
    mirror::bare(&f, "empty", "sha1");
    paths[1] = f
        .scratch
        .join("trusted/objects")
        .to_str()
        .unwrap()
        .to_owned();
    reject(&paths);
    f.git(&[
        "-C",
        "trusted",
        "remote",
        "add",
        "origin",
        f.scratch.join("empty").to_str().unwrap(),
    ]);
    let file = f.scratch.join("trusted/objects/info/alternates");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("missing", &file).unwrap();
    reject(&paths);
    fs::remove_file(file).unwrap();
    docs(&f, true);
    f.run(&["set-builder", "repo", "laptop", "0", "10", "1"]);
    let log = f.scratch.join("worker.log");
    let mut worker = schedule::Service(
        cmd(&paths)
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    wait_for(|| worker.0.try_wait().unwrap().is_some());
    assert!(!worker.0.wait().unwrap().success());
    let log = fs::read_to_string(log).unwrap();
    assert!(
        log.contains("worker main unavailable")
            && log.contains("inspect job-log")
            && !log.contains("reconnecting"),
        "{log}"
    );
}

pub(super) fn managed(f: &Fixture, op: &str) -> Command {
    let mut cmd = f.command(&["worker", op]);
    cmd.env("HOME", f.scratch.path());
    cmd
}

fn health(f: &Fixture) -> String {
    let out = managed(f, "diagnostics").output().unwrap();
    assert!(out.status.success() && out.stdout.len() < 2048);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.ends_with('\n'));
    text.lines()
        .last()
        .unwrap()
        .strip_prefix("health ")
        .unwrap()
        .to_owned()
}

pub(super) fn expect_off(mut service: schedule::Service) {
    wait_for(|| service.0.try_wait().unwrap().is_some());
    assert!(service.0.wait().unwrap().success());
}

fn enable(f: &Fixture, paths: &[String; 6], slots: &str) -> std::process::Output {
    enable_guest(f, paths, slots, None)
}

fn enable_guest(
    f: &Fixture,
    paths: &[String; 6],
    slots: &str,
    kit: Option<&std::ffi::OsStr>,
) -> std::process::Output {
    let repo = f.scratch.join("repo");
    let mut cmd = managed(f, "enable");
    cmd.args([slots, SUITE]).args(paths);
    if let Some(kit) = kit {
        cmd.arg("--kvm").arg(kit);
    }
    cmd.args([
        "--connect",
        SERVER,
        "serve-ready",
        repo.to_str().unwrap(),
        "laptop",
        "Scheduler <s@example.test>",
        SUITE,
    ])
    .output()
    .unwrap()
}

#[test]
#[ignore = "requires host Git"]
fn managed_worker_enrollment_drain_and_interrupted_restart() {
    use std::os::unix::fs::PermissionsExt;
    let (f, _) = start("sha1", "candidate");
    let (_guard, mut paths) = inputs(&f);
    let cmd = |op: &str| managed(&f, op);
    let status = || {
        let output = cmd("status").output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(status(), "disabled\n");
    let state = f.scratch.join(".td-forge-worker");
    let serve = || schedule::Service(cmd("serve").spawn().unwrap());
    expect_off(serve());
    assert_eq!(cmd("summary").output().unwrap().stdout, b"disabled 0\n");
    assert_eq!(health(&f), "offline - 0 0 0 0 0 0 none -");
    assert!(!cmd("enable").output().unwrap().status.success());
    for op in [
        "setup",
        "summary",
        "diagnostics",
        "enable",
        "status",
        "disable",
        "serve",
        "acknowledge",
    ] {
        let error = cmd(op).arg("extra").output().unwrap();
        assert!(!error.status.success() && error.stderr.starts_with(b"usage:"));
    }
    assert!(!state.exists());
    let enroll = |paths: &[String; 6]| enable(&f, paths, "2");
    for path in [&paths[4], &paths[5]] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert!(!enroll(&paths).status.success());
    mirror::bare(&f, "trusted", "sha1");
    mirror::bare(&f, "empty", "sha1");
    f.git(&[
        "-C",
        "trusted",
        "remote",
        "add",
        "origin",
        f.scratch.join("empty").to_str().unwrap(),
    ]);
    paths[1] = f
        .scratch
        .join("trusted/objects")
        .to_str()
        .unwrap()
        .to_string();
    fs::set_permissions(&paths[5], fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!enroll(&paths).status.success());
    fs::set_permissions(&paths[5], fs::Permissions::from_mode(0o700)).unwrap();
    let mut bad = paths.clone();
    bad[0] = paths[4].clone();
    assert!(!enroll(&bad).status.success());
    let result = enroll(&paths);
    assert!(result.status.success(), "{result:?}");
    assert_eq!(cmd("summary").output().unwrap().stdout, b"enabled 2\n");
    assert!(!cmd("setup")
        .args([
            "1",
            SUITE,
            &paths[4],
            "origin",
            &paths[5],
            "--connect",
            SERVER
        ])
        .output()
        .unwrap()
        .status
        .success());
    assert!(!enroll(&paths).status.success());
    assert_eq!(status(), "enabled\n");
    f.run(&["set-builder", "repo", "laptop", "0", "10", "2"]);
    let worker = serve();
    wait_for(|| f.run(&["builder-status", "repo"]).contains("laptop 2 0"));
    wait_for(|| {
        let line = health(&f);
        line.starts_with("idle ") && line.contains(" 0 2 0 0 0 ")
    });
    assert!(status().starts_with(
        "running\nworker idle, 0 active, 2 idle, 0 blocked, 2 configured\nlast scheduler contact "
    ));
    assert_eq!(cmd("summary").output().unwrap().stdout, b"running 2\n");
    assert!(cmd("disable").status().unwrap().success());
    wait_for(|| status() == "disabled\n");
    assert_eq!(cmd("summary").output().unwrap().stdout, b"disabled 2\n");
    assert_eq!(health(&f), "offline - 0 0 0 0 0 0 none -");
    expect_off(worker);
    expect_off(serve());
    // A diagnostics setup failure must not withdraw any slots.
    fs::write(state.join("health.sock"), b"occupied").unwrap();
    assert!(cmd("enable").status().unwrap().success());
    let worker = serve();
    wait_for(|| f.run(&["builder-status", "repo"]).contains("laptop 2 0"));
    assert_eq!(health(&f), "unavailable - 0 0 0 0 0 0 none -");
    assert_eq!(fs::read(state.join("health.sock")).unwrap(), b"occupied");
    fs::remove_file(state.join("health.sock")).unwrap();
    assert!(cmd("disable").status().unwrap().success());
    wait_for(|| status() == "disabled\n");
    expect_off(worker);
    // An accepted wake can reach the worker before enable publishes
    // the profile. The worker must wait for the enrollment lock.
    let guard = File::open(&state).unwrap();
    guard.lock().unwrap();
    let mut worker = serve();
    let cwd = format!("/proc/{}/cwd", worker.0.id());
    let target = state.canonicalize().unwrap();
    wait_for(|| {
        assert!(worker.0.try_wait().unwrap().is_none());
        fs::read_link(&cwd).is_ok_and(|path| path == target)
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(worker.0.try_wait().unwrap().is_none());
    fs::copy(state.join("configured"), state.join("enabled")).unwrap();
    drop(guard);
    wait_for(|| f.run(&["builder-status", "repo"]).contains("laptop 2 0"));
    assert!(cmd("disable").status().unwrap().success());
    expect_off(worker);
    fs::remove_file(state.join("configured")).unwrap();
    fs::remove_dir(&state).unwrap();
    assert!(enable(&f, &paths, "1").status.success());
    fs::write(state.join("slot-1"), b"unknown").unwrap();
    let worker = serve();
    wait_for(|| health(&f).contains(" interrupted "));
    assert!(status().starts_with(
        "running\nslot 1 unknown\nworker offline, 0 active, 0 idle, 1 blocked, 1 configured\n"
    ));
    assert!(status().contains("\n1 blocked until a person acts: "));
    assert!(cmd("disable").status().unwrap().success());
    wait_for(|| status() == "disabled\nslot 1 unknown\n");
    expect_off(worker);
    assert!(cmd("acknowledge")
        .args(["1", "unknown"])
        .status()
        .unwrap()
        .success());
    fs::remove_file(state.join("configured")).unwrap();
    fs::remove_dir(&state).unwrap();
    docs(&f, true);
    assert!(enroll(&paths).status.success());
    let worker = serve();
    let summary = || String::from_utf8(cmd("summary").output().unwrap().stdout).unwrap();
    wait_for(|| summary().split_whitespace().last().unwrap().len() == 64);
    let before = summary();
    drop(worker);
    // The killed worker's endpoint lost the job; the restarted worker
    // asks the forge, clears the slot without an acknowledgement and
    // takes the retry.
    // No capacity while it settles, so no retry overwrites the issue.
    f.run(&["set-builder", "repo", "laptop", "1", "10", "0"]);
    let _worker = serve();
    wait_for(|| health(&f).contains(" settled "));
    f.run(&["set-builder", "repo", "laptop", "2", "10", "2"]);
    wait_for(|| {
        let now = summary();
        now != before && now.split_whitespace().last().unwrap().len() == 64
    });
    let current = summary();
    assert!(cmd("disable").status().unwrap().success());
    wait_for(|| status().starts_with("disabled\n"));
    let mut fields = current.split_whitespace().skip(3);
    let slot = fields.next().unwrap();
    let job = fields.next().unwrap();
    assert_eq!(job.len(), 64);
    assert!(!enroll(&paths).status.success());
    assert!(!cmd("acknowledge")
        .args([slot, SUITE])
        .output()
        .unwrap()
        .status
        .success());
    assert!(cmd("acknowledge")
        .args([slot, job])
        .status()
        .unwrap()
        .success());
    assert_eq!(status(), "disabled\n");
}

pub(super) fn enrolled() -> (Fixture, TempDir) {
    enroll_guest(None)
}

fn enroll_guest(kit: Option<&std::ffi::OsStr>) -> (Fixture, TempDir) {
    use std::os::unix::fs::PermissionsExt;
    let (f, _) = start("sha1", "candidate");
    let (guard, mut paths) = inputs(&f);
    for path in [&paths[4], &paths[5]] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    mirror::bare(&f, "trusted", "sha1");
    f.git(&[
        "-C",
        "trusted",
        "remote",
        "add",
        "origin",
        f.scratch.path().to_str().unwrap(),
    ]);
    paths[1] = f
        .scratch
        .join("trusted/objects")
        .to_str()
        .unwrap()
        .to_owned();
    f.run(&["set-builder", "repo", "laptop", "0", "10", "1"]);
    let result = enable_guest(&f, &paths, "1", kit);
    assert!(result.status.success(), "{result:?}");

    (f, guard)
}

/// The stand-in never writes a disk. Give its worker room even when
/// the test host could not take a real job.
pub(super) fn simulated_worker(f: &Fixture) -> Command {
    let bin = f.scratch.join("worker-bin");
    fs::create_dir(&bin).unwrap();
    let written = Command::new("/bin/sh")
        .args([
            "-c",
            "printf '#!/bin/sh\\necho 16777216 4096\\n' > \"$1\" && chmod 700 \"$1\"",
            "sh",
        ])
        .arg(bin.join("stat"))
        .status()
        .unwrap();
    assert!(written.success());
    let path = std::env::var_os("PATH").unwrap();
    let paths = std::iter::once(bin).chain(std::env::split_paths(&path));
    let mut cmd = managed(f, "serve");
    cmd.env("PATH", std::env::join_paths(paths).unwrap());
    cmd
}

/// A td-builder that knows the landed branch of `clone_with_landed_work`.
pub(super) const CLEARS: &str =
    "[ \"$*\" = 'worktree-gc --landed-caches' ] || exit 1\necho >> ran\nrm -rf landed/target";

/// A clone in the worker's settings, with the build folders of a landed and
/// of an open branch.
pub(super) fn clone_with_landed_work(f: &Fixture) -> std::path::PathBuf {
    let clone = f.scratch.join("clone");
    for branch in ["landed", "open"] {
        fs::create_dir_all(clone.join(branch).join("target")).unwrap();
    }
    let list = f.scratch.join(".td-forge-worker/worktrees");
    fs::write(list, format!("{}\n", clone.display())).unwrap();
    clone
}

/// Also one without guests, which asks for no room.
#[test]
#[ignore = "requires host Git"]
fn an_idle_worker_clears_the_landed_branches_of_the_clones_it_is_given() {
    let (f, _guard) = enrolled();
    let clone = clone_with_landed_work(&f);
    let builder = f.scratch.join("clears");
    machines::executable(&builder, &format!("#!/bin/sh\n{CLEARS}\n"));
    let profile = f.scratch.join(".td-forge-worker/enabled");
    let text = fs::read_to_string(&profile).unwrap();
    // SLOTS SUITE BUILDER, as `worker enable` stores them.
    let own = text.lines().nth(2).unwrap();
    let text = text.replacen(own, builder.to_str().unwrap(), 1);
    fs::write(&profile, text).unwrap();
    let worker = schedule::Service(managed(&f, "serve").spawn().unwrap());
    wait_for(|| !clone.join("landed/target").exists());
    assert!(clone.join("open/target").exists());
    wait_for(|| health(&f).starts_with("idle "));
    assert!(managed(&f, "disable").status().unwrap().success());
    expect_off(worker);
}

/// The guests never start here, so a stand-in for the kit does.
#[test]
#[ignore = "requires host Git, a private KVM test root and memory for two guests"]
fn a_managed_worker_offers_a_small_slot_beside_its_own() {
    let kit = TempDir::new("forge-kit").unwrap();
    let written = Command::new("/bin/sh")
        .args([
            "-c",
            "printf '#!/bin/sh\\nexit 1\\n' > \"$1\" && chmod 700 \"$1\"",
            "sh",
        ])
        .arg(kit.join("td-vmm"))
        .status()
        .unwrap();
    assert!(written.success());
    fs::write(kit.join("bzImage"), b"kernel").unwrap();
    for dir in ["bin", "lib", "td", "td/store"] {
        fs::create_dir(kit.join(dir)).unwrap();
    }
    let (f, _guard) = enroll_guest(Some(kit.path().as_os_str()));
    let worker = schedule::Service(simulated_worker(&f).spawn().unwrap());
    let small = || {
        let files = fs::read_dir(f.scratch.join("repo")).unwrap();
        files.map(|e| e.unwrap().path()).find(|p| {
            let name = p.file_name().unwrap().to_str().unwrap();
            name.starts_with("builder-") && name.ends_with("-15.small")
        })
    };
    wait_for(|| small().is_some_and(|p| File::open(p).unwrap().try_lock().is_err()));
    wait_for(|| f.run(&["builder-status", "repo"]) == "laptop 1 0\n");
    wait_for(|| health(&f).starts_with("idle "));
    assert!(managed(&f, "disable").status().unwrap().success());
    expect_off(worker);
    assert!(File::open(small().unwrap()).unwrap().try_lock().is_ok());
}

#[test]
#[ignore = "requires TD_FORGE_KVM, host Git and a private KVM test root"]
fn managed_guest_crash_reclaims_only_after_fencing() {
    let Some(kit) = guest_kit() else {
        return;
    };
    for survivor in [false, true] {
        let (f, guard) = enroll_guest(Some(kit.as_ref()));
        let state = f.scratch.join(".td-forge-worker");
        let lock = File::open(f.scratch.join("trusted")).unwrap();
        lock.lock().unwrap();
        let worker = schedule::Service(managed(&f, "serve").spawn().unwrap());
        wait_for(|| health(&f).starts_with("idle "));
        let tip = code(&f);
        let root = guard.join("jobs".repeat(32));
        let attempt = || {
            fs::read_dir(&root)
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| p.join("d/candidate.bundle").exists())
        };
        wait_for(|| attempt().is_some());
        let path = attempt().unwrap();
        let job = fs::read_to_string(state.join("slot-1")).unwrap();
        assert_eq!(job.len(), 64);
        let keep = root.join("unrelated");
        fs::write(&keep, "keep").unwrap();
        let lease = survivor.then(|| {
            let file = File::open(&path).unwrap();
            file.lock_shared().unwrap();
            td_fs::HeldLock::new(file)
        });
        drop(worker);
        drop(lock);
        if !survivor {
            // No retry: the restarted worker settles the job and idles.
            f.run(&["set-builder", "repo", "laptop", "1", "10", "0"]);
        }
        let restarted = schedule::Service(managed(&f, "serve").spawn().unwrap());
        if survivor {
            // Reclaiming waits on the fenced guest while enabled.
            wait_for(|| health(&f).contains(" interrupted "));
            assert_eq!(fs::read_to_string(state.join("slot-1")).unwrap(), job);
        } else {
            // The forge lost the job with its endpoint: the restarted
            // worker reclaims the guest and clears the slot itself.
            wait_for(|| !path.exists());
            wait_for(|| fs::read_to_string(state.join("slot-1")).map_or(true, |m| m != job));
        }
        assert!(managed(&f, "disable").status().unwrap().success());
        expect_off(restarted);
        let ack = || {
            managed(&f, "acknowledge")
                .args(["1", &job])
                .output()
                .unwrap()
                .status
        };
        if survivor {
            // Reclaiming waits for the fenced guest, so the marker stays
            // for the operator.
            assert!(path.is_dir());
            assert!(!ack().success());
            assert_eq!(fs::read_to_string(state.join("slot-1")).unwrap(), job);
            drop(lease);
            assert!(ack().success());
        }
        assert!(!path.exists());
        assert_eq!(fs::read(&keep).unwrap(), b"keep");
        let pin = format!("3:{tip}");
        let plan = schedule::latest(&f, &pin);
        assert!(f
            .run(&["check-log", "repo", TOPIC, &pin, &plan.context])
            .starts_with("1 canceled -\n"));
    }
}

#[test]
#[ignore = "requires host Git"]
fn the_queue_names_a_builder_without_room_until_its_word_is_old() {
    use std::io::Write;
    let (f, _) = start("sha1", "candidate");
    f.run(&["set-builder", "repo", "test", "0", "10", "1"]);
    let tell = |name: &str, suite: u8, sizes: &[u8]| {
        let mut ask = f
            .command(&[
                "serve-ready",
                "repo",
                name,
                "Scheduler <s@example.test>",
                SUITE,
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut request = b"td-forge check 6\n".to_vec();
        request.extend_from_slice(&[suite; 32]);
        request.extend_from_slice(sizes);
        ask.stdin.take().unwrap().write_all(&request).unwrap();
        ask.wait().unwrap().success()
    };
    let page = |query: &str| review::get(&mut review::request(&f, query), 200);
    // Another suite, another name, a word too few and one too many.
    assert!(!tell("test", 0xab, &[0, 9, 0, 32]));
    assert!(!tell("other", 0xaa, &[0, 9, 0, 32]));
    assert!(!tell("test", 0xaa, &[0, 9]));
    assert!(!tell("test", 0xaa, &[0, 9, 0, 32, 0]));
    assert!(!page("").contains("takes no checks"));
    assert!(tell("test", 0xaa, &[0, 9, 0, 32]));
    let said = "test takes no checks: 9 GB free, 32 needed.";
    assert!(page("").contains(said) && page("builders").contains(said));
    let note = f.scratch.join("repo/builder-full-test");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(100);
    File::options()
        .write(true)
        .open(note)
        .unwrap()
        .set_modified(old)
        .unwrap();
    assert!(!page("").contains("takes no checks"));
}

/// Whether the forge takes `text`, said to have `len` bytes, as what a clean
/// check on builder `name` found.
pub(super) fn tell_clean(f: &Fixture, name: &str, suite: u8, len: usize, text: &str) -> bool {
    use std::io::Write;
    let mut ask = f
        .command(&[
            "serve-ready",
            "repo",
            name,
            "Scheduler <s@example.test>",
            SUITE,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut request = b"td-forge check 7\n".to_vec();
    request.extend_from_slice(&[suite; 32]);
    request.extend_from_slice(&(len as u16).to_be_bytes());
    request.extend_from_slice(text.as_bytes());
    // One refused early closes its end.
    let _ = ask.stdin.take().unwrap().write_all(&request);
    ask.wait().unwrap().success()
}

/// Makes builder `name`'s word of its clean check `seconds` old.
pub(super) fn age_clean(f: &Fixture, name: &str, seconds: u64) {
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds);
    let note = f.scratch.join(format!("repo/builder-clean-{name}"));
    let note = File::options().write(true).open(note).unwrap();
    note.set_modified(old).unwrap();
}

#[test]
#[ignore = "requires host Git"]
fn the_queue_shows_a_clean_check_of_main_that_failed() {
    let (f, _) = start("sha1", "candidate");
    f.run(&["set-builder", "repo", "test", "0", "10", "1"]);
    let send =
        |name: &str, suite: u8, len: usize, text: &str| tell_clean(&f, name, suite, len, text);
    let tell = |text: &str| send("test", 0xaa, text.len(), text);
    let page = |query: &str| review::get(&mut review::request(&f, query), 200);
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let failed = format!("{commit} fail 1\ncargo test a&b\ntd-c#1\n");
    assert!(!send("test", 0xab, failed.len(), &failed));
    assert!(!send("other", 0xaa, failed.len(), &failed));
    assert!(!send("test", 0xaa, failed.len() + 1, &failed));
    assert!(!send("test", 0xaa, failed.len() - 1, &failed));
    assert!(!tell("elsewhere fail 0\n"));
    assert!(!page("builders").contains("every check on main"));
    assert!(tell(&failed));
    for query in ["", "builders"] {
        let page = page(query);
        assert!(page.contains("test ran every check on main at <code>0123456789ab</code>"));
        assert!(page.contains("<li><code>cargo test a&amp;b</code></li><li><code>td-c#1</code>"));
        assert!(page.contains("1 step had passed before on the same content."));
    }
    // One that passed takes its place, and is news only for the builders.
    assert!(tell(&format!("{commit} pass 0\n")));
    assert!(!page("").contains("ran every check on main"));
    assert!(page("builders").contains("from an empty disk. All passed."));
    // While one has the machine to itself the page says why others wait.
    assert!(tell(&format!("{commit} run 0\n")));
    for query in ["", "builders"] {
        let page = page(query);
        assert!(page.contains("test runs every check on main from an empty disk, since none has"));
        assert!(page.contains("full checks wait") && !page.contains("reuses no earlier result"));
    }
    age_clean(&f, "test", 91);
    assert!(!page("").contains("full checks wait"));
    // One without a verdict ends the reuse, and the page says so.
    assert!(tell(&format!("{commit} none 0 off\n")));
    let shown = page("");
    assert!(shown.contains("test could not finish every check on main at"));
    assert!(shown.contains("No result") && shown.contains("test reuses no earlier result"));
    age_clean(&f, "test", 15 * 24 * 60 * 60);
    assert!(!page("builders").contains("every check on main"));
}

#[test]
#[ignore = "requires TD_FORGE_KVM, host Git and a private KVM test root"]
fn a_full_machine_frees_what_it_can_and_then_takes_no_check() {
    use std::os::unix::fs::PermissionsExt;
    let Some(kit) = guest_kit() else {
        return;
    };
    let (f, guard) = enroll_guest(Some(kit.as_ref()));
    let images = guard.join("jobs".repeat(32)).join("guest-image");
    td_fs::private_dir(&images).unwrap();
    for old in ["a", "b"] {
        fs::create_dir(images.join(old)).unwrap();
        fs::write(images.join(old).join("system.raw"), "old").unwrap();
    }
    let pinned = guard.join("jobs".repeat(32)).join("pinned");
    td_fs::private_dir(&pinned).unwrap();
    let month = std::time::Duration::from_secs(31 * 24 * 60 * 60);
    fs::File::create(pinned.join("0"))
        .and_then(|f| f.set_modified(std::time::SystemTime::now() - month))
        .unwrap();
    // 31 GiB with both old images, 32 with one.
    let stub = f.scratch.join("stub");
    fs::create_dir(&stub).unwrap();
    let write = |name: &str, body: &str| {
        let path = stub.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    };
    let count = format!(
        "set -- {}/*; echo $((33 - $#)) 1073741824",
        images.display()
    );
    write("stat", &count);
    let path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(
        [stub.clone()]
            .into_iter()
            .chain(std::env::split_paths(&path)),
    )
    .unwrap();
    let serve = || {
        let mut cmd = managed(&f, "serve");
        cmd.env("PATH", &path);
        schedule::Service(cmd.spawn().unwrap())
    };
    let worker = serve();
    wait_for(|| health(&f).starts_with("idle "));
    assert_eq!(fs::read_dir(&images).unwrap().count(), 1);
    assert!(pinned.join("0").exists());
    assert!(managed(&f, "disable").status().unwrap().success());
    expect_off(worker);
    // Nothing helps any more: the queue and the builders say why it idles.
    write("stat", "echo 9 1073741824");
    assert!(managed(&f, "enable").status().unwrap().success());
    let worker = serve();
    let said = "laptop takes no checks: 9 GB free, 32 needed.";
    wait_for(|| review::get(&mut review::request(&f, ""), 200).contains(said));
    assert!(review::get(&mut review::request(&f, "builders"), 200).contains(said));
    assert_eq!(fs::read_dir(&images).unwrap().count(), 0);
    assert!(!pinned.join("0").exists());
    assert_eq!(f.run(&["builder-status", "repo"]), "laptop 0 0\n");
    assert!(managed(&f, "disable").status().unwrap().success());
    expect_off(worker);
    // It takes none either where it cannot tell.
    write("stat", "exit 1");
    assert!(managed(&f, "enable").status().unwrap().success());
    let worker = serve();
    wait_for(|| {
        let health = health(&f);
        assert!(!health.starts_with("idle "), "{health}");
        health.contains(" local ")
    });
    assert!(managed(&f, "disable").status().unwrap().success());
    expect_off(worker);
}

#[test]
#[ignore = "requires host Git"]
fn interrupted_assignment_acknowledgment_matches_the_reviewed_snapshot() {
    let (f, _guard) = enrolled();
    let state = f.scratch.join(".td-forge-worker");
    let status = || {
        let out = managed(&f, "settings").output().unwrap();
        assert!(out.status.success());
        assert!(out.stdout.len() < 2048);
        String::from_utf8(out.stdout).unwrap()
    };
    let token = |snapshot: &str| {
        snapshot
            .lines()
            .last()
            .unwrap()
            .strip_prefix("reconcile ")
            .unwrap()
            .to_owned()
    };
    let acknowledge = |slot: &str, job: &str, stamp: &str| {
        managed(&f, "acknowledge")
            .args([slot, job, stamp])
            .output()
            .unwrap()
            .status
            .success()
    };
    let unknown = state.join("slot-1");
    let known = state.join("slot-16");
    let job = "1".repeat(64);
    fs::write(&unknown, "unknown").unwrap();
    fs::write(&known, &job).unwrap();
    assert!(!status().contains("reconcile "));
    assert!(managed(&f, "disable").status().unwrap().success());
    let original = token(&status());
    assert_eq!(original.len(), 64);
    assert!(!acknowledge("16", &"1".repeat(12), &original));
    assert!(!acknowledge("1", &job, &original));
    assert!(!acknowledge("2", "unknown", &original));
    assert!(!acknowledge("1", "unknown", "invalid"));
    {
        let lock = File::open(&state).unwrap();
        lock.lock().unwrap();
        let _lock = td_fs::HeldLock::new(lock);
        assert!(!status().contains("reconcile "));
        assert!(!acknowledge("1", "unknown", &original));
    }
    fs::copy(state.join("configured"), state.join("enabled")).unwrap();
    assert!(!acknowledge("1", "unknown", &original));
    let worker = schedule::Service(managed(&f, "serve").spawn().unwrap());
    wait_for(|| health(&f).contains(" interrupted "));
    assert!(!acknowledge("1", "unknown", &original));
    assert!(managed(&f, "disable").status().unwrap().success());
    expect_off(worker);
    let prior = token(&status());
    let temp = state.join("replacement");
    fs::write(&temp, "unknown").unwrap();
    fs::rename(&temp, &unknown).unwrap();
    assert!(!acknowledge("1", "unknown", &prior));
    assert!(unknown.exists());
    let current = token(&status());
    assert!(acknowledge("16", &job, &current));
    assert!(unknown.exists() && !known.exists());
    assert!(!acknowledge("1", "unknown", &current));
    assert!(!managed(&f, "enable").output().unwrap().status.success());
    assert!(acknowledge("1", "unknown", &token(&status())));
    assert!(!status().contains("reconcile "));
    assert_eq!(
        managed(&f, "summary").output().unwrap().stdout,
        b"disabled 1\n"
    );
}

#[test]
#[ignore = "requires host Git"]
fn managed_worker_counts_confirmed_jobs_only_in_this_session() {
    let (f, _guard) = enrolled();
    let worker = schedule::Service(managed(&f, "serve").spawn().unwrap());
    let failed = docs(&f, false);
    wait_for(|| {
        let line = health(&f);
        line.starts_with("idle ") && line.contains(" 0 1 0 1 1 ") && line.contains(" check ")
    });
    assert!(schedule::latest(&f, &format!("3:{failed}"))
        .status(&f)
        .starts_with("fail "));
    let out = managed(&f, "status").output().unwrap();
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("1 completed, 1 failed in "));
    drop(worker);
    assert_eq!(health(&f), "offline - 0 0 0 0 0 0 none -");
    let worker = schedule::Service(managed(&f, "serve").spawn().unwrap());
    wait_for(|| {
        let line = health(&f);
        line.starts_with("idle ") && line.contains(" 0 1 0 0 0 ") && line.ends_with(" none -")
    });
    assert!(managed(&f, "disable").status().unwrap().success());
    expect_off(worker);
}

#[test]
#[ignore = "requires host Git"]
fn managed_worker_drain_and_persistence_failure() {
    for fail in [false, true] {
        let (f, _guard) = enrolled();
        let _worker = schedule::Service(managed(&f, "serve").spawn().unwrap());
        wait_for(|| f.run(&["builder-status", "repo"]).contains("laptop 1 0"));
        let state = f.scratch.join(".td-forge-worker");
        let slot = state.join("slot-1");
        if fail {
            fs::create_dir(&slot).unwrap();
        }
        let lock = File::open(f.scratch.join("trusted")).unwrap();
        lock.lock().unwrap();
        let tip = docs(&f, true);
        let status = || managed(&f, "status").output().unwrap().stdout;
        if fail {
            wait_for(|| !state.join("enabled").exists());
            fs::remove_dir(&slot).unwrap();
        } else {
            wait_for(|| fs::metadata(&slot).is_ok_and(|m| m.len() == 64));
            assert!(health(&f).starts_with("busy "));
            assert!(managed(&f, "disable").status().unwrap().success());
            assert!(status().starts_with(b"draining\nslot 1 "));
            assert!(health(&f).starts_with("busy "));
        }
        drop(lock);
        wait_for(|| status() == b"disabled\n");
        let plan = schedule::latest(&f, &format!("3:{tip}"));
        assert!(plan
            .status(&f)
            .starts_with(if fail { "running " } else { "pass " }));
    }
}

#[test]
#[ignore = "requires host Git and Cargo"]
fn managed_worker_trusted_setup() {
    let (f, _) = start("sha1", "candidate");
    let (guard, paths) = inputs(&f);
    let root = f.scratch.join("trusted");
    f.git(&["clone", "--local", ".", "trusted"]);
    fs::create_dir_all(root.join("builder/src")).unwrap();
    fs::create_dir_all(root.join("builder/eval/src")).unwrap();
    fs::write(root.join(".gitignore"), "/target\n/.td-build-cache\n").unwrap();
    fs::write(root.join("builder/Cargo.toml"),"[workspace]\nmembers=['eval']\n[package]\nname='td-builder'\nversion='0.1.0'\nedition='2021'\n").unwrap();
    fs::write(
        root.join("builder/src/main.rs"),
        r#"
fn main() {
    assert_eq!(std::env::args().skip(1).collect::<Vec<_>>(), ["gate-crates", "warm-native"]);
    for name in ["GIT_DIR", "GIT_WORK_TREE", "TD_ROOT"] {
        assert!(std::env::var_os(name).is_none());
    }
    let base = std::path::Path::new(".td-build-cache/crate-vendor");
    assert!(base.join("system-x86-64").is_file());
    assert!(base.join("forge-server-x86-64").is_file());
    if base.join("fail-warm").exists() {
        std::process::exit(1);
    }
    for set in ["td-net", "td-crypto"] {
        let vendor = base.join(set).join("vendor");
        std::fs::create_dir_all(&vendor).unwrap();
        std::fs::write(vendor.join(".warm-complete"), b"native").unwrap();
        std::fs::write(vendor.join("example.crate"), b"archive").unwrap();
    }
}
"#,
    )
    .unwrap();
    fs::write(root.join("builder/eval/Cargo.toml"),"[package]\nname='td-recipe'\nversion='0.1.0'\nedition='2021'\n[[bin]]\nname='td-recipe-eval'\npath='src/main.rs'\n").unwrap();
    fs::write(
        root.join("builder/eval/src/main.rs"),
        r#"
fn main(){
    assert_eq!(std::env::args().nth(1).unwrap(),"warm");
    assert!(std::env::var("TD_BUILDER_SELF").unwrap().ends_with("target/release/td-builder"));
    let base=std::path::Path::new(".td-build-cache/crate-vendor");
    std::fs::create_dir_all(base).unwrap();
    std::fs::write(base.join(std::env::args().nth(2).unwrap()),b"warm").unwrap();
}
"#,
    )
    .unwrap();
    assert!(Command::new("cargo")
        .current_dir(root.join("builder"))
        .args(["generate-lockfile", "--offline"])
        .status()
        .unwrap()
        .success());
    f.git(&["-C", "trusted", "add", "."]);
    f.git(&[
        "-C",
        "trusted",
        "-c",
        "user.name=test",
        "-c",
        "user.email=t@example.test",
        "commit",
        "-m",
        "tools",
    ]);
    let sources = f.scratch.join(".td/sources");
    fs::create_dir_all(&sources).unwrap();
    fs::write(sources.join("pin"), b"archive").unwrap();
    let prepare = |op, dest: &Path| {
        managed(&f, op)
            .env(
                "PATH",
                format!("{}/bin:{}", paths[3], std::env::var("PATH").unwrap()),
            )
            .args(["2", SUITE])
            .arg(&root)
            .arg(f.scratch.path())
            .arg(dest)
            .args(["--connect", SERVER])
            .env("GIT_DIR", "wrong")
            .env("GIT_WORK_TREE", "wrong")
            .env("TD_ROOT", "wrong")
            .env("TD_BUILDER_SELF", "wrong")
            .env("RUSTC", "wrong")
            .output()
            .unwrap()
    };
    let setup = |dest: &Path| prepare("setup", dest);
    for invalid in [
        root.join("target/dest"),
        sources.join("bad"),
        guard.join("bad:dest"),
    ] {
        assert!(!setup(&invalid).status.success());
        assert!(!invalid.exists());
    }
    let dest = guard.join("good");
    let result = prepare("setup-new", &dest);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let inputs = dest.join("inputs");
    for target in ["system-x86-64", "forge-server-x86-64"] {
        assert_eq!(
            fs::read(inputs.join("sources/crate-vendor").join(target)).unwrap(),
            b"warm"
        );
    }
    assert_eq!(fs::read(inputs.join("sources/pin")).unwrap(), b"archive");
    let crypto = Path::new("crate-vendor").join("td-crypto");
    let marker_path = crypto.join("vendor/.warm-complete");
    assert_eq!(
        fs::read(inputs.join("sources").join(&marker_path)).unwrap(),
        b"native"
    );
    assert_eq!(
        managed(&f, "summary").output().unwrap().stdout,
        b"disabled 2\n"
    );
    let saved = f.scratch.join(".td-forge-worker/configured");
    {
        let state = saved.parent().unwrap();
        let preparing = fs::File::open(state.join("preparing")).unwrap();
        let guard = fs::File::open(state).unwrap();
        guard.lock().unwrap();
        preparing.lock().unwrap();
        // Dropping these unlocks: a child another test is starting holds a
        // copy of each until it execs, and a close alone leaves it locked.
        let _held = [guard, preparing].map(td_fs::HeldLock::new);
        assert_eq!(
            managed(&f, "summary").output().unwrap().stdout,
            b"preparing 2\n"
        );
    }
    let profile = fs::read(&saved).unwrap();
    let settings = || {
        let out = managed(&f, "settings").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let first = settings();
    assert!(
        first.starts_with("disabled 2\nhealth offline - 0 0 0 0 0 0 none -\nrefresh "),
        "{first}"
    );
    let record = first.lines().last().unwrap();
    let token = record.split(' ').nth(1).unwrap();
    assert_eq!(token.len(), 64);
    assert_eq!(record, format!("refresh {token} {SUITE}"));
    let refresh = |dir: &Path| {
        managed(&f, "refresh")
            .env(
                "PATH",
                format!("{}/bin:{}", paths[3], std::env::var("PATH").unwrap()),
            )
            .args([token, &"b".repeat(64)])
            .arg(&root)
            .arg(f.scratch.path())
            .arg(dir)
            .output()
            .unwrap()
    };
    let next = guard.join("next");
    let marker = saved.parent().unwrap().join("slot-16");
    fs::write(&marker, "unknown").unwrap();
    assert!(!settings().contains("refresh "));
    assert!(!refresh(&next).status.success());
    fs::remove_file(marker).unwrap();
    {
        let lock = File::open(saved.parent().unwrap()).unwrap();
        lock.lock().unwrap();
        let _lock = td_fs::HeldLock::new(lock);
        assert!(!settings().contains("refresh "));
        assert!(!refresh(&next).status.success());
    }
    assert!(!next.exists());
    let alias = guard.join("old");
    std::os::unix::fs::symlink(&dest, &alias).unwrap();
    assert!(!refresh(&alias.join("new")).status.success());
    assert!(!dest.join("new").exists());
    // Redirecting an existing input tree cannot hide it from the overlap check.
    let moved = guard.join("moved");
    fs::rename(&inputs, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &inputs).unwrap();
    assert!(!refresh(&moved.join("reports/new")).status.success());
    assert!(!refresh(&inputs.join("reports/new")).status.success());
    assert!(!moved.join("reports/new").exists());
    fs::remove_file(&inputs).unwrap();
    fs::rename(&moved, &inputs).unwrap();
    for redirected in [
        root.join(".td-build-cache"),
        root.join("target"),
        root.join(".td-build-cache/crate-vendor"),
        sources.clone(),
    ] {
        let original = f.scratch.join("original");
        fs::rename(&redirected, &original).unwrap();
        std::os::unix::fs::symlink(inputs.join("sources"), &redirected).unwrap();
        let result = refresh(&next);
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("keep the previous cache separate")
        );
        assert!(!next.exists());
        fs::remove_file(&redirected).unwrap();
        fs::rename(&original, &redirected).unwrap();
    }
    assert!(!setup(&dest).status.success());
    for name in [
        Path::new("crate-vendor").join("td-net"),
        crypto.join("vendor"),
        crypto.join("vendor/example.crate"),
        crypto,
    ] {
        let redirected = root.join(".td-build-cache").join(&name);
        let original = f.scratch.join("original");
        fs::rename(&redirected, &original).unwrap();
        std::os::unix::fs::symlink(inputs.join("sources").join(&name), &redirected).unwrap();
        let result = refresh(&next);
        assert!(!result.status.success(), "{name:?}");
        assert!(!next.exists());
        assert_eq!(fs::read(&saved).unwrap(), profile);
        fs::remove_file(&redirected).unwrap();
        fs::rename(&original, &redirected).unwrap();
    }
    let other = guard.join("other");
    let stale = prepare("setup-new", &other);
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("builder already configured"));
    assert!(!other.exists());
    assert_eq!(fs::read(&saved).unwrap(), profile);
    fs::write(root.join("dirty"), b"x").unwrap();
    assert!(!setup(&other).status.success());
    assert!(!refresh(&next).status.success());
    assert!(!next.exists());
    assert!(!other.exists());
    fs::remove_file(root.join("dirty")).unwrap();
    fs::create_dir(sources.join("crate-vendor")).unwrap();
    assert!(!setup(&other).status.success());
    assert!(!other.join("inputs").exists());
    assert!(!refresh(&guard.join("failed")).status.success());
    assert_eq!(fs::read(&saved).unwrap(), profile);
    fs::remove_dir(sources.join("crate-vendor")).unwrap();
    fs::remove_file(root.join(".td-build-cache").join(&marker_path)).unwrap();
    let fail = root.join(".td-build-cache/crate-vendor/fail-warm");
    fs::write(&fail, b"").unwrap();
    let failed = guard.join("failed-warm");
    let rejected = refresh(&failed);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("preparing native Cargo sources"));
    assert!(!failed.join("inputs").exists());
    assert_eq!(fs::read(&saved).unwrap(), profile);
    fs::remove_file(fail).unwrap();
    assert!(managed(&f, "enable").status().unwrap().success());
    assert!(!settings().contains("refresh "));
    assert!(!refresh(&next).status.success());
    assert!(!next.exists());
    assert!(managed(&f, "disable").status().unwrap().success());
    fs::write(inputs.join("reports/keep"), "old").unwrap();
    fs::write(sources.join("pin"), "fresh").unwrap();
    let out = refresh(&next);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(next.join("inputs/sources/pin")).unwrap(), b"fresh");
    assert_eq!(
        fs::read(next.join("inputs/sources").join(marker_path)).unwrap(),
        b"native"
    );
    assert_eq!(fs::read(inputs.join("sources/pin")).unwrap(), b"archive");
    assert_eq!(fs::read(inputs.join("reports/keep")).unwrap(), b"old");
    assert!(settings().starts_with("disabled 2\n"));
    assert!(!settings().contains(token));
    let current = fs::read_to_string(&saved).unwrap();
    assert!(current.starts_with(&format!("2\n{}\n", "b".repeat(64))));
    assert!(current.ends_with(&format!("--connect\n{SERVER}\n")));
    let stale = guard.join("stale");
    assert!(!refresh(&stale).status.success());
    assert!(!stale.exists());
    assert_eq!(fs::read_to_string(&saved).unwrap(), current);
    assert!(managed(&f, "enable").status().unwrap().success());
    assert_eq!(
        managed(&f, "summary").output().unwrap().stdout,
        b"enabled 2\n"
    );
}
