//! A fixed trusted transport consumes the entire request before responding.
use super::*;
use std::process::{Command, Stdio};

#[derive(PartialEq)]
pub(super) struct Report {
    pub(super) verdict: &'static str,
    pub(super) evidence: [u8; 32],
}

impl Report {
    pub(super) fn send(&self, id: Id, mut out: impl Write) -> io::Result<()> {
        writeln!(out, "{id} {} {}", self.verdict, Id::Sha256(self.evidence))?;
        out.flush()
    }

    /// The receipt for a report the forge took and kept no verdict from:
    /// the job's attempt had already ended.
    pub(super) fn discard(&self, id: Id, mut out: impl Write) -> io::Result<()> {
        writeln!(out, "{id} {VOID} {}", Id::Sha256(self.evidence))?;
        out.flush()
    }
}

// The same length as a verdict, so a receipt stays one fixed-size line.
const VOID: &str = "void";

/// What the forge did with a worker's report.
#[derive(PartialEq)]
pub(super) enum Receipt {
    Recorded(Report),
    Discarded([u8; 32]),
}

pub(super) fn read(input: impl Read, id: Id) -> Option<Report> {
    match receipt(input, id)? {
        Receipt::Recorded(report) => Some(report),
        Receipt::Discarded(_) => None,
    }
}

/// A receipt's length: one fixed-size line.
pub(super) const RECEIPT: usize = 135;

pub(super) fn receipt(mut input: impl Read, id: Id) -> Option<Receipt> {
    let mut bytes = [0; RECEIPT];
    input.read_exact(&mut bytes).ok()?;
    crate::require_eof(input).ok()?;
    parse(&bytes, id)
}

pub(super) fn parse(bytes: &[u8; RECEIPT], id: Id) -> Option<Receipt> {
    let line = std::str::from_utf8(bytes).ok()?.strip_suffix('\n')?;
    let (job, tail) = line.split_once(' ')?;
    if Id::from_hex(Format::Sha256, job) != Some(id) {
        return None;
    }
    let (state, digest) = tail.split_once(' ')?;
    let evidence = checks::digest(digest).ok()?;
    let verdict = match state {
        "pass" => "pass",
        "fail" => "fail",
        VOID => return Some(Receipt::Discarded(evidence)),
        _ => return None,
    };
    Some(Receipt::Recorded(Report { verdict, evidence }))
}

pub(in super::super) struct Bundle<'a, A> {
    admission: &'a A,
    data: Vec<u8>,
    refused: bool,
}

impl<A: Reservations> Write for Bundle<'_, A> {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        td_alloc::extend_from_slice_in(self.admission, &mut self.data, input).map_err(|_| {
            self.refused = true;
            io::Error::from(io::ErrorKind::OutOfMemory)
        })?;
        Ok(input.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn prepare(
    admission: &impl Reservations,
    ticket: Ticket,
    selected: Selected,
) -> Result<Vec<u8>, Failure> {
    collect(admission, |out| {
        ticket.inspect(admission, selected, "candidate-bundle", out)
    })
}

/// What `send` writes, in memory.
pub(in super::super) fn collect<A: Reservations>(
    admission: &A,
    send: impl FnOnce(&mut Bundle<'_, A>) -> Result<(), Failure>,
) -> Result<Vec<u8>, Failure> {
    let mut bundle = Bundle {
        admission,
        data: Vec::new(),
        refused: false,
    };
    let result = send(&mut bundle);
    if bundle.refused {
        return Err(refs::Error::Allocation.into());
    }
    result?;
    Ok(bundle.data)
}

pub(super) fn dispatch(
    path: &Path,
    program: &[OsString],
    job: Job<'_>,
    bundle: Vec<u8>,
    out: impl Write,
) -> Result<(), Failure> {
    let id = Id::Sha256(job.id);
    let report = execute(program, id, |mut stream| {
        job.write(&mut stream)?;
        stream.write_all(&bundle)?;
        drop(bundle);
        Ok(())
    })?;
    record(path, job, report, out)
}

pub(super) fn execute(
    program: &[OsString],
    id: Id,
    send: impl FnOnce(std::process::ChildStdin) -> io::Result<()>,
) -> Result<Report, Failure> {
    let failure = || Failure::CheckTransport(id);
    let (bin, args) = program.split_first().ok_or_else(failure)?;
    let mut child = Command::new(bin)
        .args(args)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| failure())?;
    let result = (|| {
        send(child.stdin.take()?).ok()?;
        read(child.stdout.take()?, id)
    })();
    if result.is_none() {
        let _ = child.kill();
    }
    if !child.wait().map_err(|_| failure())?.success() {
        return Err(failure());
    }
    result.ok_or_else(failure)
}

fn record(path: &Path, job: Job<'_>, report: Report, out: impl Write) -> Result<(), Failure> {
    let id = Id::Sha256(job.id);
    finish(
        path,
        Some(job.queue),
        &job.id,
        report.verdict,
        &report.evidence,
        None,
        None,
    )
    .inspect_err(|_| {
        let _ = writeln!(
            io::stderr().lock(),
            "td-forge: could not confirm job {id}, inspect job-log"
        );
    })?;
    report
        .send(id, out)
        .map_err(|e| Failure::CheckDelivered(id, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_report() {
        let id = Id::Sha256([0xab; 32]);
        let proof = "cd".repeat(32);
        let line = format!("{id} pass {proof}\n");
        assert!(read(line.as_bytes(), id).is_some());
        assert!(read(line.as_bytes(), Id::Sha256([1; 32])).is_none());
        for bad in [
            line.replace("ab", "AB"),
            line.replace("cd", "CD"),
            line.replace("cd", "00"),
            line.replace("pass", "none"),
            line.replace('\n', "\r\n"),
            line.trim_end().to_owned(),
            format!("{line}x"),
        ] {
            assert!(read(bad.as_bytes(), id).is_none());
        }
        // A bridge's verdict is never a discard; only a receipt can be.
        let void = line.replace("pass", "void");
        assert!(read(void.as_bytes(), id).is_none());
        assert!(matches!(
            receipt(void.as_bytes(), id),
            Some(Receipt::Discarded(e)) if e == [0xcd; 32]
        ));
        let report = Report {
            verdict: "pass",
            evidence: [0xcd; 32],
        };
        let mut wire = Vec::new();
        assert!(report.discard(id, &mut wire).is_ok());
        assert_eq!(wire, void.as_bytes());
        assert!(receipt(format!("{line}x").as_bytes(), id).is_none());
    }

    #[test]
    fn fixed_program_limits() {
        let valid =
            |args: &[&str]| program_args(args.iter().map(OsString::from), |_| Ok(())).is_ok();
        assert!(!valid(&["/prog"]));
        assert!(!valid(&["--", "prog"]));
        assert!(valid(&["--", "/prog", &"x".repeat(1024)]));
        assert!(!valid(&["--", "/prog", &"x".repeat(1025)]));
        let mut args = vec!["/prog"; 33];
        args.insert(0, "--");
        assert!(!valid(&args));
        args.pop();
        assert!(valid(&args));
    }
}
