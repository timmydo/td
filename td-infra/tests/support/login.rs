use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn helper(op: &str) -> ExitCode {
    assert_eq!(std::env::vars_os().count(), 0);
    let text = std::io::read_to_string(std::io::stdin()).unwrap();
    let data = td_json::parse(&text).unwrap();
    let field = |name| data.get(name).unwrap().as_str().unwrap();
    match op {
        "exchange" => {
            assert_eq!(field("client_secret"), "test-secret");
            assert_eq!(field("code_verifier").len(), 43);
            if field("code") == "session" {
                println!(r#"{{"access_token":"session-token"}}"#);
                return ExitCode::SUCCESS;
            }
            if field("code") == "broken" {
                eprintln!("provider-private");
                return ExitCode::FAILURE;
            }
            if field("code") == "denied" {
                println!(r#"{{"access_token":"denied-token"}}"#);
                return ExitCode::SUCCESS;
            }
            assert_eq!(field("code"), "sample/token");
            println!(r#"{{"access_token":"user-token"}}"#);
        }
        "impersonate" => {
            assert_eq!(field("access_token"), "user-token");
            assert_eq!(
                field("service_account"),
                "forge-publisher@td-example.iam.gserviceaccount.com"
            );
            let end = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 3600;
            let expiry = td_civil::format_rfc3339_utc(i64::try_from(end).unwrap());
            println!(r#"{{"access_token":"service-token","expire_time":"{expiry}"}}"#);
        }
        _ => panic!(),
    }
    ExitCode::SUCCESS
}

/// Answers a sign-in `link` as the browser would after the person chose:
/// sends `code` to the callback the link names. The callback's reply.
pub fn answer(link: &str, code: &str) -> String {
    let (head, state) = link.trim_end().split_once("&state=").unwrap();
    assert_eq!(state.len(), 43);
    assert!(head.contains("code_challenge_method=S256"));
    let port = head
        .split_once("127.0.0.1%3A")
        .unwrap()
        .1
        .split_once("%2F")
        .unwrap()
        .0
        .parse::<u16>()
        .unwrap();
    let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        socket,
        "GET /?state={state}&code={code} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
    )
    .unwrap();
    let reply = std::io::read_to_string(socket).unwrap();
    assert!(reply.starts_with("HTTP/1.1 200"));
    reply
}

/// What the person is told to choose: the project administrator for
/// bootstrap, cleanup and operator sessions, else the agent account.
pub fn signer(administrator: bool) -> &'static str {
    if administrator {
        "Choose the project administrator of td-example."
    } else {
        "Choose the agent Google account, the one allowed to impersonate forge-publisher@td-example.iam.gserviceaccount.com."
    }
}

fn consent(
    child: &mut std::process::Child,
    code: &str,
    bootstrap: bool,
) -> (BufReader<std::process::ChildStderr>, String, String) {
    let mut reader = BufReader::new(child.stderr.take().unwrap());
    let mut log = String::new();
    for _ in 0..3 {
        reader.read_line(&mut log).unwrap();
    }
    let mut lines = log.lines();
    assert_eq!(lines.next(), Some(signer(bootstrap)), "{log}");
    assert_eq!(
        lines.next(),
        Some("Open this URL on this computer in the next five minutes. Keep it private.")
    );
    let link = lines.next().unwrap();
    assert!(link.starts_with(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id=123-test.apps.googleusercontent.com&"
    ));
    assert_eq!(
        link.contains("&prompt=select_account%20consent&"),
        bootstrap
    );
    let reply = answer(link, code);
    (reader, log, reply)
}

pub fn exercise(cli: impl Fn() -> Command, dir: &Path, token: &Path, archive: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let client = dir.join("desktop.json");
    fs::write(&client,r#"{"installed":{"client_id":"123-test.apps.googleusercontent.com","client_secret":"test-secret","project_id":"td-example"}}"#).unwrap();
    fs::set_permissions(&client, fs::Permissions::from_mode(0o600)).unwrap();
    session(&cli, dir, &client);
    let selected = || {
        let mut cmd = cli();
        cmd.args(["--context", "prod"]);
        cmd
    };
    let verify = || {
        selected()
            .args(["verify-upload", "forge"])
            .arg(archive)
            .output()
            .unwrap()
    };
    for (code, bootstrap) in [
        ("sample%2Ftoken", false),
        ("broken", false),
        ("sample%2Ftoken", true),
        ("denied", true),
    ] {
        let mut cmd = selected();
        cmd.args(["--browser", "print"]);
        if bootstrap {
            cmd.args(["apply", "bootstrap"])
                .arg(&client)
                .arg("ops@example.org");
        } else {
            cmd.arg("login").arg(&client);
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut reader, mut log, reply) = consent(&mut child, code, bootstrap);
        reader.read_to_string(&mut log).unwrap();
        let output = child.wait_with_output().unwrap();
        let ok = code != "broken" && !bootstrap;
        if code == "denied" {
            assert!(
                log.contains("GET project metadata") && log.contains("HTTP 403"),
                "{log}"
            );
            assert!(!log.contains("cloudresourcemanager.googleapis.com"));
        } else if bootstrap {
            assert!(log.contains("wrong or inactive project"), "{log}");
        }
        assert_eq!(output.status.success(), ok, "{log}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(stdout.contains(r#""login":true"#), ok);
        for secret in [
            "provider-private",
            "denied-token",
            "test-secret",
            "sample/token",
            "user-token",
            "service-token",
        ] {
            assert!(![&log, &stdout, &reply].iter().any(|s| s.contains(secret)));
        }
        let meta = fs::symlink_metadata(token).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(meta.nlink(), 1);
        assert_eq!(fs::read(token).unwrap(), b"service-token");
        assert!(verify().status.success());
    }
    fs::File::open(token)
        .unwrap()
        .set_modified(UNIX_EPOCH)
        .unwrap();
    let stale = verify();
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("stale"));
    for _ in 0..2 {
        let logout = selected().arg("logout").output().unwrap();
        assert!(logout.status.success());
        assert!(!token.exists());
    }
}

struct Broker(std::process::Child);
impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn session(cli: &impl Fn() -> Command, dir: &Path, client: &Path) {
    let root = dir.join("sessions");
    let selected = || {
        let mut c = cli();
        c.env("TD_INFRA_HOME", &root).args(["--context", "trial"]);
        c
    };
    let profile = dir.join("profile");
    fs::write(
        &profile,
        include_str!("../../rehearsal.example.json").replace("git-forge-1", "td-example"),
    )
    .unwrap();
    let made = cli()
        .env("TD_INFRA_HOME", &root)
        .args(["context", "create", "trial"])
        .arg(profile)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let mut server = Broker(
        selected()
            .args(["--browser", "print", "operator-session"])
            .arg(client)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (mut reader, mut log, _) = consent(&mut server.0, "session", true);
    let mut ready = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert!(ready.contains(r#""lifetime_seconds":2700"#), "{ready}");
    let endpoint = root.join("trial/.operator/session");
    assert_eq!(
        fs::symlink_metadata(&endpoint).unwrap().mode() & 0o777,
        0o600
    );
    let request = |args: &[&str], ok: bool| {
        let output = selected()
            .env("TD_INFRA_NET", "/never-use-requester-helper")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), ok, "{args:?} {output:?}");
        let result = String::from_utf8(output.stdout).unwrap()
            + std::str::from_utf8(&output.stderr).unwrap();
        assert!(!result.contains("session-token") && !result.contains("test-secret"));
        result
    };
    assert!(request(&["operator-status"], true).contains("remaining_seconds"));
    assert!(request(
        &["apply", "bootstrap", "--session", "other@example.org"],
        false
    )
    .contains("unauthorized"));
    assert!(
        request(&["apply", "forge", "teardown", "--session", "wrong"], false).contains("SHA-256")
    );
    let inventory = ["inventory", "forge", "--session"];
    let original = request(&inventory, true);
    assert!(original.contains(r#""state":"empty""#));
    let config = root.join("trial/context.json");
    let raw = fs::read_to_string(&config).unwrap();
    fs::write(&config, raw.replace("192.0.2.42", "192.0.2.43")).unwrap();
    assert!(request(&inventory, false).contains("context changed"));
    fs::write(&config, raw).unwrap();
    assert_eq!(request(&inventory, true), original);
    assert!(!root.join("trial/gcp.token").exists());
    let busy = fs::File::open(root.join("trial")).unwrap();
    busy.try_lock().unwrap();
    fs::write(&config, b"invalid").unwrap();
    assert!(request(&["operator-logout"], true).contains(r#""operator":false"#));
    busy.unlock().unwrap();
    fs::write(&config, fs::read(dir.join("profile")).unwrap()).unwrap();
    assert!(server.0.wait().unwrap().success());
    reader.read_to_string(&mut log).unwrap();
    assert!(!log.contains("session-token") && !log.contains("test-secret"));
    assert!(!endpoint.exists());
    assert!(request(&inventory, false).contains("unavailable"));

    let mut granted = Broker(
        selected()
            .args(["--browser", "print", "operator-session"])
            .arg(client)
            .args(["--bootstrap", "ops@example.org"])
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (_reader, _, _) = consent(&mut granted.0, "sample%2Ftoken", true);
    ready.clear();
    BufReader::new(granted.0.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert!(ready.contains("lifetime_seconds"));
    let bootstrap = |user: &str| request(&["apply", "bootstrap", "--session", user], false);
    assert!(bootstrap("other@example.org").contains("unauthorized"));
    // Only the approved principal may reach the fake project lookup.
    assert!(bootstrap("ops@example.org").contains("wrong or inactive project"));
    request(&["operator-logout"], true);
    assert!(granted.0.wait().unwrap().success());
}

pub fn inventory_reply(url: &str) {
    let (status, body) = if url
        == "https://cloudresourcemanager.googleapis.com/v1/projects/td-example"
    {
        (
            200,
            r#"{"projectId":"td-example","projectNumber":"456","lifecycleState":"ACTIVE"}"#,
        )
    } else if url == "https://storage.googleapis.com/storage/v1/b/td-example-test-images" {
        (
            200,
            r#"{"name":"td-example-test-images","location":"US-CENTRAL1","projectNumber":"456","labels":{"td-forge":"forge-test","td-environment":"rehearsal"},"iamConfiguration":{"uniformBucketLevelAccess":{"enabled":true},"publicAccessPrevention":"enforced"}}"#,
        )
    } else if url.contains("maxResults=") {
        (200, "{}")
    } else {
        (404, "{}")
    };
    println!(r#"{{"status":{status},"body":{body}}}"#);
}
