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
fn plain(text: &str, lines: bool) -> Result<(), Refused> {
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
            db.query("issue", &[Arg::Value(Uint(number))], |r| {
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
    let args = area.map(|name| [Arg::Value(Text(name))]);
    let (query, args): (_, &[Arg<'_>]) = match &args {
        Some(args) => ("issues_in", args),
        None => ("issues", &[]),
    };
    db.query(query, args, |r| {
        Ok(writeln!(
            out,
            "{} {} {} {}",
            number(&r, 0)?,
            priority(number(&r, 1)?)?,
            text(&r, 2)?,
            text(&r, 3)?
        )?)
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
    db.query("issue", &[Arg::Value(Uint(id))], |r| {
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
    let mut stdin = io::stdin().lock();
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
        _ => Err(Failure::Usage),
    }
}

/// The requests an agent's key may make, `REPO` being its project.
pub(super) const AGENT: &[&str] = &["issues", "issue", "issue-new", "issue-edit", "issue-close"];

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
    // 1024 lines of at most 185 bytes.
    let size = if look.is_some() { 192 << 10 } else { 0 };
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
        ("issue-areas", []) => areas(out),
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
    "issue-areas",
    "issue-area",
];

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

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
}
