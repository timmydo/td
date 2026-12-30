#![allow(clippy::unwrap_used)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/ls")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = run(dir, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    out.stdout
}

#[test]
fn one_name_per_line_includes_hidden_files_and_preserves_raw_bytes() {
    let d = TempDir::new("ls-farm").unwrap();
    fs::write(d.join(".hidden"), b"").unwrap();
    fs::write(d.join("visible"), b"").unwrap();
    fs::write(d.join(OsStr::from_bytes(b"-\xff")), b"").unwrap();
    assert_eq!(ok(&d, &["-1", "-A", "."]), b"-\xff\n.hidden\nvisible\n");
    assert_eq!(ok(&d, &[]), b"-\xff\nvisible\n");
    assert_eq!(run(&d, &["-"]).status.code(), Some(2));
}

#[test]
fn boot_and_install_probes_read_permissions_numeric_owners_and_inode() {
    let d = TempDir::new("ls-mode").unwrap();
    fs::write(d.join("installed"), b"td").unwrap();
    fs::set_permissions(d.join("installed"), fs::Permissions::from_mode(0o640)).unwrap();
    assert!(ok(&d, &["-l", "installed"]).starts_with(b"-rw-r----- "));
    let m = fs::metadata(d.join("installed")).unwrap();
    let prefix = format!("-rw-r----- 1 {} {} ", m.uid(), m.gid());
    for flags in ["-ln", "-ldn", "-lnd"] {
        assert!(ok(&d, &[flags, "installed"]).starts_with(prefix.as_bytes()));
    }
    let inode = fs::metadata(&d).unwrap().ino();
    assert_eq!(ok(&d, &["-di", "."]), format!("{inode} .\n").as_bytes());
    symlink("installed", d.join("link")).unwrap();
    let link = ok(&d, &["-ld", "link"]);
    assert!(link.starts_with(b"l") && link.ends_with(b"link -> installed\n"));
}

#[test]
fn sort_named_operands_and_separate_directory_sections_only_after_output() {
    use std::time::{Duration, UNIX_EPOCH};
    let d = TempDir::new("ls-operands").unwrap();
    for (name, data, seconds) in [("a", "x", 1), ("b", "yyy", 2), ("c", "zz", 3)] {
        let mut file = fs::File::create(d.join(name)).unwrap();
        std::io::Write::write_all(&mut file, data.as_bytes()).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    }
    for dir in ["x", "y"] {
        fs::create_dir(d.join(dir)).unwrap();
        fs::write(d.join(dir).join("child"), b"").unwrap();
    }
    assert_eq!(ok(&d, &["b", "a"]), b"a\nb\n");
    assert_eq!(ok(&d, &["-r", "a", "b"]), b"b\na\n");
    assert_eq!(ok(&d, &["-t", "a", "b", "c"]), b"c\nb\na\n");
    assert_eq!(ok(&d, &["-S", "a", "b", "c"]), b"b\nc\na\n");
    assert_eq!(
        ok(&d, &["y", "a", "x", "b"]),
        b"a\nb\n\nx:\nchild\n\ny:\nchild\n"
    );
    assert_eq!(
        ok(&d, &["-r", "y", "a", "x", "b"]),
        b"b\na\n\ny:\nchild\n\nx:\nchild\n"
    );
    let missing = run(&d, &["missing", "x"]);
    assert_eq!(missing.status.code(), Some(2));
    assert_eq!(missing.stdout, b"x:\nchild\n");
}

#[test]
fn failed_dereference_reports_the_entry_and_keeps_its_siblings() {
    let d = TempDir::new("ls-dangling").unwrap();
    fs::create_dir(d.join("dir")).unwrap();
    fs::write(d.join("dir/a"), b"").unwrap();
    fs::write(d.join("dir/z"), b"").unwrap();
    symlink("missing", d.join("dir/bad")).unwrap();
    let result = run(&d, &["-L", "dir"]);
    assert_eq!(result.status.code(), Some(2));
    assert_eq!(result.stdout, b"a\nz\n");
    assert!(String::from_utf8_lossy(&result.stderr).contains("dir/bad"));
    fs::set_permissions(d.join("dir"), fs::Permissions::from_mode(0o444)).unwrap();
    assert_eq!(ok(&d, &["dir"]), b"a\nbad\nz\n");
}

#[test]
fn classify_directory_symlinks_and_unix_sockets() {
    let d = TempDir::new("ls-types").unwrap();
    fs::create_dir(d.join("dir")).unwrap();
    symlink("dir", d.join("link")).unwrap();
    fs::write(d.join("dir/file"), b"").unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(d.join("sock")).unwrap();
    assert_eq!(ok(&d, &["-F", "link"]), b"link@\n");
    assert_eq!(ok(&d, &["-F", "sock"]), b"sock=\n");
    assert_eq!(ok(&d, &["-FL", "link"]), b"file\n");
    assert_eq!(ok(&d, &["-aF"]), b"./\n../\ndir/\nlink@\nsock=\n");
    assert_eq!(ok(&d, &["-dF", "dir"]), b"dir/\n");
}

#[test]
fn closed_stdout_ends_a_listing_without_a_diagnostic() {
    let d = TempDir::new("ls-pipe").unwrap();
    fs::write(d.join("file"), b"").unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let result = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/ls")
        .current_dir(d.path())
        .args(["file", "file"])
        .stdout(writer)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(result.stderr.is_empty());
}

#[test]
fn human_sizes_carry_at_decimal_and_unit_boundaries() {
    let d = TempDir::new("ls-human").unwrap();
    for (len, field) in [(1024, "1.0K"), (10239, "10K"), (1048575, "1.0M")] {
        fs::File::create(d.join("sparse"))
            .unwrap()
            .set_len(len)
            .unwrap();
        let bytes = ok(&d, &["-nh", "sparse"]);
        let text = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(text.split_whitespace().nth(4), Some(field));
    }
}

#[test]
fn long_listing_applies_the_selected_zone_to_the_file_time() {
    let d = TempDir::new("ls-zone").unwrap();
    let zone = d.join("zone");
    let mut bytes = Vec::new();
    for _ in 0..2 {
        bytes.extend_from_slice(b"TZif2");
        bytes.extend_from_slice(&[0; 15]);
        for n in [0_u32, 0, 0, 0, 1, 4] {
            bytes.extend_from_slice(&n.to_be_bytes());
        }
        bytes.extend_from_slice(&19_800_i32.to_be_bytes());
        bytes.extend_from_slice(b"\0\0IST\0");
    }
    bytes.extend_from_slice(b"\nIST-5:30\n");
    fs::write(&zone, bytes).unwrap();
    fs::File::create(d.join("epoch"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/ls")
        .env("TZ", zone.canonicalize().unwrap())
        .current_dir(d.path())
        .args(["-n", "epoch"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(
        result.stdout.ends_with(b"1970-01-01 05:30 epoch\n"),
        "{result:?}"
    );
}

#[test]
fn terminal_fields_escape_controls_while_pipes_preserve_raw_bytes() {
    use std::io::Read;
    let d = TempDir::new("ls-terminal").unwrap();
    let dir = "dir\x1b";
    let name = OsStr::from_bytes(b"file\x07\x7f\x85\xff");
    let link = OsStr::from_bytes("café\n\u{85}\\target".as_bytes());
    fs::create_dir(d.join(dir)).unwrap();
    symlink(link, d.join(dir).join(name)).unwrap();
    let args = ["-n", dir, "missing\r"];
    let redirected = run(&d, &args);
    assert_eq!(redirected.status.code(), Some(2));
    assert!(redirected.stdout.starts_with(b"dir\x1b:\n"));
    assert!(redirected
        .stdout
        .ends_with(b"file\x07\x7f\x85\xff -> caf\xc3\xa9\n\xc2\x85\\target\n"));
    assert!(redirected.stderr.starts_with(b"ls: missing\r:"));
    let pty = td_pty::Pty::open().unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/ls")
        .current_dir(d.path())
        .args(args)
        .stdout(pty.peer().unwrap())
        .stderr(pty.peer().unwrap())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2));
    let mut screen = Vec::new();
    if let Err(e) = pty.into_master().read_to_end(&mut screen) {
        assert_eq!(e.raw_os_error(), Some(5));
    }
    assert!(!screen.contains(&0x1b));
    let text = std::str::from_utf8(&screen).unwrap();
    assert!(text.contains(r"ls: missing\x0d:"), "{text:?}");
    assert!(text.contains(r"dir\x1b:"), "{text:?}");
    assert!(
        text.contains(r"file\x07\x7f\x85\xff -> café\x0a\xc2\x85\\target"),
        "{text:?}"
    );
}
