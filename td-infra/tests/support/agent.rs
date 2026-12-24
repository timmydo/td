use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, ExitCode};

pub fn helper(token: &Path, method: &str, url: &str) -> ExitCode {
    assert_eq!(fs::read(token).unwrap(), b"private-rehearsal");
    assert!(!url.contains("cloudflare"));
    if method == "POST" {
        let body = std::io::read_to_string(std::io::stdin()).unwrap();
        if url=="https://cloudresourcemanager.googleapis.com/v1/projects/git-forge-1:testIamPermissions"{
            assert!(body.starts_with(r#"{"permissions":["#));
            println!(r#"{{"status":200,"body":{body}}}"#);
        } else {
            assert_eq!(url,"https://compute.googleapis.com/compute/v1/projects/git-forge-1/global/images");
            assert!(body.contains("https://storage.googleapis.com/git-forge-1-test-images/forge-test-001.tar.gz"));
            fs::write(token.with_extension("create"),"attempted").unwrap();
            return ExitCode::FAILURE;
        }
    } else {
        assert_eq!(method, "GET");
        if url.contains("/o/forge-test-001.tar.gz?") {
            println!(
                r#"{{"status":200,"body":{{"bucket":"git-forge-1-test-images","name":"forge-test-001.tar.gz","generation":"77","size":"3","crc32c":"Nks/tw=="}}}}"#
            );
        } else if url.contains("/iam/testPermissions?") {
            println!(
                r#"{{"status":200,"body":{{"permissions":["storage.objects.create","storage.objects.get"]}}}}"#
            );
        } else if url.ends_with("/zones/us-central1-a") {
            println!(r#"{{"status":200,"body":{{"name":"us-central1-a","status":"UP"}}}}"#);
        } else if url.ends_with("/machineTypes/e2-standard-2") {
            println!(
                r#"{{"status":200,"body":{{"name":"e2-standard-2","zone":"us-central1-a"}}}}"#
            );
        } else {
            assert!(
                url.starts_with("https://compute.googleapis.com/compute/v1/projects/git-forge-1/")
            );
            let race = token.with_extension("race");
            let late = token.with_extension("late");
            if url.ends_with("/global/images/forge-test-001") && late.exists() {
                println!("{}", fs::read_to_string(late).unwrap());
            } else if url.ends_with("/global/images/forge-test-001") && race.exists() {
                fs::rename(race, late).unwrap();
                println!(r#"{{"status":404}}"#);
            } else if token.with_extension("create").exists() {
                println!(r#"{{"status":200,"body":{{}}}}"#);
            } else {
                println!(r#"{{"status":404}}"#);
            }
        }
    }
    ExitCode::SUCCESS
}

pub fn exercise(cli: impl Fn() -> Command, dir: &Path, home: &Path) {
    let setup = cli()
        .args([
            "context",
            "create",
            "test",
            concat!(env!("CARGO_MANIFEST_DIR"), "/rehearsal.example.json"),
        ])
        .output()
        .unwrap();
    assert!(setup.status.success(), "{setup:?}");
    assert!(cli()
        .args(["context", "use", "prod"])
        .output()
        .unwrap()
        .status
        .success());
    let token = home.join("test/gcp.token");
    fs::write(&token, b"private-rehearsal").unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    let marker = token.with_extension("create");
    let archive = dir.join("forge-test-001.tar.gz");
    fs::write(&archive, b"abc").unwrap();
    let grant = ["--allow-provision", archive.to_str().unwrap(), "77"];
    let run = |context: &str, request: &str, args: &[&str], ok: bool| {
        let output = cli()
            .args(["--context", context, "agent"])
            .args(args)
            .env("SSH_ORIGINAL_COMMAND", request)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), ok, "{request:?} {output:?}");
        let error = String::from_utf8(output.stderr).unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!error.contains("private-rehearsal"));
        assert!(!text.contains("private-rehearsal"));
        if ok {
            text
        } else {
            assert!(text.is_empty());
            error
        }
    };
    assert!(run("test", "plan forge", &[], true).contains("git-forge-1"));
    assert!(run("prod", "plan forge", &[], true).contains("td-example"));
    for cmd in [
        "",
        "login",
        "logout",
        "context list",
        "--context prod status forge",
        "status forge\n",
        "status forge; true",
        "preflight forge dns",
        "apply forge publish 192.0.2.1",
        "apply forge upload /etc/hosts",
        "apply forge recover copy",
        "apply forge schedule",
        "schedule-status forge",
        "apply forge snapshot a",
        "agent",
        "plan /etc/passwd",
    ] {
        assert!(run("test", cmd, &grant, false).contains("not authorized"));
    }
    assert!(run("prod", "apply forge", &grant, false).contains("not authorized"));
    assert!(run("test", "apply forge", &[], false).contains("not authorized"));
    assert!(run("test", "preflight forge", &[], true).contains(r#""preflight":"fresh""#));
    assert!(!run("test", "status forge", &[], false).contains("not authorized"));
    let mut stale = grant;
    *stale.last_mut().unwrap() = "76";
    assert!(run("test", "apply forge", &stale, false).contains("generation changed"));
    fs::write(&archive, b"def").unwrap();
    assert!(run("test", "apply forge", &grant, false).contains("checksum"));
    assert!(!marker.exists());
    fs::write(&archive, b"abc").unwrap();
    let plan = run("test", "plan forge", &[], true);
    let mut image = plan
        .lines()
        .filter_map(|line| td_json::parse(line).ok())
        .find(|v| v.get("kind").and_then(|k| k.as_str()) == Some("image"))
        .unwrap()
        .get("body")
        .unwrap()
        .clone();
    image.insert("id", "11");
    image.insert("diskSizeGb", "100");
    image.insert("status", "READY");
    fs::write(
        token.with_extension("race"),
        format!(r#"{{"status":200,"body":{image}}}"#),
    )
    .unwrap();
    let late = run("test", "apply forge", &grant, false);
    assert!(late.contains("already in use"), "{late}");
    fs::remove_file(token.with_extension("late")).unwrap();
    assert!(run("test", "apply forge", &grant, false).contains("unconfirmed"));
    assert!(marker.exists());
    assert!(run("test", "apply forge", &grant, false).contains("already in use"));
}
