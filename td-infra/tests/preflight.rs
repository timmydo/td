#![allow(clippy::unwrap_used)]
use std::fs;
use std::process::{Command, Output};
use td_fs::TempDir;

fn key(index: u8) -> String {
    let mut bytes = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
    bytes.extend_from_slice(&[index; 32]);
    format!("ssh-ed25519 {}", td_encoding::base64(&bytes))
}

fn fixture() -> TempDir {
    let dir = TempDir::new("infra-preflight").unwrap();
    for (file, content) in [
        (
            "login.pub",
            format!("# login\n{}\n{} again\n{}\n", key(1), key(1), key(2)),
        ),
        ("admin.pub", key(3)),
        ("operator.pub", key(4)),
        ("primary", "git@example.org owner/path.git".into()),
        ("backup", "git@backup.example.org /srv/project.git".into()),
        (
            "known_hosts",
            format!("example.org {}\nbackup.example.org {}\n", key(5), key(6)),
        ),
        ("listen", "direct\n".into()),
        (
            "review",
            "review.tdlinux.org ops@example.org https://ca.invalid/directory --defer-acme\n".into(),
        ),
    ] {
        fs::write(dir.join(file), content).unwrap();
    }
    dir
}
fn check(dir: &std::path::Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-infra"))
        .args([
            "preflight",
            concat!(env!("CARGO_MANIFEST_DIR"), "/forge.example.json"),
        ])
        .arg(dir)
        .arg(dir.join("login.pub"))
        .arg(dir.join("admin.pub"))
        .output()
        .unwrap()
}
#[test]
fn public_inputs_are_checked_before_building() {
    let dir = fixture();
    let result = check(&dir);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        String::from_utf8(result.stdout).unwrap().trim(),
        r#"{"type":"preflight","machine":"forge","review":"review.tdlinux.org","login_keys":2,"admin_keys":1,"operator_keys":1,"local_receivers":0,"acme":"deferred","disk_gib":100,"disk_checked":false}"#
    );
    for name in ["primary", "backup"] {
        fs::write(dir.join(name), "local sha1\n").unwrap()
    }
    fs::write(dir.join("known_hosts"), "local\n").unwrap();
    assert!(String::from_utf8(check(&dir).stdout)
        .unwrap()
        .contains("\"local_receivers\":2"));
    fs::write(dir.join("backup"), "local sha256").unwrap();
    assert!(!check(&dir).status.success());
}

#[test]
fn shared_keys_are_counted_once_for_each_role() {
    let dir = fixture();
    let keys = format!("# both\n{}\n\n{} copy\n{}\n", key(1), key(1), key(2));
    for role in ["admin.pub", "operator.pub", "login.pub"] {
        fs::write(dir.join(role), &keys).unwrap();
    }
    let result = check(&dir);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8(result.stdout)
        .unwrap()
        .contains(r#""login_keys":2,"admin_keys":2,"operator_keys":2"#));
    for role in ["admin.pub", "operator.pub", "login.pub"] {
        let file = dir.join(role);
        let many = (0..=64).map(key).collect::<Vec<_>>().join("\n");
        for invalid in [many, "# none".to_owned(), format!("{keys}ssh-rsa bad")] {
            fs::write(&file, invalid).unwrap();
            assert!(!check(&dir).status.success());
        }
        fs::write(file, &keys).unwrap();
    }
}

#[test]
fn invalid_keys_and_pins_are_refused_without_echo() {
    let dir = fixture();
    for (file, content) in [
        ("operator.pub", format!("command=\"cat\" {}", key(1))),
        ("admin.pub", format!("{}\nno-key", key(2))),
        ("login.pub", format!("command=\"cat\" {}", key(1))),
        (
            "login.pub",
            format!("#no-key\n{}", key(1).replace("AAAA", "ZZZZ")),
        ),
        ("login.pub", "-----BEGIN PRIVATE KEY-----".into()),
        ("known_hosts", format!("example.org {}", key(5))),
        ("primary", "git@example.org repo;oops".into()),
        ("backup", "git@other.example.org repo".into()),
        ("listen", "forwarded".into()),
        (
            "review",
            "review.tdlinux.org ops@example.org https://ca.invalid/directory --accept-terms".into(),
        ),
        (
            "review",
            "code.tdlinux.org ops@example.org https://ca.invalid/directory --defer-acme".into(),
        ),
        (
            "review",
            "review.tdlinux.org ops@example.org https://ca.invalid/directory".into(),
        ),
        (
            "review",
            "review.tdlinux.org ops@example.org http://ca.invalid/directory --defer-acme".into(),
        ),
    ] {
        let file = dir.join(file);
        let original = fs::read(&file).unwrap();
        fs::write(&file, &content).unwrap();
        let out = check(&dir);
        assert!(!out.status.success() && out.stdout.is_empty(), "{content}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains(content.as_str()));
        fs::write(file, original).unwrap();
    }
}
#[test]
fn refuses_directory_symlinks_even_with_trailing_components() {
    let dir = fixture();
    std::os::unix::fs::symlink(".", dir.join("link")).unwrap();
    for path in ["link", "link/", "link/.", "link/.//./"] {
        assert!(!check(&dir.join(path)).status.success(), "{path}");
    }
}

#[test]
fn refuses_symlinks_and_oversize_inputs() {
    let dir = fixture();
    let dst = dir.join("admin.pub");
    fs::rename(&dst, dir.join("pin")).unwrap();
    std::os::unix::fs::symlink("pin", &dst).unwrap();
    assert!(!check(&dir).status.success());
    fs::remove_file(&dst).unwrap();
    fs::write(&dst, format!("{}{}", key(3), " ".repeat(65536))).unwrap();
    assert!(!check(&dir).status.success());
}

#[test]
fn a_leftover_public_origin_setting_is_refused() {
    let dir = fixture();
    assert!(check(&dir).status.success());
    let public = "public.tdlinux.org ops@example.org https://ca.invalid/directory --defer-acme";
    fs::write(dir.join("public"), public).unwrap();
    let out = check(&dir);
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no public origin"));
}
