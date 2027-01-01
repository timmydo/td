//! PRs on top of other open PRs (DESIGN.md, "Stacks").
use super::*;
use td_alloc::SmallText;
use td_git::object::{Commit, Committer};

/// The most unlanded PRs of a stack that are prepared.
pub(super) const MOST: usize = 8;
/// The decided pushes one pass looks at: they hold back no preparation.
const DECIDED: usize = 4;
/// The pushes one pass lists, as `unlisted` gives them.
const LISTED: usize = 64;
// The commits of a push that are looked at, as `record_commits` takes them.
const COMMITS: usize = 256;

pub(super) type Name = SmallText<211>;

pub(super) fn named(s: &str) -> Result<Name, Failure> {
    Ok(Name::copy(s).ok_or_else(invalid)?)
}

fn short(_: td_alloc::Error) -> Failure {
    refs::Error::Allocation.into()
}

/// What a push sits on.
#[derive(Clone, Copy)]
pub(super) struct Stack {
    /// The open PR below, or '' for main.
    below: Name,
    /// The landed PR that brought the commits up to `floor` to main, or ''.
    landed: Name,
    /// Its own commits are those after this one.
    pub(super) floor: Option<Id>,
}

impl Stack {
    fn read(r: &Row<'_>, at: usize) -> Result<Self, Failure> {
        Ok(Self {
            below: named(text(r, at)?)?,
            landed: named(text(r, at + 1)?)?,
            floor: commit(text(r, at + 2)?)?,
        })
    }

    pub(super) fn below(&self) -> Option<&str> {
        Some(self.below.as_str()).filter(|s| !s.is_empty())
    }

    pub(super) fn landed(&self) -> Option<&str> {
        Some(self.landed.as_str()).filter(|s| !s.is_empty())
    }

    /// Whether the PR below is still open, also before the forge looks again.
    pub(super) fn sits(&self, db: &mut Db<'_>) -> Result<bool, Failure> {
        let mut open = false;
        if let Some(below) = self.below() {
            db.query("branch", &[Arg::Value(Text(below))], |_| {
                open = true;
                Ok(())
            })?;
        }
        Ok(open)
    }

    fn same(&self, other: &Self) -> bool {
        self.floor == other.floor
            && self.below.as_str() == other.below.as_str()
            && self.landed.as_str() == other.landed.as_str()
    }
}

/// A stored commit ID, '-' being none.
fn commit(s: &str) -> Result<Option<Id>, Failure> {
    if s == "-" {
        return Ok(None);
    }
    let id = Id::from_hex(Format::Sha1, s).or(Id::from_hex(Format::Sha256, s));
    Ok(Some(id.ok_or_else(invalid)?))
}

/// What a push sits on, once the forge has looked at it.
pub(super) fn read(db: &mut Db<'_>, revision: u64) -> Result<Option<Stack>, Failure> {
    let mut found = None;
    db.query("stack", &[Arg::Value(Uint(revision))], |r| {
        found = Some(Stack::read(&r, 0)?);
        Ok(())
    })?;
    Ok(found)
}

/// The same of every open push.
pub(super) fn all(
    db: &mut Db<'_>,
    mut visit: impl FnMut(u64, Stack) -> Result<(), Failure>,
) -> Result<(), Failure> {
    db.query("stacks", &[], |r| {
        visit(number(&r, 0)?, Stack::read(&r, 1)?)
    })
}

/// An open branch's current push. A draft is none.
struct Pull {
    name: Name,
    revision: u64,
    tip: Id,
    /// A push before this was of another branch with the name.
    began: u64,
    integrated: Option<Id>,
    stored: Option<Stack>,
    pending: bool,
    /// The forge has listed its commits.
    listed: bool,
}

/// A push whose tip is a commit of another push, below that one's tip.
struct Held {
    position: u64,
    id: Id,
    generation: u64,
    name: Name,
}

/// What a push was found to sit on.
struct Edge {
    /// The open PR below.
    on: Option<usize>,
    /// It is held by that PR's current tip, not by an earlier one.
    current: bool,
    landed: Name,
    floor: Option<Id>,
    /// How far below the tip that is.
    position: u64,
}

impl Edge {
    const MAIN: Self = Self {
        on: None,
        current: false,
        landed: Name::new(),
        floor: None,
        position: u64::MAX,
    };
}

fn pulls(admission: &impl Reservations, db: &mut Db<'_>) -> Result<Vec<Pull>, Failure> {
    let mut list: Vec<Pull> = Vec::new();
    db.query("queue", &[], |r| {
        if is_draft(text(&r, 0)?) {
            return Ok(());
        }
        if list.len() == refs::MAX_BRANCHES {
            return Err(refs::Error::Limit.into());
        }
        let pull = Pull {
            name: named(text(&r, 0)?)?,
            revision: number(&r, 1)?,
            tip: commit(text(&r, 2)?)?.ok_or_else(invalid)?,
            began: number(&r, 6)?,
            integrated: commit(text(&r, 7)?)?,
            stored: None,
            pending: text(&r, 4)? == "pending",
            listed: false,
        };
        td_alloc::push_in(admission, &mut list, pull).map_err(short)
    })?;
    all(db, |revision, stack| {
        if let Some(pull) = list.iter_mut().find(|p| p.revision == revision) {
            pull.stored = Some(stack);
        }
        Ok(())
    })?;
    for pull in &mut list {
        pull.listed = recorded(db, pull.revision)?;
    }
    Ok(list)
}

fn recorded(db: &mut Db<'_>, revision: u64) -> Result<bool, Failure> {
    let mut found = false;
    db.query("recorded", &[Arg::Value(Uint(revision))], |_| {
        found = true;
        Ok(())
    })?;
    Ok(found)
}

/// Record the commits of each push that is new to the forge, also of one that
/// is over by now, and what every open push sits on. Only a change of a ref
/// changes that: `seen` is the generation of the last look, once that had
/// them all.
pub(super) fn refresh(
    admission: &impl Reservations,
    path: &Path,
    seen: &mut Option<u64>,
) -> Result<(), Failure> {
    let mut damaged = Vec::new();
    loop {
        let (fresh, more) = match fresh(admission, path, *seen, &damaged)? {
            Some(found) => found,
            None => return Ok(()),
        };
        for push in &fresh {
            match record(admission, path, push) {
                // It holds up its own PR and those on top.
                Err(e) if unreadable(&e) => {
                    report(push.name.as_str(), &e);
                    skip(push)?;
                    td_alloc::push_in(admission, &mut damaged, push.revision).map_err(short)?;
                }
                result => result?,
            }
        }
        if !more {
            break;
        }
    }
    look(admission, path)?;
    place(admission, path, seen, &damaged)
}

/// The pushes to list next, the oldest first, and whether there are more;
/// none if no ref changed since the last look.
fn fresh(
    admission: &impl Reservations,
    path: &Path,
    seen: Option<u64>,
    damaged: &[u64],
) -> Result<Option<(Vec<Fresh>, bool)>, Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (_, generation) = current(db)?;
            if seen == Some(generation) {
                return Ok(None);
            }
            let mut fresh: Vec<Fresh> = Vec::new();
            let pulls = pulls(admission, db)?;
            db.query("unlisted", &[], |r| {
                let revision = number(&r, 0)?;
                let pull = pulls.iter().find(|p| p.revision == revision);
                let push = Fresh::new(named(text(&r, 1)?)?, revision, pull, &pulls);
                td_alloc::push_in(admission, &mut fresh, push).map_err(short)
            })?;
            let more = fresh.len() >= LISTED;
            // Those from before the forge listed any, or that it could not read.
            for pending in [true, false] {
                let new = pulls.iter().filter(|p| !p.listed && p.pending == pending);
                let new = new.filter(|p| !damaged.contains(&p.revision));
                for pull in new.take(if pending { usize::MAX } else { DECIDED }) {
                    if !more && !fresh.iter().any(|f| f.revision == pull.revision) {
                        let push = Fresh::new(pull.name, pull.revision, Some(pull), &pulls);
                        td_alloc::push_in(admission, &mut fresh, push).map_err(short)?;
                    }
                }
            }
            Ok(Some((fresh, more)))
        })
    })
}

/// Whether a failure is of the stored bytes of a branch, not of the store's
/// connection or this process.
pub(super) fn unreadable(e: &Failure) -> bool {
    use io::ErrorKind::{InvalidData, NotFound, UnexpectedEof};
    use td_git::pack::Error::{Allocation, Exceeds, Limit, Worker};
    match e {
        Failure::Pack(e) => !matches!(e, Allocation | Exceeds(_) | Limit | Worker),
        Failure::Io(e) => matches!(e.kind(), InvalidData | NotFound | UnexpectedEof),
        _ => false,
    }
}

pub(super) fn report(name: &str, e: &Failure) {
    let mut err = io::stderr().lock();
    let _ = write!(err, "td-forge: cannot read {name}: ");
    let _ = crate::report(e, &mut err);
}

/// A push that is new to the forge.
struct Fresh {
    name: Name,
    revision: u64,
    /// It is over, or an older open PR ends in the same commit.
    over: bool,
    copy: bool,
}

impl Fresh {
    fn new(name: Name, revision: u64, open: Option<&Pull>, pulls: &[Pull]) -> Self {
        let copies = |of: &Pull| {
            let older = |p: &Pull| p.tip == of.tip && p.revision < of.revision;
            pulls.iter().any(older)
        };
        Self {
            name,
            revision,
            over: open.is_none(),
            copy: open.is_some_and(copies),
        }
    }
}

/// List a push's own commits once. A draft has none that count.
fn record(admission: &impl Reservations, path: &Path, push: &Fresh) -> Result<(), Failure> {
    use td_git::pack::Error;
    if is_draft(push.name.as_str()) {
        return skip(push);
    }
    let mut ids = Vec::new();
    let (own, whole) = match own_commits(admission, path, push, &mut ids) {
        // What main has of one that is over may have landed since.
        Ok(own) => ((own || push.over) && !push.copy, ids.len() < COMMITS),
        // Too large to be read, but for its tip.
        Err(Failure::Pack(Error::Limit | Error::Exceeds(_))) => {
            ids.truncate(1);
            (true, false)
        }
        Err(e) => return Err(e),
    };
    let mut hex = Vec::new();
    for id in &ids {
        let mut buf = [0; 64];
        let text = SmallText::<64>::copy(schedule::hex(&mut buf, *id)?).ok_or_else(invalid)?;
        td_alloc::push_in(admission, &mut hex, text).map_err(short)?;
    }
    let mut values = Vec::new();
    for text in &hex {
        td_alloc::push_in(admission, &mut values, Text(text.as_str())).map_err(short)?;
    }
    connect(|db| {
        let args = [
            Arg::Value(Uint(push.revision)),
            Arg::Array(&values),
            Arg::Value(Text(push.name.as_str())),
            Arg::Value(Value::Bool(own)),
            Arg::Value(Value::Bool(whole)),
        ];
        apply(db, "record_commits", &args)
    })
}

fn skip(push: &Fresh) -> Result<(), Failure> {
    connect(|db| apply(db, "skip_push", &[Arg::Value(Uint(push.revision))]))
}

/// List the tip of a push and what follows it that main lacks. False where
/// main has the tip.
fn own_commits(
    admission: &impl Reservations,
    path: &Path,
    push: &Fresh,
    ids: &mut Vec<Id>,
) -> Result<bool, Failure> {
    let name = push.name.as_str();
    let (objects, format, then, now, main) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let at = Some(Historical::Submission(push.revision));
            let then = read_head(admission, db, format, name, at)?;
            let now = branch(admission, db, format, name)?;
            let main = branch(admission, db, format, MAIN)?;
            let then = then.ok_or(Failure::MissingSubmission)?;
            Ok((
                objects,
                format,
                then,
                now,
                main.ok_or(Failure::MissingBranch)?,
            ))
        })
    })?;
    let (mut a, mut b) = ([0; 64], [0; 64]);
    let onto = schedule::hex(&mut a, main.id)?;
    let onto = checked_tip(format, MAIN, onto, &main)?;
    td_alloc::push_in(admission, ids, then.id).map_err(short)?;
    objects.inspect(admission, &main, onto, |main| {
        // One that is over has no index of its own any more: main, or what
        // the branch is at now, may hold it.
        if push.over && main.contains(then.id)? {
            return Ok(false);
        }
        for head in now.iter().filter(|_| push.over).chain([&then]) {
            let tip = schedule::hex(&mut b, head.id)?;
            let tip = checked_tip(format, name, tip, head)?;
            let found = objects.inspect(admission, head, tip, |topic| {
                if !topic.contains(then.id)? {
                    return Ok(None);
                }
                ids.clear();
                Ok(Some(topic.unheld(main, then.id, COMMITS, ids)?))
            })?;
            if let Some(own) = found {
                return Ok(own);
            }
        }
        Err(invalid().into())
    })
}

/// Look at the candidates from before the forge did so as it prepared one.
fn look(admission: &impl Reservations, path: &Path) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let mut tickets: Vec<[u8; 32]> = Vec::new();
        for query in ["unlooked", "unlooked_approved"] {
            db.query(query, &[], |r| {
                td_alloc::push_in(admission, &mut tickets, bytes(&r, 0)?).map_err(short)
            })?;
        }
        for ticket in &tickets {
            apply(db, "take_commits", &[Arg::Value(Bytes(ticket))])?;
        }
        Ok(())
    })
}

/// Work out and store what every open push sits on whose commits are listed.
/// Until the rest is, but for the `damaged`, each pass looks again.
fn place(
    admission: &impl Reservations,
    path: &Path,
    seen: &mut Option<u64>,
    damaged: &[u64],
) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let (generation, pulls, found) = db.snapshot(|db| {
            let (_, generation) = current(db)?;
            let mut pulls = pulls(admission, db)?;
            for pull in &mut pulls {
                let args = [
                    Arg::Value(Text(pull.name.as_str())),
                    Arg::Value(Uint(pull.revision)),
                ];
                db.query("branch_began", &args, |r| {
                    pull.began = pull.began.max(number(&r, 0)?);
                    Ok(())
                })?;
            }
            let edges = edges(admission, db, &pulls)?;
            let mut found = Vec::new();
            for (pull, edge) in pulls.iter().zip(&edges) {
                let below = edge.on.and_then(|i| pulls.get(i));
                let stack = Stack {
                    below: below.map_or(Name::new(), |p| p.name),
                    landed: edge.landed,
                    floor: edge.floor,
                };
                if pull.listed && !pull.stored.is_some_and(|s| s.same(&stack)) {
                    let item = (pull.revision, stack);
                    td_alloc::push_in(admission, &mut found, item).map_err(short)?;
                }
            }
            Ok((generation, pulls, found))
        })?;
        for (revision, stack) in &found {
            // A ref moved: the next pass looks again.
            if !store(db, generation, *revision, stack)? {
                return Ok(());
            }
        }
        let left = |p: &Pull| !p.listed && !damaged.contains(&p.revision);
        if !pulls.iter().any(left) {
            *seen = Some(generation);
        }
        Ok(())
    })
}

/// Store what a push sits on, unless a ref moved since.
fn store(db: &mut Db<'_>, generation: u64, revision: u64, stack: &Stack) -> Result<bool, Failure> {
    let guard = [Arg::Value(Uint(generation))];
    let mut buf = [0; 64];
    let floor = match stack.floor {
        Some(id) => schedule::hex(&mut buf, id)?,
        None => "-",
    };
    let set = [
        Arg::Value(Uint(revision)),
        Arg::Value(Text(stack.below.as_str())),
        Arg::Value(Text(stack.landed.as_str())),
        Arg::Value(Text(floor)),
    ];
    let calls = [("guard_generation", &guard[..]), ("set_stack", &set)];
    let [guard, set] = calls.map(|(name, args)| {
        let statement = db.statement(name)?;
        Ok::<_, Failure>(CallIn { statement, args })
    });
    db.txn(&[guard?, set?])
}

/// The first place below its tip where another PR's commits begin says what
/// each push sits on.
fn edges(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    pulls: &[Pull],
) -> Result<Vec<Edge>, Failure> {
    let mut rewritten = 0;
    db.query("main_rewritten", &[], |r| {
        rewritten = number(&r, 0)?;
        Ok(())
    })?;
    let mut edges = Vec::new();
    for pull in pulls {
        let edge = edge(admission, db, pulls, pull, rewritten, |_| false)?;
        td_alloc::push_in(admission, &mut edges, edge).map_err(short)?;
    }
    // Where PRs hold each other's tips, one of them passes over the others of
    // that circle, and goes on whatever is below them.
    let mut barred: Vec<(usize, usize)> = Vec::new();
    while let Some((victim, circle)) = circle(admission, pulls, &edges)? {
        for other in circle {
            td_alloc::push_in(admission, &mut barred, (victim, other)).map_err(short)?;
        }
        let me = pulls.get(victim).ok_or_else(invalid)?;
        let over = |on: usize| barred.contains(&(victim, on));
        let edge = edge(admission, db, pulls, me, rewritten, over)?;
        *edges.get_mut(victim).ok_or_else(invalid)? = edge;
    }
    Ok(edges)
}

/// One circle of PRs, and which of them is to go on something else: one that
/// holds only an earlier tip of the next, then the older push.
fn circle(
    admission: &impl Reservations,
    pulls: &[Pull],
    edges: &[Edge],
) -> Result<Option<(usize, Vec<usize>)>, Failure> {
    for start in 0..edges.len() {
        let mut at = start;
        let mut lowest: Option<((bool, u64), usize)> = None;
        let mut members = Vec::new();
        for _ in 0..edges.len() {
            let (Some(edge), Some(pull)) = (edges.get(at), pulls.get(at)) else {
                break;
            };
            td_alloc::push_in(admission, &mut members, at).map_err(short)?;
            let rank = (edge.current, pull.revision);
            if lowest.is_none_or(|(other, _)| rank < other) {
                lowest = Some((rank, at));
            }
            let Some(below) = edge.on else {
                break;
            };
            at = below;
            if at == start {
                return Ok(lowest.map(|(_, victim)| (victim, members)));
            }
        }
    }
    Ok(None)
}

pub(super) fn position(db: &mut Db<'_>, revision: u64, id: Id) -> Result<Option<u64>, Failure> {
    let mut buf = [0; 64];
    let args = [
        Arg::Value(Uint(revision)),
        Arg::Value(Text(schedule::hex(&mut buf, id)?)),
    ];
    let mut at = None;
    db.query("own_position", &args, |r| {
        at = Some(number(&r, 0)?);
        Ok(())
    })?;
    Ok(at)
}

/// The nearest to its tip of a push's commits that another push holds too.
fn shared(db: &mut Db<'_>, revision: u64, other: u64) -> Result<Option<(u64, Id)>, Failure> {
    let mut near = None;
    let args = [Arg::Value(Uint(revision)), Arg::Value(Uint(other))];
    db.query("shared", &args, |r| {
        near = Some((number(&r, 0)?, commit(text(&r, 1)?)?.ok_or_else(invalid)?));
        Ok(())
    })?;
    Ok(near)
}

/// What a push sits on, but for the PRs it is to pass `over`: the nearest
/// commit below its tip that another PR was pushed with, or that landed.
fn edge(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    pulls: &[Pull],
    me: &Pull,
    rewritten: u64,
    over: impl Fn(usize) -> bool,
) -> Result<Edge, Failure> {
    let mut held: Vec<Held> = Vec::new();
    db.query("held_tips", &[Arg::Value(Uint(me.revision))], |r| {
        let tip = Held {
            position: number(&r, 0)?,
            id: commit(text(&r, 1)?)?.ok_or_else(invalid)?,
            generation: number(&r, 2)?,
            name: named(text(&r, 3)?)?,
        };
        td_alloc::push_in(admission, &mut held, tip).map_err(short)
    })?;
    let mine = |h: &Held| h.name.as_str() == me.name.as_str() && h.generation >= me.began;
    let mut best: Option<(Rank, Edge)> = None;
    let mut offer = |rank: Rank, edge: Edge| {
        if best.as_ref().is_none_or(|(other, _)| rank < *other) {
            best = Some((rank, edge));
        }
    };
    // Landed commits come first, then a current tip, then the older push.
    db.query("landed_parts", &[Arg::Value(Uint(me.revision))], |r| {
        let (position, name, at) = (number(&r, 0)?, text(&r, 2)?, number(&r, 3)?);
        // What landed of the branch itself is told by `integrated`.
        if at >= rewritten && !(name == me.name.as_str() && at > me.began) {
            let edge = Edge {
                on: None,
                current: false,
                landed: named(name)?,
                floor: commit(text(&r, 1)?)?,
                position,
            };
            offer((position, false, false, at), edge);
        }
        Ok(())
    })?;
    // The branch's own first commits that landed say where the rest begin.
    let end = match me.integrated {
        Some(id) => position(db, me.revision, id)?.unwrap_or(u64::MAX),
        None => u64::MAX,
    };
    for tip in held.iter().filter(|h| h.position < end && !mine(h)) {
        // A push from before `began` was of another branch with the name.
        let open = pulls
            .iter()
            .position(|p| p.name.as_str() == tip.name.as_str() && tip.generation > p.began);
        // It had this very tip before the other: that one was begun on it.
        let first =
            |h: &Held| mine(h) && h.position == tip.position && h.generation < tip.generation;
        if open.is_some_and(|i| over(i) || held.iter().any(first)) {
            continue;
        }
        let (last, until) = match open.and_then(|i| pulls.get(i)) {
            Some(pull) => (pull.tip, u64::MAX),
            None => match ended(db, &tip.name, tip.generation)? {
                Some(end) if end.landed && end.at >= rewritten => (end.tip, end.at),
                _ => continue,
            },
        };
        let current = last == tip.id;
        // That PR has let go of this commit, which is this one's since.
        if !current && gave_up(db, &held, tip, until)? {
            continue;
        }
        // It may hold more of this one's commits by now, or all.
        let (mut position, mut floor) = (tip.position, tip.id);
        if let Some(pull) = open.and_then(|i| pulls.get(i)).filter(|_| !current) {
            let near = shared(db, me.revision, pull.revision)?;
            if let Some(near) = near.filter(|(at, _)| *at < position) {
                (position, floor) = near;
            }
            if position == 0 {
                continue;
            }
        }
        let edge = Edge {
            on: open,
            current,
            landed: if open.is_none() {
                tip.name
            } else {
                Name::new()
            },
            floor: Some(floor),
            position,
        };
        let rank = (position, open.is_some(), !current, tip.generation);
        offer(rank, edge);
    }
    let found = best.map(|(_, edge)| edge).filter(|e| e.position < end);
    Ok(found.unwrap_or(Edge::MAIN))
}

/// How far below the tip a commit is, whether its PR is open, whether that has
/// another tip by now, and when it was pushed: the least comes first.
type Rank = (u64, bool, bool, u64);

/// How the branch a push was made to ended.
struct End {
    at: u64,
    tip: Id,
    /// That tip became main.
    landed: bool,
}

fn ended(db: &mut Db<'_>, name: &Name, pushed: u64) -> Result<Option<End>, Failure> {
    let mut end = None;
    let args = [Arg::Value(Text(name.as_str())), Arg::Value(Uint(pushed))];
    db.query("branch_ended", &args, |r| {
        end = Some(End {
            at: number(&r, 0)?,
            tip: commit(text(&r, 1)?)?.ok_or_else(invalid)?,
            landed: flag(&r, 2)?,
        });
        Ok(())
    })?;
    Ok(end)
}

/// Whether a branch went back below an earlier tip before `until`: to a
/// commit further down, or to none of its own, which that tip itself may
/// have been. A version pushed after that is other work, and does not stand
/// for the commits it left behind.
fn gave_up(db: &mut Db<'_>, held: &[Held], tip: &Held, until: u64) -> Result<bool, Failure> {
    let deeper = |h: &Held| {
        h.name.as_str() == tip.name.as_str()
            && h.position > tip.position
            && (tip.generation..until).contains(&h.generation)
    };
    let mut found = held.iter().any(deeper);
    let args = [
        Arg::Value(Text(tip.name.as_str())),
        Arg::Value(Uint(tip.generation)),
        Arg::Value(Uint(until)),
    ];
    for query in ["gave_up", "went_back"] {
        if !found {
            db.query(query, &args, |_| {
                found = true;
                Ok(())
            })?;
        }
    }
    Ok(found)
}

/// Whether the push came to sit on an open PR after this candidate of it was
/// prepared, which holds that one's commits too. Nothing lands it by itself.
pub(super) fn overtaken(db: &mut Db<'_>, ticket: &[u8; 32]) -> Result<bool, Failure> {
    let mut found = false;
    db.query("overtaken", &[Arg::Value(Bytes(ticket))], |_| {
        found = true;
        Ok(())
    })?;
    Ok(found)
}

/// Commits next to each other in a PR that another one was the first to push.
pub(super) struct Taken {
    /// The last of them.
    pub(super) upto: Id,
    pub(super) count: u64,
    pub(super) from: Name,
}

/// Those a candidate has as its own, but for what the owner saw in `seen`.
pub(super) fn taken_over(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    ticket: &[u8; 32],
    seen: Option<&[u8; 32]>,
) -> Result<Vec<Taken>, Failure> {
    let mut rows: Vec<(u64, Id, Name)> = Vec::new();
    let args = [
        Arg::Value(Bytes(ticket)),
        Arg::Value(Bytes(seen.unwrap_or(&[0; 32]))),
    ];
    db.query("taken_over", &args, |r| {
        if !flag(&r, 3)? {
            let id = commit(text(&r, 1)?)?.ok_or_else(invalid)?;
            let row = (number(&r, 0)?, id, named(text(&r, 2)?)?);
            td_alloc::push_in(admission, &mut rows, row).map_err(short)?;
        }
        Ok(())
    })?;
    rows.sort_unstable_by_key(|(position, ..)| *position);
    let mut list: Vec<Taken> = Vec::new();
    let mut next = None;
    for (position, upto, from) in rows {
        match list.last_mut() {
            Some(run) if next == Some(position) && run.from.as_str() == from.as_str() => {
                run.count += 1;
            }
            _ => {
                let run = Taken {
                    upto,
                    count: 1,
                    from,
                };
                td_alloc::push_in(admission, &mut list, run).map_err(short)?;
            }
        }
        next = position.checked_add(1);
    }
    Ok(list)
}

/// What holds a candidate up: whether everything but main under it stands.
pub(super) struct Lease {
    pub(super) revision: u64,
    pub(super) context: [u8; 32],
    pub(super) split: bool,
    /// It can be decided: main is under it.
    pub(super) current: bool,
    /// The same but for that main.
    pub(super) own: bool,
    fits: bool,
    prepared_on: Option<[u8; 32]>,
    carried: Option<[u8; 32]>,
    pub(super) against: Id,
    pub(super) topic: Name,
}

impl Lease {
    /// The unlanded candidate it goes on, if it stands. The store goes on
    /// naming the one below once that has landed as it was prepared; from
    /// then on main is under this one.
    pub(super) fn below(&self) -> Option<[u8; 32]> {
        self.prepared_on.filter(|_| !self.current)
    }

    pub(super) fn checks(&self, db: &mut Db<'_>, ticket: &[u8; 32]) -> Result<Checks, Failure> {
        Checks::read(db, self.revision, &self.context, ticket, self.split)
    }
}

pub(super) fn flag(r: &Row<'_>, i: usize) -> Result<bool, Failure> {
    match r.get(i) {
        Some(Value::Bool(on)) => Ok(on),
        _ => Err(invalid().into()),
    }
}

pub(super) fn lease(db: &mut Db<'_>, ticket: &[u8; 32]) -> Result<Lease, Failure> {
    let epoch = db.ready.store_epoch;
    let args = [Arg::Value(Bytes(ticket)), Arg::Value(Bytes(&epoch))];
    let mut found = None;
    db.query("eligibility", &args, |r| {
        let digest = |i| match r.get(i) {
            Some(Value::Null) => Ok(None),
            _ => bytes::<32>(&r, i).map(Some),
        };
        found = Some(Lease {
            revision: number(&r, 0)?,
            context: bytes(&r, 1)?,
            current: flag(&r, 2)?,
            split: flag(&r, 3)?,
            own: flag(&r, 4)?,
            fits: flag(&r, 5)?,
            prepared_on: digest(6)?,
            carried: digest(7)?,
            against: commit(text(&r, 8)?)?.ok_or_else(invalid)?,
            topic: named(text(&r, 9)?)?,
        });
        Ok(())
    })?;
    found.ok_or(Failure::MissingCandidate)
}

/// The unlanded result a candidate goes on, and the pack that holds it.
#[derive(Clone, Copy)]
pub(super) struct Link {
    topic: Name,
    ticket: [u8; 32],
    result: Id,
    pack: [u8; 32],
}

/// The PRs that have not landed which a candidate stands on, visited
/// downwards, and main's tip under the last of them; none if it does not
/// stand. One that main is under stands on no other.
fn under(
    db: &mut Db<'_>,
    lease: &Lease,
    mut visit: impl FnMut(Link) -> Result<(), Failure>,
) -> Result<Option<Id>, Failure> {
    let mut next;
    let mut at = lease;
    for _ in 0..MOST {
        if at.current {
            return Ok(Some(at.against));
        }
        let (true, Some(below), Some(pack)) = (at.own && at.fits, at.below(), at.carried) else {
            return Ok(None);
        };
        let result = at.against;
        next = self::lease(db, &below)?;
        visit(Link {
            topic: next.topic,
            ticket: below,
            result,
            pack,
        })?;
        at = &next;
    }
    Ok(None)
}

/// Main's tip under a candidate that stands, on main or on other PRs.
pub(super) fn main_under(db: &mut Db<'_>, lease: &Lease) -> Result<Option<Id>, Failure> {
    under(db, lease, |_| Ok(()))
}

/// Whether a candidate that main is not under stands on another PR's.
pub(super) fn stands(db: &mut Db<'_>, lease: &Lease) -> Result<bool, Failure> {
    Ok(!lease.current && main_under(db, lease)?.is_some())
}

/// Whether what a candidate goes on is or was main: it was prepared on main,
/// or the one below landed as it was prepared.
pub(super) fn was_main(db: &mut Db<'_>, lease: &Lease) -> Result<bool, Failure> {
    Ok(lease.prepared_on.is_none() || receive::main_tip(db, lease.against)?.is_some())
}

/// Store something about a candidate that stands: `then` makes the
/// transaction, whose first call refuses it if the candidate, or one it goes
/// on, no longer does.
pub(super) fn bound<T>(
    db: &mut Db<'_>,
    ticket: &[u8; 32],
    then: impl FnOnce(&mut Db<'_>, CallIn<'_>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let mut chain = [*ticket; MOST];
    let mut count = 1;
    let top = lease(db, ticket)?;
    let stands = under(db, &top, |link| {
        if let Some(next) = chain.get_mut(count) {
            *next = link.ticket;
        }
        count += 1;
        Ok(())
    })?;
    // The rows of a candidate never change, so neither does what lies below.
    let tickets = chain.each_ref().map(|ticket| Bytes(ticket));
    let (Some(_), Some(tickets)) = (stands, tickets.get(..count)) else {
        return Err(refs::Error::Stale.into());
    };
    let root = *tickets.last().ok_or_else(invalid)?;
    let epoch = db.ready.store_epoch;
    let args = [
        Arg::Array(tickets),
        Arg::Value(root),
        Arg::Value(Bytes(&epoch)),
    ];
    let guard = CallIn {
        statement: db.statement("guard_stack")?,
        args: &args,
    };
    then(db, guard)
}

/// The snapshot a candidate goes on, and the branch its index is cached under.
pub(super) fn target(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    format: Format,
    lease: &Lease,
) -> Result<(Head, Name), Failure> {
    let mut links: Vec<Link> = Vec::new();
    let stands = under(db, lease, |link| {
        td_alloc::push_in(admission, &mut links, link).map_err(short)
    })?;
    if stands.is_none() {
        return Err(refs::Error::Stale.into());
    }
    let mut head = branch(admission, db, format, MAIN)?.ok_or(Failure::MissingBranch)?;
    for link in links.iter().rev() {
        climb(admission, &mut head, link.result, link.pack)?;
    }
    match links.first() {
        Some(link) => Ok((head, link.topic)),
        None => Ok((head, named(MAIN)?)),
    }
}

/// Put one more unlanded result on a snapshot.
fn climb(
    admission: &impl Reservations,
    head: &mut Head,
    result: Id,
    pack: [u8; 32],
) -> Result<(), Failure> {
    td_alloc::push_in(admission, &mut head.bases, head.id).map_err(short)?;
    td_alloc::push_in(admission, &mut head.parts, pack).map_err(short)?;
    head.id = result;
    head.unlanded = true;
    Ok(())
}

/// The commits to put on a snapshot: a branch's after `floor` up to
/// `through`.
pub(super) struct Climb<'a> {
    pub(super) submission: &'a Head,
    pub(super) tip: td_git::Tip<'a>,
    pub(super) floor: Option<Id>,
    pub(super) through: Id,
    pub(super) who: Committer<'a>,
}

/// What a replay of a branch makes: its last commit, that one's tree and the
/// pack of what is new, which follows `header` in `bundle`.
struct Replayed {
    id: Id,
    tree: Id,
    bundle: Vec<u8>,
    header: usize,
}

impl Replayed {
    fn pack(&self) -> Result<&[u8], Failure> {
        Ok(self.bundle.get(self.header..).ok_or_else(invalid)?)
    }
}

impl Climb<'_> {
    /// Replay them onto `head`, whose index is cached under `from`.
    fn replay(
        &self,
        admission: &impl Reservations,
        objects: &Objects,
        head: &Head,
        from: &str,
    ) -> Result<Replayed, Failure> {
        let format = self.tip.format();
        let mut buf = [0; 64];
        let onto = td_git::Tip::from_ref(format, schedule::hex(&mut buf, head.id)?, from)
            .ok_or_else(invalid)?;
        let mut data = Vec::new();
        let (id, tree) = objects.inspect(admission, self.submission, self.tip, |topic| {
            objects.inspect(admission, head, onto, |target| {
                if let Some(id) = self.floor {
                    topic.replay_after(id)?;
                }
                let mut commits = Vec::new();
                topic.landing_series(target, self.through, self.who, &mut commits)?;
                let last = commits.last().ok_or_else(invalid)?;
                let commit = Commit::parse(format, &last.body).ok_or_else(invalid)?;
                topic.landing_bundle(target, self.through, self.who, last.id, &mut data)?;
                Ok((last.id, commit.tree))
            })
        })?;
        let mut buf = [0; 256];
        let header = td_git::pack::candidate_header(&mut buf, format, head.id, id)?;
        if !data.starts_with(header.as_bytes()) {
            return Err(invalid().into());
        }
        Ok(Replayed {
            id,
            tree,
            header: header.len(),
            bundle: data,
        })
    }

    /// Replay them onto `head`, whose index is cached under `from`, and make
    /// `head` the result, cached under `to`. Returns the result's tree.
    pub(super) fn onto(
        &self,
        admission: &(impl Reservations + Sync),
        objects: &Objects,
        head: &mut Head,
        from: &str,
        to: &str,
    ) -> Result<Id, Failure> {
        let made = self.replay(admission, objects, head, from)?;
        let mut buf = [0; 64];
        let id = schedule::hex(&mut buf, made.id)?;
        let tip = td_git::Tip::from_ref(self.tip.format(), id, to).ok_or_else(invalid)?;
        let (_, pack) = objects.put_unlanded(admission, head, from, tip, made.pack()?)?;
        climb(admission, head, made.id, pack.digest)?;
        Ok(made.tree)
    }
}

/// The replay that made a candidate.
fn again<'a>(ticket: &'a Ticket, submission: &'a Head) -> Result<Climb<'a>, Failure> {
    Ok(Climb {
        tip: checked_tip(ticket.format, &ticket.topic, &ticket.tip, submission)?,
        submission,
        floor: Some(ticket.source),
        through: ticket.through,
        who: Committer::parse(&ticket.who).ok_or_else(invalid)?,
    })
}

/// Read a branch's unlanded result, which is made in memory: nothing is
/// stored of it.
pub(super) fn inspect_result<A: Reservations, T>(
    admission: &A,
    ticket: &Ticket,
    selected: &Selected,
    inspect: impl FnOnce(&mut Reader<'_, A>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let (objects, target) = (&selected.objects, &selected.target);
    let from = ticket.onto.as_str();
    let made = again(ticket, &selected.submission)?
        .replay(admission, objects, target, from)
        .map_err(remade)?;
    if made.id != ticket.result {
        return Err(Failure::CandidateMismatch);
    }
    let mut buf = [0; 64];
    let id = schedule::hex(&mut buf, made.id)?;
    let tip = td_git::Tip::from_ref(ticket.format, id, &ticket.topic).ok_or_else(invalid)?;
    objects.inspect_over(admission, (target, from), tip, made.pack()?, inspect)
}

/// A branch's unlanded result as a snapshot another PR goes on, and the pack
/// that holds it over what the branch itself goes on.
pub(super) fn result(
    admission: &(impl Reservations + Sync),
    ticket: &Ticket,
    selected: Selected,
) -> Result<(Head, Name, [u8; 32]), Failure> {
    let Selected {
        objects,
        submission,
        target: mut head,
    } = selected;
    let to = named(&ticket.topic)?;
    again(ticket, &submission)?
        .onto(
            admission,
            &objects,
            &mut head,
            ticket.onto.as_str(),
            to.as_str(),
        )
        .map_err(remade)?;
    if head.id != ticket.result {
        return Err(Failure::CandidateMismatch);
    }
    let pack = *head.parts.last().ok_or_else(invalid)?;
    Ok((head, to, pack))
}

/// A replay that gave a candidate once and now fails is another replay, not
/// a conflict of the PR on top.
fn remade(e: Failure) -> Failure {
    match e {
        Failure::Conflict(..)
        | Failure::ExtraHeaders(_)
        | Failure::NoSelection
        | Failure::Pack(td_git::pack::Error::NonLinear) => Failure::CandidateMismatch,
        e => e,
    }
}

/// Write what `main` lacks of a candidate on another PR as a Git bundle: the
/// commits of the PRs below, then its own.
pub(super) fn bundle(
    admission: &(impl Reservations + Sync),
    objects: &Objects,
    main: Id,
    (ticket, selected): (Ticket, Selected),
    mut out: impl Write,
) -> Result<(), Failure> {
    let (head, name, _) = result(admission, &ticket, selected)?;
    let format = ticket.format;
    let mut buf = [0; 64];
    let tip = td_git::Tip::from_ref(format, schedule::hex(&mut buf, head.id)?, name.as_str())
        .ok_or_else(invalid)?;
    let mut data = Vec::new();
    let sent = objects.inspect(admission, &head, tip, |r| {
        Ok(r.export_missing(&[main], true, &mut data)?)
    })?;
    sent.ok_or(Failure::Pack(td_git::pack::Error::Limit))?;
    let mut buf = [0; 256];
    let header = td_git::pack::candidate_header(&mut buf, format, main, head.id)?;
    out.write_all(header.as_bytes())?;
    out.write_all(&data)?;
    Ok(out.flush()?)
}
