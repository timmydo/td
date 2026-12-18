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

pub fn exercise(cli: impl Fn() -> Command, dir: &Path, token: &Path, archive: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let client = dir.join("desktop.json");
    fs::write(&client,r#"{"installed":{"client_id":"123-test.apps.googleusercontent.com","client_secret":"test-secret","project_id":"td-example"}}"#).unwrap();
    fs::set_permissions(&client, fs::Permissions::from_mode(0o600)).unwrap();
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
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let mut log = String::new();
        for _ in 0..2 {
            reader.read_line(&mut log).unwrap();
        }
        let (head, state) = log.trim_end().split_once("&state=").unwrap();
        assert_eq!(state.len(), 43);
        assert_eq!(
            head.contains("&prompt=select_account%20consent&"),
            bootstrap
        );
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
