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
    /// The unlanded candidate it goes on, while it is `stacked`.
    pub(super) below: Option<[u8; 32]>,
}

/// What a candidate goes on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Base {
    Main(Id),
    /// This candidate's result.
    Below([u8; 32], Id),
    /// The PR below has no candidate to go on yet.
    Waits,
}

impl Base {
    pub(super) fn against(self) -> Option<Id> {
        match self {
            Self::Main(id) | Self::Below(_, id) => Some(id),
            Self::Waits => None,
        }
    }

    pub(super) fn below(self) -> Option<[u8; 32]> {
        match self {
            Self::Below(ticket, _) => Some(ticket),
            _ => None,
        }
    }
}

pub(super) struct Item {
    pub(super) blocked: Option<&'static str>,
    pub(super) prepared: Option<Prepared>,
    /// What agents' reviews say of it, but in a plain view.
    pub(super) gate: opinion::Gate,
    /// And how the one asked for stands.
    pub(super) review: opinion::wanted::Progress,
    pub(super) name: String,
    pub(super) revision: u64,
    pub(super) tip: Id,
    pub(super) decision: u64,
    pub(super) disposition: &'static str,
    pub(super) sequence: u64,
    /// What the push sits on, once the forge has looked at it.
    pub(super) stack: Option<stack::Stack>,
    /// The commits selected are in what it goes on already.
    spent: bool,
    /// What a candidate of it goes on now.
    pub(super) base: Base,
    /// The open PR that holds that up, or ''. One that sits on a PR with
    /// nothing to land comes after what that one sits on.
    on: stack::Name,
    /// How many unlanded PRs that makes, itself included.
    depth: usize,
    /// How many open PRs it sits on, whether or not they are prepared.
    height: usize,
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
            stack: None,
            spent: false,
            base: Base::Waits,
            on: stack::Name::new(),
            depth: 1,
            height: 0,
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
                    match r.get(7) {
                        Some(Value::Null) => None,
                        _ => Some(bytes::<32>(&r, 7)?),
                    },
                ));
                Ok(())
            },
        )?;
        let (ticket, through, result, context, source, tree, prepared_ms, below) =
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
            // The row names the one below also once that has landed.
            below: below.filter(|_| state == "stacked"),
        });
        Ok(())
    }

    /// The commit to prepare, if the item needs a candidate.
    pub(super) fn selection(&self) -> Option<Id> {
        if self.disposition != "pending" || is_draft(&self.name) || self.base == Base::Waits {
            return None;
        }
        let Some(p) = &self.prepared else {
            return Some(self.tip);
        };
        let through = if self.spent { self.tip } else { p.through };
        match (p.state, self.base) {
            ("landed", _) => Some(self.tip),
            ("stale", _) => Some(through),
            // The owner decided on this very candidate.
            ("approved" | "overridden", _) => None,
            ("stacked", Base::Below(ticket, _)) if p.below == Some(ticket) => None,
            ("stacked", _) | (_, Base::Below(..)) => Some(through),
            _ => None,
        }
    }

    /// The next preparation pass makes a candidate of it.
    pub(super) fn prepares(&self) -> bool {
        self.blocked.is_none() && self.selection().is_some() && self.base.against().is_some()
    }

    /// What a PR on top of this one goes on, how deep, and whose that is.
    fn bears(&self) -> Result<(Base, usize, stack::Name), Failure> {
        // All of it is on its own base already.
        let whole = self.selection() == Some(self.tip);
        if self.disposition == "pending" && self.blocked == Some("empty") && whole {
            return Ok((self.base, self.depth, self.on));
        }
        let name = stack::named(&self.name)?;
        if self.disposition != "pending" || self.base == Base::Waits {
            return Ok((Base::Waits, 1, name));
        }
        Ok(match &self.prepared {
            Some(p)
                if self.selection().is_none()
                    && p.through == self.tip
                    && self.depth < stack::MOST =>
            {
                (Base::Below(p.ticket, p.result), self.depth + 1, name)
            }
            _ => (Base::Waits, 1, name),
        })
    }

    /// Look up what blocks its preparation. One of selected commits that are
    /// in what it goes on already gives way to the rest of the push.
    fn block(&mut self, db: &mut Db<'_>, version: u64) -> Result<(), Failure> {
        let (Some(through), Some(against)) = (self.selection(), self.base.against()) else {
            return Ok(());
        };
        self.blocked = self.blocks(db, version, against, self.tip)?;
        if through != self.tip {
            let part = match self.blocked {
                None => self.blocks(db, version, against, through)?,
                whole => whole,
            };
            self.spent = self.blocked.is_some() || part == Some("empty");
            if !self.spent {
                self.blocked = part;
            }
        }
        Ok(())
    }

    fn blocks(
        &self,
        db: &mut Db<'_>,
        version: u64,
        against: Id,
        through: Id,
    ) -> Result<Option<&'static str>, Failure> {
        let epoch = db.ready.store_epoch;
        let mut a = [0; 64];
        let mut b = [0; 64];
        let mut blocked = None;
        db.query(
            "preparation_block",
            &[
                Arg::Value(Uint(self.revision)),
                Arg::Value(Uint(self.sequence)),
                Arg::Value(Uint(self.decision)),
                Arg::Value(Uint(version)),
                Arg::Value(Bytes(&epoch)),
                Arg::Value(Text(schedule::hex(&mut a, against)?)),
                Arg::Value(Text(schedule::hex(&mut b, through)?)),
            ],
            |r| {
                blocked = Some(match text(&r, 0)? {
                    "conflict" => "conflict",
                    "headers" => "headers",
                    "nonlinear" => "nonlinear",
                    "empty" => "empty",
                    _ => return Err(invalid().into()),
                });
                Ok(())
            },
        )?;
        Ok(blocked)
    }

    /// The open PR it lands after.
    pub(super) fn below(&self) -> Option<&str> {
        Some(self.on.as_str()).filter(|s| !s.is_empty())
    }

    /// Orders each PR after those it goes on, also while those wait to be
    /// prepared again.
    pub(super) fn line(&self) -> (usize, u64) {
        (self.height, self.revision)
    }

    /// Nothing can be prepared before the PR below is.
    pub(super) fn waits(&self) -> bool {
        self.base == Base::Waits && self.below().is_some()
    }

    /// Whether the push came to sit on an open PR after its candidate was
    /// prepared, as `stack::overtaken` asks the store.
    pub(super) fn overtaken(&self, items: &[Self]) -> bool {
        let (Some(stack), Some(p)) = (&self.stack, &self.prepared) else {
            return false;
        };
        let open = |name| items.iter().any(|i| i.name == name);
        stack.floor != Some(p.source) && stack.below().is_some_and(open)
    }

    /// Its candidate can be decided and holds its own commits only, so main
    /// has all below them.
    fn owns(&self) -> bool {
        let floor = self.stack.as_ref().and_then(|s| s.floor);
        let on_main = |p: &&Prepared| !matches!(p.state, "stale" | "stacked");
        self.prepared.as_ref().filter(on_main).map(|p| p.source) == floor && floor.is_some()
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

/// Say what each item's candidate goes on, from the bottom of its stack,
/// and what blocks the preparation of one.
fn settle(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    items: &mut [Item],
    main: Id,
    version: u64,
) -> Result<(), Failure> {
    stack::all(db, |revision, stack| {
        if let Some(item) = items.iter_mut().find(|i| i.revision == revision) {
            item.stack = Some(stack);
        }
        Ok(())
    })?;
    let short = |_| refs::Error::Allocation;
    let mut lower = Vec::new();
    for item in items.iter() {
        let below = item.stack.as_ref().and_then(|s| s.below());
        let at = below.and_then(|name| items.iter().position(|b| b.name == name));
        td_alloc::push_in(admission, &mut lower, at).map_err(short)?;
    }
    let mut done = td_alloc::filled_vec(admission, items.len(), false).map_err(short)?;
    for top in 0..items.len() {
        // Each turn settles the lowest one of the stack that is left.
        while done.get(top) == Some(&false) {
            let lower = |i: usize| lower.get(i).copied().flatten();
            let left = |i| lower(i).filter(|j| done.get(*j) == Some(&false));
            let mut at = top;
            for _ in 0..items.len() {
                let Some(below) = left(at) else { break };
                at = below;
            }
            let below = items
                .get(at)
                .and_then(|i| i.stack.as_ref())
                .map(|s| s.below());
            let (base, depth, on) = match below {
                // The forge has yet to look at the push.
                None => (Base::Waits, 1, stack::Name::new()),
                Some(None) => (Base::Main(main), 1, stack::Name::new()),
                Some(Some(name)) => match lower(at) {
                    Some(j) if done.get(j) == Some(&true) => {
                        items.get(j).ok_or_else(invalid)?.bears()?
                    }
                    // It is gone, or they changed places meanwhile.
                    _ => {
                        let on_main = items.get(at).is_some_and(Item::owns);
                        let name = if on_main { "" } else { name };
                        (Base::Waits, 1, stack::named(name)?)
                    }
                },
            };
            let height = lower(at)
                .filter(|j| done.get(*j) == Some(&true))
                .and_then(|j| items.get(j))
                .map_or(0, |below| below.height + 1);
            let item = items.get_mut(at).ok_or_else(invalid)?;
            (item.base, item.depth, item.on) = (base, depth, on);
            item.height = height;
            item.block(db, version)?;
            *done.get_mut(at).ok_or_else(invalid)? = true;
        }
    }
    Ok(())
}

pub(super) struct Queue {
    pub(super) ready: td_db_client::wire::Ready,
    pub(super) main: Id,
    pub(super) policy: Policy,
    pub(super) items: Vec<Item>,
}

impl Queue {
    /// The item whose candidate another one goes on, and what to prepare it
    /// again from. None if the owner decided on that very candidate.
    pub(super) fn lower(&self, item: &Item) -> Option<(&Item, (Id, Id))> {
        let ticket = item.base.below()?;
        let of = |i: &&Item| i.prepared.as_ref().is_some_and(|p| p.ticket == ticket);
        let lower = self.items.iter().find(of)?;
        let p = lower.prepared.as_ref()?;
        let decided = matches!(p.state, "approved" | "overridden");
        (!decided).then_some((lower, (p.through, lower.base.against()?)))
    }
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
    Ok(with(admission, path, view, |_, _| Ok(()))?.0)
}

/// The queue, and what `then` reads of the same moment.
pub(super) fn with<T>(
    admission: &impl Reservations,
    path: &Path,
    view: View<'_>,
    then: impl FnOnce(&mut Db<'_>, &Queue) -> Result<T, Failure>,
) -> Result<(Queue, T), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let queue = load(admission, db, view)?;
            let more = then(db, &queue)?;
            Ok((queue, more))
        })
    })
}

fn load(admission: &impl Reservations, db: &mut Db<'_>, view: View<'_>) -> Result<Queue, Failure> {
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
    }
    if !matches!(view, View::Ticket(_)) {
        settle(admission, db, &mut items, main, policy.version)?;
    }
    if !matches!(view, View::Plain) {
        opinion::gates(db, &mut items)?;
    }
    Ok(Queue {
        ready: db.ready,
        main,
        policy,
        items,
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
