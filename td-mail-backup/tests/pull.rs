//! A real td-db stream, a disposable backup directory and no remote host.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::fs::{self, File};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use td_fs::TempDir;

#[path = "support/stream.rs"]
mod fixture;
use fixture::stream;

struct Peer {
    bin: TempDir,
    home: TempDir,
}

impl Peer {
    fn new() -> Self {
        let bin = TempDir::new("backup-peer").unwrap();
        let home = TempDir::new_in(Path::new("/dev/shm"), "mail-copies").unwrap();
        fs::write(
            bin.join("ssh"),
            r#"#!/bin/sh
echo "$*" >> calls
while [ "$1" != "--" ]; do
    [ "$#" -gt 0 ] || exit 2
    shift
done
[ "$2" = mail-backup ] && [ "$#" = 3 ] || exit 3
case "$3" in
  backup) PATH=$TOOLS cat stream || exit 4
          while [ -e hold ]; do PATH=$TOOLS sleep 0.05; done
          exit "$BACKUP_EXIT" ;;
  status) echo status
          exit "$STATUS_EXIT" ;;
  *) exit 5 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(bin.join("ssh"), fs::Permissions::from_mode(0o700)).unwrap();
        td_fs::private_dir(&home.join("copies")).unwrap();
        Self { bin, home }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-mail-backup"));
        cmd.current_dir(self.home.path())
            .env_clear()
            .env("PATH", self.bin.path())
            .env("TOOLS", std::env::var_os("PATH").unwrap())
            .env("BACKUP_EXIT", "0")
            .env("STATUS_EXIT", "0");
        cmd
    }

    fn pull(&self, bytes: &[u8], backup: i32, status: i32) -> Output {
        fs::write(self.home.join("stream"), bytes).unwrap();
        self.command()
            .args(["pull", "copies"])
            .env("BACKUP_EXIT", backup.to_string())
            .env("STATUS_EXIT", status.to_string())
            .output()
            .unwrap()
    }

    fn copies(&self) -> Vec<String> {
        let mut names = fs::read_dir(self.home.join("copies"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        names.sort();
        names
    }
}

#[test]
fn damaged_truncated_or_unsuccessful_pulls_preserve_every_previous_copy() {
    let peer = Peer::new();
    let copies = peer.home.join("copies");
    for day in 1..=9 {
        fs::write(copies.join(format!("mail-1900-01-{day:02}")), b"saved").unwrap();
    }
    let previous = peer.copies();
    let mut bytes = stream();
    let short = peer.pull(&bytes[..bytes.len() - 1], 0, 0);
    assert!(
        !short.status.success() && String::from_utf8_lossy(&short.stderr).contains("trailer"),
        "{short:?}"
    );
    assert_eq!(peer.copies(), previous);
    let failed = peer.pull(&bytes, 255, 0);
    assert!(
        !failed.status.success() && String::from_utf8_lossy(&failed.stderr).contains("255"),
        "{failed:?}"
    );
    assert_eq!(peer.copies(), previous);
    bytes[32] ^= 1;
    assert!(!peer.pull(&bytes, 0, 0).status.success());
    assert_eq!(peer.copies(), previous);
    assert!(!peer
        .command()
        .args(["verify", "stream"])
        .output()
        .unwrap()
        .status
        .success());
    let calls = fs::read_to_string(peer.home.join("calls")).unwrap();
    assert_eq!(calls.lines().count(), 3);
    assert!(calls
        .lines()
        .all(|line| line.ends_with("-- mail-backup backup")));
    for file in previous {
        assert_eq!(fs::read(copies.join(file)).unwrap(), b"saved");
    }
}

#[test]
fn checked_copies_rotate_before_an_attention_failure_and_can_be_checked_by_hand() {
    let peer = Peer::new();
    let copies = peer.home.join("copies");
    for n in 1..=12 {
        for name in [
            format!("mail-1900-01-{n:02}"),
            format!("mail-week-1900-{n:02}"),
        ] {
            fs::write(copies.join(name), b"old").unwrap();
        }
    }
    for name in [
        ".mail-backup.part",
        ".mail-week.part",
        "mail-1899-02-30",
        "mail-week-1900-99",
        "notes",
    ] {
        fs::write(copies.join(name), b"old").unwrap();
    }
    symlink("notes", copies.join("mail-1899-01-01")).unwrap();
    let bytes = stream();
    let attention = peer.pull(&bytes, 0, 1);
    assert!(!attention.status.success());
    assert!(
        String::from_utf8_lossy(&attention.stderr).contains("mail-backup status"),
        "{attention:?}"
    );
    assert!(String::from_utf8_lossy(&attention.stdout).contains("verified"));
    let calls = fs::read_to_string(peer.home.join("calls")).unwrap();
    assert_eq!(calls.lines().count(), 2);
    assert!(calls.ends_with("-- mail-backup status\n"));
    for word in [
        "-T",
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oClearAllForwardings=yes",
    ] {
        assert!(calls
            .lines()
            .all(|line| line.split_whitespace().any(|arg| arg == word)));
    }
    assert!(!copies.join("mail-1900-01-06").exists());
    assert!(copies.join("mail-1900-01-07").exists());
    assert!(!copies.join("mail-week-1900-05").exists());
    assert!(copies.join("mail-week-1900-06").exists());
    assert!(copies.join("mail-1899-01-01").is_symlink());
    assert!(copies.join("mail-1899-02-30").exists());
    assert!(copies.join("mail-week-1900-99").exists());
    assert!(copies.join("notes").exists());
    let saved = peer.copies();
    assert_eq!(saved.len(), 7 + 8 + 4, "{saved:?}");
    let text = String::from_utf8(attention.stdout).unwrap();
    let (_, published) = text.lines().next().unwrap().split_once("saved ").unwrap();
    let (today, week) = published.split_once(" and ").unwrap();
    assert!(today.starts_with("mail-") && week.starts_with("mail-week-"));
    let day = copies.join(today);
    assert_eq!(fs::read(&day).unwrap(), bytes);
    let metadata = fs::metadata(&day).unwrap();
    assert_eq!(
        metadata.ino(),
        fs::metadata(copies.join(week)).unwrap().ino()
    );
    assert_eq!(metadata.mode() & 0o777, 0o600);
    let verify = peer.command().arg("verify").arg(&day).output().unwrap();
    assert!(verify.status.success(), "{verify:?}");
    let full = peer
        .command()
        .arg("verify")
        .arg(&day)
        .stdout(File::options().write(true).open("/dev/full").unwrap())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        !full.status.success() && String::from_utf8_lossy(&full.stderr).contains("No space left")
    );
    assert!(!peer.pull(b"bad", 0, 0).status.success());
    assert_eq!(peer.copies(), saved);
    assert_eq!(fs::read(&day).unwrap(), bytes);
    let success = peer.pull(&bytes, 0, 0);
    assert!(success.status.success(), "{success:?}");
}

#[test]
fn lost_confirmation_reports_publication_and_leaves_old_copies_alone() {
    let peer = Peer::new();
    let bytes = stream();
    fs::write(peer.home.join("stream"), &bytes).unwrap();
    let copies = peer.home.join("copies");
    for n in 1..=7 {
        fs::write(copies.join(format!("mail-1900-01-{n:02}")), b"old").unwrap();
    }
    let output = peer
        .command()
        .args(["pull", "copies"])
        .stdout(File::options().write(true).open("/dev/full").unwrap())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(
        !output.status.success()
            && diagnostic.contains("daily copy published")
            && diagnostic.contains("No space left"),
        "{diagnostic}"
    );
    assert_eq!(peer.copies().len(), 9);
    assert_eq!(fs::read(copies.join("mail-1900-01-01")).unwrap(), b"old");
    assert_eq!(
        peer.copies()
            .iter()
            .filter(|name| fs::read(copies.join(name)).unwrap() == bytes)
            .count(),
        2
    );
    assert!(peer.pull(&bytes, 0, 0).status.success());
    // The two pulls can straddle the start of a week.
    assert_eq!(
        peer.copies()
            .iter()
            .filter(|name| !name.starts_with("mail-week-"))
            .count(),
        7
    );
}

#[test]
fn refuse_a_backwards_clock_or_obstructed_destination_without_requesting_a_backup() {
    let peer = Peer::new();
    let copies = peer.home.join("copies");
    let bytes = stream();
    let refused = |reason: &str| {
        let output = peer.pull(&bytes, 0, 0);
        assert!(
            !output.status.success() && String::from_utf8_lossy(&output.stderr).contains(reason),
            "{output:?}"
        );
        assert!(
            !peer.home.join("calls").exists(),
            "requested a backup for an unusable destination"
        );
    };
    for name in ["mail-9999-12-31", "mail-week-9999-01"] {
        fs::write(copies.join(name), b"newer").unwrap();
        refused("newer backup");
        assert_eq!(fs::read(copies.join(name)).unwrap(), b"newer");
        fs::remove_file(copies.join(name)).unwrap();
    }
    // The pull may cross midnight.
    let now = td_civil_std::now_unix();
    for timestamp in [now, now + 86_400] {
        let date = td_civil::unix_to_civil_utc(timestamp);
        symlink(
            "elsewhere",
            copies.join(format!("mail-{}", td_civil::format_ymd(&date))),
        )
        .unwrap();
    }
    refused("not a regular file");
    assert_eq!(peer.copies().len(), 2);
}

#[test]
fn refuse_an_insecure_directory_and_a_second_pull_before_contacting_ssh() {
    let peer = Peer::new();
    let folder = peer.home.join("copies");
    let dir = File::open(&folder).unwrap();
    dir.try_lock().unwrap();
    let busy = peer.pull(&[], 0, 0);
    assert!(
        !busy.status.success()
            && String::from_utf8_lossy(&busy.stderr).contains("already in progress")
    );
    drop(dir);
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!peer.pull(&[], 0, 0).status.success());
    assert!(!peer.home.join("calls").exists());
}

/// The key whose secret is the bytes 0 to 31, and that secret as text.
const KEY: &[u8] = include_bytes!("support/known.key");
const ID: &str = "ec15faa1bcefd175";
const SECRET: &[u8] = b"000G 40R4 0M30 E209 185G R38E 1W81 24GK 2GAH C5RR 34D1 P70X 3RFQ HT01\n";

impl Peer {
    /// A peer whose home has the public key.
    fn with_key() -> Self {
        let peer = Self::new();
        fs::write(peer.home.join("mail.key"), KEY).unwrap();
        peer.key_mode(0o600);
        peer
    }

    fn key_mode(&self, mode: u32) {
        let mode = fs::Permissions::from_mode(mode);
        fs::set_permissions(self.home.join("mail.key"), mode).unwrap();
    }

    fn pull_sealed(&self, bytes: &[u8], backup: i32) -> Output {
        fs::write(self.home.join("stream"), bytes).unwrap();
        self.command()
            .args(["pull", "copies", "--key", "mail.key"])
            .env("BACKUP_EXIT", backup.to_string())
            .output()
            .unwrap()
    }

    /// Run with `input` on standard input.
    fn given(&self, args: &[&str], input: &[u8]) -> Output {
        fs::write(self.home.join("input"), input).unwrap();
        self.command()
            .args(args)
            .stdin(File::open(self.home.join("input")).unwrap())
            .output()
            .unwrap()
    }

    fn calls(&self) -> usize {
        fs::read_to_string(self.home.join("calls")).map_or(0, |calls| calls.lines().count())
    }
}

fn says(output: &Output, what: &str) -> bool {
    String::from_utf8_lossy(&output.stderr).contains(what)
}

/// Another program's reader, from DESIGN.md's words and numbers alone.
fn by_the_book(file: &[u8], seed: &[u8; 32]) -> Vec<u8> {
    use td_primitives::sha::{Digest, Sha256};
    use td_primitives::{chacha20_poly1305, curve25519::x25519, hmac::mac, mlkem768};

    let part = |name: &str| {
        let key = mac::<Sha256>(b"td-mail-backup secret 1", &[seed]);
        mac::<Sha256>(&key, &[name.as_bytes(), &[1]])
    };
    let x = part("x25519");
    let (ek, dk) = mlkem768::keygen(&part("ml-kem-768 d"), &part("ml-kem-768 z"));
    let (body, digest) = file.split_at(file.len() - 32);
    assert_eq!(Sha256::digest(body), digest);
    let (header, mut pieces) = body.split_at(1144);
    assert_eq!(&header[..8], b"TDSEALED");
    assert_eq!(header[8..16], [1, 0, 0, 0, 0, 0, 1, 0]);
    let public = [&x25519::public_key(&x)[..], &ek].concat();
    let id = Sha256::digest(&[b"td-mail-backup public 1", &public[..]].concat());
    assert_eq!(header[16..24], id[..8]);
    let kem = mlkem768::decaps(&dk, &header[56..]).unwrap();
    let agreed = x25519::agree(&x, header[24..56].try_into().unwrap()).unwrap();
    let key = mac::<Sha256>(b"td-mail-backup sealed 1", &[&kem, &agreed]);
    let key = mac::<Sha256>(&key, &[header, &public, &[1]]);
    let (mut out, mut number) = (Vec::new(), 0u64);
    while !pieces.is_empty() {
        let (piece, rest) = pieces.split_at(pieces.len().min(65_552));
        let mut nonce = [0; 12];
        nonce[..8].copy_from_slice(&number.to_le_bytes());
        nonce[8] = u8::from(rest.is_empty());
        let (text, tag) = piece.split_at(piece.len() - 16);
        let mut text = text.to_vec();
        chacha20_poly1305::open(&key, &nonce, b"", &mut text, tag.try_into().unwrap()).unwrap();
        out.extend(text);
        (pieces, number) = (rest, number + 1);
    }
    out
}

#[test]
fn encrypted_copies_live_beside_readable_ones_and_open_again() {
    let peer = Peer::with_key();
    let copies = peer.home.join("copies");
    let bytes = fixture::long();
    let old = copies.join("mail-1900-01-01");
    fs::write(&old, &bytes).unwrap();

    let pulled = peer.pull_sealed(&bytes, 0);
    assert!(pulled.status.success(), "{pulled:?}");
    let text = String::from_utf8(pulled.stdout).unwrap();
    assert!(
        text.contains(&format!(
            "verified 200 blocks, encrypted for key {ID}, saved "
        )),
        "{text}"
    );
    let (_, names) = text.lines().next().unwrap().split_once("saved ").unwrap();
    let (today, week) = names.split_once(" and ").unwrap();
    let day = copies.join(today);
    let file = fs::read(&day).unwrap();
    let meta = fs::metadata(&day).unwrap();
    assert_eq!(meta.ino(), fs::metadata(copies.join(week)).unwrap().ino());
    assert_eq!(meta.mode() & 0o777, 0o600);
    assert_eq!(
        file.len(),
        1144 + bytes.len() + bytes.len().div_ceil(65_536) * 16 + 32
    );
    // A block's contents, which the readable copy is full of.
    let readable = |file: &[u8]| file.windows(64).any(|part| part == &bytes[5000..5064]);
    assert!(readable(&bytes) && !readable(&file));
    assert!(by_the_book(&file, &std::array::from_fn(|at| at as u8)) == bytes);

    // Both kinds are checked, and only one needs the secret.
    let day = day.to_str().unwrap();
    let old = old.to_str().unwrap();
    for copy in [day, old] {
        let checked = peer.given(&["verify", copy], b"");
        assert!(checked.status.success(), "{checked:?}");
    }
    let checked = peer.given(&["verify", day], b"");
    assert!(String::from_utf8_lossy(&checked.stdout).contains(ID));
    let checked = peer.given(&["verify", "--secret-stdin", day], SECRET);
    assert!(String::from_utf8_lossy(&checked.stdout).contains("verified 200 blocks"));
    assert!(says(
        &peer.given(&["verify", "--secret-stdin", old], SECRET),
        "no secret"
    ));
    assert!(says(
        &peer.given(&["open", "--secret-stdin", old], SECRET),
        "use it as it is"
    ));

    let opened = peer.given(&["open", "--secret-stdin", day], SECRET);
    assert!(opened.status.success() && opened.stdout == bytes);
    let full = peer
        .command()
        .args(["open", "--secret-stdin", day])
        .stdin(File::open(peer.home.join("input")).unwrap())
        .stdout(File::options().write(true).open("/dev/full").unwrap())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        !full.status.success() && says(&full, "No space left"),
        "{full:?}"
    );

    // A wrong secret, none, and more than one; and it is never an argument.
    let mut wrong = SECRET.to_vec();
    wrong[0] = b'1';
    for (input, why) in [
        (&wrong[..], "wrong"),
        (b"", "56"),
        (&[SECRET, SECRET].concat()[..], "more than"),
    ] {
        let refused = peer.given(&["open", "--secret-stdin", day], input);
        assert!(!refused.status.success() && refused.stdout.is_empty());
        assert!(says(&refused, why), "{refused:?}");
    }
    // The secret may stand apart, and an input that is none is not read to its end.
    let mut apart = SECRET.to_vec();
    apart.resize(1024, b'\n');
    assert!(peer
        .given(&["verify", "--secret-stdin", day], &apart)
        .status
        .success());
    apart.push(b'\n');
    for (input, why) in [(&b"!"[..], "no secret has"), (&apart[..], "more than")] {
        use std::io::Write;
        let mut child = peer
            .command()
            .args(["open", "--secret-stdin", day])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut open = child.stdin.take().unwrap();
        open.write_all(input).unwrap();
        until("the refusal of an input that goes on", || {
            child.try_wait().unwrap().is_some()
        });
        let refused = child.wait_with_output().unwrap();
        assert!(!refused.status.success() && refused.stdout.is_empty());
        assert!(says(&refused, why), "{refused:?}");
        drop(open);
    }
    let secret = std::str::from_utf8(SECRET).unwrap().trim();
    for args in [
        &["open", day, secret][..],
        &["open", "--secret", day],
        &["open", "--secret-stdin", "--secret-stdin", day],
        &["verify", "--key", "mail.key", day],
        &["pull", "copies", "--key"],
        &["pull", "copies", "--kye", "mail.key"],
        &["pull", "--kye"],
    ] {
        assert!(says(&peer.given(args, b""), "usage"), "{args:?}");
    }

    // A damaged copy gives nothing out.
    let mut bad = file.clone();
    bad[file.len() / 2] ^= 1;
    fs::write(peer.home.join("bad"), &bad).unwrap();
    assert!(says(&peer.given(&["verify", "bad"], b""), "damaged"));
    let refused = peer.given(&["open", "--secret-stdin", "bad"], SECRET);
    assert!(!refused.status.success() && refused.stdout.is_empty());

    // Without the key's name no readable copy takes an encrypted one's place.
    let calls = peer.calls();
    let refused = peer.pull(&bytes, 0, 0);
    assert!(
        !refused.status.success() && says(&refused, "--key"),
        "{refused:?}"
    );
    assert_eq!(peer.calls(), calls);
    assert!(fs::read(day).unwrap() == file);
}

#[test]
fn a_bad_stream_or_key_leaves_no_encrypted_and_no_readable_copy() {
    let peer = Peer::with_key();
    let bytes = fixture::long();
    let mut flipped = bytes.clone();
    flipped[100_000] ^= 1;
    for (stream, exit, why) in [
        (&bytes[..bytes.len() - 1], 0, "trailer"),
        (&bytes[..70_000], 255, "255"),
        (&bytes, 255, "255"),
        (&flipped, 0, "chain"),
        (&[&bytes[..], b"x"].concat(), 0, "after"),
        (b"", 0, "trailer"),
    ] {
        let refused = peer.pull_sealed(stream, exit);
        assert!(
            !refused.status.success() && says(&refused, why),
            "{refused:?}"
        );
        assert!(peer.copies().is_empty(), "{why}");
    }
    let calls = peer.calls();
    let refused = |why: &str| {
        let output = peer.pull_sealed(&bytes, 0);
        assert!(!output.status.success() && says(&output, why), "{output:?}");
        assert!(peer.copies().is_empty(), "{why}");
        assert_eq!(peer.calls(), calls, "{why}");
    };
    let key = peer.home.join("mail.key");
    for at in [0, 30, 60, KEY.len() / 2, KEY.len() - 1] {
        let mut bad = KEY.to_vec();
        bad[at] = if bad[at] == b'1' { b'2' } else { b'1' };
        fs::write(&key, bad).unwrap();
        refused("damaged");
    }
    fs::write(&key, &KEY[..KEY.len() - 1]).unwrap();
    refused("damaged");
    fs::write(&key, KEY).unwrap();
    peer.key_mode(0o620);
    refused("closed to changes");
    fs::remove_file(&key).unwrap();
    refused("public key");
}

/// Wait until `done`, or fail.
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !done() {
        assert!(start.elapsed().as_secs() < 60, "no {what}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn an_interrupted_pull_leaves_nothing_readable_and_the_next_one_works() {
    let peer = Peer::with_key();
    let bytes = fixture::long();
    let part = peer.home.join("copies/.mail-backup.part");
    let hold = peer.home.join("hold");
    fs::write(&hold, b"").unwrap();
    fs::write(peer.home.join("stream"), &bytes[..bytes.len() / 2]).unwrap();
    let mut pull = peer
        .command()
        .args(["pull", "copies", "--key", "mail.key"])
        .spawn()
        .unwrap();
    until("encrypted pieces", || {
        fs::metadata(&part).is_ok_and(|meta| meta.len() > 500_000)
    });
    // SIGKILL: no guard of the program runs.
    pull.kill().unwrap();
    pull.wait().unwrap();
    fs::remove_file(&hold).unwrap();
    let left = fs::read(&part).unwrap();
    assert_eq!(&left[..8], b"TDSEALED");
    assert!(!left.windows(64).any(|part| part == &bytes[5000..5064]));
    fs::write(peer.home.join("left"), &left).unwrap();
    assert!(!peer.given(&["verify", "left"], b"").status.success());
    let next = peer.pull_sealed(&bytes, 0);
    assert!(next.status.success(), "{next:?}");
    assert_eq!(peer.copies().len(), 2);
}

/// A command on a terminal of its own.
struct Session {
    child: std::process::Child,
    keys: File,
    screen: File,
    seen: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

impl Session {
    fn start(peer: &Peer, line: &str) -> Self {
        use std::io::Read;
        let pty = td_pty::Pty::open().unwrap();
        pty.resize(24, 80).unwrap();
        let command = td_pty::ChildCommand {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), line.into()],
            leads_session: true,
        };
        let env = [
            ("PATH", peer.bin.path().as_os_str().to_owned()),
            ("TOOLS", std::env::var_os("PATH").unwrap()),
            ("PROGRAM", env!("CARGO_BIN_EXE_td-mail-backup").into()),
        ];
        let child = td_pty::spawn(&command, &env, peer.home.path(), pty.peer().unwrap()).unwrap();
        let screen = pty.peer().unwrap();
        let keys = pty.into_master();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (mut output, all) = (keys.try_clone().unwrap(), seen.clone());
        std::thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(count @ 1..) = output.read(&mut bytes) {
                all.lock().unwrap().extend_from_slice(&bytes[..count]);
            }
        });
        Self {
            child,
            keys,
            screen,
            seen,
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.seen.lock().unwrap()).into_owned()
    }

    fn wait_for(&self, text: &str) {
        until(text, || self.text().contains(text));
    }

    fn press(&mut self, keys: &str) {
        use std::io::Write;
        self.keys.write_all(keys.as_bytes()).unwrap();
    }

    fn end(mut self) -> (bool, String) {
        let mut status = None;
        until("end of the command", || {
            status = self.child.try_wait().unwrap();
            status.is_some()
        });
        // What it wrote last may still be on its way here.
        std::thread::sleep(std::time::Duration::from_millis(200));
        (status.unwrap().success(), self.text())
    }
}

#[test]
fn a_key_is_made_only_once_its_secret_was_given_back() {
    let peer = Peer::new();
    let key = peer.home.join("new.key");
    let make = r#""$PROGRAM" key new.key"#;

    for stage in [0, 1] {
        let mut given_up = Session::start(&peer, make);
        given_up.wait_for("Enter when you have");
        if stage == 1 {
            given_up.press("\r");
            given_up.wait_for("Ctrl-U");
        }
        given_up.press("\x03");
        let (made, _) = given_up.end();
        assert!(!made && !key.exists());
    }

    let mut session = Session::start(&peer, make);
    session.wait_for("Enter when you have");
    let text = session.text();
    let secret = text.lines().nth(2).unwrap().trim().to_owned();
    assert_eq!(secret.len(), 69, "{text:?}");
    session.press("\r");
    session.wait_for("Ctrl-U");
    assert!(!key.exists());
    // The secret of another key, a wrong character, and then two lines.
    session.press(&String::from_utf8_lossy(SECRET).replace('\n', "\r"));
    session.wait_for("another key");
    let end = if secret.ends_with('0') { "1" } else { "0" };
    session.press(&format!("{}{end}\r", &secret[..68]));
    session.wait_for("wrong");
    assert!(!key.exists());
    session.press(&secret[..34].to_lowercase());
    session.press("\r");
    session.wait_for("28 of 56");
    session.press("!\x7f");
    session.press(&secret[34..]);
    session.press("\r");
    let (made, text) = session.end();
    assert!(made, "{text}");
    assert_eq!(
        text.matches(&secret[..14]).count(),
        1,
        "shown once: {text:?}"
    );
    let (shown, after) = text.split_once("\x1b[?1049l").unwrap();
    assert!(shown.contains(&secret) && !after.contains(&secret[35..49]));
    let id = after.split_once("made key ").unwrap().1[..16].to_owned();
    assert!(text.contains(&format!("The secret of mail backup key {id}")));
    assert_eq!(fs::metadata(&key).unwrap().mode() & 0o777, 0o600);
    let public = fs::read(&key).unwrap();

    // It is never replaced, and nobody is shown a secret for nothing.
    let (again, text) = Session::start(&peer, make).end();
    assert!(!again && text.contains("never replaced") && !text.contains("secret of"));
    assert!(fs::read(&key).unwrap() == public);

    // What it encrypts opens with the secret typed at a terminal, in a pipe.
    fs::write(peer.home.join("mail.key"), &public).unwrap();
    peer.key_mode(0o600);
    let bytes = fixture::long();
    assert!(peer.pull_sealed(&bytes, 0).status.success());
    let name = peer.copies().remove(0);
    let open = format!(r#""$PROGRAM" open copies/{name} | PATH="$TOOLS" cat > out"#);
    let mut session = Session::start(&peer, &open);
    session.wait_for("Ctrl-U");
    assert!(session
        .text()
        .contains(&format!("the secret of mail backup key {id}.")));
    session.press(&format!("{secret}\r"));
    let (_, text) = session.end();
    assert!(fs::read(peer.home.join("out")).unwrap() == bytes, "{text}");
    assert!(!text.contains(&secret[..14]));

    // A cut file and one of another format are refused before the question.
    let file = fs::read(peer.home.join("copies").join(&name)).unwrap();
    let mut other = file.clone();
    other[8] = 2;
    for (bad, why) in [(&file[..1000], "is cut"), (&other[..], "does not know")] {
        fs::write(peer.home.join("bad"), bad).unwrap();
        for op in ["verify --secret bad", "open bad | read -r none"] {
            let (_, text) = Session::start(&peer, &format!(r#""$PROGRAM" {op}"#)).end();
            assert!(text.contains(why) && !text.contains("Ctrl-U"), "{text}");
        }
    }

    // Another program on the terminal, as an ssh in the pipe that asked for a
    // passphrase, puts the echo back while the secret is typed.
    let mut session = Session::start(&peer, &format!("read -r go && {open}"));
    let mut other = td_pty::RelayTerminal::enter(session.screen.try_clone().unwrap()).unwrap();
    session.press("\n");
    session.wait_for("Ctrl-U");
    session.press(&secret[..34]);
    std::thread::sleep(std::time::Duration::from_millis(300));
    other.restore().unwrap();
    session.wait_for("another program uses this terminal");
    let (_, text) = session.end();
    assert!(!text.contains(&secret[..14]), "{text}");
    assert!(fs::read(peer.home.join("out")).unwrap().is_empty());

    let (opened, text) = Session::start(&peer, &format!(r#""$PROGRAM" open copies/{name}"#)).end();
    assert!(!opened && text.contains("a terminal cannot take a backup"));
}
