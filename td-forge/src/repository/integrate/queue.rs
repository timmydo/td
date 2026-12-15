//! Snapshot of the latest preparation for each active submission.
use super::*;

struct Prepared {
    ticket: [u8; 32],
    state: &'static str,
    through: Id,
    result: Id,
    context: [u8; 32],
}

struct Item {
    prepared: Option<Prepared>,
    name: String,
    revision: u64,
    tip: Id,
    decision: u64,
    disposition: &'static str,
    sequence: u64,
}

impl Item {
    fn read(admission: &impl Reservations, format: Format, r: Row<'_>) -> Result<Self, Failure> {
        Ok(Self {
            prepared: None,
            name: td_alloc::string_in(admission, text(&r, 0)?)
                .map_err(|_| refs::Error::Allocation)?,
            revision: number(&r, 1)?,
            tip: Id::from_hex(format, text(&r, 2)?).ok_or_else(invalid)?,
            decision: number(&r, 3)?,
            disposition: match text(&r, 4)? {
                "pending" => "pending",
                "changes" => "changes",
                "deferred" => "deferred",
                "rejected" => "rejected",
                _ => return Err(invalid().into()),
            },
            sequence: number(&r, 5)?,
        })
    }

    fn resolve(&mut self, db: &mut Db<'_>, format: Format) -> Result<(), Failure> {
        if self.sequence == 0 {
            return Ok(());
        }
        let mut selected = None;
        db.query(
            "queued",
            &[
                Arg::Value(Uint(self.revision)),
                Arg::Value(Uint(self.sequence)),
            ],
            |r| {
                selected = Some((
                    bytes::<32>(&r, 0)?,
                    Id::from_hex(format, text(&r, 1)?).ok_or_else(invalid)?,
                    Id::from_hex(format, text(&r, 2)?).ok_or_else(invalid)?,
                    bytes::<32>(&r, 3)?,
                ));
                Ok(())
            },
        )?;
        let (ticket, through, result, context) = selected.ok_or_else(invalid)?;
        let (_, state) = read_status(db, &ticket)?;
        self.prepared = Some(Prepared {
            ticket,
            state,
            through,
            result,
            context,
        });
        Ok(())
    }

    fn show(self, out: &mut impl Write) -> io::Result<()> {
        write!(
            out,
            "{} {}:{} {} {} {} ",
            self.name, self.revision, self.tip, self.decision, self.disposition, self.sequence
        )?;
        let Some(Prepared {
            ticket,
            state,
            through,
            result,
            context,
        }) = self.prepared
        else {
            return writeln!(out, "unprepared - - - -");
        };
        writeln!(
            out,
            "{state} {} {through} {result} {}",
            Id::Sha256(ticket),
            Id::Sha256(context)
        )
    }
}

pub(super) fn list(
    admission: &impl Reservations,
    path: &Path,
    mut out: impl Write,
) -> Result<(), Failure> {
    let (main, policy, items) = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let policy = policy(db)?.ok_or(refs::Error::Stale)?;
            let mut main = None;
            db.query("branch", &[Arg::Value(Text(MAIN))], |r| {
                main = Some(Id::from_hex(format, text(&r, 0)?).ok_or_else(invalid)?);
                Ok(())
            })?;
            let main = main.ok_or(Failure::MissingBranch)?;
            let mut items = Vec::new();
            db.query("queue", &[], |r| {
                if items.len() == refs::MAX_BRANCHES {
                    return Err(refs::Error::Limit.into());
                }
                td_alloc::push_in(admission, &mut items, Item::read(admission, format, r)?)
                    .map_err(|_| refs::Error::Allocation)?;
                Ok(())
            })?;
            for item in &mut items {
                item.resolve(db, format)?;
            }
            Ok((main, policy, items))
        })
    })?;
    writeln!(
        out,
        "{main} {} {} {}",
        policy.version,
        policy.scope.name(),
        Id::Sha256(policy.suite)
    )?;
    for item in items {
        item.show(&mut out)?;
    }
    Ok(out.flush()?)
}
