//! Optional live relay, with temporary keys and a loopback single-user sshd.
use super::*;
use std::os::fd::OwnedFd;
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
#[ignore = "set TD_FORGE_CONSOLE_MUX to an absolute td-mux binary on a td test host"]
fn console_round_trip() {
    let Some(mux) = std::env::var_os("TD_FORGE_CONSOLE_MUX") else {
        return;
    };
    let home = TempDir::new("console").unwrap();
    let dir = home.path();
    std::os::unix::fs::symlink(&mux, dir.join("mux")).unwrap();
    let (mut viewer, socket) = UnixStream::pair().unwrap();
    let _owner = schedule::Service(
        Command::new(&mux)
            .args(["--serve", "demo", "--here"])
            .current_dir(dir)
            .env_clear()
            .env("HOME", dir)
            .stdin(OwnedFd::from(socket))
            .spawn()
            .unwrap(),
    );
    viewer
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    viewer.write_all(b"\x01A\0\x18\0P").unwrap();
    let mut ack = [0];
    viewer.read_exact(&mut ack).unwrap();
    assert_eq!(ack, *b"+");
    drop(viewer);

    let (f, _) = start("sha256", "candidate");
    let keys = TempDir::new("console-keys").unwrap();
    for path in [dir.join("host"), keys.join("lab.key")] {
        assert!(Command::new("/bin/td-ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(path)
            .status()
            .unwrap()
            .success());
    }
    let public = fs::read_to_string(keys.join("lab.key.pub")).unwrap();
    fs::write(
        dir.join("authorized"),
        format!("restrict,command=\"./mux console\" {public}"),
    )
    .unwrap();
    let key = fs::read_to_string(dir.join("host.pub")).unwrap();
    fs::write(keys.join("lab.hosts"), format!("lab {key}")).unwrap();
    let config = format!("Port 0\nListenAddress 127.0.0.1\nHostKey {}/host\nAuthorizedKeysFile authorized\nPermitRootLogin no\n", dir.display());
    fs::write(dir.join("sshd_config"), config).unwrap();
    let log = dir.join("log");
    let mut daemon = schedule::Service(
        Command::new("/bin/td-sshd")
            .arg("-f")
            .arg(dir.join("sshd_config"))
            .args(["--single-user", "tester"])
            .env_clear()
            .env("HOME", dir)
            .env("SHELL", "/bin/sh")
            .current_dir(dir)
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let port = loop {
        let text = fs::read_to_string(&log).unwrap();
        if let Some(port) = text
            .split("listening on port ")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse::<u16>().ok())
        {
            break port;
        }
        assert!(
            Instant::now() < deadline && daemon.0.try_wait().unwrap().is_none(),
            "{text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let config = keys.join("devboxes");
    fs::write(&config, format!("{HOST}\nlab tester 127.0.0.1 {port}\n")).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let (_service, fd) = configured(&f, USER, &["--passkeys", keys.to_str().unwrap()]);
    let auth = pair(&f, &fd);
    let run = |hello: &[u8], command: &[u8], expected: &[u8]| {
        let mut form = format!("console=open.lab.{}", td_encoding::hex(hello));
        let mut display = Vec::new();
        let mut keys = command;
        let until = Instant::now() + Duration::from_secs(12);
        loop {
            let page = visit(&fd, "", &auth, &form, HOST, 200);
            let (nonce, data) = page.split_once("\r\n\r\n").unwrap().1.split_at(64);
            display.extend(td_encoding::from_base64(data).unwrap());
            if display.windows(expected.len()).any(|s| s == expected) {
                visit(
                    &fd,
                    "",
                    &auth,
                    &format!("console=close.{nonce}."),
                    HOST,
                    200,
                );
                break;
            }
            assert!(Instant::now() < until, "{display:?}");
            let mut packet = Vec::new();
            if display.starts_with(b"+") && !keys.is_empty() {
                packet.extend([b'K', 0, keys.len() as u8]);
                packet.extend(keys);
                keys = &[];
            }
            form = format!("console=io.{nonce}.{}", td_encoding::hex(&packet));
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    run(b"\x01\0", b"", b"demo\tdetached\n\0");
    run(
        b"\x01\x04demo\0\x18\0P",
        b"v=ok; echo browser-$v\r",
        b"browser-ok",
    );
}
