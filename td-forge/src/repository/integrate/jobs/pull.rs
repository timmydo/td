//! A trusted host offers one slot over an operator-authenticated stream.
use super::*;
use std::process::{Command, Stdio};

const MAGIC: &[u8] = b"td-forge check 1\n";
pub(super) const HEADER: usize = 2048;
const MAX_BUNDLE: usize = td_git::pack::MAX_PACK + 512;

fn receive<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut data = [0; N];
    input.read_exact(&mut data)?;
    Ok(data)
}

fn hello(input: &mut impl Read) -> io::Result<()> {
    if receive::<{ MAGIC.len() }>(input)? != MAGIC {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn accept(suite: &[u8; 32]) -> Result<(), Failure> {
    let mut input = io::stdin().lock();
    hello(&mut input)?;
    if receive::<32>(&mut input)? != *suite {
        return Err(refs::Error::Stale.into());
    }
    Ok(())
}

pub(super) fn idle(mut out: impl Write) -> io::Result<()> {
    out.write_all(MAGIC)?;
    out.write_all(&0u16.to_be_bytes())?;
    out.flush()
}

pub(super) fn frame<'a>(
    job: &Job<'_>,
    size: usize,
    buf: &'a mut [u8; HEADER],
) -> Result<&'a [u8], Failure> {
    if !(1..=MAX_BUNDLE).contains(&size) {
        return Err(invalid().into());
    }
    let mut rest = buf.as_mut_slice();
    job.write(&mut rest)?;
    let n = HEADER - rest.len();
    Ok(buf.get(..n).filter(|h| !h.is_empty()).ok_or_else(invalid)?)
}

pub(super) fn offer(
    path: &Path,
    job: Job<'_>,
    header: &[u8],
    bundle: Vec<u8>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let id = Id::Sha256(job.id);
    let send = || -> io::Result<()> {
        out.write_all(MAGIC)?;
        out.write_all(&(header.len() as u16).to_be_bytes())?;
        out.write_all(&(bundle.len() as u64).to_be_bytes())?;
        out.write_all(header)?;
        out.write_all(&bundle)?;
        drop(bundle);
        out.flush()
    };
    send().map_err(|_| Failure::CheckTransport(id))?;
    let report = bridge::read(io::stdin().lock(), id).ok_or(Failure::CheckTransport(id))?;
    bridge::record(path, job, report, out)
}

fn header(bytes: &[u8], suite: &[u8; 32]) -> Result<Id, Failure> {
    let line = std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.strip_suffix('\n'))
        .ok_or_else(invalid)?;
    if !line.bytes().all(|b| b == b' ' || b.is_ascii_graphic()) {
        return Err(invalid().into());
    }
    let mut fields = line.split(' ');
    let id = checks::digest(fields.next().ok_or_else(invalid)?).map_err(|_| invalid())?;
    for index in 1..16 {
        let field = fields
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid)?;
        if index == 11 && checks::digest(field).map_err(|_| invalid())? != *suite {
            return Err(invalid().into());
        }
    }
    if fields.next().is_some() {
        return Err(invalid().into());
    }
    Ok(Id::Sha256(id))
}

fn exchange(
    admission: &impl Reservations,
    suite: &[u8; 32],
    runner: &[OsString],
    mut input: impl Read,
    mut output: impl Write,
) -> Result<Option<(Id, bridge::Report)>, Failure> {
    output.write_all(MAGIC)?;
    output.write_all(suite)?;
    output.flush()?;
    hello(&mut input)?;
    let n = usize::from(u16::from_be_bytes(receive(&mut input)?));
    if n == 0 {
        drop(output);
        crate::require_eof(input)?;
        return Ok(None);
    }
    let mut buf = [0; HEADER];
    let line = buf.get_mut(..n).ok_or_else(invalid)?;
    let size = usize::try_from(u64::from_be_bytes(receive(&mut input)?))
        .ok()
        .filter(|&n| n > 0 && n <= MAX_BUNDLE)
        .ok_or_else(invalid)?;
    input.read_exact(line)?;
    let id = header(line, suite)?;
    let mut bundle =
        td_alloc::filled_vec(admission, size, 0).map_err(|_| refs::Error::Allocation)?;
    input
        .read_exact(&mut bundle)
        .map_err(|_| Failure::CheckTransport(id))?;
    if !bundle.starts_with(b"# v3 git bundle\n") {
        return Err(Failure::CheckTransport(id));
    }
    let report = bridge::execute(runner, id, |mut pipe| {
        pipe.write_all(line)?;
        pipe.write_all(&bundle)?;
        drop(bundle);
        Ok(())
    })?;
    report
        .send(id, &mut output)
        .map_err(|_| Failure::CheckTransport(id))?;
    drop(output);
    let receipt = bridge::read(input, id).ok_or(Failure::CheckTransport(id))?;
    if receipt != report {
        return Err(Failure::CheckTransport(id));
    }
    Ok(Some((id, report)))
}

fn poll(
    admission: &impl Reservations,
    suite: &[u8; 32],
    runner: &[OsString],
    transport: &[OsString],
    out: &mut impl Write,
) -> Result<(), Failure> {
    let (bin, args) = transport.split_first().ok_or(Failure::Usage)?;
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = (|| {
        exchange(
            admission,
            suite,
            runner,
            child.stdout.take().ok_or_else(invalid)?,
            child.stdin.take().ok_or_else(invalid)?,
        )
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait();
    let response = result?;
    if let Err(e) = status.and_then(|s| {
        if s.success() {
            Ok(())
        } else {
            Err(io::Error::other("worker transport exited unsuccessfully"))
        }
    }) {
        return Err(match response {
            Some((id, _)) => Failure::CheckDelivered(id, e),
            None => Failure::Io(e),
        });
    }
    if let Some((id, report)) = response {
        report
            .send(id, out)
            .map_err(|e| Failure::CheckDelivered(id, e))?;
    }
    Ok(())
}

pub(crate) fn worker(
    admission: &impl Reservations,
    suite: &std::ffi::OsStr,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let suite = checks::digest(arg(suite)?)?;
    let delay = interval(arg(&args.next().ok_or(Failure::Usage)?)?)?;
    let runner = program(admission, args.by_ref().take_while(|a| a != "--connect"))?;
    let mut transport = Vec::new();
    program_words(args, |a| {
        td_alloc::push_in(admission, &mut transport, a).map_err(|_| refs::Error::Allocation.into())
    })?;
    loop {
        poll(admission, &suite, &runner, &transport, &mut out)?;
        let Some(delay) = delay else { return Ok(()) };
        std::thread::sleep(delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_frames_and_suite() {
        let suite = [0xab; 32];
        let admission = td_alloc::Alloc::UNLIMITED;
        let request = |data: &[u8]| exchange(&admission, &suite, &[], data, io::sink());
        let mut frame = MAGIC.to_vec();
        assert!(request(&frame).is_err());
        frame.extend_from_slice(&[0, 0]);
        assert!(matches!(request(&frame), Ok(None)));
        frame.push(b'x');
        assert!(request(&frame).is_err());
        for (n, size) in [(1, 0), (2049, 1), (1, u64::MAX), (1, MAX_BUNDLE as u64 + 1)] {
            let mut frame = MAGIC.to_vec();
            frame.extend_from_slice(&u16::to_be_bytes(n));
            frame.extend_from_slice(&size.to_be_bytes());
            assert!(
                matches!(request(&frame), Err(Failure::Io(e)) if e.kind()==io::ErrorKind::InvalidData)
            );
        }
        let id = Id::Sha256([1; 32]);
        let line = format!(
            "{id} full t topic pin src through against result tree scope {} key 1 0 -\n",
            Id::Sha256(suite)
        );
        assert_eq!(header(line.as_bytes(), &suite).ok(), Some(id));
        assert!(header(line.as_bytes(), &[1; 32]).is_err());
        for bad in [
            line.replace("full", " full"),
            line.replace("pin", "pin\n"),
            line.replace(" 0 -", " 0"),
            line.trim_end().to_owned(),
        ] {
            assert!(header(bad.as_bytes(), &suite).is_err());
        }
    }
}
