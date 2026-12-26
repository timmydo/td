//! The owner's exception: point protected main at a branch's exact tip.
use super::*;
use td_git::pack::{self, Kind};

/// `set-main REPO BRANCH EXPECTED-OLD-MAIN REASON...`
pub(super) fn run(
    admission: &(impl Reservations + Sync),
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let (Some(name), Some(expected)) = (args.next(), args.next()) else {
        return Err(Failure::Usage);
    };
    let name = arg(&name)?;
    let expected = arg(&expected)?;
    if !refs::valid_branch(name) || name == MAIN {
        return Err(Failure::BadBranch);
    }
    if Id::from_hex(Format::Sha1, expected).is_none()
        && Id::from_hex(Format::Sha256, expected).is_none()
    {
        return Err(Failure::Usage);
    }
    let mut buf = [0; overrides::REASON];
    let reason = overrides::joined(args, &mut buf)?;
    set(
        admission,
        path,
        name,
        expected,
        overrides::CLI_ACTOR,
        reason,
    )?;
    // Whoever types it means it for themselves.
    writeln!(out, "Agents can read this reason in the landing log")?;
    Ok(out.flush()?)
}

fn set(
    admission: &(impl Reservations + Sync),
    path: &Path,
    name: &str,
    expected: &str,
    actor: &str,
    reason: &str,
) -> Result<(), Failure> {
    let (ready, objects, format, old, head) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            if !protected(db)? {
                return Err(refs::Error::Stale.into());
            }
            let old = Id::from_hex(format, expected).ok_or(Failure::Usage)?;
            let main = branch(admission, db, format, MAIN)?.ok_or(Failure::MissingBranch)?;
            if main.id != old {
                return Err(Failure::MainMoved);
            }
            let head = branch(admission, db, format, name)?.ok_or(Failure::MissingBranch)?;
            if head.id == old {
                return Err(Failure::NoChange);
            }
            Ok((db.ready, objects, format, old, head))
        })
    })?;
    let mut buf = [0; 64];
    let spelling = format_into(&mut buf, format_args!("{}", head.id)).map_err(|_| invalid())?;
    let tip = td_git::Tip::from_ref(format, spelling, name).ok_or_else(invalid)?;
    // The verified closure holds exactly the commits the tip reaches.
    let forward = objects.inspect(admission, &head, tip, |reader| match reader.object(old) {
        Ok((Kind::Commit, _)) => Ok(true),
        Ok(_) => Err(invalid().into()),
        Err(pack::Error::Missing) => Ok(false),
        Err(e) => Err(e.into()),
    })?;
    let index = objects.adopted_index(admission, &head, tip)?;
    let mut id = [0u8; 32];
    td_primitives::random::fill(&mut id).map_err(|_| io::Error::other("main set ID"))?;
    connect(|db| {
        if db.ready.store_id != ready.store_id || db.ready.store_epoch != ready.store_epoch {
            return Err(refs::Error::Stale.into());
        }
        let advance = db.statement("advance")?;
        let statement = db.statement("set_main")?;
        let at_ms = checks::timestamp_ms();
        for _ in 0..32 {
            let (_, previous) = current(db)?;
            let g = previous.checked_add(1).ok_or_else(invalid)?;
            // Main takes its own series from this generation, as a fork does.
            let series = if head.series != 0 { g } else { 0 };
            let committed = db.txn(&[
                CallIn {
                    statement: advance,
                    args: &[Arg::Value(Uint(previous))],
                },
                CallIn {
                    statement,
                    args: &[
                        Arg::Value(Uint(g)),
                        Arg::Value(Text(name)),
                        Arg::Value(Text(expected)),
                        Arg::Value(Text(spelling)),
                        Arg::Value(Uint(series)),
                        Arg::Value(Value::Bool(forward)),
                        Arg::Value(Bytes(&id)),
                        Arg::Value(Text(actor)),
                        Arg::Value(Text(reason)),
                        Arg::Value(Uint(at_ms)),
                    ],
                },
            ])?;
            if committed {
                return Ok(());
            }
        }
        Err(io::Error::from(io::ErrorKind::WouldBlock).into())
    })?;
    if let Some(bytes) = index {
        objects.cache_branch(MAIN, &bytes);
    }
    Ok(())
}

/// One recorded move of main by the owner.
pub(super) struct MainSet<'a> {
    pub(super) generation: u64,
    pub(super) branch: &'a str,
    pub(super) old: &'a str,
    pub(super) new: &'a str,
    pub(super) forward: bool,
    pub(super) actor: &'a str,
    pub(super) reason: &'a str,
    pub(super) at_ms: u64,
}

impl<'a> MainSet<'a> {
    /// Read the columns generation, branch, old, new, forward, actor,
    /// reason and time from `at` on.
    pub(super) fn parse(row: &Row<'a>, at: usize) -> Result<Self, Failure> {
        let Some(Value::Bool(forward)) = row.get(at + 4) else {
            return Err(invalid().into());
        };
        Ok(Self {
            generation: number(row, at)?,
            branch: text(row, at + 1)?,
            old: text(row, at + 2)?,
            new: text(row, at + 3)?,
            forward,
            actor: text(row, at + 5)?,
            reason: text(row, at + 6)?,
            at_ms: number(row, at + 7)?,
        })
    }

    pub(super) fn kind(&self) -> &'static str {
        if self.forward {
            "forward"
        } else {
            "rewrite"
        }
    }
}

/// `review-audit REPO ID` for a move of main: whether `id` names one.
pub(super) fn audit(path: &Path, id: &[u8; 32], mut out: impl Write) -> Result<bool, Failure> {
    let found = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let mut found = false;
            db.query("main_set", &[Arg::Value(Bytes(id))], |r| {
                let set = MainSet::parse(&r, 0)?;
                writeln!(
                    out,
                    "{} set-main {} {} {} {} {} {} {}",
                    set.generation,
                    set.actor,
                    set.at_ms,
                    set.kind(),
                    set.old,
                    set.new,
                    set.branch,
                    set.reason
                )?;
                found = true;
                Ok(())
            })?;
            Ok(found)
        })
    })?;
    out.flush()?;
    Ok(found)
}
