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

fn poll(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn split(channel: Channel) -> io::Result<i32> {
    let (mut reader, mut writer) = channel.split();
    let (tick, ready) = std::sync::mpsc::sync_channel(1);
    let control = std::thread::Builder::new().spawn(move || -> io::Result<[u8; 4]> {
        assert!(denied());
        let mut frame = [0; 4];
        let mut filled = 0;
        let mut sent = false;
        while filled < frame.len() {
            match reader.read(frame.get_mut(filled..).unwrap()) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => filled += n,
                Err(error) if poll(&error) => {
                    if filled == 2 && !sent {
                        tick.send(()).unwrap();
                        sent = true;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(frame)
    })?;
    ready.recv().unwrap();
    writer.write_all(b"tick")?;
    writer.write_all(&control.join().unwrap()?)?;
    Ok(0)
}

const CHUNK: usize = 32 << 10;
const ROUNDS: u8 = 128;

fn transfer(mut channel: Channel) -> io::Result<i32> {
    let mut stalled = false;
    for round in 0..ROUNDS {
        let bytes = [round; CHUNK];
        let mut pending = bytes.as_slice();
        while !pending.is_empty() {
            match channel.write(pending) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => pending = pending.get(n..).unwrap(),
                Err(error) if poll(&error) => stalled = true,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }
    Ok(if stalled { 0 } else { 5 })
}

fn child(mut channel: Channel) -> io::Result<i32> {
    let mut command = [0];
    loop {
        match channel.read_exact(&mut command) {
            Err(e) if poll(&e) => continue,
            result => {
                result?;
                break;
            }
        }
    }
    if command == [3] {
        return transfer(channel);
    }
    if command == [2] {
        return split(channel);
    }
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
    for invalid in [
        Duration::ZERO,
        Duration::from_secs(1) + Duration::from_nanos(1),
    ] {
        assert!(
            matches!(Process::spawn_with_poll(invalid), Err(e) if e.kind() == io::ErrorKind::InvalidInput)
        );
    }
    for interval in [
        Duration::from_nanos(1),
        Duration::from_millis(20),
        Duration::from_secs(1),
    ] {
        let mut process = Process::spawn_with_poll(interval)?;
        process.set_timeout(Duration::from_secs(5))?;
        process.write_all(&[2, b'a', b'b'])?;
        let mut frame = [0; 4];
        process.read_exact(&mut frame)?;
        assert_eq!(&frame, b"tick");
        process.write_all(b"cd")?;
        process.read_exact(&mut frame)?;
        assert_eq!(&frame, b"abcd");
        assert!(process.finish()?.success());
    }

    let tick = Duration::from_millis(5);
    for (read, write) in [
        (Duration::ZERO, tick),
        (Duration::from_secs(2), tick),
        (tick, Duration::ZERO),
        (tick, Duration::from_secs(30) + Duration::from_nanos(1)),
    ] {
        assert!(
            matches!(Process::spawn_with_timeouts(read, write), Err(e) if e.kind() == io::ErrorKind::InvalidInput)
        );
    }
    let mut bulk = Process::spawn_with_timeouts(tick, tick)?;
    bulk.set_timeout(Duration::from_secs(5))?;
    bulk.write_all(&[3])?;
    for round in 0..ROUNDS {
        let mut buffer = [0; CHUNK];
        bulk.read_exact(&mut buffer)?;
        assert_eq!(buffer, [round; CHUNK]);
        // Deliberately let the sender fill its buffer several times.
        if round % 16 == 0 {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let until = Instant::now() + Duration::from_secs(5);
    while bulk.try_wait()?.is_none() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(bulk.try_wait()?.unwrap().success());
    assert!(bulk.finish()?.success());

    let mut page = Process::spawn()?;
    page.set_timeout(Duration::from_secs(5))?;
    page.write_all(&[0])?;
    let mut reply = [0; 8];
    page.read_exact(&mut reply)?;
    assert_eq!(&reply, b"confined");
    assert!(page.try_wait()?.is_none());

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
