//! Host input for the native keyboard and serial sockets.
use super::native_console::error;
use std::{
    os::unix::net::UnixDatagram,
    path::Path,
    time::{Duration, Instant},
};

fn left(end: Instant) -> Result<Duration, String> {
    end.checked_duration_since(Instant::now())
        .filter(|t| !t.is_zero())
        .ok_or_else(|| error("native input", "deadline reached"))
}

pub(super) fn send(
    tx: &UnixDatagram,
    path: &Path,
    bytes: &[u8],
    end: Instant,
) -> Result<(), String> {
    tx.set_write_timeout(Some(left(end)?))
        .map_err(|e| error("set native input timeout", e))?;
    if tx
        .send_to(bytes, path)
        .map_err(|e| error("send native input", e))?
        != bytes.len()
    {
        return Err(error("native input", "short datagram"));
    }
    Ok(())
}

pub(super) fn line(
    tx: &UnixDatagram,
    path: &Path,
    command: &str,
    end: Instant,
) -> Result<(), String> {
    for chunk in command.as_bytes().chunks(4096) {
        send(tx, path, chunk, end)?;
    }
    send(tx, path, b"\n", end)
}

fn scan(key: &str) -> Option<(u8, u8)> {
    const LETTERS: &[u8] = &[
        0x1c, 0x32, 0x21, 0x23, 0x24, 0x2b, 0x34, 0x33, 0x43, 0x3b, 0x42, 0x4b, 0x3a, 0x31, 0x44,
        0x4d, 0x15, 0x2d, 0x1b, 0x2c, 0x3c, 0x2a, 0x1d, 0x22, 0x35, 0x1a,
    ];
    const DIGITS: &[u8] = &[0x45, 0x16, 0x1e, 0x26, 0x25, 0x2e, 0x36, 0x3d, 0x3e, 0x46];
    Some(match key.as_bytes() {
        [c @ b'a'..=b'z'] => (0, *LETTERS.get(usize::from(c - b'a'))?),
        [c @ b'0'..=b'9'] => (0, *DIGITS.get(usize::from(c - b'0'))?),
        b"ctrl" => (0, 0x14),
        b"alt" => (0, 0x11),
        b"esc" => (0, 0x76),
        b"ret" => (0, 0x5a),
        b"delete" => (2, 0x71),
        b"down" => (2, 0x72),
        b"tab" => (0, 0x0d),
        b"minus" => (0, 0x4e),
        b"slash" => (0, 0x4a),
        b"spc" => (0, 0x29),
        _ => return None,
    })
}

pub(super) fn key(
    tx: &UnixDatagram,
    path: &Path,
    keys: &[&str],
    end: Instant,
) -> Result<(), String> {
    let emit = |key: &str, release| {
        let (extended, code) = scan(key).ok_or_else(|| error("unsupported native key", key))?;
        send(tx, path, &[extended | u8::from(release), code], end)
    };
    for key in keys {
        emit(key, false)?;
    }
    std::thread::sleep(left(end)?.min(Duration::from_millis(40)));
    for key in keys.iter().rev() {
        emit(key, true)?;
    }
    Ok(())
}
