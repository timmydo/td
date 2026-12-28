//! Agents' PRs that main's policy approves (DESIGN.md, "Approval by the
//! policy"): the landing pass gives and ends those standing approvals.
use super::policy::{rules, Rules};
use super::*;

/// Who gave such an approval. No person has this name.
pub(in super::super) const ACTOR: &str = "policy";

/// Why a candidate waits for the owner's own approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum Asks {
    Kept,
    Link,
    Unread,
    Pusher,
    Owner,
    Fix,
    Taken,
    Many,
}

impl Asks {
    const ALL: &[(Self, &str, &str)] = &[
        (Self::Kept, "kept", "it touches "),
        (
            Self::Link,
            "link",
            "it adds or changes a symbolic link or a submodule",
        ),
        (
            Self::Unread,
            "unread",
            "the forge could not list all it changes",
        ),
        (
            Self::Pusher,
            "pusher",
            "no agent that may write it pushed it",
        ),
        (
            Self::Owner,
            "owner",
            "an approval of this branch ended or the owner sent it back before",
        ),
        (
            Self::Fix,
            "fix",
            "the owner asked for a fix, so the policy does not approve it any more",
        ),
        (Self::Taken, "taken", "it has commits of another PR"),
        (
            Self::Many,
            "many",
            "it has too many commits to compare with other PRs",
        ),
    ];

    fn row(self) -> (&'static str, &'static str) {
        let row = Self::ALL.iter().find(|(asks, ..)| *asks == self);
        row.map_or(("", ""), |&(_, word, why)| (word, why))
    }
}

/// What a page or a command says of a PR that waits for the owner, as the
/// landing pass left it. It decides nothing.
pub(in super::super) struct Waiting {
    asks: Asks,
    /// The policy's entries that it touches, a line each.
    kept: Vec<u8>,
}

impl Waiting {
    pub(in super::super) fn read(
        admission: &impl Reservations,
        path: &Path,
        ticket: &[u8; 32],
    ) -> Result<Option<Self>, Failure> {
        match notes::ASKS.read(admission, path, ticket) {
            Ok(text) => Ok(text.and_then(Self::parse)),
            Err(e) if short(&e) => Err(e),
            // One that cannot be read says nothing.
            Err(_) => Ok(None),
        }
    }

    fn parse(mut text: Vec<u8>) -> Option<Self> {
        let end = text.iter().position(|b| *b == b'\n')?;
        let word = text.get(..end)?;
        let &(asks, ..) = Asks::ALL.iter().find(|(_, w, _)| w.as_bytes() == word)?;
        text.drain(..=end);
        std::str::from_utf8(&text).ok()?;
        ((asks == Asks::Kept) != text.is_empty()).then_some(Self { asks, kept: text })
    }

    pub(in super::super) fn why(&self) -> &'static str {
        self.asks.row().1
    }

    pub(in super::super) fn kept(&self) -> impl Iterator<Item = &str> {
        std::str::from_utf8(&self.kept).unwrap_or_default().lines()
    }
}

/// What the process that lands knows of the open PRs' candidates. It is
/// kept nowhere else, so that nothing lost or damaged approves one.
#[derive(Default)]
pub(in super::super) struct Judged {
    list: Vec<Judgment>,
    /// The policy approves nothing, and the notes of when it did are gone.
    cleared: bool,
}

struct Judgment {
    ticket: [u8; 32],
    revision: u64,
    listed: bool,
    rules: Id,
    /// The main whose policy the latest pass read.
    main: Id,
    /// What it changes that is the owner's, once that was looked at.
    changed: Option<Option<(Asks, Vec<u8>)>>,
    past: Past,
    /// Whether the latest pass found that the policy approves it.
    free: bool,
    /// What the owner said was looked at while the policy's approval stood.
    /// What they say later is of that approval, and ends or holds it.
    heard: bool,
    /// What its note says, once this process wrote or removed that.
    noted: Option<Option<Asks>>,
}

/// What a pass found in the branch's pushes and need not look for again while
/// its newest push stays: nobody can hold an earlier one or let it go, and
/// what the owner decided stays decided. An approval is given, and what it
/// approves lands, on a look at them all.
#[derive(Default)]
struct Past {
    /// Whether the owner holds an earlier push.
    held: Option<bool>,
    /// The owner decided on a push.
    decided: bool,
}

impl Past {
    /// Whether the owner holds a push, by a walk of the earlier ones and a look at
    /// the newest.
    fn held<D>(
        &mut self,
        db: &mut D,
        earlier: impl FnOnce(&mut D) -> Result<bool, Failure>,
        newest: impl FnOnce(&mut D) -> Result<bool, Failure>,
    ) -> Result<bool, Failure> {
        let earlier = match self.held {
            Some(held) => held,
            None => {
                let held = earlier(db)?;
                self.held = Some(held);
                held
            }
        };
        Ok(earlier || newest(db)?)
    }

    /// Whether the owner decided on a push, by a walk of them all.
    fn decided(&mut self, walk: impl FnOnce() -> Result<bool, Failure>) -> Result<bool, Failure> {
        self.decided = self.decided || walk()?;
        Ok(self.decided)
    }
}

impl Judged {
    /// Whether the policy approves this very candidate, in the snapshot that
    /// says it is to land: by the latest pass, and still.
    pub(super) fn stands(
        &self,
        admission: &impl Reservations,
        db: &mut Db<'_>,
        topic: &str,
        ticket: &[u8; 32],
    ) -> Result<bool, Failure> {
        let known = self.list.iter().find(|j| j.ticket == *ticket && j.free);
        let Some(known) = known else {
            return Ok(false);
        };
        let push = Push {
            topic,
            revision: known.revision,
            ticket,
            listed: known.listed,
        };
        let past = &mut Past::default();
        Ok(look(admission, db, &known.main, push, known.asks(), past, true)?.is_none())
    }

    fn entry(
        &mut self,
        admission: &impl Reservations,
        case: &Case,
        rules: &Rules,
    ) -> Result<&mut Judgment, Failure> {
        let at = self.list.iter().position(|j| j.ticket == case.ticket);
        let at = at.unwrap_or(self.list.len());
        if at == self.list.len() {
            let judgment = Judgment {
                ticket: case.ticket,
                revision: case.revision,
                listed: case.listed,
                rules: rules.id,
                main: rules.main,
                changed: None,
                past: Past::default(),
                free: false,
                heard: false,
                noted: None,
            };
            td_alloc::push_in(admission, &mut self.list, judgment)
                .map_err(|_| refs::Error::Allocation)?;
        }
        let known = self.list.get_mut(at).ok_or_else(invalid)?;
        // Until this look is through, nothing lands by an earlier one.
        (known.main, known.listed, known.free) = (rules.main, case.listed, false);
        Ok(known)
    }
}

impl Judgment {
    fn asks(&self) -> Option<Asks> {
        self.changed.iter().flatten().map(|(asks, _)| *asks).next()
    }
}

/// A candidate as judged, of a branch's newest push.
#[derive(Clone, Copy)]
struct Push<'a> {
    topic: &'a str,
    revision: u64,
    ticket: &'a [u8; 32],
    /// The forge knows which of its commits other PRs have. One that is
    /// listed stays so.
    listed: bool,
}

/// An open PR that the owner has not approved in person.
struct Case {
    topic: String,
    revision: u64,
    ticket: [u8; 32],
    listed: bool,
    result: Id,
    /// The policy's approval, and whether the owner holds it.
    given: Option<([u8; 32], bool)>,
}

impl Case {
    fn judged(&self) -> Push<'_> {
        Push {
            topic: &self.topic,
            revision: self.revision,
            ticket: &self.ticket,
            listed: self.listed,
        }
    }
}

/// Them all, each with a current candidate of the whole push.
fn cases(admission: &impl Reservations, db: &mut Db<'_>) -> Result<Vec<Case>, Failure> {
    let short = |_| refs::Error::Allocation;
    let given = all(admission, db)?;
    let mut open: Vec<(String, u64)> = Vec::new();
    db.query("queue", &[], |r| {
        let name = text(&r, 0)?;
        let by = given.iter().find(|c| c.topic == name);
        let policy = by.is_some_and(Consent::by_policy);
        if (policy || by.is_none()) && text(&r, 4)? == "pending" && !is_draft(name) {
            let name = td_alloc::string_in(admission, name).map_err(short)?;
            td_alloc::push_in(admission, &mut open, (name, number(&r, 1)?)).map_err(short)?;
        }
        Ok::<_, Failure>(())
    })?;
    let mut unlisted: Vec<[u8; 32]> = Vec::new();
    db.query("unlooked", &[], |r| {
        td_alloc::push_in(admission, &mut unlisted, bytes::<32>(&r, 0)?).map_err(short)?;
        Ok::<_, Failure>(())
    })?;
    let mut list = Vec::new();
    for (topic, revision) in open {
        let mut ticket = None;
        db.query("prepared_ticket", &[Arg::Value(Text(&topic))], |r| {
            ticket = Some(bytes::<32>(&r, 0)?);
            Ok::<_, Failure>(())
        })?;
        let Some(ticket) = ticket else {
            continue;
        };
        // What the owner decided on or selected is theirs, and one that is
        // replayed first is judged after that.
        let state = read_status(db, &ticket)?.1;
        if matches!(state, "stale" | "landed" | "approved" | "overridden")
            || stack::overtaken(db, &ticket)?
        {
            continue;
        }
        let mut result = None;
        db.query("ticket", &[Arg::Value(Bytes(&ticket))], |r| {
            if text(&r, 1)? == text(&r, 2)? {
                let id = text(&r, 4)?;
                result = Id::from_hex(Format::Sha1, id).or(Id::from_hex(Format::Sha256, id));
            }
            Ok::<_, Failure>(())
        })?;
        let Some(result) = result else {
            continue;
        };
        let given = given.iter().find(|c| c.topic == topic);
        let case = Case {
            given: given.map(|c| (c.id, c.kept_out)),
            topic,
            revision,
            listed: !unlisted.contains(&ticket),
            ticket,
            result,
        };
        td_alloc::push_in(admission, &mut list, case).map_err(short)?;
    }
    Ok(list)
}

/// Whether an agent that may still write the branch made its newest push.
fn pushed(admission: &impl Reservations, db: &mut Db<'_>, case: Push<'_>) -> Result<bool, Failure> {
    let (format, _) = current(db)?;
    let mut by: Option<SmallText<64>> = None;
    let mut first = true;
    let after = case.revision.checked_sub(1).ok_or_else(invalid)?;
    db.query("agent_pushes", &[Arg::Value(Uint(after))], |r| {
        if std::mem::take(&mut first) && number(&r, 0)? == case.revision {
            by = Some(SmallText::copy(text(&r, 1)?).ok_or_else(invalid)?);
        }
        Ok::<_, Failure>(())
    })?;
    let Some(by) = by else {
        return Ok(false);
    };
    match ssh::authorized(db, admission, by.as_str(), format) {
        Ok((grant, _)) => Ok(receive::covers(&grant, case.topic)),
        Err(Failure::AccessDenied) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether `says` is true of a push of the branch. Only a landing of the
/// whole branch makes other work of what is pushed under its name later, not
/// its removal, which an agent can do.
fn any_push(
    db: &mut Db<'_>,
    case: Push<'_>,
    says: impl Fn(&mut Db<'_>, u64) -> Result<bool, Failure>,
) -> Result<bool, Failure> {
    let topic = Arg::Value(Text(case.topic));
    let (mut after, mut at) = (0, case.revision);
    loop {
        let mut end = None;
        db.query("branch_began", &[topic, Arg::Value(Uint(at))], |r| {
            end = Some(number(&r, 0)?);
            Ok::<_, Failure>(())
        })?;
        let Some(before) = end.and_then(|g: u64| g.checked_sub(1)) else {
            break;
        };
        at = before.saturating_add(1);
        let mut landed = false;
        db.query("branch_ended", &[topic, Arg::Value(Uint(before))], |r| {
            landed = stack::flag(&r, 2)?;
            Ok::<_, Failure>(())
        })?;
        if landed {
            after = at;
            break;
        }
    }
    loop {
        // What `submissions` returns at most.
        let (mut pushes, mut count) = ([0; 64], 0);
        db.query("submissions", &[topic, Arg::Value(Uint(after))], |r| {
            *pushes.get_mut(count).ok_or_else(invalid)? = number(&r, 0)?;
            count += 1;
            Ok::<_, Failure>(())
        })?;
        for &push in pushes.iter().take(count) {
            after = push;
            if says(db, push)? {
                return Ok(true);
            }
        }
        if count < pushes.len() {
            return Ok(false);
        }
    }
}

/// Whether the owner decided on a push, or an approval of it ended otherwise
/// than by a landing or by the policy.
fn decided(db: &mut Db<'_>, push: u64) -> Result<bool, Failure> {
    let epoch = db.ready.store_epoch;
    let mut spoken = false;
    let push = Arg::Value(Uint(push));
    db.query("review_history", &[push, Arg::Value(Uint(0))], |_| {
        spoken = true;
        Ok::<_, Failure>(())
    })?;
    let mut plan = Some(([0; 32], u64::MAX));
    while let Some((_, sequence)) = plan.take() {
        db.query("earlier_plan", &[push, Arg::Value(Uint(sequence))], |r| {
            plan = Some((bytes::<32>(&r, 0)?, number(&r, 2)?));
            Ok::<_, Failure>(())
        })?;
        let Some((ticket, _)) = &plan else {
            break;
        };
        db.query("consents_on", &[Arg::Value(Bytes(ticket))], |r| {
            let by_policy = text(&r, 0)? == ACTOR;
            spoken |= match text(&r, 2)? {
                "landed" | "replaced" => false,
                // Not `ON_HOLD`: the owner put it there.
                "canceled" => !matches!(text(&r, 3)?, ACTOR | BY_OWNERS),
                // From before a store restore.
                "-" => !by_policy && bytes::<16>(&r, 5)? != epoch,
                _ => true,
            };
            Ok::<_, Failure>(())
        })?;
    }
    Ok(spoken)
}

/// Whether a candidate has commits of other PRs, by the forge's list.
fn takes(db: &mut Db<'_>, ticket: &[u8; 32]) -> Result<bool, Failure> {
    let mut taken = false;
    let args = [Arg::Value(Bytes(ticket)), Arg::Value(Bytes(&[0; 32]))];
    db.query("taken_over", &args, |_| {
        taken = true;
        Ok::<_, Failure>(())
    })?;
    Ok(taken)
}

/// All that a candidate touches: against what it goes on, with each of its
/// commits, and as pushed, before main had any of it.
fn touched(
    admission: &impl Reservations,
    path: &Path,
    token: &[u8; 32],
) -> Result<Vec<u8>, Failure> {
    let (ticket, selected, ()) = Ticket::view(admission, path, token, |_, _, _| Ok(()))?;
    ticket.pair(selected)?.inspect(admission, |topic, onto| {
        let (mut raw, _) = changes(&ticket, topic, onto)?;
        topic.diff_paths(ticket.source, &mut raw)?;
        Ok(raw)
    })
}

/// Each raw change, a line and a path that end in NUL each. Before those of
/// a commit is its ID; None is what is none of these.
fn each(raw: &[u8]) -> impl Iterator<Item = Option<(&[u8], &[u8])>> {
    let mut words = raw.strip_suffix(b"\0").unwrap_or(raw).split(|b| *b == 0);
    std::iter::from_fn(move || {
        let word = words.find(|word| !word.iter().all(u8::is_ascii_hexdigit))?;
        let path = words.next().filter(|_| word.starts_with(b":"));
        Some(path.map(|path| (word, path)))
    })
}

/// What of raw changes is the owner's, with the entries that say so.
fn sift(
    admission: &impl Reservations,
    rules: &Rules,
    raw: &[u8],
) -> Result<Option<(Asks, Vec<u8>)>, Failure> {
    let (mut kept, mut link) = (Vec::new(), false);
    for change in each(raw) {
        let (change, path) = change.ok_or_else(invalid)?;
        // The mode it leaves: a link's or a submodule's.
        let mode = change.split(|b| *b == b' ').nth(1);
        link |= matches!(mode, Some(b"120000" | b"160000"));
        if let Some(entry) = rules.keeps(path) {
            let known = |line: &[u8]| line == entry.as_bytes();
            if !kept.split(|b| *b == b'\n').any(known) {
                for part in [entry.as_bytes(), b"\n"] {
                    td_alloc::extend_from_slice_in(admission, &mut kept, part)
                        .map_err(|_| refs::Error::Allocation)?;
                }
            }
        }
    }
    Ok(if !kept.is_empty() {
        Some((Asks::Kept, kept))
    } else {
        link.then_some((Asks::Link, kept))
    })
}

/// What keeps a candidate with the owner, all as one snapshot has it. What it
/// changes never changes, so `changed` is what was found of that; the rest
/// can come about at any time, but for what `past` has. What the owner said
/// counts if `hear`. Stale where main or the branch's candidate is not the one
/// judged any more.
fn look(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    main: &Id,
    case: Push<'_>,
    changed: Option<Asks>,
    past: &mut Past,
    hear: bool,
) -> Result<Option<Asks>, Failure> {
    let (format, _) = current(db)?;
    let tip = branch(admission, db, format, MAIN)?.map(|head| head.id);
    if tip != Some(*main) || opinion::prepared(db, case.topic)? != Some(*case.ticket) {
        return Err(refs::Error::Stale.into());
    }
    if !pushed(admission, db, case)? {
        return Ok(Some(Asks::Pusher));
    }
    // An agent's hold is no word of the owner's.
    let earlier = |db: &mut Db<'_>| {
        any_push(db, case, |db, push| {
            Ok(push < case.revision && opinion::remarks::held_by_owner(db, push)?)
        })
    };
    // Without a push after it, the owner can still lift it.
    let newest = |db: &mut Db<'_>| opinion::remarks::held_by_owner(db, case.revision);
    if past.held(db, earlier, newest)? {
        return Ok(Some(Asks::Fix));
    }
    if !case.listed {
        return Ok(Some(Asks::Many));
    }
    if takes(db, case.ticket)? {
        return Ok(Some(Asks::Taken));
    }
    if changed.is_some() {
        return Ok(changed);
    }
    let spoken = hear && past.decided(|| any_push(db, case, decided))?;
    Ok(spoken.then_some(Asks::Owner))
}

/// What it changes that is the owner's.
fn changed(
    admission: &impl Reservations,
    path: &Path,
    rules: &Rules,
    case: &Case,
) -> Result<Option<(Asks, Vec<u8>)>, Failure> {
    let raw = touched(admission, path, &case.ticket);
    match raw.and_then(|raw| sift(admission, rules, &raw)) {
        Ok(found) => Ok(found),
        // Another candidate has its place, or the next pass may read it.
        Err(e) if !waits(&e) || short(&e) => Err(e),
        Err(e) => {
            if !matches!(e, Failure::Pack(Error::Limit | Error::Exceeds(_))) {
                report(&case.topic, "listing the changes of", &e);
            }
            Ok(Some((Asks::Unread, Vec::new())))
        }
    }
}

/// End every approval by the policy, whatever its branch's candidate is and
/// be it on hold: a forge that does not know them takes one for the owner's.
fn end_all(
    admission: &impl Reservations,
    path: &Path,
    out: &mut impl Write,
) -> Result<(), Failure> {
    let given = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        let mut given = Vec::new();
        db.query("standing", &[], |r| {
            let consent = Consent::read(admission, &r, &epoch)?;
            if let Some(consent) = consent.filter(Consent::by_policy) {
                td_alloc::push_in(admission, &mut given, consent)
                    .map_err(|_| refs::Error::Allocation)?;
            }
            Ok::<_, Failure>(())
        })?;
        Ok(given)
    })?;
    for consent in &given {
        let Consent { id, topic, .. } = consent;
        // The owner's hold keeps the policy away also once it is back.
        let done = match consent.kept_out {
            true => cancel(path, id, ON_HOLD),
            false => withdraw(path, id),
        };
        match done {
            Ok(()) => writeln!(out, "asks {topic}")?,
            Err(e) => go_on(topic, e)?,
        }
    }
    Ok(())
}

/// Fail, or leave the branch to the next pass.
fn go_on(topic: &str, e: Failure) -> Result<(), Failure> {
    if jobs::fatal(&e) {
        return Err(e);
    }
    // Else a push, a landing or a decision came first.
    if waits(&e) {
        report(topic, "judging", &e);
    }
    Ok(())
}

/// Approve every open PR that main's policy says is the owner's no more, and
/// end the policy's approval of one that is again. An approval that the owner
/// gave, and one that they hold, stay as they are.
pub(super) fn approve(
    admission: &impl Reservations,
    path: &Path,
    judged: &mut Judged,
    out: &mut impl Write,
) -> Result<(), Failure> {
    // Without a valid policy nothing lands, and no approval changes.
    let Some(rules) = rules(admission, path)? else {
        judged.list.clear();
        return Ok(());
    };
    if !rules.agents() {
        judged.list.clear();
        // What the notes say is no longer why a PR waits.
        if !judged.cleared {
            match notes::ASKS.clear_all(path) {
                Ok(()) => judged.cleared = true,
                Err(e) => {
                    let mut err = io::stderr().lock();
                    let _ =
                        err.write_all(b"td-forge: notes on what waits for the owner not removed: ");
                    let _ = crate::report(&e, &mut err);
                }
            }
        }
        return end_all(admission, path, out);
    }
    judged.cleared = false;
    let cases = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| cases(admission, db))
    })?;
    let stands = |j: &Judgment| j.rules == rules.id && cases.iter().any(|c| c.ticket == j.ticket);
    judged.list.retain(stands);
    for case in &cases {
        if let Err(e) = one(admission, path, &rules, case, judged, out) {
            go_on(&case.topic, e)?;
        }
    }
    Ok(())
}

/// End an approval by the policy, unless the owner holds it by now: only one
/// that is not on hold can be put there, in the same transaction.
fn withdraw(path: &Path, id: &[u8; 32]) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        let hold = CallIn {
            statement: db.statement("hold_consent")?,
            args: &[Arg::Value(Bytes(id)), Arg::Value(Bytes(&epoch))],
        };
        let cancel = CallIn {
            statement: db.statement("cancel_consent")?,
            args: &[
                Arg::Value(Bytes(id)),
                Arg::Value(Text(ACTOR)),
                Arg::Value(Uint(checks::timestamp_ms())),
            ],
        };
        db.txn(&[hold, cancel]).map(|_| ())
    })
}

/// End the policy's approval, if there is one that the owner does not hold.
fn end(path: &Path, case: &Case, out: &mut impl Write) -> Result<(), Failure> {
    if let Some((id, false)) = &case.given {
        withdraw(path, id)?;
        writeln!(out, "asks {}", case.topic)?;
    }
    Ok(())
}

fn one(
    admission: &impl Reservations,
    path: &Path,
    rules: &Rules,
    case: &Case,
    judged: &mut Judged,
    out: &mut impl Write,
) -> Result<(), Failure> {
    let known = judged.entry(admission, case, rules)?;
    let heard = case.given.is_some() && known.heard;
    let look = |found, past: &mut Past, hear| {
        connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            db.snapshot(|db| look(admission, db, &rules.main, case.judged(), found, past, hear))
        })
    };
    let hear = !heard && known.changed.is_some();
    let mut asks = look(known.asks(), &mut known.past, hear)?;
    if asks.is_none() && known.changed.is_none() {
        known.changed = Some(changed(admission, path, rules, case)?);
        // That can take long, and nothing is approved on an old look.
        asks = look(known.asks(), &mut known.past, !heard)?;
    }
    known.heard = case.given.is_some() && asks.is_none();
    if let Some(asks) = asks {
        // One of an earlier month goes when another is written.
        let there = || notes::ASKS.has(&directory(path)?, &case.ticket);
        if known.noted != Some(Some(asks)) || !there().unwrap_or(false) {
            let kept = known.changed.iter().flatten().next();
            let kept = kept.filter(|_| asks == Asks::Kept);
            let kept = kept.map_or(&b""[..], |(_, kept)| kept);
            match note(admission, path, case, asks, kept) {
                Ok(()) => known.noted = Some(Some(asks)),
                Err(e) => report(&case.topic, "noting what keeps", &e),
            }
        }
        return end(path, case, out);
    }
    known.free = true;
    if known.noted != Some(None) {
        // Of an earlier pass, whose reason is gone.
        match notes::ASKS.clear(path, &case.ticket) {
            Ok(()) => known.noted = Some(None),
            Err(e) => report(&case.topic, "removing the note of", &e),
        }
    }
    if case.given.is_some() {
        return Ok(());
    }
    let mut hex = [0; 64];
    let result = schedule::hex(&mut hex, case.result)?;
    let still = |db: &mut Db<'_>| match self::look(
        admission,
        db,
        &rules.main,
        case.judged(),
        None,
        &mut Past::default(),
        true,
    )? {
        None => Ok(()),
        Some(_) => Err(refs::Error::Stale.into()),
    };
    if let Ok(given) = create(admission, path, &case.ticket, result, ACTOR, still)? {
        if !given.stands {
            writeln!(out, "approved {}", case.topic)?;
        }
    }
    Ok(())
}

/// Leave for the pages why a PR waits for the owner. Without it they say
/// less, and it still waits.
fn note(
    admission: &impl Reservations,
    path: &Path,
    case: &Case,
    asks: Asks,
    kept: &[u8],
) -> Result<(), Failure> {
    let mut text = Vec::new();
    for part in [asks.row().0.as_bytes(), b"\n", kept] {
        td_alloc::extend_from_slice_in(admission, &mut text, part)
            .map_err(|_| refs::Error::Allocation)?;
    }
    notes::ASKS.keep(path, &case.ticket, &text)
}

/// As the end of a command's line.
impl std::fmt::Display for Waiting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the owner decides, since {}", self.why())?;
        for (n, entry) in self.kept().enumerate() {
            write!(f, "{}{entry}", if n == 0 { "" } else { ", " })?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_note_says_why_a_pr_waits() {
        let read = |text: &[u8]| {
            let found = Waiting::parse(text.to_vec());
            found.map(|w| (w.asks, w.kept().map(str::to_owned).collect::<Vec<_>>()))
        };
        for &(asks, word, why) in Asks::ALL {
            assert!(!why.is_empty() && asks.row() == (word, why));
            if asks != Asks::Kept {
                let note = format!("{word}\n");
                assert_eq!(read(note.as_bytes()), Some((asks, Vec::new())));
                assert_eq!(read(word.as_bytes()), None);
            }
        }
        let two = vec!["a/".to_owned(), "b c".to_owned()];
        assert_eq!(read(b"kept\na/\nb c\n"), Some((Asks::Kept, two)));
        for bad in [
            &b""[..],
            b"\n",
            b"kept\n",
            b"free\n",
            b"link\na\n",
            b"kept\n\xff\n",
        ] {
            assert_eq!(read(bad), None, "{bad:?}");
        }
    }

    /// Only what can still change is looked for again.
    #[test]
    fn the_past_of_a_push_is_walked_once() {
        let never = |_: &mut u32| -> Result<bool, Failure> { Err(invalid().into()) };
        let is = |found: Result<bool, Failure>| found.ok().unwrap();
        for earlier in [false, true] {
            let (mut past, mut walks) = (Past::default(), 0);
            let walk = |walks: &mut u32| {
                *walks += 1;
                Ok(earlier)
            };
            assert_eq!(is(past.held(&mut walks, walk, |_| Ok(false))), earlier);
            assert_eq!(walks, 1);
            // The newest can be held and let go at any time.
            for newest in [true, false] {
                let held = past.held(&mut walks, never, |_| Ok(newest));
                assert_eq!(is(held), earlier || newest);
            }
        }
        let mut past = Past::default();
        assert!(!is(past.decided(|| Ok(false))));
        assert!(past.decided(|| Err(invalid().into())).is_err());
        assert!(is(past.decided(|| Ok(true))));
        assert!(is(past.decided(|| never(&mut 0))));
        // A failed walk is no answer.
        let mut past = Past::default();
        let failed = past.held(&mut 0, |_| Err(invalid().into()), |_| Ok(false));
        assert!(failed.is_err() && past.held.is_none());
    }

    #[test]
    fn every_raw_change_is_looked_at() {
        let id = "ab".repeat(20);
        let rules = Rules::of("auto-land 1\nkeep k/\nkeep one\n");
        let sift = |changes: &[&str]| {
            let raw: String = changes.iter().map(|word| format!("{word}\0")).collect();
            let found = sift(&td_alloc::Alloc::UNLIMITED, &rules, raw.as_bytes());
            found
                .map_err(|_| ())
                .map(|found| found.map(|(asks, kept)| (asks, String::from_utf8(kept).unwrap())))
        };
        let kept = |names: &str| Ok(Some((Asks::Kept, names.to_owned())));
        let edit = format!(":100644 100644 {id} {id} M");
        let link = format!(":100644 120000 {id} {id} T");
        let unlink = format!(":120000 100644 {id} {id} T");
        let module = format!(":000000 160000 {id} {id} A");
        assert_eq!(sift(&[]), Ok(None));
        assert_eq!(sift(&[&edit, "a", &id, &edit, "a", &id]), Ok(None));
        // In any commit, each entry once, and before a link.
        assert_eq!(sift(&[&edit, "a", &id, &id, &edit, "one"]), kept("one\n"));
        let both = [&edit, "k/a", &id, &link, "k/b", &edit, "one", &id];
        assert_eq!(sift(&both), kept("k/\none\n"));
        for change in [&link, &module] {
            let found = Ok(Some((Asks::Link, String::new())));
            assert_eq!(sift(&[&id, change, "a"]), found);
        }
        assert_eq!(sift(&[&unlink, "a"]), Ok(None));
        // A path that looks like an ID or a change is a path.
        assert_eq!(sift(&[&edit, "ab", &edit, "one"]), kept("one\n"));
        assert_eq!(sift(&[&edit, ":a", &edit, "one"]), kept("one\n"));
        for bad in [&["x", "one"][..], &[&edit], &[&edit, "a", "one"]] {
            assert_eq!(sift(bad), Err(()), "{bad:?}");
        }
    }

    #[test]
    fn a_candidate_is_free_only_once_it_was_judged() {
        let all = td_alloc::Alloc::UNLIMITED;
        let mut judged = Judged::default();
        let (a, b) = ([1; 32], [2; 32]);
        let rules = Rules::of("auto-land 1\napprove-agents\n");
        let case = |ticket| Case {
            topic: "refs/heads/work/a".into(),
            revision: 1,
            ticket,
            listed: true,
            result: rules.id,
            given: None,
        };
        for ticket in [a, b, a] {
            let known = judged.entry(&all, &case(ticket), &rules).ok().unwrap();
            assert!(!known.free);
            known.free = true;
        }
        // Each pass judges it anew.
        assert!(!judged.entry(&all, &case(a), &rules).ok().unwrap().free);
        assert_eq!(judged.list.len(), 2);
    }
}
