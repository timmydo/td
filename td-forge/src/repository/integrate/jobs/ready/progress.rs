//! Multiplex best-effort output and one authoritative final report.
use super::*;
use std::collections::VecDeque;
use std::sync::{mpsc, Mutex};

// Hold the 2 MiB guest qualification burst and its surrounding output
// even if the SSH writer hasn't been scheduled yet.
const BACKLOG: usize = 4 << 20;

const FRAME: u32 = 1 << 31;
pub(super) const CHUNK: usize = 16384;
const MAX_BYTES: usize = 128 << 20;
const MAX_FRAMES: usize = 1 << 20;
const OMITTED: &[u8] = b"\n[forge: some output omitted due to streaming limits]\n";

#[derive(Default)]
struct Usage {
    bytes: usize,
    frames: usize,
}

impl Usage {
    fn count(&mut self, n: usize) -> io::Result<()> {
        if n == 0 || n > CHUNK || self.bytes > MAX_BYTES - n || self.frames == MAX_FRAMES {
            return Err(invalid());
        }
        self.bytes += n;
        self.frames += 1;
        Ok(())
    }
}

pub(super) fn receive_reply(
    admission: &impl Reservations,
    mut input: impl Read,
    mut log: Option<log::Log>,
) -> Result<Vec<u8>, Failure> {
    let mut usage = Usage::default();
    let mut chunk = [0; CHUNK];
    loop {
        let mut prefix = [0; 4];
        input.read_exact(&mut prefix)?;
        let size = u32::from_be_bytes(prefix);
        if size & FRAME == 0 {
            return transfer::receive(admission, prefix.chain(input));
        }
        let n = (size ^ FRAME) as usize;
        usage.count(n)?;
        let data = chunk.get_mut(..n).ok_or_else(invalid)?;
        input.read_exact(data)?;
        if log
            .as_mut()
            .is_some_and(|file| file.write_chunk(data).is_err())
        {
            log = None;
        }
    }
}

fn frame(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    out.write_all(&(FRAME | bytes.len() as u32).to_be_bytes())?;
    out.write_all(bytes)?;
    out.flush()
}

fn forward(
    queue: &Mutex<VecDeque<u8>>,
    wake: mpsc::Receiver<()>,
    out: &mut impl Write,
) -> io::Result<bool> {
    let mut buf = [0; CHUNK];
    let mut usage = Usage::default();
    loop {
        // Never hold the queue while waiting or writing to SSH.
        let n = queue.lock().map_err(|_| invalid())?.read(&mut buf)?;
        if n == 0 {
            if wake.recv().is_err() {
                return Ok(false);
            }
            continue;
        }
        // Leave room for a final omission notice, even after a flood.
        if usage.bytes + n + OMITTED.len() > MAX_BYTES || usage.frames + 1 >= MAX_FRAMES {
            return Ok(true);
        }
        usage.count(n)?;
        frame(out, buf.get(..n).ok_or_else(invalid)?)?;
    }
}

// A blocked SSH transport must never hold up console draining or the VMM
// deadline. Join the only writer before sending the ordinary result.
pub(super) fn stream<T>(
    admission: &impl Reservations,
    out: &mut (impl Write + Send),
    run: impl FnOnce(&mut dyn FnMut(&[u8])) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let Ok(storage) = td_alloc::with_capacity_in::<u8>(admission, BACKLOG) else {
        let result = run(&mut |_| {});
        frame(out, OMITTED)?;
        return result;
    };
    let queue = Mutex::new(VecDeque::from(storage));
    let mut dropped = false;
    let (result, capped) = std::thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(1);
        let Ok(writer) =
            std::thread::Builder::new().spawn_scoped(scope, || forward(&queue, rx, out))
        else {
            return (run(&mut |_| {}), Ok(true));
        };
        let result = run(&mut |bytes| {
            let Ok(mut pending) = queue.lock() else {
                dropped = true;
                return;
            };
            if bytes.len() > BACKLOG.saturating_sub(pending.len())
                || pending.write_all(bytes).is_err()
            {
                dropped = true;
            } else {
                // A pending wake already covers everything in the queue.
                let _ = tx.try_send(());
            }
        });
        drop(tx);
        (
            result,
            std::thread::ScopedJoinHandle::join(writer).unwrap_or_else(|_| Err(invalid())),
        )
    });
    if capped? || dropped {
        frame(out, OMITTED)?;
    }
    result
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Hold the SSH writer until the guest has sent the entire burst.
    #[test]
    fn qualification_burst_survives_a_stalled_transport() {
        struct Stalled(mpsc::Receiver<()>, Vec<u8>);
        impl Write for Stalled {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.1.is_empty() {
                    self.0.recv().unwrap();
                }
                self.1.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (release, wait) = mpsc::channel();
        let mut wire = Stalled(wait, Vec::new());
        let burst = vec![b'~'; 2 << 20];
        let admission = td_alloc::Alloc::UNLIMITED;
        stream(&admission, &mut wire, |write| {
            for part in burst.chunks(4096) {
                write(part);
            }
            release.send(()).unwrap();
            Ok(())
        })
        .ok()
        .unwrap();
        let mut input = wire.1.as_slice();
        let mut seen = Vec::new();
        while !input.is_empty() {
            let mut prefix = [0; 4];
            input.read_exact(&mut prefix).unwrap();
            let n = (u32::from_be_bytes(prefix) ^ FRAME) as usize;
            assert!(n <= CHUNK);
            let (data, rest) = input.split_at_checked(n).unwrap();
            seen.extend_from_slice(data);
            input = rest;
        }
        assert_eq!(seen.len(), burst.len());
        assert_eq!(seen, burst);
    }

    #[test]
    fn a_refused_queue_marks_the_log_and_still_runs_the_job() {
        let mut wire = Vec::new();
        let run = stream(&td_alloc::Alloc::new(0), &mut wire, |write| {
            write(b"test output");
            Ok(7)
        });
        assert!(matches!(run, Ok(7)));
        assert_eq!(wire.get(4..), Some(OMITTED));
    }

    #[test]
    fn diagnostic_bytes_cannot_frame_a_result() {
        let mut wire = Vec::new();
        let payload = b"\0\0\0\x04pass\xff";
        let admission = td_alloc::Alloc::UNLIMITED;
        stream(&admission, &mut wire, |write| {
            write(payload);
            Ok(())
        })
        .ok()
        .unwrap();
        let alloc = td_alloc::Alloc::UNLIMITED;
        let read = |wire: &[u8]| receive_reply(&alloc, wire, None);
        assert_eq!(wire.get(4..), Some(payload.as_slice()));
        assert!(read(&wire).is_err());
        transfer::send(&mut wire, b"real").unwrap();
        assert_eq!(read(&wire).ok().unwrap(), b"real");
        for n in [0, CHUNK + 1] {
            assert!(read(&(FRAME | n as u32).to_be_bytes()).is_err());
        }
        let mut usage = Usage {
            bytes: MAX_BYTES - 1,
            frames: 1,
        };
        assert!(usage.count(1).is_ok());
        assert!(usage.count(1).is_err());
        let mut many = Usage {
            bytes: 1,
            frames: MAX_FRAMES,
        };
        assert!(many.count(1).is_err());
    }

    #[test]
    fn flush_even_without_verdict() {
        let mut wire = Vec::new();
        let admission = td_alloc::Alloc::UNLIMITED;
        let result: Result<(), Failure> = stream(&admission, &mut wire, |write| {
            write(b"before timeout");
            Err(invalid().into())
        });
        assert!(result.is_err());
        assert_eq!(wire.get(4..), Some(b"before timeout".as_slice()));
    }
}
