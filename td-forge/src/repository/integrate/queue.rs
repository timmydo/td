//! Snapshot of the latest preparation for each active submission.
use super::*;

pub(super) struct Prepared {
    pub(super) checks: Checks,
    pub(super) source: Id,
    pub(super) tree: Id,
    pub(super) ticket: [u8; 32],
    pub(super) state: &'static str,
    pub(super) through: Id,
    pub(super) result: Id,
    pub(super) context: [u8; 32],
}

pub(super) struct Item {
    pub(super) prepared: Option<Prepared>,
    pub(super) name: String,
    pub(super) revision: u64,
    pub(super) tip: Id,
    pub(super) decision: u64,
    pub(super) disposition: &'static str,
    pub(super) sequence: u64,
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
                    Id::from_hex(format, text(&r, 4)?).ok_or_else(invalid)?,
                    Id::from_hex(format, text(&r, 5)?).ok_or_else(invalid)?,
                ));
                Ok(())
            },
        )?;
        let (ticket, through, result, context, source, tree) = selected.ok_or_else(invalid)?;
        let (checks, state) = read_status(db, &ticket)?;
        self.prepared = Some(Prepared {
            checks,
            source,
            tree,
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
            ..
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

pub(super) struct Queue {
    pub(super) ready: td_db_client::wire::Ready,
    pub(super) main: Id,
    pub(super) policy: Policy,
    pub(super) items: Vec<Item>,
}

pub(super) fn read(admission: &impl Reservations, path: &Path) -> Result<Queue, Failure> {
    select(admission, path, None)
}
pub(super) fn select(
    admission: &impl Reservations,
    path: &Path,
    ticket: Option<&[u8; 32]>,
) -> Result<Queue, Failure> {
    connect(|db| {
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
            let key;
            let (query, args): (&str, &[Arg<'_>]) = if let Some(id) = ticket {
                key = [Arg::Value(Bytes(id))];
                ("queued_ticket", &key)
            } else {
                ("queue", &[])
            };
            db.query(query, args, |r| {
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
            Ok(Queue {
                ready: db.ready,
                main,
                policy,
                items,
            })
        })
    })
}
pub(super) fn list(
    admission: &impl Reservations,
    path: &Path,
    mut out: impl Write,
) -> Result<(), Failure> {
    let Queue {
        main,
        policy,
        items,
        ..
    } = read(admission, path)?;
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
