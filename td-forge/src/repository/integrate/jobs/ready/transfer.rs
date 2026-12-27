//! Transfer only a claimed check's prerequisite and its own report.
use super::*;

pub(in crate::repository::integrate) fn report_digest(
    db: &mut Db<'_>,
    job: &[u8; 32],
) -> Result<Option<[u8; 32]>, Failure> {
    let mut result = None;
    db.query("check_report", &[Arg::Value(Bytes(job))], |r| {
        result = Some(bytes(&r, 0)?);
        Ok(())
    })?;
    Ok(result)
}

pub(in crate::repository::integrate) fn read_report(
    admission: &impl Reservations,
    path: &Path,
    job: &[u8; 32],
) -> Result<Vec<u8>, Failure> {
    let (store, digest) = connect(|db| {
        let store = Objects::open(path, &db.ready.store_id, false)?;
        Ok((store, report_digest(db, job)?.ok_or(refs::Error::Stale)?))
    })?;
    load_report(admission, &store, job, &digest)
}

pub(in crate::repository::integrate) fn load_report(
    admission: &impl Reservations,
    store: &Objects,
    job: &[u8; 32],
    digest: &[u8; 32],
) -> Result<Vec<u8>, Failure> {
    let data = reports::load(admission, store.external(), digest, record::LIMIT)?;
    if Record::parse(&data)?.request.id != Id::Sha256(*job) {
        return Err(invalid().into());
    }
    Ok(data)
}

pub(super) fn send(mut out: impl Write, bytes: &[u8]) -> io::Result<()> {
    out.write_all(
        &u32::try_from(bytes.len())
            .map_err(|_| invalid())?
            .to_be_bytes(),
    )?;
    out.write_all(bytes)
}

pub(super) fn receive(
    admission: &impl Reservations,
    mut input: impl Read,
) -> Result<Vec<u8>, Failure> {
    let mut buf = [0; 4];
    input.read_exact(&mut buf)?;
    let size = u32::from_be_bytes(buf) as usize;
    if size > record::LIMIT {
        return Err(invalid().into());
    }
    let mut data = td_alloc::filled_vec(admission, size, 0).map_err(|_| refs::Error::Allocation)?;
    input.read_exact(&mut data)?;
    Ok(data)
}

fn request(header: &[u8]) -> Result<Request<'_>, Failure> {
    Request::parse(
        std::str::from_utf8(header.strip_suffix(b"\n").ok_or_else(invalid)?)
            .map_err(|_| invalid())?,
    )
}

/// A report the forge took.
pub(in crate::repository::integrate::jobs) struct Taken {
    pub report: bridge::Report,
    /// Its size, if it was kept.
    pub size: Option<u64>,
    /// What failed, if that may have been by chance.
    pub account: Option<second::Account>,
}

pub(in crate::repository::integrate::jobs) struct Transfer {
    prior: Vec<u8>,
    /// The report of the run that failed, for a second one.
    first: Vec<u8>,
    bundle: [u8; 32],
    log: Option<log::Log>,
}

impl Transfer {
    pub fn prior(
        admission: &impl Reservations,
        path: &Path,
        job: &Job<'_>,
    ) -> Result<Option<Vec<u8>>, Failure> {
        let Some(pass) = job.prerequisite else {
            return Ok(Some(Vec::new()));
        };
        let source = connect(|db| {
            if db.ready.store_id != job.queue.ready.store_id
                || db.ready.store_epoch != job.queue.ready.store_epoch
            {
                return Err(refs::Error::Stale.into());
            }
            db.snapshot(|db| {
                let mut id = None;
                db.query(
                    "job_origin",
                    &[
                        Arg::Value(Uint(job.item.revision)),
                        Arg::Value(Bytes(&job.prepared.context)),
                        Arg::Value(Uint(pass.attempt)),
                    ],
                    |r| {
                        id = Some(bytes(&r, 0)?);
                        Ok(())
                    },
                )?;
                let Some(id) = id else { return Ok(None) };
                let Some(digest) = report_digest(db, &id)? else {
                    return Ok(None);
                };
                if digest != pass.evidence {
                    return Err(invalid().into());
                }
                Ok(Some(id))
            })
        })?;
        let Some(id) = source else { return Ok(None) };
        let store = Objects::open(path, &job.queue.ready.store_id, false)?;
        Ok(Some(load_report(admission, &store, &id, &pass.evidence)?))
    }

    pub fn prepare(
        admission: &impl Reservations,
        path: &Path,
        job: &Job<'_>,
        prior: Vec<u8>,
        header: &[u8],
        bundle: &[u8],
    ) -> Result<Self, Failure> {
        let current = request(header)?;
        if let Some(pass) = job.prerequisite {
            let full = Record::parse(&prior)?;
            if !full.covers(&current, pass.attempt) {
                return Err(invalid().into());
            }
        }
        let first = match &job.first {
            Some(first) => {
                let store = Objects::open(path, &job.queue.ready.store_id, false)?;
                load_report(admission, &store, &first.job, &first.evidence)?
            }
            None => Vec::new(),
        };
        Ok(Self {
            prior,
            first,
            bundle: Sha256::digest(bundle),
            log: None,
        })
    }

    pub fn start_log(&mut self, path: &Path, job: &Job<'_>) {
        self.log = log::Log::begin(path, job).ok();
    }

    pub fn send(&self, out: impl Write) -> io::Result<()> {
        send(out, &self.prior)
    }

    fn verify<'a>(
        &self,
        admission: &impl Reservations,
        header: &[u8],
        data: &'a [u8],
    ) -> Result<Record<'a>, Failure> {
        let report = Record::parse(data)?;
        if report.request.line != request(header)?.line || report.bundle != self.bundle {
            return Err(invalid().into());
        }
        // What failed must have run again: a pass of another run is none.
        if report.verdict == "pass"
            && !self.first.is_empty()
            && !second::ran(
                admission,
                Record::parse(&self.first)?.manifest,
                report.manifest,
            )?
        {
            return Err(invalid().into());
        }
        Ok(report)
    }

    pub fn accept(
        mut self,
        admission: &impl Reservations,
        path: &Path,
        job: &Job<'_>,
        header: &[u8],
        mut input: impl Read,
        keep: impl FnOnce() -> bool,
    ) -> Result<Taken, Failure> {
        let data = progress::receive_reply(admission, &mut input, self.log.take())?;
        crate::require_eof(input)?;
        let record = self.verify(admission, header, &data)?;
        let verdict = record.verdict;
        if !keep() {
            let evidence = Sha256::digest(&data);
            return Ok(Taken {
                report: bridge::Report { verdict, evidence },
                size: None,
                account: None,
            });
        }
        let store = Objects::open(path, &job.queue.ready.store_id, false)?;
        let evidence = reports::retain(admission, store.external(), &data)?;
        // A key has one second run.
        let account = match job.prerequisite.is_none() && !job.seconded {
            true => second::Account::of(admission, &record)?,
            false => None,
        };
        Ok(Taken {
            report: bridge::Report { verdict, evidence },
            size: Some(data.len() as u64),
            account,
        })
    }
}

impl Config {
    pub(in crate::repository::integrate::jobs) fn exchange(
        &self,
        admission: &impl Reservations,
        header: &[u8],
        size: usize,
        mut input: impl Read,
        mut output: impl Write + Send,
        ended: &mut dyn FnMut() -> bool,
    ) -> Result<bridge::Report, Failure> {
        let job = request(header)?;
        let prior = receive(admission, &mut input)?;
        if job.prior.is_some() == prior.is_empty() {
            return Err(invalid().into());
        }
        let result = progress::stream(admission, &mut output, |progress| {
            execute(
                admission,
                self,
                &job,
                input.take(size as u64),
                Some(size as u64),
                Some(&prior),
                &mut Relay {
                    progress,
                    ended,
                    contradicted: 0,
                },
            )
        })?;
        let data = reports::load(admission, &self.reports, &result.evidence, record::LIMIT)?;
        send(&mut output, &data)?;
        output.flush()?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_record_bundle_and_frame() {
        let sha = "a".repeat(64);
        let tip = "b".repeat(40);
        let base = "c".repeat(40);
        let inputs=format!("{sha} refs/heads/work/test 1:{tip} {base} {tip} {base} {tip} {tip} split {sha} {sha} 1");
        let output = Id::Sha256(Sha256::digest(b""));
        let prior =
            format!("td-forge ready 1\n{sha} full {inputs} 0 -\npass {sha} {sha} {output} 0 1\n")
                .into_bytes();
        let line = format!(
            "{sha} record {inputs} 1 {}\n",
            Id::Sha256(Sha256::digest(&prior))
        );
        let transfer = Transfer {
            prior,
            first: Vec::new(),
            bundle: [0xaa; 32],
            log: None,
        };
        let reply = format!("td-forge ready 1\n{line}pass {sha} {sha} {output} 0 1\n");
        let other = "d".repeat(64);
        let verify = |reply: &str| {
            transfer
                .verify(
                    &td_alloc::Alloc::UNLIMITED,
                    line.as_bytes(),
                    reply.as_bytes(),
                )
                .is_ok()
        };
        assert!(verify(&reply));
        // Main's builder can change between the full and the result check.
        assert!(verify(
            &reply.replace(&format!("pass {sha}"), &format!("pass {other}"))
        ));
        assert!(!verify(&reply.replace(
            &format!("pass {sha} {sha}"),
            &format!("pass {sha} {other}")
        )));
        let alloc = td_alloc::Alloc::UNLIMITED;
        assert!(receive(&alloc, u32::MAX.to_be_bytes().as_slice()).is_err());
        assert!(receive(&alloc, 1u32.to_be_bytes().as_slice()).is_err());
    }
}
