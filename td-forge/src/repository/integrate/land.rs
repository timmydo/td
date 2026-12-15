//! Rebuild the exact private candidate, then commit under fresh leases.
use super::*;
use td_git::pack;

struct Advance<'a> {
    ticket: &'a [u8; 32],
    result: &'a str,
    pass: Pass,
    root: [u8; 32],
    prior: u64,
}

impl Advance<'_> {
    fn commit(&self, db: &mut Db<'_>, pack: &Pack) -> Result<(), Failure> {
        let epoch = db.ready.store_epoch;
        let [ticket, epoch, result, attempt, evidence] =
            self.pass.guard(self.ticket, &epoch, self.result);
        let advance = db.statement("advance")?;
        let land = db.statement("land")?;
        for _ in 0..32 {
            let (_, previous) = current(db)?;
            let g = previous.checked_add(1).ok_or_else(invalid)?;
            let series = if let Some(ext) = pack.extension {
                if self.root != ext.root || self.prior != ext.series {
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
            let args = [
                ticket,
                epoch,
                result,
                attempt,
                evidence,
                Arg::Value(Uint(g)),
                Arg::Value(Bytes(&pack.digest)),
                Arg::Value(Uint(pack.size)),
                Arg::Value(Bytes(&self.root)),
                Arg::Value(Uint(self.prior)),
                Arg::Value(Uint(series)),
            ];
            if db.txn(&[
                CallIn {
                    statement: advance,
                    args: &[Arg::Value(Uint(previous))],
                },
                CallIn {
                    statement: land,
                    args: &args,
                },
            ])? {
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
) -> Result<(), Failure> {
    if Id::from_hex(Format::Sha1, result).is_none()
        && Id::from_hex(Format::Sha256, result).is_none()
    {
        return Err(Failure::Usage);
    }
    let (ticket, selected, pass) =
        Ticket::load(admission, path, token, |db, revision, context| {
            let pass = approved(db, token)?.ok_or(refs::Error::Stale)?;
            let mut matched = false;
            db.query(
                "latest",
                &[Arg::Value(Uint(revision)), Arg::Value(Bytes(&context))],
                |r| {
                    matched = number(&r, 0)? == pass.attempt
                        && text(&r, 1)? == "pass"
                        && bytes::<32>(&r, 2)? == pass.evidence;
                    Ok(())
                },
            )?;
            matched
                .then_some(pass)
                .ok_or_else(|| refs::Error::Stale.into())
        })?;
    let pair = ticket.pair(selected)?;
    let format = pair.tip.format();
    let id = ticket.result;
    if id != ticket.through {
        return Err(io::Error::other("landing requires a fast-forward").into());
    }
    if Some(id) != Id::from_hex(format, result) {
        return Err(Failure::CandidateMismatch);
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
    let change = Advance {
        ticket: token,
        result,
        pass,
        root: pair.target.digest,
        prior: pair.target.series,
    };
    let installed = pair
        .objects
        .receive_pack(admission, Some(pair.target), tip, incoming)?;
    drop(data);
    connect(|db| {
        if db.ready.store_id != ticket.ready.store_id
            || db.ready.store_epoch != ticket.ready.store_epoch
        {
            return Err(refs::Error::Stale.into());
        }
        change.commit(db, &installed.branch.1)
    })?;
    if let Some(bytes) = installed.index {
        pair.objects.cache_branch(MAIN, &bytes);
    }
    Ok(())
}
