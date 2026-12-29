//! The list of open work (DESIGN.md, "Issues"). It belongs to the store, like
//! delegated keys. Each change is one transaction that names the version it
//! read, so two writers cannot overwrite each other unseen.
use super::*;
use crate::keys::Utc;
use std::fmt;

pub(super) const MAX_TITLE: usize = 120;
pub(super) const MAX_DESCRIPTION: usize = 4096;
pub(super) const MAX_REASON: usize = 256;
const MAX_AREA: usize = 32;
/// How long a claim holds after it was made or its branch was last pushed.
const CLAIM_MS: i64 = 24 * 60 * 60 * 1000;
/// A text as sent: a line end may take two bytes, of which one is kept.
const MAX_INPUT: usize = 2 * (MAX_TITLE + MAX_DESCRIPTION);

/// Indexed by the stored rank, in the order the list shows them.
pub(super) const PRIORITIES: &[&str] = &["now", "next", "later", "unsorted"];

/// Why a change to the list was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    Missing,
    Changed,
    Closed,
    Open,
    Full,
    UnknownArea,
    KnownArea,
    FixedArea,
    AreasFull,
    AreaName,
    Title,
    Description,
    Reason,
    Characters,
    Held,
    Unclaimed,
    Claims,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Missing => "no such issue",
            Self::Changed => "the issue changed since that version: read it again",
            Self::Closed => "the issue is closed: reopen it to change it",
            Self::Open => "the issue is open",
            Self::Full => "1024 issues are open: close one first",
            Self::UnknownArea => "that area is not on the list",
            Self::KnownArea => "that area is on the list already",
            Self::FixedArea => "that area is always on the list",
            Self::AreasFull => "the list holds 64 areas: remove one first",
            Self::AreaName => "an area is 1 to 32 lowercase letters, digits and hyphens",
            Self::Title => "a title is one line of 1 to 120 bytes",
            Self::Description => "a description is at most 4096 bytes",
            Self::Reason => "a reason is one line of 1 to 256 bytes",
            Self::Held => "another branch holds that issue: `issue` names it",
            Self::Unclaimed => "the issue has no such claim",
            Self::Claims => "a branch holds at most 16 issues: release one first",
            Self::Characters => {
                "the text holds a control character or one that reorders or breaks lines"
            }
        })
    }
}

impl From<Refused> for Failure {
    fn from(refused: Refused) -> Self {
        Self::Issue(refused)
    }
}

/// Drop each carriage return before a line feed, in place, so a browser's
/// line ends count as one byte. The length that is left.
pub(super) fn unix_lines(buf: &mut [u8]) -> usize {
    let mut kept = 0;
    for at in 0..buf.len() {
        let pair = (buf.get(at).copied(), buf.get(at + 1).copied());
        if pair == (Some(b'\r'), Some(b'\n')) {
            continue;
        }
        if let (Some(byte), Some(slot)) = (pair.0, buf.get_mut(kept)) {
            *slot = byte;
            kept += 1;
        }
    }
    kept
}

/// The characters a task note refuses, but for a description's line feeds
/// and tabs.
pub(super) fn plain(text: &str, lines: bool) -> Result<(), Refused> {
    let refused = |c: char| {
        !(lines && matches!(c, '\n' | '\t'))
            && (c.is_control()
                || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}'
                    | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    };
    if text.chars().any(refused) {
        return Err(Refused::Characters);
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Draft<'a> {
    pub(super) title: &'a str,
    pub(super) description: &'a str,
}

impl<'a> Draft<'a> {
    /// What is trimmed is checked too.
    pub(super) fn new(title: &'a str, description: &'a str) -> Result<Self, Refused> {
        plain(title, false)?;
        plain(description, true)?;
        let (title, description) = (title.trim(), description.trim_end());
        if title.is_empty() || title.len() > MAX_TITLE {
            return Err(Refused::Title);
        }
        if description.len() > MAX_DESCRIPTION {
            return Err(Refused::Description);
        }
        Ok(Self { title, description })
    }

    /// The title on the first line, then the description. One empty line
    /// between them and what is blank after the last word are dropped.
    fn parse(text: &'a str) -> Result<Self, Refused> {
        let (title, rest) = text.split_once('\n').unwrap_or((text, ""));
        Self::new(title, rest.strip_prefix('\n').unwrap_or(rest))
    }
}

/// One line, whose line ends after it are dropped.
pub(super) fn reason(text: &str) -> Result<&str, Refused> {
    let text = text.trim_end_matches('\n');
    if text.contains('\n') {
        return Err(Refused::Reason);
    }
    plain(text, false)?;
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_REASON {
        return Err(Refused::Reason);
    }
    Ok(text)
}

pub(super) fn area(name: &str) -> Result<&str, Refused> {
    let word = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    if name.is_empty() || name.len() > MAX_AREA || !name.bytes().all(word) {
        return Err(Refused::AreaName);
    }
    Ok(name)
}

pub(super) fn whole(word: &str) -> Result<u64, Failure> {
    let digits = !word.starts_with('0') && word.bytes().all(|b| b.is_ascii_digit());
    word.parse().ok().filter(|_| digits).ok_or(Failure::Usage)
}

fn time(row: &Row<'_>, i: usize) -> Result<Utc, Failure> {
    match row.get(i) {
        Some(Value::Time(at)) => Ok(Utc(at)),
        _ => Err(invalid().into()),
    }
}

pub(super) fn flag(row: &Row<'_>, i: usize) -> Result<bool, Failure> {
    match row.get(i) {
        Some(Value::Bool(b)) => Ok(b),
        _ => Err(invalid().into()),
    }
}

/// A claim made or renewed before this has ended.
pub(super) fn stale(db: &mut Db<'_>) -> Result<Arg<'static>, Failure> {
    Ok(Arg::Value(Value::Time(db.now()?.saturating_sub(CLAIM_MS))))
}

/// The branch a claim names, as people write it.
pub(super) fn short(claim: &str) -> &str {
    claim.strip_prefix("refs/heads/").unwrap_or(claim)
}

/// When a claim ends unless it is renewed, in milliseconds.
pub(super) fn until(row: &Row<'_>, i: usize) -> Result<i64, Failure> {
    Ok(time(row, i)?.0.saturating_add(CLAIM_MS))
}

fn priority(rank: u64) -> Result<&'static str, Failure> {
    let index = usize::try_from(rank).map_err(|_| invalid())?;
    Ok(PRIORITIES.get(index).copied().ok_or_else(invalid)?)
}

/// The grant a request was admitted with: its version, and the store that
/// was asked.
#[derive(Clone, Copy)]
struct Grant {
    version: u64,
    store: [u8; 16],
    epoch: [u8; 16],
}

/// Who makes a change and, for an agent, its grant.
#[derive(Clone, Copy)]
pub(super) struct By<'a> {
    actor: &'a str,
    grant: Option<Grant>,
}

impl<'a> By<'a> {
    pub(super) fn person(actor: &'a str) -> Self {
        Self { actor, grant: None }
    }

    fn grant(self) -> Option<(&'a str, Grant)> {
        self.grant.map(|grant| (self.actor, grant))
    }
}

/// Run one command. `named` is the issue and the version it was read at,
/// and whether the command takes an open one: a refusal is explained from
/// what the store holds now.
fn change(
    db: &mut Db<'_>,
    command: &str,
    args: &[Arg<'_>],
    named: Option<(u64, u64, bool)>,
    grant: Option<(&str, Grant)>,
    returned: &mut dyn FnMut(Row<'_>),
) -> Result<(), Failure> {
    let call = CallIn {
        statement: db.statement(command)?,
        args,
    };
    let result = match grant {
        None => db.returning(&[call], returned),
        // In the same transaction, so a grant that ended writes nothing.
        Some((actor, grant)) => {
            if (grant.store, grant.epoch) != (db.ready.store_id, db.ready.store_epoch) {
                return Err(Failure::AccessDenied);
            }
            let auth = CallIn {
                statement: db.statement("authorize_agent")?,
                args: &[
                    Arg::Value(Text(actor)),
                    Arg::Value(Uint(grant.version)),
                    Arg::Value(Bytes(&grant.epoch)),
                ],
            };
            db.returning(&[auth, call], returned)
        }
    };
    match result {
        Err(Failure::Refs(refs::Error::Limit)) => Err(Refused::Full.into()),
        Err(Failure::Refs(refs::Error::Stale)) => {
            let Some((number, version, takes_open)) = named else {
                return Err(refs::Error::Stale.into());
            };
            let mut refused = Refused::Missing;
            let stale = stale(db)?;
            db.query("issue", &[Arg::Value(Uint(number)), stale], |r| {
                let open = flag(&r, 1)?;
                refused = if self::number(&r, 0)? != version || open == takes_open {
                    Refused::Changed
                } else if open {
                    Refused::Open
                } else {
                    Refused::Closed
                };
                Ok(())
            })?;
            Err(refused.into())
        }
        result => result.map(drop),
    }
}

pub(super) fn file(area: &str, draft: &Draft<'_>, by: By<'_>) -> Result<u64, Failure> {
    connect(|db| {
        let mut filed = None;
        change(
            db,
            "file_issue",
            &[
                Arg::Value(Text(area)),
                Arg::Value(Text(draft.title)),
                Arg::Value(Text(draft.description)),
                Arg::Value(Text(by.actor)),
            ],
            None,
            by.grant(),
            &mut |r| filed = number(&r, 0).ok(),
        )?;
        filed.ok_or_else(|| Failure::IssueFiled(invalid()))
    })
}

/// File what the reviews of a landed push found, and say so in the landing's
/// record in the same step.
pub(super) fn file_findings(
    landed: &[u8; 32],
    draft: &Draft<'_>,
    actor: &str,
) -> Result<u64, Failure> {
    connect(|db| {
        let file = CallIn {
            statement: db.statement("file_issue")?,
            args: &[
                Arg::Value(Text("other")),
                Arg::Value(Text(draft.title)),
                Arg::Value(Text(draft.description)),
                Arg::Value(Text(actor)),
            ],
        };
        let settle = CallIn {
            statement: db.statement("settle_findings")?,
            args: &[Arg::Value(Bytes(landed)), Arg::Value(Value::Bool(true))],
        };
        let mut filed = None;
        match db.returning(&[file, settle], &mut |r| filed = number(&r, 0).ok()) {
            Err(Failure::Refs(refs::Error::Limit)) => return Err(Refused::Full.into()),
            result => result?,
        };
        filed.ok_or_else(|| Failure::IssueFiled(invalid()))
    })
}

/// The description with a line more, without its first lines that begin with
/// `- ` where it has no room.
fn with_line(admission: &impl Reservations, old: &str, line: &str) -> Result<String, Failure> {
    let short = |_| Failure::Refs(refs::Error::Allocation);
    let mut text = String::new();
    let mut over = (old.len() + 1 + line.len()).saturating_sub(MAX_DESCRIPTION);
    for part in old.split_inclusive('\n') {
        match over > 0 && part.starts_with("- ") {
            true => over = over.saturating_sub(part.len()),
            false => td_alloc::push_str_in(admission, &mut text, part).map_err(short)?,
        }
    }
    if !text.is_empty() && !text.ends_with('\n') {
        td_alloc::push_str_in(admission, &mut text, "\n").map_err(short)?;
    }
    td_alloc::push_str_in(admission, &mut text, line).map_err(short)?;
    Ok(text)
}

/// Add a line, which begins with `- `, to the open issue of this title, or
/// file one that begins with `about`. Where the description is full its
/// first lines of that kind go.
pub(super) fn note(
    admission: &impl Reservations,
    title: &str,
    about: &str,
    line: &str,
    by: By<'_>,
) -> Result<(), Failure> {
    let short = |_| Failure::Refs(refs::Error::Allocation);
    // Somebody may change it between the two steps.
    for _ in 0..4 {
        let mut known = None;
        connect(|db| {
            let mut number = None;
            let ended = stale(db)?;
            db.query("issues", &[ended], |r| {
                if text(&r, 3)? == title {
                    number = Some(self::number(&r, 0)?);
                }
                Ok(())
            })?;
            let Some(number) = number else { return Ok(()) };
            db.query("issue", &[Arg::Value(Uint(number)), ended], |r| {
                known = Some((
                    (number, self::number(&r, 0)?),
                    td_alloc::string_in(admission, text(&r, 3)?).map_err(short)?,
                    td_alloc::string_in(admission, text(&r, 5)?).map_err(short)?,
                ));
                Ok(())
            })
        })?;
        let Some((at, area, old)) = known else {
            let text = with_line(admission, about, line)?;
            return file("other", &Draft::new(title, &text)?, by).map(drop);
        };
        let text = with_line(admission, &old, line)?;
        match edit(at, &area, &Draft::new(title, &text)?, by) {
            Err(Failure::Issue(Refused::Changed | Refused::Closed)) => {}
            result => return result,
        }
    }
    Err(Refused::Changed.into())
}

pub(super) fn edit(
    (number, version): (u64, u64),
    area: &str,
    draft: &Draft<'_>,
    by: By<'_>,
) -> Result<(), Failure> {
    let args = [
        Arg::Value(Uint(number)),
        Arg::Value(Uint(version)),
        Arg::Value(Text(area)),
        Arg::Value(Text(draft.title)),
        Arg::Value(Text(draft.description)),
        Arg::Value(Text(by.actor)),
    ];
    let named = Some((number, version, true));
    connect(|db| change(db, "edit_issue", &args, named, by.grant(), &mut |_| {}))
}

pub(super) fn set_priority(
    (number, version): (u64, u64),
    word: &str,
    actor: &str,
) -> Result<(), Failure> {
    let rank = PRIORITIES.iter().position(|p| *p == word);
    let args = [
        Arg::Value(Uint(number)),
        Arg::Value(Uint(version)),
        Arg::Value(Uint(rank.ok_or(Failure::Usage)? as u64)),
        Arg::Value(Text(actor)),
    ];
    let named = Some((number, version, true));
    connect(|db| change(db, "rank_issue", &args, named, None, &mut |_| {}))
}

pub(super) fn close(
    (number, version): (u64, u64),
    reason: &str,
    by: By<'_>,
) -> Result<(), Failure> {
    let args = [
        Arg::Value(Uint(number)),
        Arg::Value(Uint(version)),
        Arg::Value(Text(reason)),
        Arg::Value(Text(by.actor)),
    ];
    let named = Some((number, version, true));
    connect(|db| change(db, "close_issue", &args, named, by.grant(), &mut |_| {}))
}

pub(super) fn reopen((number, version): (u64, u64), actor: &str) -> Result<(), Failure> {
    let args = [
        Arg::Value(Uint(number)),
        Arg::Value(Uint(version)),
        Arg::Value(Text(actor)),
    ];
    let named = Some((number, version, false));
    connect(|db| change(db, "reopen_issue", &args, named, None, &mut |_| {}))
}

/// The branch as stored: `refs/heads/` may be left out. Main takes none.
pub(super) fn branch<'a>(name: &str, buf: &'a mut [u8]) -> Result<&'a str, Failure> {
    let name =
        format_into(buf, format_args!("refs/heads/{}", short(name))).map_err(|_| Failure::Usage)?;
    if !refs::valid_branch(name) || name == integrate::MAIN {
        return Err(Failure::Usage);
    }
    Ok(name)
}

/// Why a claim was refused, from what the store holds now.
fn unclaimed(db: &mut Db<'_>, number: u64) -> Result<Refused, Failure> {
    let mut refused = Refused::Missing;
    let args = [Arg::Value(Uint(number)), stale(db)?];
    db.query("issue", &args, |r| {
        refused = if flag(&r, 1)? {
            Refused::Unclaimed
        } else {
            Refused::Closed
        };
        Ok(())
    })?;
    Ok(refused)
}

fn claim(number: u64, branch: &str, by: By<'_>) -> Result<(), Failure> {
    connect(|db| {
        let args = [
            Arg::Value(Uint(number)),
            Arg::Value(Text(branch)),
            stale(db)?,
            Arg::Value(Text(by.actor)),
        ];
        match change(db, "claim_issue", &args, None, by.grant(), &mut |_| {}) {
            Err(Failure::Refs(refs::Error::Stale)) => Err(match unclaimed(db, number)? {
                // Reopened since.
                Refused::Unclaimed => Refused::Changed,
                refused => refused,
            }
            .into()),
            Err(Failure::Issue(Refused::Full)) => Err(Refused::Claims.into()),
            result => result,
        }
    })
}

/// `branch` gives up its claim, or without one the owner ends any.
pub(super) fn release(number: u64, branch: Option<&str>, by: By<'_>) -> Result<(), Failure> {
    connect(|db| {
        let (id, stale) = (Arg::Value(Uint(number)), stale(db)?);
        let (named, any);
        let (command, args) = match branch {
            Some(branch) => {
                named = [id, Arg::Value(Text(branch)), stale];
                ("release_issue", named.as_slice())
            }
            None => {
                any = [id, stale];
                ("free_issue", any.as_slice())
            }
        };
        match change(db, command, args, None, by.grant(), &mut |_| {}) {
            Err(Failure::Refs(refs::Error::Stale)) => Err(unclaimed(db, number)?.into()),
            result => result,
        }
    })
}

/// How many different issues one candidate may name.
pub(super) const MAX_NAMED: usize = 32;

/// What a commit says of an issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Says {
    Fixes,
    After,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Name {
    number: u64,
    /// The first commit that finishes it, as it will be on main.
    fixes: Option<Id>,
    /// The candidate is to land after it is closed.
    after: bool,
}

/// The issues a candidate's commits finish or wait for.
pub(super) struct Named {
    list: [Option<Name>; MAX_NAMED],
    /// Some that they finish are left out.
    more: bool,
    /// Some that they wait for are.
    unread: bool,
}

impl Named {
    pub(super) fn new() -> Self {
        Self {
            list: [None; MAX_NAMED],
            more: false,
            unread: false,
        }
    }

    pub(super) fn commit(&mut self, id: Id, body: &[u8]) {
        names(body, |says, number| {
            let mut slots = self.list.iter_mut();
            let Some(slot) = slots.find(|s| s.is_none_or(|name| name.number == number)) else {
                match says {
                    Says::Fixes => self.more = true,
                    Says::After => self.unread = true,
                }
                return;
            };
            let name = slot.get_or_insert(Name {
                number,
                fixes: None,
                after: false,
            });
            match says {
                Says::Fixes => name.fixes = name.fixes.or(Some(id)),
                Says::After => name.after = true,
            }
        });
    }

    /// Run `prepare` and, in the same transaction, name the issues and look
    /// at the commits of the candidate.
    pub(super) fn txn(
        &self,
        db: &mut Db<'_>,
        ticket: &[u8; 32],
        prepare: CallIn<'_>,
    ) -> Result<bool, Failure> {
        let mut names = [[0; 64]; MAX_NAMED];
        let mut fixes = [[Arg::Value(Uint(0)); 4]; MAX_NAMED];
        let fixed = self.list.iter().flatten();
        let fixed = fixed.filter_map(|name| Some((name.number, name.fixes?)));
        let mut finishes = 0;
        for ((name, args), (number, id)) in names.iter_mut().zip(&mut fixes).zip(fixed) {
            finishes += 1;
            let name = format_into(name, format_args!("{id}")).map_err(|_| invalid())?;
            *args = [
                Arg::Value(Bytes(ticket)),
                Arg::Value(Uint(number)),
                Arg::Value(Text(name)),
                Arg::Value(Value::Bool(self.more)),
            ];
        }
        // Number 0, which is no issue's, stands for those left out.
        if let Some(args) = fixes.first_mut().filter(|_| self.more && finishes == 0) {
            finishes = 1;
            *args = [
                Arg::Value(Bytes(ticket)),
                Arg::Value(Uint(0)),
                Arg::Value(Text("-")),
                Arg::Value(Value::Bool(true)),
            ];
        }
        let after = self.list.iter().flatten().filter(|name| name.after);
        let after = after.map(|name| (name.number, name.fixes.is_some()));
        let after = after.chain(self.unread.then_some((0, false)));
        let mut waits = 0;
        let mut waited = [[Arg::Value(Uint(0)); 3]; MAX_NAMED + 1];
        for (args, (number, own)) in waited.iter_mut().zip(after) {
            waits += 1;
            *args = [
                Arg::Value(Bytes(ticket)),
                Arg::Value(Uint(number)),
                Arg::Value(Value::Bool(own)),
            ];
        }
        let (name, wait) = (db.statement("name_issue")?, db.statement("name_wait")?);
        let fixes = fixes.iter().take(finishes).map(|args| CallIn {
            statement: name,
            args,
        });
        let waited = waited.iter().take(waits).map(|args| CallIn {
            statement: wait,
            args,
        });
        let look = [Arg::Value(Bytes(ticket))];
        let look = CallIn {
            statement: db.statement("take_commits")?,
            args: &look,
        };
        let mut all = [look; 2 * MAX_NAMED + 3];
        let calls = std::iter::once(prepare).chain(fixes).chain(waited);
        for (slot, call) in all.iter_mut().zip(calls) {
            *slot = call;
        }
        db.txn(all.get(..finishes + waits + 2).ok_or_else(invalid)?)
    }
}

/// `first`, then `statement` with each of `args`.
fn calls<'a, const N: usize>(
    first: CallIn<'a>,
    statement: u16,
    args: &'a [[Arg<'a>; N]; MAX_NAMED],
) -> [CallIn<'a>; MAX_NAMED + 1] {
    let mut args = args.iter();
    std::array::from_fn(|i| match i {
        0 => CallIn {
            statement: first.statement,
            args: first.args,
        },
        _ => CallIn {
            statement,
            args: args.next().map_or(&[], |args| args.as_slice()),
        },
    })
}

/// The key of a trailer line, as td-review reads them.
fn trailer(line: &str) -> Option<&str> {
    let (key, _) = line.split_once(':')?;
    let named = key.starts_with(|c: char| c.is_ascii_alphabetic())
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    named.then_some(key)
}

/// The numbers a commit says it finishes or waits for: lines `Fixes #1001`
/// and `After: #1001` alone in the paragraphs right above the trailers, or
/// above a `Next:` block before those. Older commits close with review lines
/// too. Quoted or anywhere else the lines are only text.
fn names(body: &[u8], mut take: impl FnMut(Says, u64)) {
    let line = |line: &str| {
        let of = |prefix| Some(whole(line.strip_prefix(prefix)?).ok()?);
        let fixes = of("Fixes #").map(|n| (Says::Fixes, n));
        fixes.or_else(|| Some((Says::After, of("After: #")?)))
    };
    let Some(at) = body.windows(2).position(|pair| pair == b"\n\n") else {
        return;
    };
    let message = std::str::from_utf8(body.get(at + 2..).unwrap_or_default()).unwrap_or_default();
    let mut blocks = message
        .trim_end()
        .rsplit("\n\n")
        .map(|block| block.trim_matches('\n'))
        .filter(|block| !block.is_empty());
    let trailers = |block: &str| {
        let key = |line| trailer(line).unwrap_or_default();
        let closing = ["Checks", "Reviewed-by", "Review-waiver"];
        block.split('\n').all(|line| trailer(line).is_some())
            && block.split('\n').any(|line| {
                closing
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(key(line)))
            })
    };
    let Some(closing) = blocks.next().filter(|block| trailers(block)) else {
        return;
    };
    let mut block = blocks.next();
    if block.is_some_and(|block| block.starts_with("Next:")) {
        block = blocks.next();
    }
    // `After:` reads as a trailer too. Passed over there it would let the PR
    // land too early without a word. The first paragraph is the subject.
    if block.is_some() {
        for (says, number) in closing.split('\n').filter_map(line) {
            take(says, number);
        }
    }
    while let (Some(text), Some(above)) = (block, blocks.next()) {
        if text.split('\n').any(|text| line(text).is_none()) {
            return;
        }
        for (says, number) in text.split('\n').filter_map(line) {
            take(says, number);
        }
        block = Some(above);
    }
}

/// Where the pass over the landings is. The first call only marks where
/// the log ends.
fn place(db: &mut Db<'_>) -> Result<Option<u64>, Failure> {
    let mut after = None;
    db.query("issue_pass", &[], |r| {
        after = Some(number(&r, 0)?);
        Ok(())
    })?;
    if after.is_none() {
        let mut last = 0;
        db.query("last_landing", &[], |r| {
            last = number(&r, 0)?;
            Ok(())
        })?;
        let begin = CallIn {
            statement: db.statement("begin_issue_pass")?,
            args: &[Arg::Value(Uint(last))],
        };
        db.txn(&[begin])?;
    }
    Ok(after)
}

/// Mark that place before anything lands that the pass must see.
pub(super) fn begin_landed() -> Result<(), Failure> {
    connect(|db| place(db).map(drop))
}

/// Close the issues each landing since the last pass finished, one landing
/// at a time.
pub(super) fn close_landed(mut out: impl Write) -> Result<(), Failure> {
    connect(|db| loop {
        let Some(after) = place(db)? else {
            return Ok(());
        };
        let mut next = None;
        db.query("next_landing", &[Arg::Value(Uint(after))], |r| {
            next = Some((number(&r, 0)?, bytes::<32>(&r, 1)?));
            Ok(())
        })?;
        let Some((generation, ticket)) = next else {
            return Ok(());
        };
        let mut names = [(0, td_alloc::SmallText::<64>::new()); MAX_NAMED];
        let mut n = 0;
        db.query("landing_issues", &[Arg::Value(Bytes(&ticket))], |r| {
            let commit = td_alloc::SmallText::copy(text(&r, 1)?).ok_or_else(invalid)?;
            *names.get_mut(n).ok_or_else(invalid)? = (number(&r, 0)?, commit);
            n += 1;
            Ok(())
        })?;
        let mut args = [[Arg::Value(Uint(0)); 2]; MAX_NAMED];
        for (args, (number, commit)) in args.iter_mut().zip(&names) {
            *args = [Arg::Value(Uint(*number)), Arg::Value(Text(commit.as_str()))];
        }
        let advance = CallIn {
            statement: db.statement("advance_issue_pass")?,
            args: &[Arg::Value(Uint(after)), Arg::Value(Uint(generation))],
        };
        let calls = calls(advance, db.statement("close_landed")?, &args);
        let mut closed = [0; MAX_NAMED];
        let mut slots = closed.iter_mut();
        let result = db.returning(calls.get(..=n).ok_or_else(invalid)?, &mut |r| {
            if let (Ok(number), Some(slot)) = (number(&r, 0), slots.next()) {
                *slot = number;
            }
        });
        match result {
            // Another pass was here first.
            Err(Failure::Refs(refs::Error::Stale)) => return Ok(()),
            result => result?,
        };
        for (number, commit) in names.iter().filter(|(number, _)| closed.contains(number)) {
            if *number != 0 {
                writeln!(out, "closed {number} {}", commit.as_str())?;
            }
        }
        out.flush()?;
    })
}

fn add_area(name: &str) -> Result<(), Failure> {
    if name == "other" {
        return Err(Refused::KnownArea.into());
    }
    match connect(|db| {
        change(
            db,
            "add_area",
            &[Arg::Value(Text(name))],
            None,
            None,
            &mut |_| {},
        )
    }) {
        Err(Failure::Refs(refs::Error::Stale)) => Err(Refused::KnownArea.into()),
        Err(Failure::Issue(Refused::Full)) => Err(Refused::AreasFull.into()),
        result => result,
    }
}

fn remove_area(name: &str) -> Result<(), Failure> {
    if name == "other" {
        return Err(Refused::FixedArea.into());
    }
    let args = [Arg::Value(Text(name))];
    match connect(|db| change(db, "remove_area", &args, None, None, &mut |_| {})) {
        Err(Failure::Refs(refs::Error::Stale)) => Err(Refused::UnknownArea.into()),
        result => result,
    }
}

/// Each area in order. `other` is always one, so no row holds it.
pub(super) fn each_area(
    db: &mut Db<'_>,
    mut take: impl FnMut(&str) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let mut after = false;
    db.query("issue_areas", &[], |r| {
        let name = text(&r, 0)?;
        if !after && name > "other" {
            take("other")?;
            after = true;
        }
        take(name)
    })?;
    if !after {
        take("other")?;
    }
    Ok(())
}

fn areas(mut out: impl Write) -> Result<(), Failure> {
    connect(|db| each_area(db, |name| Ok(writeln!(out, "{name}")?)))?;
    Ok(out.flush()?)
}

/// Every open issue, or those of one area, as the pages order them.
fn open(db: &mut Db<'_>, area: Option<&str>, mut out: impl Write) -> Result<(), Failure> {
    let stale = stale(db)?;
    let args = [Arg::Value(Text(area.unwrap_or_default())), stale];
    let (query, args) = match area {
        Some(_) => ("issues_in", args.as_slice()),
        None => ("issues", args.get(1..).ok_or_else(invalid)?),
    };
    db.query(query, args, |r| {
        write!(
            out,
            "{} {} {} {}",
            number(&r, 0)?,
            priority(number(&r, 1)?)?,
            text(&r, 2)?,
            text(&r, 3)?
        )?;
        match text(&r, 4)? {
            "" => writeln!(out)?,
            claim => writeln!(out, " [{}]", short(claim))?,
        }
        Ok(())
    })
}

/// Every closed issue, the last closed first.
fn closed(mut out: impl Write) -> Result<(), Failure> {
    connect(|db| {
        let mut from = (i64::MAX, 0);
        db.snapshot(|db| loop {
            let mut next = None;
            db.query(
                "issues_closed",
                &[Arg::Value(Value::Time(from.0)), Arg::Value(Uint(from.1))],
                |r| {
                    let (id, at) = (number(&r, 0)?, time(&r, 1)?);
                    writeln!(out, "{id} {at} {} {}", text(&r, 2)?, text(&r, 3)?)?;
                    next = Some((at.0, id));
                    Ok(())
                },
            )?;
            match next {
                Some(next) => from = next,
                None => return Ok(()),
            }
        })
    })?;
    Ok(out.flush()?)
}

fn show(db: &mut Db<'_>, id: u64, mut out: impl Write) -> Result<(), Failure> {
    let mut found = false;
    let args = [Arg::Value(Uint(id)), stale(db)?];
    db.query("issue", &args, |r| {
        found = true;
        let state = if flag(&r, 1)? { "open" } else { "closed" };
        writeln!(
            out,
            "{} {state} {} {}",
            number(&r, 0)?,
            priority(number(&r, 2)?)?,
            text(&r, 3)?
        )?;
        writeln!(out, "filed {} {}", text(&r, 8)?, time(&r, 9)?)?;
        writeln!(out, "changed {} {}", text(&r, 10)?, time(&r, 11)?)?;
        match text(&r, 12)? {
            "" => {}
            claim => writeln!(
                out,
                "claimed {} {} until {}",
                short(claim),
                text(&r, 13)?,
                Utc(until(&r, 14)?)
            )?,
        }
        match (text(&r, 6)?, text(&r, 7)?) {
            ("", "") => {}
            (reason, "") => writeln!(out, "reason {reason}")?,
            (_, commit) => writeln!(out, "landed {commit}")?,
        }
        writeln!(out, "\n{}", text(&r, 4)?)?;
        match text(&r, 5)? {
            "" => {}
            description => writeln!(out, "\n{description}")?,
        }
        Ok(())
    })?;
    if !found {
        return Err(Refused::Missing.into());
    }
    Ok(())
}

/// What `issues` and `issue` ask for.
enum Look<'a> {
    List(Option<&'a str>),
    One(u64),
}

impl<'a> Look<'a> {
    /// None if the command is neither.
    fn parse(op: &str, words: &[&'a str]) -> Result<Option<Self>, Failure> {
        Ok(Some(match (op, words) {
            ("issues", []) => Self::List(None),
            ("issues", [name]) => Self::List(Some(area(name)?)),
            ("issue", [number]) => Self::One(whole(number)?),
            ("issues" | "issue", _) => return Err(Failure::Usage),
            _ => return Ok(None),
        }))
    }

    fn print(&self, db: &mut Db<'_>, out: impl Write) -> Result<(), Failure> {
        match *self {
            Self::List(area) => open(db, area, out),
            Self::One(number) => show(db, number, out),
        }
    }
}

/// Standard input as text with line feeds alone.
fn input(buf: &mut [u8], long: Refused) -> Result<&str, Failure> {
    let mut used = 0;
    let mut stdin = ssh::pace::input();
    while let Some(free) = buf.get_mut(used..).filter(|b| !b.is_empty()) {
        match stdin.read(free) {
            Ok(0) => break,
            Ok(n) => used += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    if used == buf.len() {
        // Without a line end it is all title.
        let titled = long == Refused::Description && !buf.contains(&b'\n');
        return Err(if titled { Refused::Title } else { long }.into());
    }
    let read = buf.get_mut(..used).ok_or_else(invalid)?;
    let kept = unix_lines(read);
    std::str::from_utf8(read.get(..kept).ok_or_else(invalid)?)
        .map_err(|_| Refused::Characters.into())
}

/// An area the list lacks is refused with the list.
fn listing_areas<T>(result: Result<T, Failure>) -> Result<T, Failure> {
    if matches!(result, Err(Failure::Issue(Refused::UnknownArea))) {
        let mut err = io::stderr().lock();
        writeln!(err, "td-forge: the areas are:")?;
        areas(err)?;
    }
    result
}

/// The changes an agent may make too.
fn write(op: &str, words: &[&str], by: By<'_>, mut out: impl Write) -> Result<(), Failure> {
    let mut buf = [0; MAX_INPUT + 1];
    match (op, words) {
        ("issue-new", [name]) => {
            let name = area(name)?;
            let draft = Draft::parse(input(&mut buf, Refused::Description)?)?;
            let number = listing_areas(file(name, &draft, by))?;
            writeln!(out, "{number}")
                .and_then(|()| out.flush())
                .map_err(Failure::IssueFiled)
        }
        ("issue-edit", [number, version, name]) => {
            let (at, name) = ((whole(number)?, whole(version)?), area(name)?);
            let draft = Draft::parse(input(&mut buf, Refused::Description)?)?;
            listing_areas(edit(at, name, &draft, by))
        }
        ("issue-close", [number, version]) => {
            let at = (whole(number)?, whole(version)?);
            close(at, reason(input(&mut buf, Refused::Reason)?)?, by)
        }
        ("issue-claim", [number, name]) => claim(whole(number)?, branch(name, &mut buf)?, by),
        ("issue-release", [number, name]) => {
            release(whole(number)?, Some(branch(name, &mut buf)?), by)
        }
        _ => Err(Failure::Usage),
    }
}

/// The requests an agent's key may make, `REPO` being its project.
pub(super) const AGENT: &[&str] = &[
    "issues",
    "issue",
    "issue-new",
    "issue-edit",
    "issue-close",
    "issue-claim",
    "issue-release",
];

/// Run an agent's request. It needs the access a push needs, checked with
/// what it reads and again in the transaction that writes.
pub(super) fn agent<'a>(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    op: &str,
    mut args: impl Iterator<Item = &'a str>,
    mut out: impl Write,
) -> Result<(), Failure> {
    integrate::check_name(actor)?;
    let mut words = [""; 4];
    let mut n = 0;
    for (word, value) in words.iter_mut().zip(&mut args) {
        *word = value;
        n += 1;
    }
    let words = words.get(..n).ok_or(Failure::Usage)?;
    let look = Look::parse(op, words)?;
    // A slow reader must not pin a database snapshot. The longest list is
    // 1024 lines of at most 388 bytes.
    let size = if look.is_some() { 400 << 10 } else { 0 };
    let mut reply =
        td_alloc::filled_vec(admission, size, 0u8).map_err(|_| refs::Error::Allocation)?;
    let mut dst = reply.as_mut_slice();
    let grant = connect(|db| {
        let (store, epoch) = (db.ready.store_id, db.ready.store_epoch);
        Objects::open(path, &store, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let (_, version) = ssh::authorized(db, admission, actor, format)?;
            if let Some(look) = &look {
                look.print(db, &mut dst)?;
            }
            Ok(Grant {
                version,
                store,
                epoch,
            })
        })
    })?;
    if look.is_some() {
        let left = dst.len();
        out.write_all(reply.get(..size - left).ok_or_else(invalid)?)?;
        return Ok(out.flush()?);
    }
    let by = By {
        actor,
        grant: Some(grant),
    };
    write(op, words, by, out)
}

pub(crate) fn run(
    op: &str,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    const ACTOR: &str = "operator";
    let owned: [Option<OsString>; 4] = std::array::from_fn(|_| args.next());
    let mut words = [""; 4];
    let mut n = 0;
    for (word, value) in words.iter_mut().zip(owned.iter().flatten()) {
        *word = value.to_str().ok_or(Failure::Usage)?;
        n += 1;
    }
    let words = words.get(..n).ok_or(Failure::Usage)?;
    if let Some(look) = Look::parse(op, words)? {
        connect(|db| db.snapshot(|db| look.print(db, &mut out)))?;
        return Ok(out.flush()?);
    }
    match (op, words) {
        ("issues-closed", []) => closed(out),
        ("issue-priority", [number, version, word]) => {
            set_priority((whole(number)?, whole(version)?), word, ACTOR)
        }
        ("issue-reopen", [number, version]) => reopen((whole(number)?, whole(version)?), ACTOR),
        ("issue-release", [number]) => release(whole(number)?, None, By::person(ACTOR)),
        ("issue-areas", []) => areas(out),
        ("close-landed", []) => close_landed(out),
        ("issue-area", ["add", name]) => add_area(area(name)?),
        ("issue-area", ["remove", name]) => remove_area(area(name)?),
        _ => write(op, words, By::person(ACTOR), out),
    }
}

/// The commands `run` takes, each also forwarded by the appliance.
pub(crate) const COMMANDS: &[&str] = &[
    "issues",
    "issues-closed",
    "issue",
    "issue-new",
    "issue-edit",
    "issue-priority",
    "issue-close",
    "issue-reopen",
    "issue-claim",
    "issue-release",
    "issue-areas",
    "close-landed",
    "issue-area",
];

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_line_more_takes_the_place_of_the_oldest() {
        let add = |old: &str, line: &str| {
            with_line(&td_alloc::Alloc::UNLIMITED, old, line)
                .ok()
                .unwrap()
        };
        assert_eq!(add("Why.\n", "- one\n"), "Why.\n- one\n");
        assert_eq!(add("Why.\n- one", "- two\n"), "Why.\n- one\n- two\n");
        // Its only line goes, and what is left fills the room to the byte.
        let why = "w".repeat(MAX_DESCRIPTION - 7);
        let text = add(&format!("{why}\n- one"), "- two\n");
        assert_eq!(text, format!("{why}\n- two\n"));
        assert_eq!(text.len(), MAX_DESCRIPTION);
    }

    #[test]
    fn a_text_is_a_title_then_a_description() {
        let draft = |title, description| Ok(Draft { title, description });
        for (text, want) in [
            ("One", draft("One", "")),
            ("One\n", draft("One", "")),
            ("One\nTwo\n", draft("One", "Two")),
            ("One\n\nTwo\n\n\tThree\n\n", draft("One", "Two\n\n\tThree")),
            ("One\n\n\nTwo", draft("One", "\nTwo")),
            ("", Err(Refused::Title)),
            ("\nTwo", Err(Refused::Title)),
            ("O\tne", Err(Refused::Characters)),
            ("\tOne", Err(Refused::Characters)),
            ("One\r", Err(Refused::Characters)),
            ("\u{2028}One", Err(Refused::Characters)),
            ("One\nTwo\u{2028}", Err(Refused::Characters)),
            ("One\nTwo\r\n", Err(Refused::Characters)),
            ("One\nT\rwo", Err(Refused::Characters)),
            ("One\nT\u{202e}wo", Err(Refused::Characters)),
            ("One\nT\u{2028}wo", Err(Refused::Characters)),
        ] {
            assert_eq!(Draft::parse(text), want, "{text:?}");
        }
        let text = |title: usize, description: usize| {
            format!("{}\n{}", "t".repeat(title), "d".repeat(description))
        };
        assert!(Draft::parse(&text(120, 4096)).is_ok());
        assert_eq!(Draft::parse(&text(121, 1)), Err(Refused::Title));
        assert_eq!(Draft::parse(&text(1, 4097)), Err(Refused::Description));
    }

    #[test]
    fn only_a_carriage_return_before_a_line_feed_goes() {
        for (text, want) in [
            ("", ""),
            ("a\r\nb\r\n", "a\nb\n"),
            ("\r\r\n\r", "\r\n\r"),
            ("a\nb\rc", "a\nb\rc"),
        ] {
            let mut buf = text.as_bytes().to_vec();
            let kept = unix_lines(&mut buf);
            assert_eq!(buf.get(..kept).unwrap(), want.as_bytes(), "{text:?}");
        }
    }

    #[test]
    fn areas_reasons_and_numbers_are_exact() {
        assert!(area("td-web2").is_ok() && area(&"a".repeat(32)).is_ok());
        for bad in ["", "Web", "a b", "a_b", "é", &"a".repeat(33)] {
            assert_eq!(area(bad), Err(Refused::AreaName), "{bad}");
        }
        assert_eq!(reason(" done \n"), Ok("done"));
        assert!(reason(&"r".repeat(256)).is_ok());
        for bad in ["", " \n", "a\nb", "\ndone", &"r".repeat(257)] {
            assert_eq!(reason(bad), Err(Refused::Reason), "{bad}");
        }
        for bad in ["\tdone", "done\r", "done\u{2029}\n"] {
            assert_eq!(reason(bad), Err(Refused::Characters), "{bad:?}");
        }
        assert!(matches!(whole("1001"), Ok(1001)));
        for bad in ["", "0", "01", "+1", "#1001", "18446744073709551616"] {
            assert!(whole(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_a_paragraph_above_the_trailers_finishes_issues() {
        const END: &str = "Checks: all\n";
        let found = |message: &str| {
            let mut numbers = Vec::new();
            let body = format!("tree 1\nauthor A\n\n{message}");
            names(body.as_bytes(), |says, n| {
                assert_eq!(says, Says::Fixes);
                numbers.push(n);
            });
            numbers
        };
        let ends = |text: &str| found(&format!("Subject\n\n{text}\n\n{END}"));
        assert_eq!(ends("Why.\n\nFixes #1001"), [1001]);
        assert_eq!(
            ends("Fixes #1001\nFixes #1002\nFixes #1001"),
            [1001, 1002, 1001]
        );
        assert_eq!(ends("Why.\n\n\nFixes #7\n\n"), [7]);
        assert_eq!(ends("Fixes #1001\n\nNext: the rest\nof it"), [1001]);
        assert_eq!(
            found("Subject\n\nFixes #1001\n\nSigned-off-by: A <a>\nreviewed-by: a/b\n"),
            [1001]
        );
        assert_eq!(
            found("Subject\n\nFixes #1001\n\nReview-waiver: docs-only\nChecks: a\n \n"),
            [1001]
        );
        assert_eq!(
            found("Subject\n\nFixes #1001\n\nReviewed-by: a/b\nReview-effort: high\nChecks: a\n"),
            [1001]
        );
        for text in [
            "Fixes #1001\n\nWhy.",
            "Why.\nFixes #1001",
            "Fixes #1001\nand more",
            "Fixes #1001, #1002",
            "Fixes #1001.",
            "fixes #1001",
            "Fixes: #1001",
            "    Fixes #1001",
            "> Fixes #1001",
            "Fixes #1001\r",
            "Fixes #01001",
            "Fixes #",
            "Next: the rest\n\nFixes #1001\n\nNext: more\n\nand more",
        ] {
            assert_eq!(ends(text), [], "{text:?}");
        }
        for message in [
            "Fixes #1001\n",
            "Subject\n\nFixes #1001\n",
            "Fixes #1001\n\nReviewed-by: a/b\n",
            "Subject\n\nFixes #1001\n\nSigned-off-by: A <a>\n",
            "Subject\n\nFixes #1001\n\nChecks: all\nof them\n",
            "Subject\n\nFixes #1001\n\nIt says\nReviewed-by: a/b\n",
            "Subject\n\nReviewed-by: a/b\n\nFixes #1001\n",
            "",
        ] {
            assert_eq!(found(message), [], "{message:?}");
        }
        let mut none = 0;
        names(b"no message", |_, n| none += n);
        let mut one = 0;
        names(b"author \xff\n\nS\n\nFixes #1\n\nReviewed-by: a", |_, n| {
            one += n
        });
        assert_eq!(one, 1);
        names(b"a\n\nb\xff\n\nFixes #1\n\nReviewed-by: a", |_, n| {
            none += n
        });
        assert_eq!(none, 0);
    }

    #[test]
    fn a_wait_is_read_above_the_trailers_and_among_them() {
        let found = |message: &str| {
            let mut said = Vec::new();
            names(format!("tree 1\n\n{message}").as_bytes(), |says, n| {
                said.push((says, n));
            });
            said.sort_unstable_by_key(|(_, n)| *n);
            said
        };
        let (fixes, after) = (Says::Fixes, Says::After);
        for (text, want) in [
            ("Why.\n\nAfter: #1\n\nChecks: a", &[(after, 1)][..]),
            ("After: #1\n\nNext: the rest\n\nChecks: a", &[(after, 1)]),
            // One paragraph, or one for each, in any order.
            (
                "Fixes #1\nAfter: #2\nAfter: #3\n\nChecks: a",
                &[(fixes, 1), (after, 2), (after, 3)],
            ),
            (
                "Fixes #1\n\nAfter: #2\n\nChecks: a",
                &[(fixes, 1), (after, 2)],
            ),
            (
                "After: #1\n\n\nFixes #2\n\nChecks: a",
                &[(after, 1), (fixes, 2)],
            ),
            // It looks like a trailer.
            ("Why.\n\nAfter: #1\nChecks: a", &[(after, 1)]),
            (
                "Fixes #1\n\nChecks: a\nAfter: #2",
                &[(fixes, 1), (after, 2)],
            ),
            // Only text.
            ("After: #1\n\nWhy.\n\nChecks: a", &[]),
            ("Why.\nAfter: #1\n\nChecks: a", &[]),
            ("After: #1\nand more\n\nChecks: a", &[]),
            ("After: #1, #2\n\nChecks: a", &[]),
            ("After #1\n\nChecks: a", &[]),
            ("after: #1\n\nChecks: a", &[]),
            ("> After: #1\n\nChecks: a", &[]),
            ("After: #01\n\nChecks: a", &[]),
            ("After: #1", &[]),
        ] {
            assert_eq!(found(&format!("Subject\n\n{text}\n")), want, "{text:?}");
        }
        assert_eq!(found("After: #1\n\nChecks: a\n"), []);
        assert_eq!(found("After: #1\nChecks: a\n"), []);
    }

    #[test]
    fn a_candidate_names_32_issues_once_each() {
        let id = |byte| Id::Sha1([byte; 20]);
        let mut named = Named::new();
        let body = |from: u64, to: u64| {
            let lines: Vec<_> = (from..=to).map(|n| format!("Fixes #{n}")).collect();
            format!("t\n\nS\n\n{}\n\nReviewed-by: a", lines.join("\n"))
        };
        named.commit(id(1), body(1, 20).as_bytes());
        named.commit(id(2), body(15, 32).as_bytes());
        assert!(!named.more);
        let list: Vec<_> = named.list.iter().flatten().copied().collect();
        let name = |number, by| Name {
            number,
            fixes: Some(id(by)),
            after: false,
        };
        let first = (1..=20).map(|n| name(n, 1));
        assert_eq!(
            list,
            first
                .chain((21..=32).map(|n| name(n, 2)))
                .collect::<Vec<_>>()
        );
        named.commit(id(3), body(32, 33).as_bytes());
        assert!(named.more && !named.unread);
        // One that it waits for takes a place of the same 32.
        named.commit(id(4), b"t\n\nS\n\nAfter: #32\n\nChecks: a");
        let last = named.list.last().copied().flatten().unwrap();
        assert!(last.after && last.fixes == Some(id(2)) && !named.unread);
        named.commit(id(4), b"t\n\nS\n\nAfter: #34\n\nChecks: a");
        assert!(named.unread);
    }
}
