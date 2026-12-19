//! Multiplex best-effort output and one authoritative final report.
use super::*;
use std::os::unix::net::UnixStream;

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

fn forward(mut pipe: UnixStream, out: &mut impl Write) -> io::Result<bool> {
    let mut buf = [0; CHUNK];
    let mut usage = Usage::default();
    loop {
        let n = match pipe.read(&mut buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            return Ok(false);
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
    out: &mut (impl Write + Send),
    run: impl FnOnce(&mut dyn FnMut(&[u8])) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let Ok((mut tx, rx)) = UnixStream::pair() else {
        return run(&mut |_| {});
    };
    if tx.set_nonblocking(true).is_err() {
        return run(&mut |_| {});
    }
    let mut dropped = false;
    let (result, capped) = std::thread::scope(|scope| {
        let Ok(writer) = std::thread::Builder::new().spawn_scoped(scope, || forward(rx, out))
        else {
            return (run(&mut |_| {}), Ok(false));
        };
        let result = run(&mut |bytes| {
            if tx.write_all(bytes).is_err() {
                dropped = true;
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

    #[test]
    fn diagnostic_bytes_cannot_frame_a_result() {
        let mut wire = Vec::new();
        let payload = b"\0\0\0\x04pass\xff";
        stream(&mut wire, |write| {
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
        let result: Result<(), Failure> = stream(&mut wire, |write| {
            write(b"before timeout");
            Err(invalid().into())
        });
        assert!(result.is_err());
        assert_eq!(wire.get(4..), Some(b"before timeout".as_slice()));
    }
}
