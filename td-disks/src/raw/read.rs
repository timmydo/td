//! A disk's bytes to its owner. It changes nothing and asks nobody.

use super::{ask, piece, say, told, Blocks, Disk, Lines, Pieces, Progress, Stop, STEP};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::Path;

/// The child's verb, shared by the spawner and `main`'s router.
pub const VERB: &str = "raw-read";

/// The child's half: `go BYTES`, the disk in pieces, then `ok` or why not.
pub fn serve(caller: &UnixStream, disk: Result<Disk, Stop>) -> Result<(), Stop> {
    let disk = match disk {
        Ok(disk) => disk,
        Err(stop) => {
            say(caller, format_args!("error {stop}"))?;
            return Err(stop);
        }
    };
    say(caller, format_args!("go {}", disk.bytes))?;
    let done = send(caller, &disk);
    if !matches!(done, Err(Stop::Caller)) {
        piece(caller, &[]).map_err(|_| Stop::Caller)?;
        match &done {
            Ok(()) => say(caller, format_args!("ok"))?,
            Err(stop) => say(caller, format_args!("error {stop}"))?,
        }
    }
    done
}

fn send(caller: &UnixStream, disk: &Disk) -> Result<(), Stop> {
    let mut blocks = Blocks::new(STEP)?;
    let mut at = 0;
    while at < disk.bytes {
        let count = Disk::step(at, disk.bytes);
        disk.read(blocks.first_mut(count), at)?;
        piece(caller, blocks.first(count)).map_err(|_| Stop::Caller)?;
        at += count as u64;
    }
    // An exchange during the last step is one too.
    disk.same()
}

/// The caller's half: `name`'s bytes to `out`, and how many they were.
pub fn fetch(
    socket: &Path,
    name: &str,
    out: &mut impl Write,
    progress: &mut Progress,
) -> Result<u64, String> {
    receive(
        &ask(socket, format_args!("read {name}"))?,
        name,
        out,
        progress,
    )
}

fn receive(
    from: &UnixStream,
    name: &str,
    out: &mut impl Write,
    progress: &mut Progress,
) -> Result<u64, String> {
    let mut lines = Lines::default();
    let mut answer = || match lines.next(from) {
        Ok(Some(line)) => Ok(line),
        _ => Err(told(format_args!(
            "the reader of {name} ended without an answer"
        ))),
    };
    let first = answer()?;
    let bytes: u64 = first
        .strip_prefix("go ")
        .and_then(|bytes| bytes.parse().ok())
        .ok_or_else(|| refusal(name, &first))?;
    let mut blocks = Blocks::new(STEP).map_err(|e| told(format_args!("{e}")))?;
    let mut pieces = Pieces::new(from);
    let mut at = 0u64;
    loop {
        let read = pieces
            .fill(blocks.first_mut(STEP))
            .map_err(|_| told(format_args!("the reader of {name} ended without an answer")))?;
        if read == 0 {
            break;
        }
        out.write_all(blocks.first(read))
            .map_err(|e| told(format_args!("writing what was read: {e}")))?;
        at += read as u64;
        progress.show("read", at, Some(bytes));
    }
    out.flush()
        .map_err(|e| told(format_args!("writing what was read: {e}")))?;
    let last = answer()?;
    if last != "ok" {
        return Err(refusal(name, &last));
    }
    if at != bytes {
        return Err(told(format_args!(
            "{name} has {bytes} bytes and only {at} came"
        )));
    }
    Ok(bytes)
}

pub(super) fn refusal(name: &str, line: &str) -> String {
    let why = line
        .strip_prefix("error ")
        .unwrap_or("an answer td-disks does not know");
    told(format_args!("{name}: {why}"))
}
