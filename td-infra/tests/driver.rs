//! Run this same test executable as a disposable td-net stand-in.
#![allow(clippy::unwrap_used, clippy::panic)]
use std::path::Path;
use std::process::{Command, ExitCode};

fn helper(args: &[String]) -> ExitCode {
    if let [op, host, days] = args {
        assert_eq!(op, "certificate");
        assert_eq!(std::env::vars_os().count(), 0);
        assert!(matches!(
            host.as_str(),
            "code.tdlinux.org" | "review.tdlinux.org"
        ));
        let public = host.starts_with("code.");
        let valid = public || days != "8";
        let reported = if public && days == "9" { "other" } else { host };
        println!(r#"{{"host":"{reported}","days":{days},"valid":{valid}}}"#);
        return ExitCode::SUCCESS;
    }
    let [provider, token, method, url, rest @ ..] = args else {
        panic!("unexpected helper args")
    };
    assert_eq!(std::env::vars_os().count(), 0);
    assert_eq!(provider, "gcp");
    if method == "GET" {
        assert_eq!(url,"https://storage.googleapis.com/storage/v1/b/td-example-private-images/o/td-forge-001.tar.gz?fields=bucket,name,generation,size,crc32c,contentEncoding");
        assert!(rest.is_empty());
    } else {
        assert_eq!(method, "UPLOAD");
        let [file] = rest else { panic!() };
        assert_eq!(url,"https://storage.googleapis.com/upload/storage/v1/b/td-example-private-images/o?uploadType=media&name=td-forge-001.tar.gz&ifGenerationMatch=0");
        assert_eq!(std::fs::read(file).unwrap(), b"abc");
    }
    let mode = Path::new(token).file_name().unwrap();
    let checksum = match mode.to_str().unwrap() {
        "corrupt" => r#","crc32c":"AAAAAA==""#,
        "absent" => "",
        "encoded" => r#","contentEncoding":"gzip","crc32c":"Nks/tw==""#,
        _ => r#","crc32c":"Nks/tw==""#,
    };
    let size = if mode == "wrong" { 4 } else { 3 };
    println!(
        r#"{{"status":200,"body":{{"bucket":"td-example-private-images","name":"td-forge-001.tar.gz","generation":"77","size":"{size}"{checksum}}}}}"#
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
                assert!(text.contains(r#""public":{"host":"code.tdlinux.org","valid":null}"#));
                assert!(text.contains(r#""review":{"host":"review.tdlinux.org","valid":true}"#));
            }
            _ => assert!(text.is_empty()),
        }
    }
    let dir = td_fs::TempDir::new("infra-driver").unwrap();
    let archive = dir.join("td-forge-001.tar.gz");
    std::fs::write(&archive, b"abc").unwrap();
    for (operation, receipt) in [("upload", "uploaded"), ("verify-upload", "verified-upload")] {
        for mode in ["success", "wrong", "failed", "corrupt", "absent", "encoded"] {
            let out = Command::new(env!("CARGO_BIN_EXE_td-infra"))
                .args([
                    "cloud",
                    concat!(env!("CARGO_MANIFEST_DIR"), "/forge.example.json"),
                    "--apply",
                ])
                .arg(std::env::current_exe().unwrap())
                .arg(dir.join(mode))
                .arg(operation)
                .arg(&archive)
                .output()
                .unwrap();
            assert_eq!(out.status.success(), mode == "success");
            if mode == "success" {
                assert_eq!(
                    std::str::from_utf8(&out.stdout).unwrap().trim(),
                    format!(
                        r#"{{"type":"{receipt}","archive":"td-forge-001.tar.gz","generation":"77"}}"#
                    )
                );
            } else {
                assert!(out.stdout.is_empty());
            }
        }
    }
    ExitCode::SUCCESS
}
