//! Snapshot of the latest preparation for each active submission.
use super::*;

pub(super) struct Prepared {
    pub(super) prepared_ms: u64,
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
    pub(super) blocked: Option<&'static str>,
    pub(super) prepared: Option<Prepared>,
    /// What agents' reviews say of it, where the view asks.
    pub(super) gate: opinion::Gate,
    /// And how the one asked for stands.
    pub(super) review: opinion::wanted::Progress,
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
            blocked: None,
            gate: opinion::Gate::default(),
            review: opinion::wanted::Progress::None,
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
                    number(&r, 6)?,
                ));
                Ok(())
            },
        )?;
        let (ticket, through, result, context, source, tree, prepared_ms) =
            selected.ok_or_else(invalid)?;
        let (checks, state) = read_status(db, &ticket)?;
        self.prepared = Some(Prepared {
            prepared_ms,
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

    pub(super) fn selection(&self) -> Option<Id> {
        if self.disposition != "pending" || is_draft(&self.name) {
            return None;
        }
        match &self.prepared {
            None => Some(self.tip),
            Some(p) if p.state == "landed" => Some(self.tip),
            Some(p) if p.state == "stale" => Some(p.through),
            Some(_) => None,
        }
    }

    fn block(&mut self, db: &mut Db<'_>, main: Id, version: u64) -> Result<(), Failure> {
        let Some(through) = self.selection() else {
            return Ok(());
        };
        let epoch = db.ready.store_epoch;
        let mut a = [0; 64];
        let mut b = [0; 64];
        db.query(
            "preparation_block",
            &[
                Arg::Value(Uint(self.revision)),
                Arg::Value(Uint(self.sequence)),
                Arg::Value(Uint(self.decision)),
                Arg::Value(Uint(version)),
                Arg::Value(Bytes(&epoch)),
                Arg::Value(Text(schedule::hex(&mut a, main)?)),
                Arg::Value(Text(schedule::hex(&mut b, through)?)),
            ],
            |r| {
                self.blocked = Some(match text(&r, 0)? {
                    "conflict" => "conflict",
                    "headers" => "headers",
                    "nonlinear" => "nonlinear",
                    "empty" => "empty",
                    _ => return Err(invalid().into()),
                });
                Ok(())
            },
        )
    }

    pub(super) fn state(&self) -> &'static str {
        match &self.prepared {
            Some(p) => p.state,
            None if is_draft(&self.name) => "draft",
            None => "unprepared",
        }
    }

    fn show(self, out: &mut impl Write) -> io::Result<()> {
        write!(
            out,
            "{} {}:{} {} {} {} ",
            self.name, self.revision, self.tip, self.decision, self.disposition, self.sequence
        )?;
        let state = self.state();
        let Some(Prepared {
            ticket,
            through,
            result,
            context,
            ..
        }) = self.prepared
        else {
            return writeln!(out, "{state} - - - -");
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

pub(super) enum View<'a> {
    Plain,
    Blockers,
    Ticket(&'a [u8; 32]),
}
pub(super) fn select(
    admission: &impl Reservations,
    path: &Path,
    view: View<'_>,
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
            let (query, args): (&str, &[Arg<'_>]) = if let View::Ticket(id) = view {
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
                // A draft has no PR, whatever prepared it before this rule.
                if !is_draft(&item.name) {
                    item.resolve(db, format)?;
                }
                if matches!(view, View::Blockers) {
                    item.block(db, main, policy.version)?;
                }
            }
            if matches!(view, View::Blockers) {
                opinion::gates(db, &mut items)?;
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

/// The queue's items whose branch `wanted` names, with their checks.
pub(super) fn read(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    format: Format,
    items: &mut Vec<Item>,
    wanted: impl Fn(&str) -> bool,
) -> Result<(), Failure> {
    let mut seen = 0;
    db.query("queue", &[], |r| {
        if seen == refs::MAX_BRANCHES {
            return Err(refs::Error::Limit.into());
        }
        seen += 1;
        if wanted(text(&r, 0)?) {
            td_alloc::push_in(admission, items, Item::read(admission, format, r)?)
                .map_err(|_| refs::Error::Allocation)?;
        }
        Ok(())
    })?;
    for item in items.iter_mut().filter(|item| !is_draft(&item.name)) {
        item.resolve(db, format)?;
    }
    Ok(())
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
    } = select(admission, path, View::Plain)?;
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
