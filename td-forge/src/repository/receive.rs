//! A trusted sender creating, advancing, replacing or deleting a branch.
use super::*;
use crate::{hash, packet, read_packet};
use td_alloc::{extend_from_slice_in, with_capacity_in};
use td_git::{pack, Command, Tip, MAX_PAYLOAD};

fn advertise(format: Format, name: &str, old: Option<Id>, out: &mut impl Write) -> io::Result<()> {
    let mut buf = [b'0'; 64];
    let (id, reference) = match old {
        Some(id) => (
            format_into(&mut buf, format_args!("{id}")).map_err(|_| invalid())?,
            name,
        ),
        None => (
            std::str::from_utf8(buf.get(..format.width() * 2).ok_or_else(invalid)?)
                .map_err(|_| invalid())?,
            "capabilities^{}",
        ),
    };
    packet(
        out,
        &[
            id,
            " ",
            reference,
            "\0report-status ofs-delta object-format=",
            format.name(),
        ],
    )?;
    out.write_all(b"0000")?;
    out.flush()
}

fn report(out: &mut impl Write, name: &str, unpack: &str, error: Option<&str>) -> io::Result<()> {
    packet(out, &["unpack ", unpack])?;
    match error {
        Some(reason) => packet(out, &["ng ", name, " ", reason])?,
        None => packet(out, &["ok ", name])?,
    }
    out.write_all(b"0000")?;
    out.flush()
}

// Stateful send-pack closes its write end before reading report-status.
fn read_pack(
    admission: &impl Reservations,
    mut input: impl Read,
    limit: usize,
) -> Result<Vec<u8>, Failure> {
    let mut buf = [0; 65536];
    let mut bytes = with_capacity_in(admission, limit.min(buf.len())).map_err(pack::Error::from)?;
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => return Ok(bytes),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        if n > limit - bytes.len() {
            return Err(pack::Error::Exceeds(pack::Bound::Pack).into());
        }
        extend_from_slice_in(admission, &mut bytes, buf.get(..n).ok_or_else(invalid)?)
            .map_err(pack::Error::from)?;
    }
}

pub(crate) fn receive(
    admission: &(impl Reservations + Sync),
    path: &Path,
    name: &str,
    input: impl Read,
    out: impl Write,
) -> Result<(), Failure> {
    if !submittable(name) {
        return Err(Failure::BadBranch);
    }
    let (ready, objects, format, base) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _, refs) = state(db, admission)?;
            let base = branch(admission, db, format, name)?;
            refs.preflight(&[Change {
                name,
                old: base.as_ref().map(|b| b.id),
                new: Some(()),
            }])?;
            Ok((db.ready, objects, format, base))
        })
    })?;

    let old = base.as_ref().map(|b| b.id);
    Offer {
        ready,
        objects,
        format,
        base,
        name,
        old,
        origin: Origin::Receive,
    }
    .serve(admission, input, out)
}

pub(super) struct Offer<'a> {
    pub ready: td_db_client::wire::Ready,
    pub objects: Objects,
    pub format: Format,
    pub base: Option<Head>,
    pub name: &'a str,
    pub old: Option<Id>,
    pub origin: Origin<'a>,
}

impl Offer<'_> {
    pub fn serve(
        self,
        admission: &(impl Reservations + Sync),
        mut input: impl Read,
        mut out: impl Write,
    ) -> Result<(), Failure> {
        let Self {
            ready,
            objects,
            format,
            base,
            name,
            old,
            origin,
        } = self;
        advertise(format, name, base.as_ref().map(|b| b.id), &mut out)?;
        let mut buf = [0; MAX_PAYLOAD];
        let command = read_packet(&mut input, &mut buf)?;
        if command.is_empty() {
            return Ok(());
        }
        let tip = Tip::from_push(format, old, command).ok_or_else(invalid)?;
        if tip.reference() != name {
            return Err(Failure::BadBranch);
        }
        let mut flush = [0; 4];
        input.read_exact(&mut flush)?;
        if &flush != b"0000" {
            return Err(invalid().into());
        }

        let previous = base.as_ref().map(|h| objects::Extension {
            root: h.digest,
            series: h.series,
        });
        let installed = timed("receive-bytes", || {
            read_pack(admission, input, pack::MAX_PACK)
        })
        .and_then(|bytes| {
            let installed = objects.receive_pack(admission, base.as_ref(), name, tip, &bytes);
            match (installed, &base) {
                (
                    Err(Failure::Pack(
                        pack::Error::Duplicate
                        | pack::Error::Exceeds(pack::Bound::Depth | pack::Bound::Chain),
                    )),
                    Some(base),
                ) => complete_over(admission, &objects, format, base, name, tip, &bytes),
                (installed, _) => installed,
            }
        });
        let new = match installed {
            Ok(pack) => pack,
            Err(e) if e.is_full() => {
                let _ = report(&mut out, name, "ok", Some("repository full"));
                return Err(e);
            }
            Err(e) => {
                let _ = report(&mut out, name, "pack rejected", Some("unpacker error"));
                return Err(e);
            }
        };
        let outcome = install(
            admission, ready, format, &objects, origin, name, old, name, previous, new,
        );
        finish(&mut out, name, outcome)
    }
}

// A pack that carries objects the branch's snapshot stores, or whose
// deltas would extend stored chains past their caps, completed against
// that snapshot: a copy of a stored object stays behind, and each delta
// whose base is stored there travels whole.
fn complete_over(
    admission: &(impl Reservations + Sync),
    objects: &Objects,
    format: Format,
    base: &Head,
    name: &str,
    tip: Tip<'_>,
    bytes: &[u8],
) -> Result<objects::Installed, Failure> {
    let mut thin = tip.thin(admission, bytes, &hash)?;
    let mut buf = [0; 64];
    let id = format_into(&mut buf, format_args!("{}", base.id)).map_err(|_| invalid())?;
    let old = Tip::from_ref(format, id, name).ok_or_else(invalid)?;
    let mut completed = Vec::new();
    objects.inspect(admission, base, old, |reader| {
        thin.resolve(reader, &hash)?;
        let mut in_base = |id| reader.contains(id);
        Ok(thin.finish(&mut in_base, &hash, &mut completed)?)
    })?;
    objects.receive_pack(admission, Some(base), name, tip, &completed)
}

// A checkpoint starts a new series but retains files from the old one.
#[allow(clippy::too_many_arguments)]
fn install(
    admission: &impl Reservations,
    ready: td_db_client::wire::Ready,
    format: Format,
    objects: &Objects,
    origin: Origin<'_>,
    name: &str,
    old: Option<Id>,
    base: &str,
    previous: Option<objects::Extension>,
    new: objects::Installed,
) -> Result<(), Failure> {
    let lease = if new.branch.1.segment.is_some() {
        Some((base, previous.ok_or_else(invalid)?))
    } else {
        None
    };
    let edit = Change {
        name,
        old,
        new: Some(new.branch),
    };
    let outcome = timed("publish", || {
        publish(admission, ready, format, origin, &[edit], lease)
    });
    if outcome.is_ok() {
        if let Some(bytes) = new.index {
            timed("cache-branch", || objects.cache_branch(name, &bytes));
        }
    }
    outcome
}

/// Whether a grant lets an agent write this branch. A grant names one
/// branch, or a prefix ending in `/`. Neither ever covers main.
pub(super) fn covers(grant: &str, name: &str) -> bool {
    submittable(name)
        && match grant.strip_suffix('/') {
            Some(_) => name.starts_with(grant),
            None => name == grant,
        }
}

/// Whether a grant is well formed: a submittable branch, or a prefix of
/// branch components under refs/heads/ that does not start with main.
pub(super) fn valid_grant(grant: &str) -> bool {
    match grant.strip_suffix('/') {
        Some("refs/heads") => true,
        Some(prefix) => submittable(prefix),
        None => submittable(grant),
    }
}

const MAX_COMMANDS: usize = 64;

// The most main commits a push's history is followed back through
// while looking for a tip main once had.
const MAX_MEET: usize = 64;

struct Order {
    old: Option<Id>,
    new: Option<Id>,
    name: String,
}

/// An agent's push over the refs every agent reads: main and each
/// submittable branch. Each command is its own transaction.
pub(super) struct AgentPush<'a> {
    pub ready: td_db_client::wire::Ready,
    pub objects: Objects,
    pub format: Format,
    pub refs: Vec<Ref>,
    pub project: &'a str,
    pub grant: &'a str,
    pub actor: &'a str,
    pub version: u64,
    /// The generation that set main's current tip as a landing or an
    /// import of main first. None for a tip a multi-ref import set at a
    /// later position: such a state seeds nothing, and a push based on
    /// it seeds from the newest main state before it.
    pub main_at: Option<u64>,
}

// What one command's snapshot extends.
enum Base {
    // A ref as admitted: a branch's own snapshot, or main's current one.
    Current(usize),
    // Main as an earlier generation left it.
    Past(Head, u64),
}

enum Refusal {
    // Sent as `ng` with this reason.
    Ng(&'static str, Failure),
    Unpack(Failure),
    // No verdict can be sent, such as after a lost commit reply.
    Fatal(Failure),
}

impl From<Rejection> for Refusal {
    fn from(e: Rejection) -> Self {
        match e {
            Rejection::Unpack(e) if e.is_full() => Self::Ng("repository full", e),
            Rejection::Unpack(e) if e.passing().is_some() => Self::Ng(failed(&e), e),
            Rejection::Unpack(e) => Self::Unpack(e),
            Rejection::Unrelated => Self::Ng("history meets no tip of main", Failure::StaleTip),
        }
    }
}

fn published(outcome: Result<(), Failure>) -> Result<(), Refusal> {
    match outcome {
        Ok(()) => Ok(()),
        Err(e @ Failure::Uncertain(_)) => Err(Refusal::Fatal(e)),
        Err(e) => Err(Refusal::Ng(failed(&e), e)),
    }
}

/// Why the branch is as it was.
fn failed(e: &Failure) -> &'static str {
    e.passing()
        .map_or("branch update failed", Passing::unchanged)
}

impl AgentPush<'_> {
    pub fn serve(
        self,
        admission: &(impl Reservations + Sync),
        mut input: impl Read,
        mut out: impl Write,
    ) -> Result<(), Failure> {
        let format = self.format;
        advertise_all(format, &self.refs, &mut out)?;
        let mut buf = [0; MAX_PAYLOAD];
        let mut orders: Vec<Order> = Vec::new();
        loop {
            let packet = read_packet(&mut input, &mut buf)?;
            if packet.is_empty() {
                break;
            }
            let command = Command::parse(format, packet, orders.is_empty()).ok_or_else(invalid)?;
            if orders.len() == MAX_COMMANDS {
                return Err(refs::Error::Limit.into());
            }
            let order = Order {
                old: command.old,
                new: command.new,
                name: td_alloc::string_in(admission, command.reference)
                    .map_err(|_| refs::Error::Allocation)?,
            };
            td_alloc::push_in(admission, &mut orders, order).map_err(pack::Error::from)?;
        }
        if orders.is_empty() {
            return Ok(());
        }
        // A client sends a pack unless every command deletes. Drain it
        // before any verdict, which the client reads only afterwards.
        let bytes = if orders.iter().any(|order| order.new.is_some()) {
            match timed("receive-bytes", || {
                read_pack(admission, input, pack::MAX_PACK)
            }) {
                Ok(bytes) => bytes,
                Err(e) => {
                    let _ = verdicts(&mut out, "pack rejected", &orders, |_| {
                        Some("unpacker error")
                    });
                    let named = orders.iter().find(|order| order.new.is_some());
                    if let (Failure::Pack(error), Some(order)) = (&e, named) {
                        let why = Verdict(Some(*error));
                        self.refused(&order.name, None, &why, &Trace::default());
                    }
                    return Err(e);
                }
            }
        } else {
            Vec::new()
        };
        let mut reasons: Vec<Option<&str>> = Vec::new();
        for _ in &orders {
            td_alloc::push_in(admission, &mut reasons, None).map_err(pack::Error::from)?;
        }
        let mut first = None;
        let mut installed = false;
        let mut unpacked = true;
        // Each branch would wait as long as the first for the same room.
        let mut waited = None;
        for n in self.bottom_up(admission, &orders, &bytes)? {
            let order = orders.get(n).ok_or_else(invalid)?;
            let repeated = orders
                .get(..n)
                .is_some_and(|before| before.iter().any(|o| o.name == order.name));
            let result = if repeated {
                Err(Refusal::Ng("named twice", Failure::BadBranch))
            } else if let Some(lack) = waited {
                Err(Refusal::Ng(Passing::unchanged(lack), Failure::Later))
            } else {
                self.apply(admission, order, &bytes)
            };
            let reason = match result {
                Ok(()) => {
                    installed = true;
                    None
                }
                Err(Refusal::Fatal(e)) => return Err(e),
                Err(Refusal::Unpack(e)) => {
                    unpacked = false;
                    first.get_or_insert(e);
                    Some("unpacker error")
                }
                Err(Refusal::Ng(reason, e)) => {
                    waited = waited.or(e.passing());
                    first.get_or_insert(e);
                    Some(reason)
                }
            };
            *reasons.get_mut(n).ok_or_else(invalid)? = reason;
        }
        let unpack = if unpacked || installed {
            "ok"
        } else {
            "pack rejected"
        };
        let mut i = 0;
        let written = verdicts(&mut out, unpack, &orders, |_| {
            let reason = reasons.get(i).copied().flatten();
            i += 1;
            reason
        });
        if written.is_ok() {
            self.tell(&orders, &reasons);
        }
        match (first, written) {
            (Some(e), _) => Err(e),
            (None, Err(e)) if installed => Err(Failure::Committed(e)),
            (None, written) => Ok(written?),
        }
    }

    // Name the comments on what a push replaced, on the pusher's terminal: a
    // client of the protocol shows standard error as it is. The push stands,
    // whether or not this can be told.
    fn tell(&self, orders: &[Order], reasons: &[Option<&str>]) {
        let done = orders.iter().zip(reasons).filter(|(order, reason)| {
            reason.is_none() && order.old.is_some() && order.new.is_some()
        });
        for (Order { name, .. }, _) in done {
            let Ok(Some(news)) = integrate::opinion::remarks::replaced(name) else {
                continue;
            };
            let mut buf = [0; 1024];
            let line = format_into(
                &mut buf,
                format_args!(
                    "td-forge: {name} had {news}, on the push that this one replaces. Read them with: reviews {} {name}\n",
                    self.project
                ),
            );
            if let Ok(line) = line {
                let _ = io::stderr().lock().write_all(line.as_bytes());
            }
        }
    }

    // The commands' places in the order they are applied: a branch before
    // those whose sent history holds its new tip. The first push of a commit
    // says whose it is, which the client's order of the names must not.
    fn bottom_up(
        &self,
        admission: &impl Reservations,
        orders: &[Order],
        bytes: &[u8],
    ) -> Result<Vec<usize>, Failure> {
        let short = pack::Error::from;
        let sent = orders.iter().filter(|o| o.new.is_some()).count();
        // The tips that each one's history reaches first.
        let mut under = Vec::new();
        for order in orders {
            let mut buf = [0; 64];
            let below = order.new.filter(|_| sent > 1).and_then(|new| {
                let id = format_into(&mut buf, format_args!("{new}")).ok()?;
                let tip = Tip::from_ref(self.format, id, &order.name)?;
                let mut pack = tip.thin(admission, bytes, &hash).ok()?;
                let other = |id| id != new && orders.iter().any(|o| o.new == Some(id));
                pack.frontier(&mut |id| Ok(other(id))).ok()
            });
            // What cannot be read is refused in its turn.
            td_alloc::push_in(admission, &mut under, below.unwrap_or_default()).map_err(short)?;
        }
        let mut places: Vec<usize> = Vec::new();
        while places.len() < orders.len() {
            let left = |n: &usize| !places.contains(n);
            let waits = |n: &usize| {
                let mut later = (0..orders.len()).filter(left);
                later.any(|m| {
                    let tip = orders.get(m).and_then(|o| o.new);
                    let below = under.get(*n);
                    tip.is_some_and(|tip| below.is_some_and(|b| b.contains(&tip)))
                })
            };
            let next = (0..orders.len()).filter(left).find(|n| !waits(n));
            let next = next.or((0..orders.len()).find(left)).ok_or_else(invalid)?;
            td_alloc::push_in(admission, &mut places, next).map_err(short)?;
        }
        Ok(places)
    }

    // One command, checked and published on its own.
    fn apply(
        &self,
        admission: &(impl Reservations + Sync),
        order: &Order,
        bytes: &[u8],
    ) -> Result<(), Refusal> {
        let name = order.name.as_str();
        let target = self.refs.iter().skip(1).position(|r| r.name == name);
        let target = target.map(|i| i + 1);
        let current = target.and_then(|i| self.refs.get(i)).map(|r| r.head.id);
        let reason = if !refs::valid_branch(name) {
            Some("not a branch")
        } else if name == integrate::MAIN {
            Some("main is protected")
        } else if !covers(self.grant, name) {
            Some("branch not granted")
        } else if order.old != current {
            Some("stale old tip")
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(Refusal::Ng(reason, Failure::BadBranch));
        }
        let submission = |seed| {
            Origin::Agent(ssh::Submission::new(
                self.actor,
                self.version,
                self.grant,
                seed,
            ))
        };
        let Some(new) = order.new else {
            let edit = Change {
                name,
                old: current,
                new: None,
            };
            return published(publish(
                admission,
                self.ready,
                self.format,
                submission(None),
                &[edit],
                None,
            ));
        };
        let mut trace = Trace::default();
        let placed = self.place(admission, target, name, new, bytes, &mut trace);
        match &placed {
            Err(Rejection::Unpack(Failure::Pack(e))) => {
                self.refused(name, Some(bytes.len()), &Verdict(Some(*e)), &trace);
            }
            Err(Rejection::Unpack(Failure::Full(room))) => {
                self.refused(name, Some(bytes.len()), room, &trace);
            }
            _ => {}
        }
        let (base, installed) = placed?;
        let (head, base_ref, seed) = match &base {
            Base::Current(i) => {
                let r = self
                    .refs
                    .get(*i)
                    .ok_or_else(|| Refusal::Unpack(invalid().into()))?;
                // A branch based on main again starts its own history.
                let seed = match (*i, self.main_at) {
                    (0, Some(at)) => Some(ssh::Seed::of(&r.head, at)),
                    (0, None) => return Err(Refusal::Unpack(invalid().into())),
                    _ => None,
                };
                (&r.head, r.name.as_str(), seed)
            }
            Base::Past(head, at) => (head, integrate::MAIN, Some(ssh::Seed::of(head, *at))),
        };
        let previous = Some(objects::Extension {
            root: head.digest,
            series: head.series,
        });
        published(install(
            admission,
            self.ready,
            self.format,
            &self.objects,
            submission(seed),
            name,
            current,
            base_ref,
            previous,
            installed,
        ))
    }

    // Extend one snapshot: the branch itself on a fast-forward, else the
    // newest state of main the pushed history contains. Any object the
    // client omitted because an advertised ref holds it is copied in.
    fn place(
        &self,
        admission: &(impl Reservations + Sync),
        target: Option<usize>,
        name: &str,
        new: Id,
        bytes: &[u8],
        trace: &mut Trace,
    ) -> Result<(Base, objects::Installed), Rejection> {
        let format = self.format;
        let mut buf = [0; 64];
        let id = format_into(&mut buf, format_args!("{new}")).map_err(|_| invalid())?;
        let tip = Tip::from_ref(format, id, name).ok_or_else(invalid)?;
        // Main's current state is a base only if it can seed a branch.
        if let Some(fast) = target.or(self.main_at.map(|_| 0)) {
            let first = {
                let r = self.refs.get(fast).ok_or_else(invalid)?;
                self.objects
                    .receive_pack(admission, Some(&r.head), &r.name, tip, bytes)
            };
            match first {
                Ok(installed) => return Ok((Base::Current(fast), installed)),
                Err(Failure::Pack(e)) => trace.first = Some(e),
                Err(e) => return Err(e.into()),
            }
        }
        let mut thin = tip.thin(admission, bytes, &hash).map_err(Failure::from)?;
        let main = self.refs.first().ok_or_else(invalid)?;
        // A client may send deltas against anything it was advertised.
        self.inspect(admission, &main.head, &main.name, |m| {
            Ok(thin.resolve(m, &hash)?)
        })?;
        if let Some(t) = target {
            let r = self.refs.get(t).ok_or_else(invalid)?;
            let forward = self.inspect(admission, &r.head, &r.name, |old| {
                thin.resolve(old, &hash)?;
                Ok(thin.lacks(&mut |id| old.contains(id), Some(r.head.id))?.1)
            })?;
            if forward {
                let installed = self.complete(
                    admission,
                    thin,
                    (&r.head, &r.name),
                    None,
                    t,
                    target,
                    tip,
                    trace,
                )?;
                return Ok((Base::Current(t), installed));
            }
        }
        // Where does the pushed history meet main?
        let frontier = self.inspect(admission, &main.head, &main.name, |m| {
            let mut in_main = |id| m.contains(id);
            self.borrow(admission, &mut thin, &mut in_main, 0, target)?;
            Ok(thin.frontier(&mut in_main)?)
        })?;
        let at = self
            .meet(admission, &frontier)?
            .ok_or(Rejection::Unrelated)?;
        if Some(at) == self.main_at {
            let installed = self.complete(
                admission,
                thin,
                (&main.head, &main.name),
                None,
                0,
                target,
                tip,
                trace,
            )?;
            return Ok((Base::Current(0), installed));
        }
        let (head, at) = self.past(admission, at)?;
        // Main's index holds that of its past state. Only without it is the
        // whole state verified again.
        let index = self
            .objects
            .cut_back(admission, &main.name, &main.head, &head)?;
        let installed = self.complete(
            admission,
            thin,
            (&head, integrate::MAIN),
            index.as_ref(),
            usize::MAX,
            target,
            tip,
            trace,
        )?;
        Ok((Base::Past(head, at), installed))
    }

    // Absorb donors, the likeliest first, until nothing is missing:
    // the branch's old tip, main, then every other branch.
    fn borrow<A: Reservations>(
        &self,
        admission: &A,
        thin: &mut pack::Thin<'_, A>,
        in_base: &mut dyn FnMut(Id) -> Result<bool, pack::Error>,
        skip: usize,
        target: Option<usize>,
    ) -> Result<(), Failure> {
        let order = target
            .into_iter()
            .chain(core::iter::once(0))
            .chain(1..self.refs.len());
        for (n, i) in order.enumerate() {
            if i == skip || (n > 1 && Some(i) == target) {
                continue;
            }
            if thin.lacks(in_base, None)?.0 == 0 {
                break;
            }
            let donor = self.refs.get(i).ok_or_else(invalid)?;
            self.inspect(admission, &donor.head, &donor.name, |d| {
                Ok(thin.absorb(d, in_base, &hash)?)
            })?;
        }
        Ok(())
    }

    // Complete the push over `base`, whose own deltas count too, and
    // verify the result as an increment of it.
    #[allow(clippy::too_many_arguments)]
    fn complete<A: Reservations + Sync>(
        &self,
        admission: &A,
        mut thin: pack::Thin<'_, A>,
        (base, base_ref): (&Head, &str),
        index: Option<&pack::CachedIndex>,
        skip: usize,
        target: Option<usize>,
        tip: Tip<'_>,
        trace: &mut Trace,
    ) -> Result<objects::Installed, Rejection> {
        let mut completed = Vec::new();
        self.inspect_by(admission, (base, base_ref), index, |reader| {
            thin.resolve(reader, &hash)?;
            let mut in_base = |id| reader.contains(id);
            self.borrow(admission, &mut thin, &mut in_base, skip, target)?;
            Ok(thin.finish(&mut in_base, &hash, &mut completed)?)
        })?;
        trace.completed = Some(completed.len());
        let installed =
            self.objects
                .receive_on(admission, (base, base_ref, index), tip, &completed);
        if let Err(Failure::Pack(pack::Error::Exceeds(_))) = installed {
            trace.base = self.objects.stored_size(base).ok();
        }
        Ok(installed?)
    }

    // Describe a refused pack to the pusher and in the repository's
    // refusal log, from stack storage: the refusal may be a failed
    // reservation.
    fn refused(
        &self,
        name: &str,
        pushed: Option<usize>,
        why: &impl std::fmt::Display,
        trace: &Trace,
    ) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut buf = [0; 1024];
        let line = format_into(
            &mut buf,
            format_args!(
                "td-forge: {secs} push to {name} by {actor} refused: {why}; first attempt {}; pushed {} bytes, completed {} bytes, base {} bytes\n",
                Verdict(trace.first),
                Bytes(pushed.map(|n| n as u64)),
                Bytes(trace.completed.map(|n| n as u64)),
                Bytes(trace.base),
                actor = self.actor,
            ),
        );
        if let Ok(line) = line {
            let _ = io::stderr().lock().write_all(line.as_bytes());
            self.objects.log_refusal(line.as_bytes());
        }
    }

    // The newest generation whose main tip the frontier's first-parent
    // history reaches within MAX_MEET commits.
    fn meet(&self, admission: &impl Reservations, frontier: &[Id]) -> Result<Option<u64>, Failure> {
        let main = self.refs.first().ok_or_else(invalid)?;
        let format = self.format;
        self.inspect(admission, &main.head, &main.name, |m| {
            connect(|db| {
                db.snapshot(|db| {
                    let mut best = None;
                    let mut steps = 0;
                    for &start in frontier {
                        let mut at = Some(start);
                        while let Some(id) = at {
                            if steps == MAX_MEET {
                                return Ok(best);
                            }
                            steps += 1;
                            if let Some(g) = main_tip(db, id)? {
                                best = best.max(Some(g));
                                break;
                            }
                            let (kind, body) = m.object(id)?;
                            if kind != pack::Kind::Commit {
                                return Err(invalid().into());
                            }
                            at = td_git::object::Commit::parse(format, &body)
                                .ok_or_else(invalid)?
                                .parents()
                                .next();
                        }
                    }
                    Ok(best)
                })
            })
        })
    }

    // Main as generation `at` left it. A state holding the most
    // increments is replaced by the one before it, whose tip the push
    // contains too, so the new snapshot never needs a checkpoint of a
    // past main.
    fn past(&self, admission: &impl Reservations, at: u64) -> Result<(Head, u64), Failure> {
        let format = self.format;
        connect(|db| {
            db.snapshot(|db| {
                let at_main = Some(Historical::Landing(at));
                let head = read_head(admission, db, format, integrate::MAIN, at_main)?
                    .ok_or_else(invalid)?;
                if head.parts.len() < MAX_INCREMENTS {
                    return Ok((head, at));
                }
                let before = *head.bases.last().ok_or_else(invalid)?;
                let at = main_tip(db, before)?.ok_or_else(invalid)?;
                let at_main = Some(Historical::Landing(at));
                let head = read_head(admission, db, format, integrate::MAIN, at_main)?
                    .ok_or_else(invalid)?;
                Ok((head, at))
            })
        })
    }

    fn inspect<A: Reservations, T>(
        &self,
        admission: &A,
        head: &Head,
        name: &str,
        f: impl FnOnce(&mut pack::Reader<'_, A, fn(Format, &[u8]) -> Id>) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        self.inspect_by(admission, (head, name), None, f)
    }

    fn inspect_by<A: Reservations, T>(
        &self,
        admission: &A,
        (head, name): (&Head, &str),
        index: Option<&pack::CachedIndex>,
        f: impl FnOnce(&mut pack::Reader<'_, A, fn(Format, &[u8]) -> Id>) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let mut buf = [0; 64];
        let id = format_into(&mut buf, format_args!("{}", head.id)).map_err(|_| invalid())?;
        let tip = Tip::from_ref(self.format, id, name).ok_or_else(invalid)?;
        self.objects.inspect_by(admission, head, index, tip, f)
    }
}

/// The generation that last made `id` main's tip, if one did.
pub(super) fn main_tip(db: &mut Db<'_>, id: Id) -> Result<Option<u64>, Failure> {
    let mut buf = [0; 64];
    let tip = format_into(&mut buf, format_args!("{id}")).map_err(|_| invalid())?;
    let mut found = None;
    db.query("main_tip", &[Arg::Value(Text(tip))], |row| {
        found = Some(number(&row, 0)?);
        Ok(())
    })?;
    Ok(found)
}

// What placing one push tried, for a refusal's description.
#[derive(Default)]
struct Trace {
    // How the pack failed as an increment of the branch or of main.
    first: Option<pack::Error>,
    // The completed pack, and the stored snapshot it would not fit.
    completed: Option<usize>,
    base: Option<u64>,
}

struct Verdict(Option<pack::Error>);

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            None => f.write_str("none"),
            Some(pack::Error::Exceeds(bound)) => write!(f, "over the {bound} limit"),
            Some(e) => write!(f, "{e:?}"),
        }
    }
}

struct Bytes(Option<u64>);

impl std::fmt::Display for Bytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            None => f.write_str("-"),
            Some(n) => write!(f, "{n}"),
        }
    }
}

enum Rejection {
    Unpack(Failure),
    // The pushed history holds no commit main ever had as its tip.
    Unrelated,
}

impl From<Failure> for Rejection {
    fn from(e: Failure) -> Self {
        Self::Unpack(e)
    }
}

impl From<io::Error> for Rejection {
    fn from(e: io::Error) -> Self {
        Self::Unpack(e.into())
    }
}

// Every readable ref with its tip, so a client can check its lease.
fn advertise_all(format: Format, refs: &[Ref], out: &mut impl Write) -> io::Result<()> {
    let mut buf = [0; 64];
    for (i, r) in refs.iter().enumerate() {
        let id = format_into(&mut buf, format_args!("{}", r.head.id)).map_err(|_| invalid())?;
        if i == 0 {
            packet(
                out,
                &[
                    id,
                    " ",
                    &r.name,
                    "\0report-status delete-refs ofs-delta object-format=",
                    format.name(),
                ],
            )?;
        } else {
            packet(out, &[id, " ", &r.name])?;
        }
    }
    out.write_all(b"0000")?;
    out.flush()
}

// One report: the unpack status, then a verdict per command in order.
fn verdicts<'r>(
    out: &mut impl Write,
    unpack: &str,
    orders: &[Order],
    mut reason: impl FnMut(&Order) -> Option<&'r str>,
) -> io::Result<()> {
    packet(out, &["unpack ", unpack])?;
    for order in orders {
        match reason(order) {
            Some(why) => packet(out, &["ng ", &order.name, " ", why])?,
            None => packet(out, &["ok ", &order.name])?,
        }
    }
    out.write_all(b"0000")?;
    out.flush()
}

fn finish(out: &mut impl Write, name: &str, outcome: Result<(), Failure>) -> Result<(), Failure> {
    match outcome {
        Ok(()) => report(out, name, "ok", None).map_err(Failure::Committed),
        Err(e @ Failure::Uncertain(_)) => Err(e),
        Err(e) => {
            let _ = report(out, name, "ok", Some(failed(&e)));
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn lost_database_reply_has_no_wire_verdict() {
        use td_db_client::client::{Error, TransportError};
        let mut out = Vec::new();
        let lost = Failure::Uncertain(Error::Receive(TransportError::Closed));
        assert!(matches!(
            finish(&mut out, "refs/heads/task", Err(lost)),
            Err(Failure::Uncertain(_))
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn pack_size_and_allocation_are_bounded() {
        let input = vec![17; 65537];
        let limit = input.len();
        let admission = Alloc::UNLIMITED;
        assert!(read_pack(&admission, input.as_slice(), limit).is_ok_and(|b| b == input));
        assert!(matches!(
            read_pack(&admission, input.as_slice(), limit - 1),
            Err(Failure::Pack(pack::Error::Exceeds(pack::Bound::Pack)))
        ));
        for attempts in [0, 1] {
            assert!(matches!(
                read_pack(&Alloc::new(attempts), input.as_slice(), limit),
                Err(Failure::Pack(pack::Error::Allocation))
            ));
        }
    }
}
