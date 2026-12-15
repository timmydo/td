use super::*;

fn inputs(f: &Fixture) -> (TempDir, [String; 6]) {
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
    let input = scratch.join("jobs");
    fs::create_dir(&input).unwrap();
    (
        scratch,
        [builder, base, cache, tools, alias.join("jobs"), reports]
            .map(|p| p.to_str().unwrap().to_string()),
    )
}

fn docs(f: &Fixture, pass: bool) -> String {
    fs::write(f.scratch.path().join("notes.md"), "Notes\n").unwrap();
    f.git(&["add", "notes.md"]);
    let msg = if pass {
        "docs: notes\n\nReview-waiver: docs-only\nChecks: prose checked"
    } else {
        "missing review"
    };
    f.git(&["commit", "-m", msg]);
    f.push()
}

#[test]
#[ignore = "requires host Git"]
fn isolated_ready_and_record() {
    for (format, pass) in [("sha1", true), ("sha256", false)] {
        let (f, base) = start(format, "split");
        let (_guard, [builder, objects, cache, tools, scratch, reports]) = inputs(&f);
        let tip = docs(&f, pass);
        let plan = prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
        let cmd = [
            "run-check",
            "repo",
            SUITE,
            "--",
            SERVER,
            "ready-runner",
            SUITE,
            &builder,
            &objects,
            &cache,
            &tools,
            &scratch,
            &reports,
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
    let os_release = Path::new("/etc/os-release").exists();
    fs::write(
        root.join("tests/start.sh"),
        format!(
            r#"rustc -C linker-features=-lld --crate-name probe - -o probe <<'RUST' && ./probe
fn main() {{
    assert!(std::env::var_os("TD_FORGE_RUN").is_none());
    assert_eq!(std::path::Path::new("/etc/os-release").exists(),{os_release});
    assert!(!std::path::Path::new("../claim").exists());
    assert!(!std::path::Path::new("../candidate.bundle").exists());
    assert!(std::fs::read_to_string(std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".td/sources/input")).is_ok());
    std::fs::write("Cargo.toml","[workspace]\n").unwrap();
    assert!(std::process::Command::new("/toolchain/bin/cargo").env_clear().args(["locate-project","--workspace"]).status().unwrap().success());
    assert!(!std::path::Path::new("{reports}/private").exists());
    assert_eq!(std::fs::read_to_string("/sources/input").unwrap(),"warm");
    assert!(std::fs::write("/sources/input","changed").is_err());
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
    f.git(&["commit","-m","exercise the start preflight\n\nReviewed-by: agy/gemini-4-neon-high\nReview-effort: high\nChecks: test fixture"]);
    let tip = f.push();
    prepare(&f, &format!("3:{tip}"), &base, &tip, "0");
    let line = f.run(&[
        "run-check",
        "repo",
        SUITE,
        "--",
        SERVER,
        "ready-runner",
        SUITE,
        &builder,
        &objects,
        &cache,
        &tools,
        &scratch,
        &reports,
    ]);
    let log = fs::read_to_string(Path::new(&reports).join(line.split_whitespace().last().unwrap()))
        .unwrap();
    assert!(
        line.contains(" pass ") && log.contains("isolated compiled test passed"),
        "{log}"
    );
}

fn direct(f: &Fixture, args: &[String; 6], line: &str, bundle: &[u8]) -> std::process::Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = f
        .command(&["ready-runner", SUITE])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(line.as_bytes()).unwrap();
    input.write_all(bundle).unwrap();
    drop(input);
    child.wait_with_output().unwrap()
}

#[test]
#[ignore = "requires host Git"]
fn refuses_bad_candidate_and_unverifiable_prior() {
    let (f, base) = start("sha1", "split");
    f.reject(&["ready-child"]);
    f.reject(&["ready-child", "extra"]);
    f.reject(&["ready-runner", SUITE]);
    let (_guard, args) = inputs(&f);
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
