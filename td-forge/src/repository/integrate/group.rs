//! One full check for several approved branches (DESIGN.md, "A group").
use super::*;
use standing::{Mark, Place, Wanted};
use td_git::object::Committer;

/// The most branches in one group, as `group_members` reads.
pub(super) const MOST: usize = 8;

/// The first half of what `searched` says of the branches of a failed group
/// that some have left: they are not halved yet. No group's key begins so. The
/// second half is their key's, as another failed group may stand beside them.
const REST: [u8; 16] = [0; 16];

/// A failed group's key as `searched` has it for those that are left.
fn rest(mut key: [u8; 32]) -> [u8; 32] {
    for (byte, zero) in key.iter_mut().zip(REST) {
        *byte = zero;
    }
    key
}

/// A branch as its group checks it, with the tree main then has.
pub(super) struct Member {
    ticket: [u8; 32],
    pub(super) revision: u64,
    pub(super) consent: [u8; 32],
    tree: Name,
    pub(super) topic: String,
}

impl Member {
    /// Whether it is the branch as it was put in, under the same approval.
    pub(super) fn is(&self, mark: &Mark) -> bool {
        mark.consent.id == self.consent
            && mark.consent.revision == self.revision
            && mark.ticket == Some(self.ticket)
    }

    /// Why it has no place in the line that it was put in for, and what
    /// lifts that.
    pub(super) fn out(&self, line: &[Mark]) -> Option<&'static str> {
        const GONE: &str = "was pushed again, decided, landed or put on another main since, or \
                            its approval ended: that check is over";
        let mark = line.iter().find(|m| self.is(m));
        mark.map_or(Some(GONE), Mark::out)
    }
}

/// Whether a builder may be given the check of all of them: each is still in
/// the line.
fn due(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    members: &[Member],
) -> Result<bool, Failure> {
    let line = standing::line(admission, db)?;
    Ok(members.iter().all(|m| m.out(&line).is_none()))
}

type Name = td_alloc::SmallText<64>;

fn name(hex: &str) -> Result<Name, Failure> {
    Ok(Name::copy(hex).ok_or_else(invalid)?)
}

/// A group to be checked.
pub(super) struct Formed {
    pub(super) wanted: Wanted,
    pub(super) result: Id,
    pub(super) tree: Id,
    main: Name,
    members: Vec<Member>,
    /// The store has it open since its first run.
    pub(super) open: bool,
}

impl Formed {
    pub(super) fn branches(&self) -> impl Iterator<Item = (&[u8; 32], &str)> {
        self.members.iter().map(|m| (&m.ticket, m.topic.as_str()))
    }
}

/// How the line's branches are checked next: each by itself, unless told.
#[derive(Default)]
pub(super) struct Next {
    /// None for now: a group is open, or one of them is checked or about
    /// to land.
    pub(super) wait: bool,
    /// These together, and the bundle of their commits.
    pub(super) group: Option<(Formed, Vec<u8>)>,
}

impl Next {
    const ALONE: Self = Self {
        wait: false,
        group: None,
    };
    const WAIT: Self = Self {
        wait: true,
        group: None,
    };
}

impl Mark {
    /// The state of the check its landing waits for.
    fn check(&self) -> &'static str {
        match (&self.waits, self.state) {
            (Some(main), "pass") => main.check.state,
            (_, state) => state,
        }
    }

    /// Its checks have passed, and the next landing pass lands it.
    fn lands(&self) -> bool {
        self.check() == "pass" && self.may()
    }

    /// Read whether the last try to land it, or the next of its group, found
    /// no room or a full disk.
    pub(super) fn see_room(&mut self, root: &File) -> Result<(), Failure> {
        let passed = match &self.group {
            Some(group) => (group.check.state == "pass").then_some(group.key),
            None => self.ticket.filter(|_| self.lands()),
        };
        self.lack = None;
        if let Some(id) = passed {
            for lack in standing::Lack::ALL {
                if lack.note().has(root, &id)? {
                    self.lack = Some(*lack);
                }
            }
        }
        Ok(())
    }
}

/// What a branch does that the line's next group waits for, as its landing
/// would end the check of others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Doing {
    /// It is in the open group.
    Grouped,
    /// Its full check runs.
    Full,
    /// Its result check runs.
    Result,
    Lands,
}

/// The branches of the line that are checked or about to land.
pub(super) fn under_way<'a>(
    items: &'a [queue::Item],
    line: &'a [Mark],
) -> impl Iterator<Item = (&'a Mark, Doing)> {
    let result = |mark: &Mark| {
        let mut prepared = items.iter().filter_map(|i| i.prepared.as_ref());
        let own = prepared.find(|p| Some(p.ticket) == mark.ticket);
        let record = own.and_then(|p| p.checks.record.as_ref());
        record.is_some_and(|r| r.state == "running")
    };
    lined(line).filter_map(move |m| {
        let doing = match &m.group {
            Some(group) => (!group.runs_again()).then_some(Doing::Grouped),
            None if result(m) => Some(Doing::Result),
            None if m.check() == "running" => Some(Doing::Full),
            None => m.lands().then_some(Doing::Lands),
        };
        Some((m, doing?))
    })
}

/// Whether main is about to move under the line, or its open group to end, or
/// some that could stand in it are about to be prepared on main. A branch that
/// only runs its check may take hours, so it is none of these.
pub(super) fn settling(items: &[queue::Item], line: &[Mark]) -> bool {
    let lands = |m: &Mark| m.group.is_none() && matches!(m.place, Place::Nth(_)) && m.lands();
    // The next landing pass lands of a group that passed and ends any other
    // that is not checked, nor is to be again with all its branches in place.
    let grouped = || lined(line).filter(|m| m.group.is_some()).count();
    let ends = |group: &Together| match group.check.state {
        "running" => false,
        "again" => grouped() < group.more.saturating_add(2),
        _ => true,
    };
    let prepares = |m: &Mark| {
        let item = items.iter().find(|i| i.name == m.consent.topic);
        item.is_some_and(|i| i.prepares() && !i.gate.holds() && !standing::awaited(i.review))
    };
    line.iter()
        .any(|m| m.group.as_ref().is_some_and(ends) || !m.consent.held && (lands(m) || prepares(m)))
}

/// Whether it is one of those that a check of half of them is due for.
fn halved(mark: &Mark) -> bool {
    mark.consent
        .searched
        .is_some_and(|key| !key.starts_with(&REST))
}

/// How many of the next `run` branches one check covers. Those of a group that
/// failed are halved, as one of them is bad.
fn share(run: usize, halved: bool) -> usize {
    match halved {
        true => (run / 2).max(1),
        false => run.min(MOST),
    }
}

/// The branches of the line.
fn lined(marks: &[Mark]) -> impl Iterator<Item = &Mark> {
    marks.iter().filter(|m| matches!(m.place, Place::Nth(_)))
}

/// Each of these with how many from it on are searched in the same group or
/// in none.
fn runs<'a, I: Iterator<Item = &'a Mark>>(
    line: impl Fn() -> I,
) -> impl Iterator<Item = (&'a Mark, usize)> {
    line().enumerate().map(move |(at, mark)| {
        let same = |m: &&Mark| m.consent.searched == mark.consent.searched;
        (mark, line().skip(at).take_while(same).count())
    })
}

/// For each place of the line the number of the check that covers it, if
/// those before it pass. An open group's is the first, and covers no other.
pub(super) fn checks(admission: &impl Reservations, line: &[Mark]) -> Result<Vec<u64>, Failure> {
    let mut list = Vec::new();
    let open = lined(line).any(|m| m.group.is_some());
    let mut rest = runs(|| lined(line).filter(|m| m.group.is_none()));
    let (mut check, mut left) = (u64::from(open), 0);
    for mark in lined(line) {
        let number = if mark.group.is_some() {
            1
        } else {
            let run = rest.next().map_or(1, |(_, run)| run);
            if left == 0 {
                check += 1;
                left = share(run, halved(mark));
            }
            left -= 1;
            check
        };
        td_alloc::push_in(admission, &mut list, number).map_err(|_| refs::Error::Allocation)?;
    }
    Ok(list)
}

/// What the line's next full check is. A group ends where the search for a
/// bad branch begins or ends, so newer branches do not overtake that.
pub(super) fn next(
    admission: &(impl Reservations + Sync),
    path: &Path,
    queue: &queue::Queue,
    line: &[Mark],
    grouping: bool,
) -> Result<Next, Failure> {
    let (open, pause) = connect(|db| {
        db.snapshot(|db| {
            let open = match open(db)? {
                Some(open) => {
                    let members = members(admission, db, &open.key)?;
                    // Else the landing pass ends it.
                    let again = open.check(db)?.state == "again" && due(admission, db, &members)?;
                    Some((members, open.key, again))
                }
                None => None,
            };
            Ok((open, standing::pause(db)?))
        })
    })?;
    if let Some((members, key, again)) = open {
        if !again || pause.paused || !grouping {
            return Ok(Next::WAIT);
        }
        return second(admission, path, queue, &members, &key);
    }
    if pause.paused || !grouping {
        return Ok(Next::ALONE);
    }
    if under_way(&queue.items, line).next().is_some() {
        return Ok(Next::WAIT);
    }
    let Some((first, run)) = runs(|| lined(line)).next() else {
        return Ok(Next::ALONE);
    };
    let mut most = share(run, halved(first));
    while most > 1 {
        let due = lined(line).take(run);
        let chain = match chain(admission, path, queue, due, most)? {
            Ok(chain) => chain,
            Err(next) => return Ok(next),
        };
        let count = chain.members.len();
        if count < 2 {
            break;
        }
        if let Some(next) = chain.form(admission, path, queue)? {
            return Ok(next);
        }
        // They failed together before, and a retry ended the search.
        most = share(count, true);
    }
    Ok(Next::ALONE)
}

/// Main with the first `most` of `due` on top, or what to do without.
fn chain<'a>(
    admission: &(impl Reservations + Sync),
    path: &Path,
    queue: &queue::Queue,
    due: impl Iterator<Item = &'a Mark>,
    most: usize,
) -> Result<Result<Chain, Next>, Failure> {
    let root = directory(path)?;
    let mut chain = None;
    for mark in due {
        if chain
            .as_ref()
            .is_some_and(|c: &Chain| c.members.len() >= most)
        {
            break;
        }
        // One that is left out takes those on top of it along.
        let joined = |t| {
            chain
                .as_ref()
                .is_some_and(|c: &Chain| c.members.iter().any(|m| m.ticket == t))
        };
        if mark.below.is_some_and(|b| !joined(b)) {
            continue;
        }
        let Some(ticket) = mark.ticket else {
            continue;
        };
        // With it the group would be too large as well.
        if notes::LARGE.has(&root, &ticket)? {
            continue;
        }
        let id = ticket;
        let (ticket, selected, ()) = match Ticket::view(admission, path, &ticket, |_, _, _| Ok(()))
        {
            Ok(loaded) => loaded,
            Err(Failure::Refs(refs::Error::Stale)) => continue,
            Err(e) => return Err(e),
        };
        if chain.is_none() {
            // Main moved since the queue was read.
            if selected.target.id != queue.main {
                return Ok(Err(Next::WAIT));
            }
            chain = Some(Chain {
                head: selected.target,
                members: Vec::new(),
                objects: selected.objects,
            });
        }
        if let Some(chain) = &mut chain {
            let place = (id, mark.consent.revision, mark.consent.id);
            chain.add(admission, &ticket, &selected.submission, place)?;
        }
    }
    Ok(chain.ok_or(Next::ALONE))
}

/// The open group's second run, on what the first one ran on. A group that
/// cannot be put together again ends, and the line forms the next one.
fn second(
    admission: &(impl Reservations + Sync),
    path: &Path,
    queue: &queue::Queue,
    members: &[Member],
    key: &[u8; 32],
) -> Result<Next, Failure> {
    let build = || {
        let mut chain: Option<Chain> = None;
        for member in members {
            let (ticket, selected, ()) =
                Ticket::view(admission, path, &member.ticket, |_, _, _| Ok(()))?;
            let chain = chain.get_or_insert(Chain {
                head: selected.target,
                members: Vec::new(),
                objects: selected.objects,
            });
            let place = (member.ticket, member.revision, member.consent);
            chain.add(admission, &ticket, &selected.submission, place)?;
        }
        let Some(mut chain) = chain.filter(|c| c.members.len() == members.len()) else {
            return Err(Failure::from(refs::Error::Stale));
        };
        let formed = chain.formed(queue, true)?;
        if formed.wanted.key != *key {
            return Err(refs::Error::Stale.into());
        }
        chain.pack(admission, queue, formed)
    };
    match build() {
        Err(e) if !jobs::fatal(&e) => {
            close(path, key, false)?;
            Ok(Next::WAIT)
        }
        next => next,
    }
}

/// Main with the branches so far on top. Its index is cached under main's name,
/// among those of what has not landed.
struct Chain {
    objects: Objects,
    head: Head,
    members: Vec<Member>,
}

impl Chain {
    /// Put a branch on top, unless it does not go there cleanly.
    fn add(
        &mut self,
        admission: &(impl Reservations + Sync),
        ticket: &Ticket,
        submission: &Head,
        (id, revision, consent): ([u8; 32], u64, [u8; 32]),
    ) -> Result<(), Failure> {
        let climb = stack::Climb {
            submission,
            tip: checked_tip(ticket.format, &ticket.topic, &ticket.tip, submission)?,
            floor: Some(ticket.source),
            through: ticket.through,
            who: Committer::parse(&ticket.who).ok_or_else(invalid)?,
        };
        use td_git::pack::Error;
        let replayed = climb.onto(admission, &self.objects, &mut self.head, MAIN, MAIN);
        let tree = match replayed {
            Ok(tree) => tree,
            Err(
                Failure::Conflict(..)
                | Failure::ExtraHeaders(_)
                | Failure::NoSelection
                | Failure::Pack(Error::NonLinear | Error::Limit | Error::Exceeds(_)),
            ) => return Ok(()),
            Err(e) => return Err(e),
        };
        let mut hex = [0; 64];
        let short = |_| Failure::Refs(refs::Error::Allocation);
        let member = Member {
            ticket: id,
            revision,
            consent,
            tree: name(schedule::hex(&mut hex, tree)?)?,
            topic: td_alloc::string_in(admission, &ticket.topic).map_err(short)?,
        };
        td_alloc::push_in(admission, &mut self.members, member).map_err(short)?;
        Ok(())
    }

    /// What is checked. `open` says that the store has the group.
    fn formed(&mut self, queue: &queue::Queue, open: bool) -> Result<Formed, Failure> {
        let last = self.members.last().ok_or_else(invalid)?;
        let tree = id(last.tree.as_str())?;
        // A ticket stands for its push, main and the policy.
        let mut hash = Sha256::new();
        hash.update(b"td-forge group v1\0");
        hash.update(tree.as_bytes());
        for member in &self.members {
            hash.update(&member.ticket);
        }
        let key = hash.finalize();
        let wanted = Wanted {
            ticket: last.ticket,
            consent: last.consent,
            key,
            check: connect(|db| db.snapshot(|db| Check::read(db, last.revision, &key)))?,
        };
        let mut hex = [0; 64];
        Ok(Formed {
            wanted,
            result: self.head.id,
            tree,
            main: name(schedule::hex(&mut hex, queue.main)?)?,
            members: std::mem::take(&mut self.members),
            open,
        })
    }

    /// None if these very branches failed together before.
    fn form(
        mut self,
        admission: &(impl Reservations + Sync),
        path: &Path,
        queue: &queue::Queue,
    ) -> Result<Option<Next>, Failure> {
        let formed = self.formed(queue, false)?;
        if formed.wanted.check.failed() {
            return Ok(None);
        }
        // Put together again as it was when it passed.
        if formed.wanted.check.state == "pass" {
            let opening = formed.opening(admission, queue.policy.version)?;
            connect(|db| {
                Objects::open(path, &db.ready.store_id, false)?;
                if db.ready.store_epoch != queue.ready.store_epoch {
                    return Err(refs::Error::Stale.into());
                }
                let mut calls = Vec::new();
                opening.calls(admission, db, &mut calls)?;
                db.txn(&calls)
            })?;
            return Ok(Some(Next::WAIT));
        }
        self.pack(admission, queue, formed).map(Some)
    }

    fn pack(
        self,
        admission: &(impl Reservations + Sync),
        queue: &queue::Queue,
        formed: Formed,
    ) -> Result<Next, Failure> {
        let result = formed.result;
        let format = match result {
            Id::Sha1(_) => Format::Sha1,
            Id::Sha256(_) => Format::Sha256,
        };
        let mut buf = [0; 64];
        let tip = td_git::Tip::from_ref(format, schedule::hex(&mut buf, result)?, MAIN)
            .ok_or_else(invalid)?;
        let suffix = self
            .objects
            .suffix(admission, &self.head, tip, queue.main)?
            .ok_or_else(invalid)?;
        let mut buf = [0; 256];
        let header = td_git::pack::candidate_header(&mut buf, format, queue.main, result)?;
        let bundle = jobs::collect(admission, |out| suffix.send(header.as_bytes(), out))?;
        Ok(Next {
            wait: false,
            group: Some((formed, bundle)),
        })
    }
}

/// The arguments of the calls that open a group.
pub(super) struct Opening<'a> {
    open: [Arg<'a>; 6],
    joins: Vec<[Arg<'a>; 5]>,
}

impl Formed {
    pub(super) fn opening(
        &self,
        admission: &impl Reservations,
        policy: u64,
    ) -> Result<Opening<'_>, Failure> {
        let last = self.members.last().ok_or_else(invalid)?;
        let key = Arg::Value(Bytes(&self.wanted.key));
        let mut joins = Vec::new();
        for (position, member) in (1..).zip(&self.members) {
            let join = [
                key,
                Arg::Value(Uint(position)),
                Arg::Value(Bytes(&member.ticket)),
                Arg::Value(Bytes(&member.consent)),
                Arg::Value(Text(member.tree.as_str())),
            ];
            td_alloc::push_in(admission, &mut joins, join).map_err(|_| refs::Error::Allocation)?;
        }
        Ok(Opening {
            open: [
                key,
                Arg::Value(Uint(last.revision)),
                Arg::Value(Uint(policy)),
                Arg::Value(Text(self.main.as_str())),
                Arg::Value(Uint(self.members.len() as u64)),
                Arg::Value(Uint(checks::timestamp_ms())),
            ],
            joins,
        })
    }
}

impl<'a> Opening<'a> {
    pub(super) fn calls(
        &'a self,
        admission: &impl Reservations,
        db: &mut Db<'_>,
        calls: &mut Vec<CallIn<'a>>,
    ) -> Result<(), Failure> {
        let open = CallIn {
            statement: db.statement("open_group")?,
            args: &self.open,
        };
        let statement = db.statement("join_group")?;
        let joins = self.joins.iter().map(|args| CallIn { statement, args });
        for call in std::iter::once(open).chain(joins) {
            td_alloc::push_in(admission, calls, call).map_err(|_| refs::Error::Allocation)?;
        }
        Ok(())
    }
}

/// The open group.
pub(super) struct Open {
    pub(super) key: [u8; 32],
    revision: u64,
    policy: u64,
    tip: Id,
    pub(super) size: u64,
    landed: u64,
    pub(super) at_ms: u64,
}

pub(super) fn open(db: &mut Db<'_>) -> Result<Option<Open>, Failure> {
    let mut open = None;
    db.query("the_group", &[], |r| {
        open = Some(Open {
            key: bytes(&r, 0)?,
            revision: number(&r, 1)?,
            policy: number(&r, 2)?,
            tip: id(text(&r, 3)?)?,
            size: number(&r, 4)?,
            landed: number(&r, 5)?,
            at_ms: number(&r, 6)?,
        });
        Ok(())
    })?;
    Ok(open)
}

pub(super) fn id(hex: &str) -> Result<Id, Failure> {
    let id = Id::from_hex(Format::Sha1, hex).or(Id::from_hex(Format::Sha256, hex));
    Ok(id.ok_or_else(invalid)?)
}

impl Open {
    /// How many go on once the next of them lands.
    pub(super) fn after(&self) -> u64 {
        self.size.saturating_sub(self.landed).saturating_sub(1)
    }

    fn check(&self, db: &mut Db<'_>) -> Result<Check, Failure> {
        Check::read(db, self.revision, &self.key)
    }
}

/// A group's branches in order, by its key.
pub(super) fn members(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    key: &[u8; 32],
) -> Result<Vec<Member>, Failure> {
    let short = |_| Failure::Refs(refs::Error::Allocation);
    let mut list = Vec::new();
    db.query("group_members", &[Arg::Value(Bytes(key))], |r| {
        let member = Member {
            ticket: bytes(&r, 1)?,
            revision: number(&r, 2)?,
            consent: bytes(&r, 3)?,
            tree: name(text(&r, 4)?)?,
            topic: td_alloc::string_in(admission, text(&r, 5)?).map_err(short)?,
        };
        td_alloc::push_in(admission, &mut list, member).map_err(short)
    })?;
    Ok(list)
}

/// A branch's group, as the pages and lists tell of it.
pub(super) struct Together {
    pub(super) key: [u8; 32],
    pub(super) check: Check,
    /// Its first run, which failed.
    pub(super) first: Option<second::First>,
    /// The next to land, which leaves the check as it is.
    pub(super) next: bool,
    /// Another branch in it, and how many there are besides the two.
    pub(super) with: String,
    pub(super) more: usize,
}

impl Together {
    /// Whether its second run is to be handed out.
    pub(super) fn runs_again(&self) -> bool {
        self.check.state == "again"
    }
}

/// Whether a branch that was in the group since left it without landing: it
/// was pushed again, held or sent back, or its approval ended.
fn left(db: &mut Db<'_>, marks: &[Mark], member: &Member) -> Result<bool, Failure> {
    let mut same = marks.iter().filter(|m| m.consent.id == member.consent);
    if let Some(mark) = same.find(|m| m.consent.revision == member.revision) {
        // One that main left behind is about to be prepared again, unless it
        // was sent back too: it may conflict, and then waits for a push.
        let soon = matches!(mark.state, "stale" | "unprepared");
        let back = mark.gate.asks_fix() || mark.gate.awaits.holds();
        return Ok(mark.consent.held || back || !soon && mark.out().is_some());
    }
    // Else a later push of it landed.
    let Some((tip, true)) = by_name::ended(db, &member.topic, member.revision)? else {
        return Ok(true);
    };
    let mut landed = false;
    let args = [
        Arg::Value(Uint(member.revision)),
        Arg::Value(Text(&member.topic)),
    ];
    db.query("submission", &args, |r| {
        landed = id(text(&r, 0)?)? == tip;
        Ok(())
    })?;
    Ok(!landed)
}

/// The bad branch may be one that left the failed group, so the others are
/// checked together again. They alone are: if that fails, theirs is a smaller
/// failed group, so whatever leaves and comes back, the search comes to an end.
fn regroup(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    marks: &mut [Mark],
) -> Result<(), Failure> {
    let mut last = None;
    for at in 0..marks.len() {
        let Some(key) = marks.get(at).and_then(|m| m.consent.searched) else {
            continue;
        };
        if key.starts_with(&REST) || last == Some(key) {
            continue;
        }
        last = Some(key);
        let mut any = false;
        for member in members(admission, db, &key)? {
            any = any || left(db, marks, &member)?;
        }
        if any {
            let its = marks.iter_mut().filter(|m| m.consent.searched == Some(key));
            its.for_each(|m| m.consent.searched = Some(rest(key)));
        }
    }
    Ok(())
}

/// Tell the marked branches what their failed group came to, and those that
/// wait on the open one so.
pub(super) fn tell(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    marks: &mut [Mark],
) -> Result<Option<Open>, Failure> {
    // One by itself says nothing of the others, and is checked alone anyway.
    if marks.len() > 1 {
        regroup(admission, db, marks)?;
    }
    let Some(open) = open(db)? else {
        return Ok(None);
    };
    let members = members(admission, db, &open.key)?;
    for (at, member) in (0..).zip(&members) {
        let mut marks = marks.iter_mut();
        let mark =
            marks.find(|m| m.consent.id == member.consent && m.consent.revision == member.revision);
        let other = members.iter().find(|m| m.revision != member.revision);
        let (Some(mark), Some(other)) = (mark.filter(|_| at >= open.landed), other) else {
            continue;
        };
        // A part of the branch leaves another main than the group's.
        let next = at == open.landed
            && match &mark.ticket {
                Some(ticket) => leaves(db, ticket, &member.tree)?,
                None => false,
            };
        let check = open.check(db)?;
        mark.group = Some(Together {
            key: open.key,
            first: second::First::of(admission, db, open.revision, &open.key, &check)?,
            check,
            next,
            with: td_alloc::string_in(admission, &other.topic)
                .map_err(|_| refs::Error::Allocation)?,
            more: members.len().saturating_sub(2),
        });
    }
    Ok(Some(open))
}

/// The branches one job checks together; none for a branch's own check.
pub(super) fn of_job(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    job: &[u8; 32],
) -> Result<Vec<Member>, Failure> {
    let mut key = None;
    db.query("job_group", &[Arg::Value(Bytes(job))], |r| {
        key = Some(bytes(&r, 0)?);
        Ok(())
    })?;
    key.map_or(Ok(Vec::new()), |key| members(admission, db, &key))
}

/// The branches a landed one was checked with, itself included, and the
/// check.
pub(super) fn of_landing(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    ticket: &[u8; 32],
) -> Result<Option<(Vec<Member>, Check, Option<second::First>)>, Failure> {
    let mut group = None;
    db.query("landed_group", &[Arg::Value(Bytes(ticket))], |r| {
        group = Some((bytes(&r, 0)?, number(&r, 1)?));
        Ok(())
    })?;
    let Some((key, revision)) = group else {
        return Ok(None);
    };
    let check = Check::read(db, revision, &key)?;
    let first = second::First::of(admission, db, revision, &key, &check)?;
    Ok(Some((members(admission, db, &key)?, check, first)))
}

/// The names of the other branches that a landed push was checked with. Its
/// ticket in the group is another one: each is prepared again to land.
pub(super) fn landed_with(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    ticket: &[u8; 32],
    revision: u64,
) -> Result<Vec<String>, Failure> {
    let mut key = None;
    db.query("landed_group", &[Arg::Value(Bytes(ticket))], |r| {
        key = Some(bytes::<32>(&r, 0)?);
        Ok(())
    })?;
    let mut names = Vec::new();
    if let Some(key) = key {
        for member in members(admission, db, &key)? {
            if member.revision != revision {
                td_alloc::push_in(admission, &mut names, member.topic)
                    .map_err(|_| refs::Error::Allocation)?;
            }
        }
    }
    Ok(names)
}

/// What an open group lets the landing pass do.
pub(super) enum Turn {
    /// Every branch lands by its own checks.
    None,
    /// None lands while the check runs.
    Checking,
    Land(Vouched),
}

/// The next branch of a group whose check passed.
pub(super) struct Vouched {
    pub(super) key: [u8; 32],
    pub(super) evidence: [u8; 32],
    consent: [u8; 32],
    revision: u64,
    tree: Name,
}

impl Vouched {
    /// Whether this candidate is that branch, with the tree checked.
    pub(super) fn covers(
        &self,
        db: &mut Db<'_>,
        consent: &standing::Consent,
        revision: u64,
        ticket: &[u8; 32],
    ) -> Result<bool, Failure> {
        Ok(self.consent == consent.id
            && self.revision == revision
            && leaves(db, ticket, &self.tree)?)
    }
}

/// Whether landing the candidate gives main this tree.
fn leaves(db: &mut Db<'_>, ticket: &[u8; 32], tree: &Name) -> Result<bool, Failure> {
    let mut same = false;
    db.query("exactness", &[Arg::Value(Bytes(ticket))], |r| {
        same = text(&r, 3)? == tree.as_str();
        Ok(())
    })?;
    Ok(same)
}

/// Whether the group's branches can still land on its check, main being
/// where the group is: each unlanded one is the same push under the same
/// approval, not on hold, and its review allows it.
fn holds(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    open: &Open,
    left: &[Member],
) -> Result<bool, Failure> {
    let mut main = None;
    db.query("branch", &[Arg::Value(Text(MAIN))], |r| {
        main = Some(id(text(&r, 0)?)?);
        Ok(())
    })?;
    if main != Some(open.tip) || policy(db)?.is_none_or(|p| p.version != open.policy) {
        return Ok(false);
    }
    let line = standing::line(admission, db)?;
    let mut next = true;
    for member in left {
        let Some(mark) = line.iter().find(|m| m.consent.id == member.consent) else {
            return Ok(false);
        };
        if mark.consent.held
            || mark.consent.revision != member.revision
            || mark.gate.holds()
            || matches!(mark.state, "approved" | "overridden")
        {
            return Ok(false);
        }
        if std::mem::take(&mut next) {
            // It came to sit on another PR, which is not in the group, and
            // lands only after that.
            if let Some(stack) = stack::read(db, member.revision)? {
                if stack.sits(db)? {
                    return Ok(false);
                }
            }
            // Prepared on this main, it must be what was checked.
            let ready = mark
                .ticket
                .filter(|_| !matches!(mark.state, "stale" | "stacked"));
            if let Some(ticket) = ready {
                if !leaves(db, &ticket, &member.tree)? {
                    return Ok(false);
                }
            } else if blocked(db, member.revision, open.tip)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn blocked(db: &mut Db<'_>, revision: u64, main: Id) -> Result<bool, Failure> {
    let mut buf = [0; 64];
    let args = [
        Arg::Value(Uint(revision)),
        Arg::Value(Text(schedule::hex(&mut buf, main)?)),
    ];
    let mut blocked = false;
    db.query("blocked_on", &args, |_| {
        blocked = true;
        Ok(())
    })?;
    Ok(blocked)
}

/// Look at the open group: end it if its check gave no pass or nothing
/// could land on one any more, as where main's policy does not allow it,
/// and say what may land. The group and main are of one moment.
pub(super) fn turn(admission: &impl Reservations, path: &Path) -> Result<Turn, Failure> {
    let found = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let Some(open) = open(db)? else {
                return Ok(None);
            };
            let check = open.check(db)?;
            let (lost, failed) = (check.state == "canceled", check.failed());
            let landed = usize::try_from(open.landed).map_err(|_| invalid())?;
            let all = members(admission, db, &open.key)?;
            let left = all.get(landed..).unwrap_or_default();
            let ends = failed
                || lost
                || !holds(admission, db, &open, left)?
                || check.state == "again" && !due(admission, db, &all)?;
            if ends {
                return Ok(Some((open.key, failed, None)));
            }
            let turn = match check.evidence {
                None => Turn::Checking,
                Some(evidence) => {
                    let next = left.first().ok_or_else(invalid)?;
                    Turn::Land(Vouched {
                        key: open.key,
                        evidence,
                        consent: next.consent,
                        revision: next.revision,
                        tree: name(next.tree.as_str())?,
                    })
                }
            };
            let main = standing::MainTip::read(admission, db, objects)?;
            Ok(Some((open.key, false, Some((main, turn)))))
        })
    })?;
    let Some((key, failed, held)) = found else {
        return Ok(Turn::None);
    };
    if let Some((main, turn)) = held {
        if main.policy(admission)? == standing::Policy::Valid {
            return Ok(turn);
        }
    }
    close(path, &key, failed)?;
    Ok(Turn::None)
}

/// End a group. After a failure its branches are checked in halves.
pub(super) fn close(path: &Path, key: &[u8; 32], failed: bool) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let args = [Arg::Value(Bytes(key)), Arg::Value(Value::Bool(failed))];
        match apply(db, "close_group", &args) {
            // It landed whole meanwhile.
            Ok(()) | Err(Failure::Refs(refs::Error::Stale)) => Ok(()),
            Err(e) => Err(e),
        }
    })
}
