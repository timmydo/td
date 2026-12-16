#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;
use std::time::{Duration, Instant};
use td_web_content::{enter, Channel, Process};

fn denied() -> bool {
    std::fs::File::open("/proc/self/status")
        .unwrap_err()
        .raw_os_error()
        == Some(38)
        && UnixStream::pair().unwrap_err().raw_os_error() == Some(38)
        && io::stderr()
            .write(b"unexpected")
            .unwrap_err()
            .raw_os_error()
            == Some(38)
}

fn child(mut channel: Channel) -> io::Result<i32> {
    let mut command = [0];
    channel.read_exact(&mut command)?;
    if command == [1] {
        channel.write_all(&[1])?;
        std::thread::sleep(Duration::from_secs(4));
        return Ok(42);
    }
    if Vec::<u8>::new().try_reserve_exact(513 << 20).is_ok() {
        return Ok(4);
    }
    if !denied() || !std::thread::Builder::new().spawn(denied)?.join().unwrap() {
        return Ok(2);
    }
    channel.write_all(b"confined")?;
    Ok(if channel.read(&mut command)? == 0 {
        0
    } else {
        3
    })
}

fn main() -> io::Result<()> {
    enter(|channel| child(channel).unwrap_or(125));
    for (role, verb) in [
        ("@td-web-content", "other"),
        ("other", "--td-web-content-child"),
    ] {
        let status = Command::new("/proc/self/exe")
            .arg0(role)
            .arg(verb)
            .env_clear()
            .status()?;
        assert_eq!(status.code(), Some(126));
    }
    for extra in [true, false] {
        let mut command = Command::new("/proc/self/exe");
        command
            .arg0("@td-web-content")
            .arg("--td-web-content-child")
            .env_clear();
        if extra {
            command.arg("--extra");
        } else {
            command.env("EXTRA", "1");
        }
        assert_eq!(command.status()?.code(), Some(126));
    }
    let mut page = Process::spawn()?;
    page.set_timeout(Duration::from_secs(5))?;
    page.write_all(&[0])?;
    let mut reply = [0; 8];
    page.read_exact(&mut reply)?;
    assert_eq!(&reply, b"confined");

    let mut held = Process::spawn()?;
    held.set_timeout(Duration::from_secs(5))?;
    held.write_all(&[1])?;
    let mut ready = [0];
    held.read_exact(&mut ready)?;
    assert_eq!(ready, [1]);
    let start = Instant::now();
    assert_eq!(held.finish()?.signal(), Some(9));
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert!(page.finish()?.success());
    let mut abandoned = Process::spawn()?;
    abandoned.set_timeout(Duration::from_secs(5))?;
    abandoned.write_all(&[1])?;
    abandoned.read_exact(&mut ready)?;
    let start = Instant::now();
    drop(abandoned);
    assert!(start.elapsed() >= Duration::from_secs(1));
    Ok(())
}
