//! Run this same test executable as a disposable td-net stand-in.
#![allow(clippy::unwrap_used, clippy::panic)]
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, ExitCode};

#[path = "support/agent.rs"]
mod agent;
#[path = "support/login.rs"]
mod login;
#[path = "../../td-busd/src/message.rs"]
#[allow(
    dead_code,
    unused_imports,
    reason = "the fake portal uses a few messages; without a harness the codec tests keep only imports"
)]
mod message;
#[path = "../../td-busd/src/name.rs"]
#[allow(
    dead_code,
    unused_imports,
    reason = "the fake portal uses a few messages; without a harness the codec tests keep only imports"
)]
mod name;
#[path = "support/portal.rs"]
mod portal;
#[path = "../../td-busd/src/wire.rs"]
#[allow(
    dead_code,
    unused_imports,
    reason = "the fake portal uses a few messages; without a harness the codec tests keep only imports"
)]
mod wire;
fn helper(args: &[String]) -> ExitCode {
    if let [provider, op] = args {
        assert_eq!(provider, "google");
        return login::helper(op);
    }
    if let [op, host, days] = args {
        if op == "operator" {
            assert_eq!(std::env::vars_os().count(), 0);
            assert_eq!(host, "GET");
            let input = std::io::read_to_string(std::io::stdin()).unwrap();
            if input == "session-token\n" {
                login::inventory_reply(days);
                return ExitCode::SUCCESS;
            }
            assert_eq!(
                days,
                "https://cloudresourcemanager.googleapis.com/v1/projects/td-example"
            );
            if input == "denied-token\n" {
                eprintln!("provider-private");
                println!(r#"{{"status":200,"body":{{"projectId":"provider-private"}}}}"#);
                return ExitCode::from(43);
            }
            assert_eq!(input, "user-token\n");
            println!(r#"{{"status":200,"body":{{"projectId":"other-project"}}}}"#);
            return ExitCode::SUCCESS;
        }
        assert_eq!(op, "certificate");
        assert_eq!(std::env::vars_os().count(), 0);
        assert_eq!(host, "code.tdlinux.org");
        let valid = days != "8";
        let reported = if days == "9" { "other" } else { host };
        println!(r#"{{"host":"{reported}","days":{days},"valid":{valid}}}"#);
        return ExitCode::SUCCESS;
    }
    let [provider, token, method, url, rest @ ..] = args else {
        panic!("unexpected helper args")
    };
    assert_eq!(std::env::vars_os().count(), 0);
    assert_eq!(provider, "gcp");
    let path = std::path::Path::new(token);
    if path.ends_with("test/gcp.token") {
        return agent::helper(path, method, url);
    }
    if method == "GET" {
        assert_eq!(url,"https://storage.googleapis.com/storage/v1/b/td-example-private-images/o/forge-001.tar.gz?fields=bucket,name,generation,size,crc32c,contentEncoding");
        assert!(rest.is_empty());
    } else {
        assert_eq!(method, "UPLOAD");
        let [file] = rest else { panic!() };
        assert_eq!(url,"https://storage.googleapis.com/upload/storage/v1/b/td-example-private-images/o?uploadType=media&name=forge-001.tar.gz&ifGenerationMatch=0");
        assert_eq!(std::fs::read(file).unwrap(), b"abc");
    }
    let contents = std::fs::read_to_string(token).unwrap();
    let mode = contents.as_str();
    let checksum = match mode {
        "corrupt" => r#","crc32c":"AAAAAA==""#,
        "absent" => "",
        "encoded" => r#","contentEncoding":"gzip","crc32c":"Nks/tw==""#,
        _ => r#","crc32c":"Nks/tw==""#,
    };
    let size = if mode == "wrong" { 4 } else { 3 };
    println!(
        r#"{{"status":200,"body":{{"bucket":"td-example-private-images","name":"forge-001.tar.gz","generation":"77","size":"{size}"{checksum}}}}}"#
    );
    if mode == "failed" {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let [cmd, rest @ ..] = args.as_slice() {
        if cmd == "infra" {
            return helper(rest);
        }
    }
    for days in ["7", "8", "9", "0", "07", "366"] {
        let out = Command::new(env!("CARGO_BIN_EXE_td-infra"))
            .args([
                "certificates",
                concat!(env!("CARGO_MANIFEST_DIR"), "/forge.example.json"),
                "--apply",
            ])
            .arg(std::env::current_exe().unwrap())
            .arg(days)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), days == "7");
        let text = std::str::from_utf8(&out.stdout).unwrap();
        match days {
            "7" => assert!(text.contains("\"healthy\":true")),
            "8" => assert!(text.contains("\"valid\":false")),
            "9" => {
                assert!(text.contains(r#""review":{"host":"code.tdlinux.org","valid":null}"#));
            }
            _ => assert!(text.is_empty()),
        }
    }
    let dir = td_fs::TempDir::new("infra-driver").unwrap();
    let home = dir.join("contexts");
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-infra"));
        cmd.env("TD_INFRA_HOME", &home)
            .env("TD_INFRA_NET", std::env::current_exe().unwrap());
        cmd
    };
    let setup = cli()
        .args([
            "context",
            "create",
            "prod",
            concat!(env!("CARGO_MANIFEST_DIR"), "/forge.example.json"),
        ])
        .output()
        .unwrap();
    assert!(setup.status.success(), "{setup:?}");
    let token = home.join("prod/gcp.token");
    let archive = dir.join("forge-001.tar.gz");
    std::fs::write(&archive, b"abc").unwrap();
    login::exercise(cli, &dir, &token, &archive);
    portal::exercise(cli, &dir, &token);
    agent::exercise(cli, &dir, &home);
    for (operation, receipt) in [("upload", "uploaded"), ("verify-upload", "verified-upload")] {
        for mode in ["success", "wrong", "failed", "corrupt", "absent", "encoded"] {
            std::fs::write(&token, mode).unwrap();
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
            let mut cmd = cli();
            cmd.args(["--context", "prod"]);
            if operation == "upload" {
                cmd.args(["apply", "forge", "upload"]);
            } else {
                cmd.args(["verify-upload", "forge"]);
            }
            let out = cmd.arg(&archive).output().unwrap();
            assert_eq!(out.status.success(), mode == "success");
            if mode == "success" {
                assert_eq!(
                    std::str::from_utf8(&out.stdout).unwrap().trim(),
                    format!(
                        r#"{{"type":"{receipt}","archive":"forge-001.tar.gz","generation":"77"}}"#
                    )
                );
            } else {
                assert!(out.stdout.is_empty());
            }
        }
    }
    ExitCode::SUCCESS
}
