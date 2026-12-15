//! A retained ready report binds the exact claim and the trusted builder.
use super::*;
use std::os::fd::AsRawFd;

const MAGIC: &str = "td-forge ready 1\n";
pub(super) const LOG: usize = 256 * 1024;
pub(super) const LIMIT: usize = LOG + 3072;

fn digest(s: &str) -> io::Result<[u8; 32]> {
    checks::digest(s).map_err(|_| invalid())
}

fn positive(s: &str) -> io::Result<u64> {
    revision_number(s).map_err(|_| invalid())
}

fn number_field(s: &str) -> io::Result<u64> {
    previous_number(s).map_err(|_| invalid())
}

pub(in crate::repository::integrate) struct Request<'a> {
    pub line: &'a str,
    pub id: Id,
    pub suite: [u8; 32],
    pub ticket: &'a str,
    pub selection: [&'a str; 4],
    pub against: &'a str,
    pub result: &'a str,
    pub tree: &'a str,
    pub key: &'a str,
    pub scope: &'a str,
    pub attempt: u64,
    pub prior: Option<(u64, [u8; 32])>,
    pub format: Format,
}

impl<'a> Request<'a> {
    pub fn parse(line: &'a str) -> Result<Self, Failure> {
        if line.len() > pull::HEADER || !line.bytes().all(|c| c == b' ' || c.is_ascii_graphic()) {
            return Err(invalid().into());
        }
        let mut fields = line.split(' ');
        let mut field = || fields.next().ok_or_else(invalid);
        let id = Id::Sha256(digest(field()?)?);
        let stage = field()?;
        let ticket = field()?;
        digest(ticket)?;
        let topic = field()?;
        let pin = field()?;
        let (revision, tip) = pin.split_once(':').ok_or_else(invalid)?;
        positive(revision)?;
        let source = field()?;
        let through = field()?;
        let against = field()?;
        let result = field()?;
        let tree = field()?;
        let scope = field()?;
        let suite = digest(field()?)?;
        let key = field()?;
        digest(key)?;
        let attempt = positive(field()?)?;
        let full = field()?;
        let proof = field()?;
        let prior = match stage {
            "full" if full == "0" && proof == "-" && matches!(scope, "candidate" | "split") => None,
            "record" if scope == "split" && key == ticket => {
                Some((positive(full)?, digest(proof)?))
            }
            _ => return Err(invalid().into()),
        };
        if fields.next().is_some() || !valid_topic(topic) || result == against || source == through
        {
            return Err(invalid().into());
        }
        let format = algorithm(if tip.len() == 40 { "sha1" } else { "sha256" })?;
        for value in [tip, source, through, against, result, tree] {
            Id::from_hex(format, value).ok_or_else(invalid)?;
        }
        Ok(Self {
            line,
            id,
            suite,
            ticket,
            selection: [topic, pin, source, through],
            against,
            result,
            tree,
            key,
            scope,
            attempt,
            prior,
            format,
        })
    }
}

pub(in crate::repository::integrate) struct Record<'a> {
    pub request: Request<'a>,
    pub output: [u8; 32],
    pub length: u64,
    pub millis: u64,
    pub log: &'a [u8],
    pub bundle: [u8; 32],
    pub builder: [u8; 32],
    pub verdict: &'static str,
}

impl<'a> Record<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self, Failure> {
        let mut lines = data
            .strip_prefix(MAGIC.as_bytes())
            .ok_or_else(invalid)?
            .splitn(3, |b| *b == b'\n');
        let mut next =
            || std::str::from_utf8(lines.next().ok_or_else(invalid)?).map_err(|_| invalid());
        let request = Request::parse(next()?)?;
        let mut fields = next()?.split(' ');
        let mut field = || fields.next().ok_or_else(invalid);
        let verdict = match field()? {
            "pass" => "pass",
            "fail" => "fail",
            _ => return Err(invalid().into()),
        };
        let builder = digest(field()?)?;
        let bundle = digest(field()?)?;
        let output = digest(field()?)?;
        let length = number_field(field()?)?;
        let millis = number_field(field()?)?;
        let log = lines.next().ok_or_else(invalid)?;
        if fields.next().is_some()
            || log.len() as u64 != length.min(LOG as u64)
            || (length <= LOG as u64 && Sha256::digest(log) != output)
        {
            return Err(invalid().into());
        }
        Ok(Self {
            request,
            output,
            length,
            millis,
            log,
            builder,
            bundle,
            verdict,
        })
    }

    pub fn covers(&self, job: &Request<'_>, builder: &[u8; 32], attempt: u64) -> bool {
        self.verdict == "pass"
            && self.request.prior.is_none()
            && self.request.scope == "split"
            && self.request.attempt == attempt
            && self.request.selection == job.selection
            && self.request.suite == job.suite
            && &self.builder == builder
            && (self.request.ticket != job.ticket
                || (self.request.against, self.request.result, self.request.tree)
                    == (job.against, job.result, job.tree))
    }
}

pub(super) fn encode(
    admission: &impl Reservations,
    request: &Request<'_>,
    builder: [u8; 32],
    bundle: [u8; 32],
    run: &sandbox::Run,
) -> Result<Vec<u8>, Failure> {
    let mut header = [0; 3072];
    let header = format_into(
        &mut header,
        format_args!(
            "{MAGIC}{}\n{} {} {} {} {} {}\n",
            request.line,
            run.verdict,
            Id::Sha256(builder),
            Id::Sha256(bundle),
            Id::Sha256(run.output),
            run.length,
            run.millis
        ),
    )
    .map_err(|_| invalid())?;
    let mut bytes = Vec::new();
    for part in [header.as_bytes(), &run.log] {
        td_alloc::extend_from_slice_in(admission, &mut bytes, part)
            .map_err(|_| refs::Error::Allocation)?;
    }
    Ok(bytes)
}

pub(super) fn load(
    admission: &impl Reservations,
    dir: &File,
    digest: &[u8; 32],
) -> Result<Vec<u8>, Failure> {
    let mut buf = [0; 128];
    let path = format_into(
        &mut buf,
        format_args!("/proc/self/fd/{}/{}", dir.as_raw_fd(), Id::Sha256(*digest)),
    )
    .map_err(|_| invalid())?;
    let (mut file, meta) = td_fs::open_real_file(Path::new(path), "report")?;
    if meta.len() > LIMIT as u64 {
        return Err(invalid().into());
    }
    let mut data = td_alloc::filled_vec(admission, meta.len() as usize, 0)
        .map_err(|_| refs::Error::Allocation)?;
    file.read_exact(&mut data)?;
    crate::require_eof(file)?;
    if Sha256::digest(&data) != *digest {
        return Err(invalid().into());
    }
    Ok(data)
}

pub(super) fn retain(
    admission: &impl Reservations,
    dir: &File,
    data: &[u8],
) -> Result<[u8; 32], Failure> {
    let digest = Sha256::digest(data);
    let mut buf = [0; 64];
    let name = schedule::hex(&mut buf, Id::Sha256(digest))?;
    let result = td_fs::replace_stream(
        dir,
        name.as_ref(),
        0o600,
        |file| file.write_all(data),
        |stage, dest| {
            std::fs::hard_link(stage, dest)?;
            std::fs::remove_file(stage)
        },
    );
    match result {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            load(admission, dir, &digest)?;
        }
        other => other?,
    }
    // replace_stream tolerates unsupported directory sync. Reports
    // require durable publication, including on the existing-file path.
    dir.sync_all()?;
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prior_must_be_a_matching_full_pass() {
        let sha = "a".repeat(64);
        let tip = "b".repeat(40);
        let base = "c".repeat(40);
        let claim=format!("{sha} full {sha} refs/heads/work/example 1:{tip} {base} {tip} {base} {tip} {tip} split {sha} {sha} 1 0 -");
        for topic in ["main/other", "refs", "refs/heads/other"] {
            assert!(Request::parse(&claim.replace("work/example", topic)).is_err());
        }
        let current = claim
            .replace(" full ", " record ")
            .replace(" 0 -", &format!(" 1 {sha}"));
        let record = format!(
            "{MAGIC}{claim}\npass {sha} {sha} {} 0 1\n",
            Id::Sha256(Sha256::digest(b""))
        );
        let covers = |full: &str, line: &str, builder: u8| {
            Record::parse(full.as_bytes())
                .is_ok_and(|r| Request::parse(line).is_ok_and(|j| r.covers(&j, &[builder; 32], 1)))
        };
        assert!(covers(&record, &current, 0xaa));
        let other = "d".repeat(64);
        let replay = current
            .replace(&format!("record {sha}"), &format!("record {other}"))
            .replace(&format!("{sha} 1 1"), &format!("{other} 1 1"))
            .replace(&format!("{tip} split"), &format!("{base} split"));
        assert!(covers(&record, &replay, 0xaa));
        assert!(!covers(&record, &current, 0xbb));
        assert!(!covers(&record.replace("pass", "fail"), &current, 0xaa));
        assert!(!covers(&record.replace(&claim, &current), &current, 0xaa));
        assert!(!covers(
            &record,
            &current.replace(&format!("{tip} split"), &format!("{base} split")),
            0xaa
        ));
    }
}
