//! Run this same test executable as a disposable td-net stand-in.
#![allow(clippy::unwrap_used, clippy::panic)]
use std::path::Path;
use std::process::{Command, ExitCode};

fn helper(args: &[String]) -> ExitCode {
    let [provider, token, method, url, file] = args else {
        panic!("unexpected helper args")
    };
    assert_eq!(std::env::vars_os().count(), 0);
    assert_eq!(provider, "gcp");
    assert_eq!(method, "UPLOAD");
    assert_eq!(url,"https://storage.googleapis.com/upload/storage/v1/b/td-example-private-images/o?uploadType=media&name=td-forge-001.tar.gz&ifGenerationMatch=0");
    assert_eq!(std::fs::read(file).unwrap(), b"abc");
    let mode = Path::new(token).file_name().unwrap();
    let size = if mode == "wrong" { 4 } else { 3 };
    println!(
        r#"{{"status":200,"body":{{"bucket":"td-example-private-images","name":"td-forge-001.tar.gz","generation":"77","size":"{size}"}}}}"#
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
    let dir = td_fs::TempDir::new("infra-driver").unwrap();
    let archive = dir.join("td-forge-001.tar.gz");
    std::fs::write(&archive, b"abc").unwrap();
    for mode in ["success", "wrong", "failed"] {
        let out = Command::new(env!("CARGO_BIN_EXE_td-infra"))
            .args([
                "cloud",
                concat!(env!("CARGO_MANIFEST_DIR"), "/forge.example.json"),
                "--apply",
            ])
            .arg(std::env::current_exe().unwrap())
            .arg(dir.join(mode))
            .arg("upload")
            .arg(&archive)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), mode == "success");
        if mode == "success" {
            assert_eq!(
                std::str::from_utf8(&out.stdout).unwrap().trim(),
                r#"{"type":"uploaded","archive":"td-forge-001.tar.gz","generation":"77"}"#
            );
        } else {
            assert!(out.stdout.is_empty());
        }
    }
    ExitCode::SUCCESS
}
