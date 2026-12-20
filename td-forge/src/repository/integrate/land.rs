//! Promote or rebuild the approved snapshot under fresh leases.
use super::*;
use td_git::pack;

#[derive(Clone, Copy)]
pub(super) enum Intent<'a> {
    Approved(Option<&'a str>),
    ApproveAndLand {
        actor: &'a str,
        full: Pass,
        record: Pass,
    },
    /// Override the checks, approve and land in one transaction.
    OverrideAndLand {
        actor: &'a str,
        reason: &'a str,
    },
}

struct Advance<'a> {
    ticket: &'a [u8; 32],
    result: &'a str,
    pass: Pass,
    root: [u8; 32],
    prior: u64,
}

enum Update<'a> {
    Installed(&'a Pack),
    Inherit(u64),
}

impl Advance<'_> {
    fn commit(
        &self,
        db: &mut Db<'_>,
        update: Update<'_>,
        intent: Intent<'_>,
    ) -> Result<(), Failure> {
        let store = db.ready.store_epoch;
        let [ticket, epoch, result, attempt, evidence] =
            self.pass.guard(self.ticket, &store, self.result);
        let advance = db.statement("advance")?;
        let land = db.statement("land")?;
        let at_ms = checks::timestamp_ms();
        for _ in 0..32 {
            let (_, previous) = current(db)?;
            let g = previous.checked_add(1).ok_or_else(invalid)?;
            let (digest, size, series, inherit, segment) = match update {
                Update::Inherit(source) => (&self.root, 0, g, source, None),
                Update::Installed(pack) => {
                    let series = if let Some(ext) = pack.extension {
                        if self.root != ext.root
                            || self.prior != ext.series
                            || pack.segment.is_some()
                        {
                            return Err(invalid().into());
                        }
                        if self.prior == 0 {
                            g
                        } else {
                            self.prior
                        }
                    } else {
                        0
                    };
                    (&pack.digest, pack.size, series, 0, pack.segment.as_ref())
                }
            };
            let [segment, segment_size] = segment_args(segment)?;
            let args = [
                ticket,
                epoch,
                result,
                attempt,
                evidence,
                Arg::Value(Uint(g)),
                Arg::Value(Bytes(digest)),
                Arg::Value(Uint(size)),
                Arg::Value(Bytes(&self.root)),
                Arg::Value(Uint(self.prior)),
                Arg::Value(Uint(series)),
                Arg::Value(Uint(inherit)),
                segment,
                segment_size,
            ];
            let first = CallIn {
                statement: advance,
                args: &[Arg::Value(Uint(previous))],
            };
            let change = CallIn {
                statement: land,
                args: &args,
            };
            let committed = match intent {
                Intent::Approved(actor) => {
                    review::commit(db, self.ticket, actor, "land", Some(first), change)?
                }
                Intent::ApproveAndLand { actor, record, .. } => {
                    let approve = CallIn {
                        statement: db.statement("approve")?,
                        args: &approval_args([ticket, epoch, result, attempt, evidence], &record),
                    };
                    review::commit_both(db, self.ticket, actor, first, None, approve, change)?
                }
                Intent::OverrideAndLand { actor, reason } => {
                    let waiver = CallIn {
                        statement: db.statement("override_checks")?,
                        args: &overrides::call_args(
                            self.ticket,
                            &store,
                            self.result,
                            actor,
                            reason,
                            at_ms,
                        ),
                    };
                    let approve = CallIn {
                        statement: db.statement("approve")?,
                        args: &approval_args(
                            [ticket, epoch, result, attempt, evidence],
                            &Pass::NONE,
                        ),
                    };
                    review::commit_both(
                        db,
                        self.ticket,
                        actor,
                        first,
                        Some(waiver),
                        approve,
                        change,
                    )?
                }
            };
            if committed {
                return Ok(());
            }
        }
        Err(io::Error::from(io::ErrorKind::WouldBlock).into())
    }
}

pub(super) fn run(
    admission: &(impl Reservations + Sync),
    path: &Path,
    token: &[u8; 32],
    result: &str,
    intent: Intent<'_>,
) -> Result<(), Failure> {
    let (ticket, selected, pass) =
        Ticket::load(admission, path, token, |db, _, revision, context, split| {
            let checks = Checks::read(db, revision, &context, token, split)?;
            match intent {
                Intent::Approved(_) => checks.accepted(),
                Intent::ApproveAndLand { full, record, .. } => (checks.approval.is_none()
                    && checks.admits(full, checks.record.as_ref().and(Some(record))))
                .then_some(full),
                Intent::OverrideAndLand { .. } => {
                    (checks.approval.is_none() && !checks.overridden).then_some(Pass::NONE)
                }
            }
            .ok_or_else(|| refs::Error::Stale.into())
        })?;
    let pair = ticket.pair(selected)?;
    let format = pair.tip.format();
    let id = ticket.result;
    if Some(id) != Id::from_hex(format, result) {
        return Err(Failure::CandidateMismatch);
    }
    let change = Advance {
        ticket: token,
        result,
        pass,
        root: pair.target.digest,
        prior: pair.target.series,
    };
    let commit = |update| {
        connect(|db| {
            if db.ready.store_id != ticket.ready.store_id
                || db.ready.store_epoch != ticket.ready.store_epoch
            {
                return Err(refs::Error::Stale.into());
            }
            change.commit(db, update, intent)
        })
    };
    let start = pair.target.parts.len();
    if id == ticket.through
        && id == pair.submission.id
        && pair.submission.digest == pair.target.digest
        && pair.submission.parts.starts_with(&pair.target.parts)
        && pair.submission.bases.get(start) == Some(&pair.target.id)
    {
        let bytes = timed("promote", || {
            pair.objects
                .promote(admission, &pair.submission, pair.tip, start)
        })?;
        commit(Update::Inherit(pair.submission.series))?;
        if let Some(bytes) = bytes {
            pair.objects.cache_branch(MAIN, &bytes);
        }
        return Ok(());
    }
    let tip = td_git::Tip::from_ref(format, result, MAIN).ok_or_else(invalid)?;
    let who = td_git::object::Committer::parse(&ticket.who).ok_or_else(invalid)?;
    let mut data = Vec::new();
    pair.inspect(admission, |topic, onto| {
        Ok(topic.landing_bundle(onto, ticket.through, who, id, &mut data)?)
    })?;
    let mut buf = [0; 256];
    let header = pack::candidate_header(&mut buf, format, pair.target.id, id)?;
    let incoming = data.strip_prefix(header.as_bytes()).ok_or_else(invalid)?;
    let installed =
        pair.objects
            .receive_pack(admission, Some(&pair.target), MAIN, tip, incoming)?;
    drop(data);
    commit(Update::Installed(&installed.branch.1))?;
    if let Some(bytes) = installed.index {
        pair.objects.cache_branch(MAIN, &bytes);
    }
    Ok(())
}

pub(super) fn history(path: &Path, mut after: u64, mut out: impl Write) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            current(db)?;
            loop {
                let mut count = 0;
                db.query("landed_after", &[Arg::Value(Uint(after))], |r| {
                    after = number(&r, 0)?;
                    write!(
                        out,
                        "{after} {} {} {}:{} {} {} {} {} {} {} ",
                        Id::Sha256(bytes(&r, 1)?),
                        text(&r, 2)?,
                        number(&r, 3)?,
                        text(&r, 4)?,
                        text(&r, 5)?,
                        text(&r, 6)?,
                        text(&r, 7)?,
                        text(&r, 8)?,
                        text(&r, 9)?,
                        Id::Sha256(bytes(&r, 10)?),
                    )?;
                    // An approval under an override binds no check result.
                    match number(&r, 11)? {
                        0 => write!(out, "0 - override")?,
                        attempt => write!(out, "{attempt} {}", Id::Sha256(bytes(&r, 12)?))?,
                    }
                    let attempt = number(&r, 13)?;
                    if attempt > 0 {
                        write!(out, " {attempt} {}", Id::Sha256(bytes(&r, 14)?))?;
                    }
                    writeln!(out)?;
                    count += 1;
                    Ok(())
                })?;
                if count < 32 {
                    return Ok(());
                }
            }
        })
    })?;
    Ok(out.flush()?)
}

pub(super) fn bundle(
    admission: &(impl Reservations + Sync),
    path: &Path,
    ticket: &[u8; 32],
    expected: &str,
    mut out: impl Write,
) -> Result<(), Failure> {
    let (tip, bytes) = materialize(admission, path, ticket, expected)?;
    tip.verify_with(admission, &bytes, crate::hash, &crate::workers::Threads)?;
    let mut buf = [0; 128];
    out.write_all(header(tip, &mut buf)?)?;
    out.write_all(&bytes)?;
    Ok(out.flush()?)
}

pub(super) fn header<'a>(tip: td_git::Tip<'_>, buf: &'a mut [u8]) -> Result<&'a [u8], Failure> {
    Ok(format_into(
        buf,
        format_args!(
            "# v3 git bundle\n@object-format={}\n{} {MAIN}\n\n",
            tip.format().name(),
            tip.id()
        ),
    )
    .map_err(|_| invalid())?
    .as_bytes())
}

pub(super) fn materialize<'a>(
    admission: &(impl Reservations + Sync),
    path: &Path,
    ticket: &[u8; 32],
    expected: &'a str,
) -> Result<(td_git::Tip<'a>, Vec<u8>), Failure> {
    let (objects, format, head) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let mut at = None;
            db.query("landed", &[Arg::Value(Bytes(ticket))], |r| {
                at = Some(Historical::Landing(number(&r, 0)?));
                Ok(())
            })?;
            let at = at.ok_or(Failure::MissingLanding)?;
            let head = read_head(admission, db, format, MAIN, Some(at))?.ok_or_else(invalid)?;
            Ok((objects, format, head))
        })
    })?;
    if Some(head.id) != Id::from_hex(format, expected) {
        return Err(Failure::CandidateMismatch);
    }
    let tip = td_git::Tip::from_ref(format, expected, MAIN).ok_or_else(invalid)?;
    let bytes = objects.load_snapshot(admission, &head, pack::MAX_PACK)?;
    Ok((tip, bytes))
}
