//! What the owner and agents say of a PR, and their holds on a push until it
//! is fixed (DESIGN.md, "Comments on a PR").
use super::*;

/// What one page lists: so many comments, of so much text in all, but always
/// one. What is left is behind a link.
const PAGE: usize = 32;
const PAGE_TEXT: u64 = MAX_TEXT as u64;
/// Above every comment's number.
const WHOLE: u64 = i64::MAX as u64;
/// The longest branch name, with room to spare.
const NAME: usize = 256;
/// How often a comment is tried that others came before.
pub(super) const RACES: usize = 16;

/// Where a page of a PR begins: at a push, before its comment `ordinal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) struct At {
    pub(in super::super) revision: u64,
    pub(in super::super) ordinal: u64,
}

impl At {
    pub(in super::super) fn push(revision: u64) -> Self {
        Self {
            revision,
            ordinal: WHOLE,
        }
    }

    pub(in super::super) fn parse(s: &str) -> Result<Self, Failure> {
        let Some((revision, ordinal)) = s.split_once('.') else {
            return Ok(Self::push(revision_number(s)?));
        };
        Ok(Self {
            revision: revision_number(revision)?,
            ordinal: revision_number(ordinal)?,
        })
    }

    /// Whether it leaves out none of the push's comments.
    fn whole(self) -> bool {
        self.ordinal == WHOLE
    }
}

impl std::fmt::Display for At {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.revision)?;
        if !self.whole() {
            write!(f, ".{}", self.ordinal)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum Hold {
    None,
    Held,
    Lifted,
    /// The owner said with it that they accept the push despite its reviews.
    /// Whether that counts is the gate's to say: `Remark::counts`.
    SaysAccepted,
    /// They did, and took that back.
    TakenBack,
}

/// One comment, without its text.
pub(in super::super) struct Remark {
    pub(in super::super) at: At,
    pub(in super::super) author: SmallText<64>,
    /// The owner's, on the site or as the operator, or else an agent's.
    pub(in super::super) owner: bool,
    pub(in super::super) at_ms: u64,
    pub(in super::super) hold: Hold,
    digest: [u8; 32],
    size: u64,
}

impl Remark {
    fn read(r: &td_db_client::wire::Row<'_>) -> Result<Self, Failure> {
        Ok(Self {
            at: At {
                revision: number(r, 0)?,
                ordinal: number(r, 1)?,
            },
            author: SmallText::copy(text(r, 2)?).ok_or_else(invalid)?,
            owner: flag(r, 3)?,
            digest: bytes(r, 4)?,
            size: number(r, 5)?,
            at_ms: number(r, 6)?,
            hold: match (text(r, 7)?, flag(r, 8)?) {
                ("none", false) => Hold::None,
                ("held", false) => Hold::Held,
                ("lifted", false) => Hold::Lifted,
                ("accept", true) => Hold::SaysAccepted,
                ("lifted", true) => Hold::TakenBack,
                _ => return Err(invalid().into()),
            },
        })
    }

    #[cfg(test)]
    pub(in super::super) fn of(revision: u64, at_ms: u64, ordinal: u64) -> Self {
        Self {
            at: At { revision, ordinal },
            author: SmallText::default(),
            owner: false,
            digest: [0; 32],
            size: 1,
            at_ms,
            hold: Hold::None,
        }
    }

    pub(in super::super) fn load(
        &self,
        admission: &impl Reservations,
        objects: &Objects,
    ) -> Result<Vec<u8>, Failure> {
        let size = usize::try_from(self.size).map_err(|_| invalid())?;
        reports::load(
            admission,
            objects.external(),
            &self.digest,
            size.min(MAX_TEXT),
        )
    }

    pub(in super::super) fn by(&self) -> &'static str {
        by(self.owner)
    }

    /// Whether the owner said with it that they accept the push, also if they
    /// took that back.
    pub(in super::super) fn accepts(&self) -> bool {
        matches!(self.hold, Hold::SaysAccepted | Hold::TakenBack)
    }

    /// Whether the push `revision` is accepted with it, by that push's gate.
    pub(in super::super) fn counts(&self, revision: u64, gate: Gate) -> bool {
        gate.accepted && self.hold == Hold::SaysAccepted && self.at.revision == revision
    }
}

/// What the owner said when they accepted a push, if they did not take that
/// back. It may count no more: `Gate::accepted` says that.
pub(in super::super) fn acceptance(
    db: &mut Db<'_>,
    revision: u64,
) -> Result<Option<Remark>, Failure> {
    let mut said = None;
    db.query("acceptance", &[Arg::Value(Uint(revision))], |r| {
        said = Some(Remark::read(&r)?);
        Ok(())
    })?;
    Ok(said)
}

fn by(owner: bool) -> &'static str {
    if owner {
        "owner"
    } else {
        "agent"
    }
}

/// A push of a PR that a page reached.
pub(in super::super) struct Push {
    pub(in super::super) revision: u64,
    pub(in super::super) tip: Id,
    /// The page has the newest of what was said of it.
    pub(in super::super) whole: bool,
}

/// One page, the newest first.
#[derive(Default)]
pub(in super::super) struct Page {
    pub(in super::super) remarks: Vec<Remark>,
    pub(in super::super) pushes: Vec<Push>,
    /// Where the next one begins, if this is not the last.
    pub(in super::super) older: Option<At>,
}

/// The first push of the PR that `revision` of `topic` belongs to.
pub(in super::super) fn began(db: &mut Db<'_>, topic: &str, revision: u64) -> Result<u64, Failure> {
    let mut began = 0;
    let args = [Arg::Value(Text(topic)), Arg::Value(Uint(revision))];
    db.query("branch_began", &args, |r| {
        began = number(&r, 0)?;
        Ok(())
    })?;
    Ok(began)
}

/// What was said of the PR that `from`'s push of `topic` belongs to, up to
/// there. A name that is used again after its branch ended is another PR.
pub(in super::super) fn page(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    format: Format,
    topic: &str,
    from: At,
) -> Result<Page, Failure> {
    let began = began(db, topic, from.revision)?;
    let before = from.revision.checked_add(1).ok_or(Failure::Usage)?;
    let mut page = Page::default();
    let mut text = 0u64;
    let short = |_| refs::Error::Allocation;
    // One more than a page has, so that it says where the next begins.
    let mut pushes = Vec::new();
    let args = [
        Arg::Value(Text(topic)),
        Arg::Value(Uint(began)),
        Arg::Value(Uint(before)),
    ];
    db.query("pushes_before", &args, |r| {
        let push = (number(&r, 0)?, id(format, &r, 1)?);
        td_alloc::push_in(admission, &mut pushes, push).map_err(short)?;
        Ok(())
    })?;
    for (revision, tip) in pushes {
        let start = match from.revision == revision {
            true => from,
            false => At::push(revision),
        };
        if page.pushes.len() == PAGE || page.remarks.len() == PAGE {
            page.older = Some(start);
            break;
        }
        let push = Push {
            revision,
            tip,
            whole: start.whole(),
        };
        td_alloc::push_in(admission, &mut page.pushes, push).map_err(short)?;
        let args = [Arg::Value(Uint(revision)), Arg::Value(Uint(start.ordinal))];
        db.query("remarks", &args, |r| {
            let remark = Remark::read(&r)?;
            let full = page.remarks.len() == PAGE
                || (!page.remarks.is_empty() && text.saturating_add(remark.size) > PAGE_TEXT);
            if full || page.older.is_some() {
                page.older.get_or_insert(At {
                    revision,
                    ordinal: remark.at.ordinal.saturating_add(1),
                });
                return Ok(());
            }
            text = text.saturating_add(remark.size);
            td_alloc::push_in(admission, &mut page.remarks, remark).map_err(short)?;
            Ok(())
        })?;
        if page.older.is_some() {
            break;
        }
    }
    Ok(page)
}

/// The newest 32 comments that the owner, or the agents, wrote on the pushes
/// after `began` and up to `revision`, the newest first.
pub(in super::super) fn side(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    topic: &str,
    owner: bool,
    (began, revision): (u64, u64),
) -> Result<Vec<Remark>, Failure> {
    let args = [
        Arg::Value(Text(topic)),
        Arg::Value(Value::Bool(owner)),
        Arg::Value(Uint(began)),
        Arg::Value(Uint(revision)),
    ];
    let mut list = Vec::new();
    db.query("remarks_of", &args, |r| {
        td_alloc::push_in(admission, &mut list, Remark::read(&r)?)
            .map_err(|_| refs::Error::Allocation)?;
        Ok(())
    })?;
    Ok(list)
}

/// What a reviewer is told of a PR: the owner's newest comments, then the
/// agents', up to 32 of each and no more than reach `room` bytes of text, and
/// whether a side has that many, so that there may be older ones. Each side is
/// read by itself, so however much one says, the other costs nothing.
pub(super) fn discussed(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    topic: &str,
    revision: u64,
    room: u64,
) -> Result<(Vec<Remark>, bool), Failure> {
    let began = began(db, topic, revision)?;
    let mut list = Vec::new();
    let mut full = false;
    let mut text = 0u64;
    for owner in [true, false] {
        let args = [
            Arg::Value(Text(topic)),
            Arg::Value(Value::Bool(owner)),
            Arg::Value(Uint(began)),
            Arg::Value(Uint(revision)),
        ];
        let mut count = 0;
        db.query("remarks_of", &args, |r| {
            let remark = Remark::read(&r)?;
            count += 1;
            // The one that goes past it is cut, and the text says so.
            if text < room {
                text = text.saturating_add(remark.size);
                td_alloc::push_in(admission, &mut list, remark)
                    .map_err(|_| refs::Error::Allocation)?;
            }
            Ok(())
        })?;
        full |= count >= PAGE;
    }
    Ok((list, full))
}

/// An acceptance is of one push. A reviewer judges what it reads all the same.
const ACCEPTED: &str = "let one push of this PR go on despite the findings of its review. \
     That says nothing of what you judge now. They said:";
const CUT: &str = "\n(The comments go on, but no more of them fits here.)\n";
const OLDER: &str =
    "\n(These are the newest 32 of the owner or of the agents. Older ones may be missing.)\n";

/// Write comments as text of a prompt and return its length. What does not
/// fit is left out. The text says so, and if the list is `full`.
pub(super) fn quote(
    admission: &impl Reservations,
    objects: &Objects,
    (list, full): (&[Remark], bool),
    out: &mut [u8],
) -> Result<usize, Failure> {
    let room = out.len().checked_sub(CUT.len().max(OLDER.len()));
    let room = room.ok_or_else(invalid)?;
    let mut used = 0;
    let mut last = if full { OLDER } else { "" };
    for remark in list {
        let data = remark.load(admission, objects)?;
        let text = std::str::from_utf8(&data).map_err(|_| invalid())?;
        let mut rest = out.get_mut(used..room).ok_or_else(invalid)?;
        let free = rest.len();
        let (by, author) = (remark.by(), remark.author.as_str());
        let how = if remark.accepts() { ACCEPTED } else { "said:" };
        let wrote =
            writeln!(rest, "The {by} {author} {how}").and_then(|()| quoted(text, &mut rest));
        used += free - rest.len();
        match wrote {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::WriteZero => {
                let whole = out.get(..used).ok_or_else(invalid)?;
                // Not within a character.
                used = std::str::from_utf8(whole).map_or_else(|e| e.valid_up_to(), str::len);
                last = CUT;
                break;
            }
            Err(e) => return Err(e.into()),
        }
    }
    let end = used + last.len();
    let note = out.get_mut(used..end).ok_or_else(invalid)?;
    note.copy_from_slice(last.as_bytes());
    Ok(end)
}

/// How many comments a push has and who wrote the newest.
pub(in crate::repository) struct News {
    pub(super) count: u64,
    author: SmallText<64>,
    owner: bool,
    at_ms: u64,
}

impl std::fmt::Display for News {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (by, author) = (by(self.owner), self.author.as_str());
        let at = overrides::Utc(self.at_ms);
        match self.count {
            1 => write!(f, "1 comment, by {by} {author} at {at}"),
            n => write!(f, "{n} comments, the newest by {by} {author} at {at}"),
        }
    }
}

pub(in super::super) fn news(db: &mut Db<'_>, revision: u64) -> Result<Option<News>, Failure> {
    let mut news = None;
    db.query("newest_remark", &[Arg::Value(Uint(revision))], |r| {
        news = Some(News {
            count: number(&r, 0)?,
            author: SmallText::copy(text(&r, 1)?).ok_or_else(invalid)?,
            owner: flag(&r, 2)?,
            at_ms: number(&r, 3)?,
        });
        Ok(())
    })?;
    Ok(news)
}

/// The same of every branch's current push that has any.
pub(in super::super) fn all_news(
    admission: &impl Reservations,
    db: &mut Db<'_>,
) -> Result<Vec<(u64, News)>, Failure> {
    let (mut said, mut list) = (Vec::new(), Vec::new());
    db.query("remarked", &[], |r| {
        if flag(&r, 1)? {
            td_alloc::push_in(admission, &mut said, number(&r, 0)?)
                .map_err(|_| refs::Error::Allocation)?;
        }
        Ok(())
    })?;
    for revision in said {
        if let Some(news) = news(db, revision)? {
            td_alloc::push_in(admission, &mut list, (revision, news))
                .map_err(|_| refs::Error::Allocation)?;
        }
    }
    Ok(list)
}

/// The comments on the push that a branch's newest one replaced, once an
/// agent has pushed.
pub(in crate::repository) fn replaced(topic: &str) -> Result<Option<News>, Failure> {
    connect(|db| {
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let (revision, _) = newest(db, format, topic)?;
            let began = began(db, topic, revision)?;
            let mut before = None;
            let args = [
                Arg::Value(Text(topic)),
                Arg::Value(Uint(began)),
                Arg::Value(Uint(revision)),
            ];
            db.query("pushes_before", &args, |r| {
                let push = number(&r, 0)?;
                before.get_or_insert(push);
                Ok(())
            })?;
            before.map_or(Ok(None), |push| news(db, push))
        })
    })
}

/// Who writes or lifts.
#[derive(Clone, Copy)]
pub(in super::super) enum By<'a> {
    /// An agent whose key may write the branch.
    Agent(&'a str),
    /// The operator, or the owner on the site.
    Owner(&'a str),
}

const CLOSED: Failure =
    Failure::Review("the branch has no open push: a comment goes to the newest one");

/// A branch's current push, unless it landed or the branch is gone.
pub(in super::super) fn newest_open(db: &mut Db<'_>, topic: &str) -> Result<Option<u64>, Failure> {
    let (format, _) = current(db)?;
    let (revision, tip) = match newest(db, format, topic) {
        Err(Failure::MissingBranch) => return Ok(None),
        newest => newest?,
    };
    let mut id = [0; 64];
    let args = [
        Arg::Value(Text(topic)),
        Arg::Value(Uint(revision)),
        Arg::Value(Text(schedule::hex(&mut id, tip)?)),
    ];
    let mut open = None;
    db.query("active_submission", &args, |_| {
        open = Some(revision);
        Ok(())
    })?;
    Ok(open)
}

pub(in super::super) fn is_open(
    db: &mut Db<'_>,
    topic: &str,
    revision: u64,
) -> Result<bool, Failure> {
    Ok(newest_open(db, topic)? == Some(revision))
}

/// The branch's current push, `shown` if it is given.
pub(super) fn open(db: &mut Db<'_>, topic: &str, shown: Option<u64>) -> Result<u64, Failure> {
    let revision = newest_open(db, topic)?.ok_or(CLOSED)?;
    if shown.is_some_and(|s| s != revision) {
        return Err(refs::Error::Stale.into());
    }
    Ok(revision)
}

/// Who holds a push: one of the owner's names, or one of the agents'.
pub(in super::super) fn holder(
    db: &mut Db<'_>,
    revision: u64,
    owner: bool,
) -> Result<Option<SmallText<64>>, Failure> {
    let mut held = None;
    let args = [Arg::Value(Uint(revision)), Arg::Value(Value::Bool(owner))];
    db.query("held", &args, |r| {
        held = Some(SmallText::copy(text(&r, 0)?).ok_or_else(invalid)?);
        Ok(())
    })?;
    Ok(held)
}

/// Whether the owner holds a push.
pub(in super::super) fn held_by_owner(db: &mut Db<'_>, revision: u64) -> Result<bool, Failure> {
    Ok(holder(db, revision, true)?.is_some())
}

/// Whether anyone holds a push.
pub(in super::super) fn is_held(db: &mut Db<'_>, revision: u64) -> Result<bool, Failure> {
    Ok(held_by_owner(db, revision)? || holder(db, revision, false)?.is_some())
}

/// Whether `by` has a hold on a push that it can lift.
fn lifts(db: &mut Db<'_>, revision: u64, by: By<'_>) -> Result<bool, Failure> {
    let By::Agent(actor) = by else {
        return is_held(db, revision);
    };
    let mut held = false;
    let args = [Arg::Value(Uint(revision)), Arg::Value(Text(actor))];
    db.query("held_by", &args, |_| {
        held = true;
        Ok(())
    })?;
    Ok(held)
}

/// Say `said` of the branch's current push, which must be `shown` if that is
/// given, and hold that push if that is asked for. Where it stands, and by
/// what word `news` knows it.
pub(in super::super) fn post(
    admission: &impl Reservations,
    path: &Path,
    by: By<'_>,
    (topic, shown): (&str, Option<u64>),
    hold: bool,
    said: &[u8],
) -> Result<(At, own::news::Word), Failure> {
    let (author, owner) = match by {
        By::Agent(actor) => (actor, false),
        By::Owner(actor) => (actor, true),
    };
    connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        let mut digest = None;
        let mut races = 0;
        loop {
            let (revision, previous, grant) = db.snapshot(|db| {
                let (format, _) = current(db)?;
                let mut version = None;
                if !owner {
                    version = Some(may(admission, db, author, format, topic)?);
                }
                let revision = open(db, topic, shown)?;
                let previous = news(db, revision)?.map_or(0, |n| n.count);
                Ok((revision, previous, version))
            })?;
            let kept = match digest {
                Some(digest) => digest,
                None => reports::retain(admission, objects.external(), said)?,
            };
            digest = Some(kept);
            let auth = [
                Arg::Value(Text(author)),
                Arg::Value(Uint(grant.unwrap_or(0))),
                Arg::Value(Bytes(&epoch)),
            ];
            let args = [
                Arg::Value(Text(topic)),
                Arg::Value(Uint(revision)),
                Arg::Value(Uint(previous)),
                Arg::Value(Text(author)),
                Arg::Value(Value::Bool(owner)),
                Arg::Value(Value::Bool(hold)),
                Arg::Value(Bytes(&kept)),
                Arg::Value(Uint(said.len() as u64)),
                Arg::Value(Uint(checks::timestamp_ms())),
            ];
            let post = CallIn {
                statement: db.statement("post_remark")?,
                args: &args,
            };
            let done = match grant {
                // In the same transaction, so a grant that ended writes nothing.
                Some(_) => {
                    let auth = CallIn {
                        statement: db.statement("authorize_agent")?,
                        args: &auth,
                    };
                    db.txn(&[auth, post])
                }
                None => db.txn(&[post]),
            };
            match done {
                // A push or another comment came first: look again.
                Err(Failure::Refs(refs::Error::Stale)) if races < RACES => races += 1,
                done => {
                    done?;
                    let ordinal = previous.saturating_add(1);
                    let at = At { revision, ordinal };
                    return Ok((at, own::news::Word::comment(&epoch, at)?));
                }
            }
        }
    })
}

/// The version of the grant by which an agent's key may write a branch.
fn may(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    actor: &str,
    format: Format,
    topic: &str,
) -> Result<u64, Failure> {
    let (grant, version) = ssh::authorized(db, admission, actor, format)?;
    match receive::covers(&grant, topic) {
        true => Ok(version),
        false => Err(Failure::AccessDenied),
    }
}

/// End the holds on the branch's current push that are for `by` to end: all
/// of them for the owner, and for an agent those of its own key.
pub(in super::super) fn lift(
    admission: &impl Reservations,
    path: &Path,
    by: By<'_>,
    topic: &str,
    shown: Option<u64>,
) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        let mut lifted = false;
        loop {
            let (revision, held, grant) = db.snapshot(|db| {
                let (format, _) = current(db)?;
                let grant = match by {
                    By::Agent(actor) => Some(may(admission, db, actor, format, topic)?),
                    By::Owner(_) => None,
                };
                let revision = open(db, topic, shown)?;
                Ok((revision, lifts(db, revision, by)?, grant))
            })?;
            if !held {
                return match (lifted, by) {
                    (true, _) => Ok(()),
                    (_, By::Owner(_)) => {
                        Err(Failure::Review("no comment holds the branch's newest push"))
                    }
                    (_, By::Agent(_)) => Err(Failure::Review(
                        "no comment of this key holds the branch's newest push; the owner lifts any",
                    )),
                };
            }
            let (By::Agent(actor) | By::Owner(actor)) = by;
            let args = [
                Arg::Value(Text(topic)),
                Arg::Value(Uint(revision)),
                Arg::Value(Text(actor)),
                Arg::Value(Uint(checks::timestamp_ms())),
            ];
            let auth = [
                Arg::Value(Text(actor)),
                Arg::Value(Uint(grant.unwrap_or(0))),
                Arg::Value(Bytes(&epoch)),
            ];
            match grant {
                Some(_) => {
                    let auth = CallIn {
                        statement: db.statement("authorize_agent")?,
                        args: &auth,
                    };
                    let lift = CallIn {
                        statement: db.statement("lift_own_holds")?,
                        args: &args,
                    };
                    db.txn(&[auth, lift])?;
                }
                None => apply(db, "lift_holds", &args)?,
            }
            lifted = true;
        }
    })
}

/// Take a comment from `input` and say where it stands.
fn write(
    admission: &impl Reservations,
    path: &Path,
    by: By<'_>,
    topic: &str,
    hold: bool,
    input: impl Read,
    mut out: impl Write,
) -> Result<(), Failure> {
    let mut buf = [0; NAME];
    let topic = issues::branch(topic, &mut buf)?;
    let said = said(admission, input)?;
    if said.is_empty() {
        return Err(Failure::Review("a comment needs a text on standard input"));
    }
    let (_, word) = post(admission, path, by, (topic, None), hold, &said)?;
    writeln!(out, "commented {topic}")
        .and_then(|()| match by {
            By::Agent(_) => writeln!(out, "mark {word}"),
            By::Owner(_) => Ok(()),
        })
        .and_then(|()| out.flush())
        .map_err(Failure::Committed)
}

/// An agent's `comment PROJECT BRANCH [hold]`.
pub(in super::super) fn agent(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    (topic, hold): (&str, bool),
    out: impl Write,
) -> Result<(), Failure> {
    let input = ssh::pace::input();
    write(admission, path, By::Agent(actor), topic, hold, input, out)
}

/// An agent's `lift-hold PROJECT BRANCH`.
pub(in super::super) fn lift_own(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    topic: &str,
) -> Result<(), Failure> {
    let mut buf = [0; NAME];
    let topic = issues::branch(topic, &mut buf)?;
    lift(admission, path, By::Agent(actor), topic, None)
}

/// The operator's `comment REPO BRANCH [hold]` and `lift-hold REPO BRANCH`.
pub(in super::super) fn run(
    admission: &impl Reservations,
    path: &Path,
    words: (&str, Option<&str>, Option<&str>),
    out: impl Write,
) -> Result<(), Failure> {
    let actor = overrides::CLI_ACTOR;
    match words {
        ("comment", Some(topic), None | Some("hold")) => {
            let (hold, input) = (words.2.is_some(), io::stdin().lock());
            write(admission, path, By::Owner(actor), topic, hold, input, out)
        }
        ("lift-hold", Some(topic), None) => {
            let mut buf = [0; NAME];
            let topic = issues::branch(topic, &mut buf)?;
            lift(admission, path, By::Owner(actor), topic, None)
        }
        _ => Err(Failure::Usage),
    }
}

/// What `reviews` prints of a page: the oldest first, as a conversation
/// reads, and how to ask for what came before. `newest` is the branch's
/// newest push with its gate.
pub(super) fn print(
    admission: &impl Reservations,
    objects: &Objects,
    (topic, newest): (&str, (u64, Gate)),
    page: &Page,
    out: &mut impl Write,
) -> Result<(), Failure> {
    if let Some(older) = page.older {
        writeln!(out, "older comments: reviews {topic} {older}")?;
    }
    for r in page.remarks.iter().rev() {
        let push = page.pushes.iter().find(|p| p.revision == r.at.revision);
        let tip = push.ok_or_else(invalid)?.tip;
        let (by, author) = (r.by(), r.author.as_str());
        write!(out, "said {by} {author} {} {} {tip}", r.at_ms, r.size)?;
        out.write_all(match r.hold {
            Hold::None => b"\n",
            // A hold ends with its push, unless it is lifted before.
            Hold::Held => b" hold\n",
            Hold::Lifted => b" lifted\n",
            Hold::SaysAccepted if r.counts(newest.0, newest.1) => b" accepted\n",
            Hold::SaysAccepted | Hold::TakenBack => b" accepted-before\n",
        })?;
        let data = r.load(admission, objects)?;
        quoted(std::str::from_utf8(&data).map_err(|_| invalid())?, out)?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_place_is_a_push_or_one_of_its_comments() {
        let whole = At::push(12);
        let within = At {
            revision: 12,
            ordinal: 3,
        };
        for (at, word) in [(whole, "12"), (within, "12.3")] {
            assert_eq!(at.to_string(), word);
            assert_eq!(At::parse(word).ok(), Some(at));
        }
        for bad in ["", "0", "x", "12.", "12.0", ".3", "12.3.4", "-1", "012"] {
            assert!(At::parse(bad).is_err(), "{bad}");
        }
    }
}
