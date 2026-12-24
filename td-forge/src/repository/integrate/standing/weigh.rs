//! What a candidate changes beyond the change the owner approved
//! (DESIGN.md, "Standing approval"). Whatever cannot be compared exactly
//! asks the owner.
use super::policy::Policy;
use super::*;
use review::{field, tally, Change, Side};
use td_git::pack::Error;

/// Files a push may change since the approval, whatever their size.
const MAX_FILES: usize = 256;
/// A changed line counts once per this many bytes, so that the limit on
/// lines also bounds what they hold.
const LINE_BYTES: usize = 100;
/// The longest line that may change without asking.
const MAX_LINE: usize = 400;
const MAGIC: &[u8] = b"td-forge approved change v1\n";
/// Contents an approval's record keeps; a file past them asks if it
/// changes and its repository copy is gone.
const MAX_KEPT: usize = 8 << 20;
pub(super) const MAX_RECORD: usize = 32 << 20;

/// Why a candidate needs the owner, or that it does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::repository::integrate) enum Verdict {
    Minor,
    /// More changed lines than the policy allows.
    Lines,
    /// More changed files than this compares.
    Files,
    /// A file outside the approved change, its tests and its documents.
    Untouched,
    /// A file the policy reserves.
    Protected,
    /// Changed text the policy reserves.
    Text,
    /// A changed line longer than a reader takes in.
    Long,
    /// Lines removed from a test the approved change did not touch.
    Removed,
    /// Contents without an exact line comparison.
    Contents,
    /// A change of file type or mode.
    Mode,
    /// A commit under an author the approval does not name.
    Author,
    /// A new commit that changes no file.
    Empty,
    /// Main changed the same file since the approval.
    Moved,
    /// Main has no valid policy.
    Policy,
    /// The repository could not supply the comparison.
    Unreadable,
}

impl Verdict {
    pub(in crate::repository::integrate) const ALL: &[(Self, &str)] = &[
        (Self::Minor, "minor"),
        (Self::Lines, "lines"),
        (Self::Files, "files"),
        (Self::Untouched, "untouched"),
        (Self::Protected, "protected"),
        (Self::Text, "text"),
        (Self::Long, "long"),
        (Self::Removed, "removed"),
        (Self::Contents, "contents"),
        (Self::Mode, "mode"),
        (Self::Author, "author"),
        (Self::Empty, "empty"),
        (Self::Moved, "moved"),
        (Self::Policy, "policy"),
        (Self::Unreadable, "unreadable"),
    ];

    pub(super) fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(v, _)| *v == self)
            .map_or("unreadable", |(_, name)| name)
    }

    pub(super) fn parse(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|(_, n)| *n == name).map(|(v, _)| *v)
    }
}

/// Which weighing decided a verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::repository::integrate) enum Basis {
    /// The files the candidate leaves.
    Result,
    /// The commits that are not approved ones.
    Commits,
    /// Those commits, while every file is left as approved.
    Rewrite,
}

impl Basis {
    const ALL: &[(Self, &str)] = &[
        (Self::Result, "result"),
        (Self::Commits, "commits"),
        (Self::Rewrite, "rewrite"),
    ];

    pub(super) fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(b, _)| *b == self)
            .map_or("result", |(_, name)| name)
    }

    pub(super) fn parse(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|(_, n)| *n == name).map(|(b, _)| *b)
    }
}

/// One verdict with the lines counted, the weighing and the file that
/// decided it.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::repository::integrate) struct Weight {
    pub(in crate::repository::integrate) verdict: Verdict,
    pub(in crate::repository::integrate) basis: Basis,
    pub(in crate::repository::integrate) lines: u64,
    pub(in crate::repository::integrate) path: Vec<u8>,
}

impl Weight {
    pub(super) fn plain(verdict: Verdict) -> Self {
        Self {
            verdict,
            basis: Basis::Result,
            lines: 0,
            path: Vec::new(),
        }
    }
}

/// Raw diff records, in the byte order of their paths.
pub(super) fn records<'a>(
    admission: &impl Reservations,
    mut raw: &'a [u8],
) -> Result<Vec<Change<'a>>, Failure> {
    let mut list: Vec<Change<'a>> = Vec::new();
    while !raw.is_empty() {
        let change = Change::parse(field(&mut raw)?, field(&mut raw)?)?;
        // Lookups below search by path.
        if list.last().is_some_and(|last| last.path >= change.path) {
            return Err(invalid().into());
        }
        td_alloc::push_in(admission, &mut list, change).map_err(Error::from)?;
    }
    Ok(list)
}

fn find<'a>(list: &[Change<'a>], path: &[u8]) -> Option<Change<'a>> {
    let at = list.binary_search_by(|c| c.path.cmp(path)).ok()?;
    list.get(at).copied()
}

/// One commit of a replayed change.
#[derive(Clone, Copy)]
pub(in crate::repository::integrate) struct Step<'a> {
    /// Its place in the candidate, from 1.
    pub(in crate::repository::integrate) at: usize,
    /// The submitted commit's ID.
    id: &'a [u8],
    /// What it changes against the commit below it.
    raw: &'a [u8],
    /// Its author's name and address.
    author: &'a [u8],
    /// Its message, after the blank line and any header a replay would
    /// refuse.
    text: &'a [u8],
}

impl<'a> Step<'a> {
    pub(in crate::repository::integrate) fn changes(
        &self,
        admission: &impl Reservations,
    ) -> Result<Vec<Change<'a>>, Failure> {
        records(admission, self.raw)
    }

    /// Its author's name and address, if they are text.
    pub(in crate::repository::integrate) fn author(&self) -> Option<&'a str> {
        std::str::from_utf8(self.author).ok()
    }

    /// The first line of its message, if it is text.
    pub(in crate::repository::integrate) fn subject(&self) -> Option<&'a str> {
        let mut rest = self.text;
        // A header a replay would refuse comes before the blank line.
        while !rest.starts_with(b"\n") {
            let end = rest.iter().position(|&b| b == b'\n')?;
            rest = rest.get(end + 1..)?;
        }
        let line = rest.get(1..)?.split(|&b| b == b'\n').next()?;
        std::str::from_utf8(line).ok()
    }
}

/// What a message is compared with when there is none to compare.
const NO_TEXT: &[u8] = b"\n";

/// A commit's author and text. Its committer and both dates are left out:
/// whoever rebases it sets them.
fn described(body: &[u8]) -> Result<(&[u8], &[u8]), Failure> {
    let (mut rest, mut author) = (body, None);
    loop {
        let end = rest.iter().position(|&b| b == b'\n').ok_or_else(invalid)?;
        let (line, after) = rest.split_at_checked(end + 1).ok_or_else(invalid)?;
        rest = after;
        if let Some(who) = line.strip_prefix(b"author ") {
            let mail = who.iter().rposition(|&b| b == b'>').ok_or_else(invalid)?;
            author = who.get(..=mail);
        } else if line.starts_with(b"committer ") {
            return Ok((author.ok_or_else(invalid)?, rest));
        }
    }
}

/// Split a landing review into the combined raw changes and its commits,
/// whose objects are `bodies`. A commit starts with its ID, a change with
/// a colon.
pub(super) fn series<'a>(
    admission: &impl Reservations,
    data: &'a [u8],
    mut bodies: impl Iterator<Item = &'a [u8]>,
) -> Result<(&'a [u8], Vec<Step<'a>>), Failure> {
    let mut steps: Vec<Step<'a>> = Vec::new();
    let mut rest = data;
    let run = |rest: &mut &'a [u8]| -> Result<&'a [u8], Failure> {
        let start = *rest;
        while rest.starts_with(b":") {
            field(rest)?;
            field(rest)?;
        }
        let length = start.len().checked_sub(rest.len()).ok_or_else(invalid)?;
        Ok(start.get(..length).ok_or_else(invalid)?)
    };
    let combined = run(&mut rest)?;
    while !rest.is_empty() {
        let id = field(&mut rest)?;
        let raw = run(&mut rest)?;
        let (author, text) = described(bodies.next().ok_or_else(invalid)?)?;
        let at = steps.len() + 1;
        let step = Step {
            at,
            id,
            raw,
            author,
            text,
        };
        td_alloc::push_in(admission, &mut steps, step).map_err(Error::from)?;
    }
    if bodies.next().is_some() {
        return Err(invalid().into());
    }
    Ok((combined, steps))
}

/// A candidate's commit that is not an approved one as it was.
pub(in crate::repository::integrate) struct Fresh<'a> {
    pub(in crate::repository::integrate) step: Step<'a>,
    /// The approved commit whose changes it makes under other words.
    was: Option<Step<'a>>,
}

impl Fresh<'_> {
    /// What differs from the approved commit that makes its changes.
    pub(in crate::repository::integrate) fn reworded(&self) -> Option<&'static str> {
        let was = self.was?;
        Some(
            match (was.author == self.step.author, was.text == self.step.text) {
                (true, _) => "message",
                (_, true) => "author",
                _ => "author and message",
            },
        )
    }
}

/// The candidate's commits that are not among those approved. A commit is
/// one of them if it makes the same change to the same contents, which a
/// clean replay onto a newer main leaves as it was, with the same author
/// and message. Each counts once.
pub(super) fn unapproved<'a>(
    admission: &impl Reservations,
    approved: &[Step<'a>],
    candidate: &[Step<'a>],
) -> Result<Vec<Fresh<'a>>, Failure> {
    let mut used = td_alloc::filled_vec(admission, approved.len(), false).map_err(Error::from)?;
    let mut rest = Vec::new();
    // Unchanged commits first, so that a changed one takes no other's place.
    for step in candidate {
        let whole =
            |a: &Step<'_>| a.raw == step.raw && a.author == step.author && a.text == step.text;
        match take(approved, &mut used, whole) {
            Some(_) => {}
            None => td_alloc::push_in(admission, &mut rest, *step).map_err(Error::from)?,
        }
    }
    let mut fresh = Vec::new();
    for step in rest {
        let was = take(approved, &mut used, |a| {
            a.raw == step.raw && a.author == step.author
        });
        let was = match was {
            None => take(approved, &mut used, |a| a.raw == step.raw),
            found => found,
        };
        td_alloc::push_in(admission, &mut fresh, Fresh { step, was }).map_err(Error::from)?;
    }
    Ok(fresh)
}

/// The paths main changed both before the approval, since the branch's fork,
/// and after it. `whole` is all main changed since the fork, and `moved`
/// since the approval.
pub(super) fn twice<'a>(
    admission: &impl Reservations,
    whole: &[Change<'_>],
    moved: &[Change<'a>],
) -> Result<Vec<&'a [u8]>, Failure> {
    let mut paths = Vec::new();
    for change in moved {
        let fork = find(whole, change.path).map_or(change.new, |c| c.old);
        if fork != change.old {
            td_alloc::push_in(admission, &mut paths, change.path).map_err(Error::from)?;
        }
    }
    Ok(paths)
}

/// The first of these paths that one of the commits changes.
pub(super) fn touched<'a>(
    admission: &impl Reservations,
    paths: &[&'a [u8]],
    steps: &[Step<'_>],
) -> Result<Option<&'a [u8]>, Failure> {
    if paths.is_empty() {
        return Ok(None);
    }
    for step in steps {
        let changes = step.changes(admission)?;
        if let Some(path) = paths.iter().find(|p| find(&changes, p).is_some()) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// The approved commits and those on top, if the approved ones lie unchanged
/// below. A branch is linear, so the same last commit at the same place has
/// the same commits below it.
pub(super) fn on_top<'a, 'r>(
    approved: &[Step<'_>],
    candidate: &'r [Step<'a>],
) -> Option<(&'r [Step<'a>], &'r [Step<'a>])> {
    let (below, new) = candidate.split_at_checked(approved.len())?;
    (below.last()?.id == approved.last()?.id).then_some((below, new))
}

/// What commits on top of the approved ones change between them, path by
/// path, and those commits, each of them new.
pub(super) fn above<'a>(
    admission: &impl Reservations,
    steps: &[Step<'a>],
) -> Result<(Vec<Delta<'a>>, Vec<Fresh<'a>>), Failure> {
    let (mut all, mut fresh) = (Vec::new(), Vec::new());
    for step in steps {
        for change in step.changes(admission)? {
            td_alloc::push_in(admission, &mut all, (step.at, change)).map_err(Error::from)?;
        }
        let new = Fresh {
            step: *step,
            was: None,
        };
        td_alloc::push_in(admission, &mut fresh, new).map_err(Error::from)?;
    }
    all.sort_unstable_by_key(|(at, change)| (change.path, *at));
    let mut deltas: Vec<Delta<'a>> = Vec::new();
    for run in all.chunk_by(|a, b| a.1.path == b.1.path) {
        let (Some((_, first)), Some((_, last))) = (run.first(), run.last()) else {
            continue;
        };
        if first.old != last.new {
            let delta = Delta {
                path: first.path,
                expected: first.old,
                actual: last.new,
            };
            td_alloc::push_in(admission, &mut deltas, delta).map_err(Error::from)?;
        }
    }
    Ok((deltas, fresh))
}

/// The first approved commit left that this accepts, now used.
fn take<'a>(
    approved: &[Step<'a>],
    used: &mut [bool],
    accepts: impl Fn(&Step<'a>) -> bool,
) -> Option<Step<'a>> {
    let (step, used) = approved
        .iter()
        .zip(used)
        .find(|(step, used)| !**used && accepts(step))?;
    *used = true;
    Some(*step)
}

/// What the owner approved: the raw changes of the candidate, its commits,
/// and the text of its files, which a rewritten branch no longer holds.
pub(super) struct Approved<'a> {
    pub(super) changes: Vec<Change<'a>>,
    pub(super) steps: Vec<Step<'a>>,
    texts: Vec<(&'a str, &'a [u8])>,
}

fn part<'a>(data: &mut &'a [u8]) -> Result<&'a [u8], Failure> {
    let (length, rest) = data.split_first_chunk::<8>().ok_or_else(invalid)?;
    let length = usize::try_from(u64::from_be_bytes(*length)).map_err(|_| invalid())?;
    let (body, rest) = rest.split_at_checked(length).ok_or_else(invalid)?;
    *data = rest;
    Ok(body)
}

impl<'a> Approved<'a> {
    pub(super) fn parse(admission: &impl Reservations, data: &'a [u8]) -> Result<Self, Failure> {
        let mut data = data.strip_prefix(MAGIC).ok_or_else(invalid)?;
        let raw = part(&mut data)?;
        let (mut list, mut bodies) = (part(&mut data)?, Vec::new());
        while !list.is_empty() {
            td_alloc::push_in(admission, &mut bodies, part(&mut list)?).map_err(Error::from)?;
        }
        let (combined, steps) = series(admission, raw, bodies.iter().copied())?;
        let changes = records(admission, combined)?;
        let mut texts = Vec::new();
        while !data.is_empty() {
            let id = std::str::from_utf8(part(&mut data)?).map_err(|_| invalid())?;
            td_alloc::push_in(admission, &mut texts, (id, part(&mut data)?))
                .map_err(Error::from)?;
        }
        Ok(Self {
            changes,
            steps,
            texts,
        })
    }

    pub(super) fn text(&self, id: &str) -> Option<&'a [u8]> {
        self.texts.iter().find(|(i, _)| *i == id).map(|(_, t)| *t)
    }
}

/// Where contents are read, by the ID a raw record names. `None` when no
/// closure at hand holds it.
pub(in crate::repository::integrate) trait Contents {
    fn read(&mut self, id: &str) -> Result<Option<Vec<u8>>, Failure>;
}

/// Record an approved candidate's landing review, its commits and the text
/// of its files.
pub(super) fn record<'a, I: Iterator<Item = &'a [u8]>>(
    admission: &impl Reservations,
    raw: &'a [u8],
    bodies: impl Fn() -> I,
    source: &mut impl Contents,
) -> Result<Vec<u8>, Failure> {
    let mut out = Vec::new();
    let add = |out: &mut Vec<u8>, bytes: &[u8]| -> Result<(), Failure> {
        for piece in [&(bytes.len() as u64).to_be_bytes()[..], bytes] {
            td_alloc::extend_from_slice_in(admission, out, piece).map_err(Error::from)?;
        }
        Ok(())
    };
    td_alloc::extend_from_slice_in(admission, &mut out, MAGIC).map_err(Error::from)?;
    add(&mut out, raw)?;
    let mut list = Vec::new();
    for body in bodies() {
        add(&mut list, body)?;
    }
    add(&mut out, &list)?;
    drop(list);
    let mut kept = 0usize;
    for change in records(admission, series(admission, raw, bodies())?.0)? {
        if !regular(change.new) {
            continue;
        }
        let Some(data) = source.read(change.new.id)? else {
            continue;
        };
        // Only text the comparison takes is worth keeping.
        if !review::comparable(&data) || kept.saturating_add(data.len()) > MAX_KEPT {
            continue;
        }
        kept = kept.saturating_add(data.len());
        add(&mut out, change.new.id.as_bytes())?;
        add(&mut out, &data)?;
    }
    if out.len() > MAX_RECORD {
        return Err(Error::Limit.into());
    }
    Ok(out)
}

fn regular(side: Side<'_>) -> bool {
    matches!(side.mode, "100644" | "100755")
}

fn absent(side: Side<'_>) -> bool {
    side.mode == "000000"
}

/// The directory of the repository's root that holds this path.
fn top(path: &[u8]) -> Option<&[u8]> {
    let at = path.iter().position(|&b| b == b'/')?;
    path.get(..at)
}

fn below<'a>(path: &'a [u8], directory: &[u8]) -> Option<&'a [u8]> {
    path.strip_prefix(directory)?.strip_prefix(b"/")
}

/// A path's directory, empty at the root, and its file name.
fn split(path: &[u8]) -> (&[u8], &[u8]) {
    let at = path.iter().rposition(|&b| b == b'/');
    match at.and_then(|at| path.split_at_checked(at)) {
        Some((directory, rest)) => (directory, rest.get(1..).unwrap_or_default()),
        None => (b"", path),
    }
}

/// How the approval covers changing a path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cover {
    /// The approved change touched it.
    Touched,
    /// A document of a touched file's directory or crate.
    Document,
    /// The test file of a touched file's module or directory.
    Test,
}

/// The module a test file's name says it tests: `x_tests.rs` is `x`'s, and
/// `tests.rs` its directory's.
pub(super) fn tested(file: &[u8]) -> Option<&[u8]> {
    if file == b"tests.rs" {
        return Some(b"");
    }
    let name = file.strip_suffix(b".rs")?;
    name.strip_suffix(b"_test")
        .or_else(|| name.strip_suffix(b"_tests"))
}

/// Whether `path` belongs to the touched file as its document or test.
fn belongs(path: &[u8], touched: &[u8]) -> Option<Cover> {
    let root = top(path)?;
    if top(touched)? != root {
        return None;
    }
    let ((directory, file), (home, source)) = (split(path), split(touched));
    if file.ends_with(b".md") {
        let near = directory == home
            || directory == root
            || below(path, root).is_some_and(|p| p.starts_with(b"docs/"));
        return near.then_some(Cover::Document);
    }
    // A directory module is named by its directory.
    let module = match source.strip_suffix(b".rs")? {
        b"mod" => split(home).1,
        name => name,
    };
    let own = || home == split(directory).0 && split(directory).1 == module;
    let test = if below(path, root).is_some_and(|p| p.starts_with(b"tests/")) {
        let name = file.strip_suffix(b".rs")?;
        name == module || tested(file) == Some(module)
    } else {
        tested(file).is_some() && (directory == home || own())
    };
    test.then_some(Cover::Test)
}

/// Whether the approval covers changing this path at all.
fn covered(approved: &[Change<'_>], path: &[u8]) -> Option<Cover> {
    if find(approved, path).is_some() {
        return Some(Cover::Touched);
    }
    approved.iter().find_map(|c| belongs(path, c.path))
}

/// One path whose content is not what replaying the approval would give.
#[derive(Clone, Copy)]
pub(in crate::repository::integrate) struct Delta<'a> {
    pub(in crate::repository::integrate) path: &'a [u8],
    pub(in crate::repository::integrate) expected: Side<'a>,
    pub(in crate::repository::integrate) actual: Side<'a>,
}

/// Compare, path by path, the candidate with a clean replay of the
/// approved change onto the candidate's main. `moved` is what main
/// changed since the approval. `Err` names a path both changed.
pub(super) fn deltas<'a>(
    admission: &impl Reservations,
    approved: &[Change<'a>],
    moved: &[Change<'a>],
    candidate: &[Change<'a>],
) -> Result<Result<Vec<Delta<'a>>, &'a [u8]>, Failure> {
    let mut list = Vec::new();
    let (mut a, mut b) = (approved.iter().peekable(), candidate.iter().peekable());
    loop {
        let path = match (a.peek(), b.peek()) {
            (None, None) => return Ok(Ok(list)),
            (Some(x), None) => x.path,
            (None, Some(y)) => y.path,
            (Some(x), Some(y)) => x.path.min(y.path),
        };
        let old = a.next_if(|c| c.path == path);
        let new = b.next_if(|c| c.path == path);
        let main = find(moved, path);
        // The path's state in the candidate's main.
        let base = match (new, main, old) {
            (Some(n), _, _) => n.old,
            (None, Some(m), _) => m.new,
            (None, None, Some(o)) => o.old,
            (None, None, None) => return Err(invalid().into()),
        };
        let expected = match old {
            None => base,
            // By whole files, even where the forge's replay merged lines.
            Some(o) if base == o.old || base == o.new => o.new,
            Some(_) => return Ok(Err(path)),
        };
        let actual = new.map_or(base, |n| n.new);
        if expected != actual {
            let delta = Delta {
                path,
                expected,
                actual,
            };
            td_alloc::push_in(admission, &mut list, delta).map_err(Error::from)?;
        }
    }
}

/// Weighs changes one by one against the policy and the approval.
struct Scale<'r, 'p, A> {
    admission: &'r A,
    policy: &'r Policy<'p>,
    approved: &'r [Change<'r>],
}

/// What a changed line counts, and whether it is too long to land.
fn line_weight(line: &str) -> (u64, bool) {
    let length = line.trim_end_matches('\n').len();
    let weight = length.div_ceil(LINE_BYTES).max(1);
    (weight as u64, length > MAX_LINE)
}

impl<A: Reservations> Scale<'_, '_, A> {
    /// Add one change's lines, or say why it asks.
    fn add(
        &self,
        delta: &Delta<'_>,
        source: &mut dyn Contents,
        lines: &mut u64,
    ) -> Result<Option<Verdict>, Failure> {
        if self.policy.protects(delta.path) {
            return Ok(Some(Verdict::Protected));
        }
        let Some(cover) = covered(self.approved, delta.path) else {
            return Ok(Some(Verdict::Untouched));
        };
        let (old, new) = (delta.expected, delta.actual);
        let plain = (regular(old) && old.mode == new.mode)
            || (absent(old) && new.mode == "100644")
            || (old.mode == "100644" && absent(new));
        if !plain {
            return Ok(Some(Verdict::Mode));
        }
        let mut read = |side: Side<'_>| {
            if absent(side) {
                Ok(Some(Vec::new()))
            } else {
                source.read(side.id)
            }
        };
        let (Some(before), Some(after)) = (read(old)?, read(new)?) else {
            return Ok(Some(Verdict::Contents));
        };
        let (mut flagged, mut long, mut removed) = (false, false, false);
        let exact = tally(self.admission, &before, &after, |sign, line| {
            let (weight, over) = line_weight(line);
            flagged |= self.policy.flags_line(line);
            long |= over;
            removed |= sign == '-';
            *lines = lines.saturating_add(weight);
        })?;
        Ok(if !exact {
            Some(Verdict::Contents)
        } else if flagged
            || self.policy.flags_file(delta.path, &before)
            || self.policy.flags_file(delta.path, &after)
        {
            Some(Verdict::Text)
        } else if long {
            Some(Verdict::Long)
        } else if removed && cover == Cover::Test {
            Some(Verdict::Removed)
        } else {
            None
        })
    }
}

impl<A: Reservations> Scale<'_, '_, A> {
    /// Add the lines of what a commit says and the approved one did not, or
    /// say why it asks.
    fn said(
        &self,
        fresh: &Fresh<'_>,
        steps: &[Step<'_>],
        lines: &mut u64,
    ) -> Result<Option<Verdict>, Failure> {
        let author = fresh.step.author;
        let before = match fresh.was {
            Some(was) if was.author == author => was.text,
            None if fresh.step.raw.is_empty() => return Ok(Some(Verdict::Empty)),
            None if steps.iter().any(|s| s.author == author) => NO_TEXT,
            _ => return Ok(Some(Verdict::Author)),
        };
        let mut long = false;
        let exact = tally(self.admission, before, fresh.step.text, |_, line| {
            let (weight, over) = line_weight(line);
            long |= over;
            *lines = lines.saturating_add(weight);
        })?;
        Ok(if !exact {
            Some(Verdict::Contents)
        } else {
            long.then_some(Verdict::Long)
        })
    }
}

/// Weigh what a candidate holds beyond the approval under main's policy:
/// the files it leaves otherwise, and each commit of its own, since main
/// keeps every commit and not only their sum. The two are bounds on the
/// same change, so the larger counts.
pub(super) fn weigh(
    admission: &impl Reservations,
    policy: &Policy<'_>,
    approved: (&[Change<'_>], &[Step<'_>]),
    deltas: &[Delta<'_>],
    fresh: &[Fresh<'_>],
    source: &mut dyn Contents,
) -> Result<Weight, Failure> {
    let (approved, steps) = approved;
    let scale = Scale {
        admission,
        policy,
        approved,
    };
    let ask = |verdict, basis, path| -> Result<Weight, Failure> {
        Ok(Weight {
            verdict,
            basis,
            lines: 0,
            path: td_alloc::copy_vec(admission, path).map_err(Error::from)?,
        })
    };
    let (mut net, mut sum, mut files) = (0u64, 0u64, 0usize);
    if deltas.len() > MAX_FILES {
        return ask(Verdict::Files, Basis::Result, b"");
    }
    for delta in deltas {
        if let Some(verdict) = scale.add(delta, source, &mut net)? {
            return ask(verdict, Basis::Result, delta.path);
        }
    }
    let commits = if deltas.is_empty() {
        Basis::Rewrite
    } else {
        Basis::Commits
    };
    for commit in fresh {
        if let Some(verdict) = scale.said(commit, steps, &mut sum)? {
            return ask(verdict, commits, b"");
        }
        // The files of an approved commit are approved.
        if commit.was.is_some() {
            continue;
        }
        for change in commit.step.changes(admission)? {
            files += 1;
            if files > MAX_FILES {
                return ask(Verdict::Files, commits, b"");
            }
            let delta = Delta {
                path: change.path,
                expected: change.old,
                actual: change.new,
            };
            if let Some(verdict) = scale.add(&delta, source, &mut sum)? {
                return ask(verdict, commits, delta.path);
            }
        }
    }
    let lines = net.max(sum);
    Ok(Weight {
        verdict: if lines > policy.limit {
            Verdict::Lines
        } else {
            Verdict::Minor
        },
        basis: if sum > net { commits } else { Basis::Result },
        lines,
        path: Vec::new(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use td_alloc::Alloc;

    const FILE: &str = "100644";
    const NONE: &str = "000000";

    /// Contents by a made-up ID, forty hexadecimal digits.
    #[derive(Default)]
    struct Texts(BTreeMap<String, Vec<u8>>);

    impl Texts {
        fn add(&mut self, text: impl AsRef<[u8]>) -> String {
            let id = format!("{:040x}", self.0.len() + 1);
            self.0.insert(id.clone(), text.as_ref().to_vec());
            id
        }
    }

    impl Contents for Texts {
        fn read(&mut self, id: &str) -> Result<Option<Vec<u8>>, Failure> {
            Ok(self.0.get(id).cloned())
        }
    }

    fn zero() -> String {
        "0".repeat(40)
    }

    type State<'a> = (&'a str, &'a str);

    fn raw(list: &[(&str, State<'_>, State<'_>)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (path, old, new) in list {
            let status = match (old.0, new.0) {
                (NONE, _) => 'A',
                (_, NONE) => 'D',
                _ => 'M',
            };
            out.extend_from_slice(
                format!(
                    ":{} {} {} {} {status}\0{path}\0",
                    old.0, new.0, old.1, new.1
                )
                .as_bytes(),
            );
        }
        out
    }

    const RULES: &[u8] =
        b"auto-land 1\nlines 4\nopen a\nopen b\nopen start\nopen tests\nopen README.md\npath a/key\nname Cargo.toml\ntext unsafe\nword .rs unsafe\n";

    fn judge(approved: &[u8], moved: &[u8], candidate: &[u8], texts: &mut Texts) -> Weight {
        let unlimited = Alloc::UNLIMITED;
        let admission = &unlimited;
        let policy = Policy::parse(RULES).unwrap();
        let list = |raw| records(admission, raw).ok().unwrap();
        let (a, m, c) = (list(approved), list(moved), list(candidate));
        match deltas(admission, &a, &m, &c) {
            Ok(Ok(found)) => match weigh(admission, &policy, (&a, &[]), &found, &[], texts) {
                Ok(weight) => weight,
                Err(_) => Weight::plain(Verdict::Unreadable),
            },
            Ok(Err(path)) => Weight {
                verdict: Verdict::Moved,
                basis: Basis::Result,
                lines: 0,
                path: path.to_vec(),
            },
            Err(_) => Weight::plain(Verdict::Unreadable),
        }
    }

    fn numbered(n: usize) -> String {
        (0..n).map(|i| format!("line {i}\n")).collect()
    }

    /// Weigh a push that leaves the approved `a/x.rs` with `text`.
    fn edit(text: impl AsRef<[u8]>) -> (Verdict, u64) {
        let mut t = Texts::default();
        let (old, ok) = (t.add("old\n"), t.add(numbered(9)));
        let new = t.add(text);
        let approved = raw(&[("a/x.rs", (FILE, &old), (FILE, &ok))]);
        let pushed = raw(&[("a/x.rs", (FILE, &old), (FILE, &new))]);
        let w = judge(&approved, b"", &pushed, &mut t);
        (w.verdict, w.lines)
    }

    /// Weigh a push that also changes `path` from `old` to `new`.
    fn also(path: &str, old: (&str, &str), new: (&str, &str)) -> (Verdict, String) {
        let mut t = Texts::default();
        let (a, b) = (t.add("a\n"), t.add("b\n"));
        let (before, after) = (t.add(old.1), t.add(new.1));
        let zero = zero();
        let side = |(mode, _): (&'static str, &str), id: &str| {
            (
                mode,
                if mode == NONE {
                    zero.clone()
                } else {
                    id.to_owned()
                },
            )
        };
        let mode = |m: &str| match m {
            NONE => NONE,
            "100755" => "100755",
            "120000" => "120000",
            "160000" => "160000",
            _ => FILE,
        };
        let (o, n) = (
            side((mode(old.0), old.1), &before),
            side((mode(new.0), new.1), &after),
        );
        let first = ("a/x.rs", (FILE, a.as_str()), (FILE, b.as_str()));
        let approved = raw(&[first]);
        let mut both = vec![first, (path, (o.0, o.1.as_str()), (n.0, n.1.as_str()))];
        both.sort_by_key(|c| c.0);
        let w = judge(&approved, b"", &raw(&both), &mut t);
        (w.verdict, String::from_utf8(w.path).unwrap())
    }

    #[test]
    fn added_and_removed_lines_both_count_up_to_the_limit() {
        use Verdict::*;
        let nine = numbered(9);
        assert_eq!(edit(&nine), (Minor, 0));
        assert_eq!(edit(format!("{nine}1\n2\n3\n4\n")), (Minor, 4));
        assert_eq!(edit(format!("{nine}1\n2\n3\n4\n5\n")), (Lines, 5));
        // Two replaced lines are four changed ones.
        assert_eq!(
            edit(nine.replace("line 1\n", "x\n").replace("line 5\n", "y\n")),
            (Minor, 4)
        );
        assert_eq!(edit(numbered(4)), (Lines, 5));
        // Undoing the approved change is a change too.
        let mut t = Texts::default();
        let (old, new) = (t.add("a\nb\n"), t.add("a\nc\n"));
        let approved = raw(&[("a/x.rs", (FILE, &old), (FILE, &new))]);
        let w = judge(&approved, b"", b"", &mut t);
        assert_eq!((w.verdict, w.lines), (Minor, 2));
    }

    #[test]
    fn a_line_counts_by_its_length_and_a_long_one_asks() {
        use Verdict::*;
        let nine = numbered(9);
        let with = |n: usize| edit(format!("{nine}{}\n", "é".repeat(n / 2)));
        assert_eq!(with(100), (Minor, 1));
        assert_eq!(with(102), (Minor, 2));
        assert_eq!(with(400), (Minor, 4));
        assert_eq!(with(402).0, Long);
        // Removing or replacing one counts the same.
        let mut t = Texts::default();
        let (old, ok) = (t.add("old\n"), t.add("y".repeat(300) + "\n"));
        let new = t.add("z\n");
        let approved = raw(&[("a/x.rs", (FILE, &old), (FILE, &ok))]);
        let pushed = raw(&[("a/x.rs", (FILE, &old), (FILE, &new))]);
        let w = judge(&approved, b"", &pushed, &mut t);
        assert_eq!((w.verdict, w.lines), (Minor, 4));
        assert_eq!(edit(format!("{nine}{}", "z".repeat(1000))).0, Long);
    }

    #[test]
    fn lines_removed_from_an_unapproved_test_ask() {
        use Verdict::*;
        let was = (FILE, "1\n2\n");
        for now in [(FILE, "1\n"), (FILE, "1\n3\n"), (NONE, "")] {
            assert_eq!(also("a/tests/x.rs", was, now).0, Removed, "{now:?}");
            assert_eq!(also("a/x/tests.rs", was, now).0, Removed, "{now:?}");
            assert_eq!(also("a/NOTES.md", was, now).0, Minor, "{now:?}");
        }
        assert_eq!(also("a/tests/x.rs", was, (FILE, "0\n1\n2\n")).0, Minor);
        // One the owner saw changes like any other file.
        let mut t = Texts::default();
        let (a, b, c) = (t.add("1\n"), t.add("1\n2\n"), t.add("1\n"));
        let approved = raw(&[("a/tests/x.rs", (FILE, &a), (FILE, &b))]);
        let pushed = raw(&[("a/tests/x.rs", (FILE, &a), (FILE, &c))]);
        assert_eq!(judge(&approved, b"", &pushed, &mut t).verdict, Minor);
    }

    /// Each commit's raw changes as a landing review lists them.
    fn review(commits: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, raw) in commits.iter().enumerate() {
            out.extend_from_slice(format!("{i:040x}\0").as_bytes());
            out.extend_from_slice(raw);
        }
        out
    }

    /// A commit object of this author and message.
    fn commit(author: &str, message: &str) -> Vec<u8> {
        format!(
            "tree {}\nauthor {author} 1 +0000\ncommitter C <c@x> 2 +0000\n\n{message}",
            zero()
        )
        .into_bytes()
    }

    const AUTHOR: &str = "A <a@x>";

    /// Weigh a candidate's commits, each its raw changes and its object,
    /// against the approved ones, with a file changed or not.
    fn commits(
        approved: &[(Vec<u8>, Vec<u8>)],
        candidate: &[(Vec<u8>, Vec<u8>)],
        texts: &mut Texts,
    ) -> Weight {
        let unlimited = Alloc::UNLIMITED;
        let policy = super::Policy::parse(RULES).unwrap();
        let split = |list: &[(Vec<u8>, Vec<u8>)]| {
            let raws: Vec<_> = list.iter().map(|c| c.0.clone()).collect();
            let bodies: Vec<_> = list.iter().map(|c| c.1.clone()).collect();
            (review(&raws), bodies)
        };
        let ((a, was), (b, is)) = (split(approved), split(candidate));
        let steps = |raw, bodies| -> Vec<Step<'_>> {
            let list: &Vec<Vec<u8>> = bodies;
            series(&unlimited, raw, list.iter().map(Vec::as_slice))
                .ok()
                .unwrap()
                .1
        };
        let (old, new) = (steps(&a, &was), steps(&b, &is));
        let fresh = unapproved(&unlimited, &old, &new).ok().unwrap();
        let first = &approved.first().unwrap().0;
        let changes = records(&unlimited, first).ok().unwrap();
        weigh(&unlimited, &policy, (&changes, &old), &[], &fresh, texts)
            .ok()
            .unwrap()
    }

    #[test]
    fn what_a_commit_says_counts_and_its_author_is_the_approved_one() {
        use Verdict::*;
        let mut t = Texts::default();
        let (a, b, c) = (t.add("a\n"), t.add("b\n"), t.add("b\nc\n"));
        let x = |from: &str, to: &str| raw(&[("a/x.rs", (FILE, from), (FILE, to))]);
        let first = (x(&a, &b), commit(AUTHOR, "Say b\n\nWhy.\n"));
        let mut judge = |list: &[(Vec<u8>, Vec<u8>)]| {
            let w = commits(std::slice::from_ref(&first), list, &mut t);
            assert!(w.path.is_empty());
            (w.verdict, w.lines, w.basis)
        };
        let same = |message: &str| (first.0.clone(), commit(AUTHOR, message));
        assert_eq!(
            judge(std::slice::from_ref(&first)),
            (Minor, 0, Basis::Result)
        );
        // A rebase sets the committer and the date, and nothing else.
        let text = String::from_utf8(first.1.clone()).unwrap();
        let rebased = text
            .replace("committer C <c@x> 2", "committer D <d@x> 9")
            .replace("<a@x> 1", "<a@x> 5");
        assert_eq!(
            judge(&[(first.0.clone(), rebased.into_bytes())]),
            (Minor, 0, Basis::Result)
        );
        // Other words for the same change count as changed lines do.
        for (message, expected) in [
            ("Say b\n\nWhy.\nMore.\n".to_owned(), (Minor, 1)),
            ("Say B\n\nWhy.\n".to_owned(), (Minor, 2)),
            (format!("Say b\n\nWhy.\n{}\n", "z".repeat(301)), (Minor, 4)),
            (format!("Say b\n\nWhy.\n{}", "z\n".repeat(5)), (Lines, 5)),
            (format!("Say b\n\nWhy.\n{}\n", "z".repeat(401)), (Long, 0)),
            ("Say b\n\nWhy.\n\0\n".to_owned(), (Contents, 0)),
        ] {
            let (verdict, lines) = expected;
            assert_eq!(judge(&[same(&message)]), (verdict, lines, Basis::Rewrite));
        }
        // The policy's text rules are about files.
        assert_eq!(judge(&[same("Say b\n\nunsafe\n")]).0, Minor);
        // So does the whole message of a new commit, beside its files.
        let more = |who, message| (x(&b, &c), commit(who, message));
        let add = |one| [first.clone(), one];
        assert_eq!(
            judge(&add(more(AUTHOR, "Add c\n\nWhy.\n"))),
            (Minor, 4, Basis::Rewrite)
        );
        assert_eq!(judge(&add(more(AUTHOR, "1\n2\n3\n4\n"))).0, Lines);
        // A header a replay would refuse is no way around it.
        let signed = String::from_utf8(commit(AUTHOR, "Say b\n\nWhy.\n"))
            .unwrap()
            .replace("2 +0000\n", "2 +0000\nnote 1\n 2\n 3\n");
        assert_eq!(judge(&[(first.0.clone(), signed.into_bytes())]).1, 3);
        // Another author, by name or address, asks, and an empty commit.
        for who in ["B <a@x>", "A <b@x>"] {
            let taken = (first.0.clone(), commit(who, "Say b\n\nWhy.\n"));
            assert_eq!(judge(&[taken]), (Author, 0, Basis::Rewrite));
            assert_eq!(judge(&add(more(who, "Add c\n"))).0, Author);
        }
        for message in ["\n", "Say b\n\nWhy.\n"] {
            assert_eq!(
                judge(&add((Vec::new(), commit(AUTHOR, message)))),
                (Empty, 0, Basis::Rewrite)
            );
        }
        // An approved empty commit replays like any other.
        let nothing = (Vec::new(), commit(AUTHOR, "Mark\n"));
        let both = [first.clone(), nothing.clone()];
        assert_eq!(commits(&both, &both, &mut t).verdict, Minor);
        let twice = [first, nothing.clone(), nothing];
        assert_eq!(commits(&both, &twice, &mut t).verdict, Empty);
    }

    #[test]
    fn the_weighing_that_decided_is_named() {
        let mut t = Texts::default();
        let unlimited = Alloc::UNLIMITED;
        let policy = super::Policy::parse(RULES).unwrap();
        let (a, b, c) = (t.add("a\n"), t.add("b\n"), t.add("b\nc\n"));
        let one = raw(&[("a/x.rs", (FILE, &a), (FILE, &b))]);
        let two = raw(&[("a/x.rs", (FILE, &b), (FILE, &c))]);
        let both = raw(&[("a/x.rs", (FILE, &a), (FILE, &c))]);
        let list = |raw| records(&unlimited, raw).ok().unwrap();
        let (approved, candidate) = (list(&one), list(&both));
        let found = deltas(&unlimited, &approved, &[], &candidate)
            .ok()
            .unwrap()
            .unwrap();
        let mut judge = |message: &str| {
            let body = commit(AUTHOR, message);
            let (author, text) = described(&body).ok().unwrap();
            let step = Step {
                id: b"",
                at: 1,
                raw: &two,
                author,
                text,
            };
            let known = [step];
            let fresh = [Fresh { step, was: None }];
            let w = weigh(
                &unlimited,
                &policy,
                (&approved, &known),
                &found,
                &fresh,
                &mut t,
            );
            let w = w.ok().unwrap();
            (w.lines, w.basis)
        };
        assert_eq!(judge(""), (1, Basis::Result));
        assert_eq!(judge("Add c\n"), (2, Basis::Commits));
    }

    #[test]
    fn every_commit_of_its_own_is_weighed() {
        use Verdict::*;
        let mut t = Texts::default();
        let zero = zero();
        let (a, b, c) = (t.add("a\n"), t.add("b\n"), t.add("b\nc\n"));
        let six = t.add("b\n1\n2\n3\n");
        let key = t.add("key\n");
        let x = |from: &str, to: &str| raw(&[("a/x.rs", (FILE, from), (FILE, to))]);
        let new = |path| raw(&[(path, (NONE, &zero), (FILE, &key))]);
        let gone = |path| raw(&[(path, (FILE, &key), (NONE, &zero))]);
        let first = x(&a, &b);
        // The file the approved change creates is reserved, and approved.
        let second = new("a/key");
        let both = [first.clone(), second.clone()];
        let mut judge = |list: &[Vec<u8>]| {
            let say = |raw: &Vec<u8>| (raw.clone(), commit(AUTHOR, ""));
            let was: Vec<_> = both.iter().map(say).collect();
            let is: Vec<_> = list.iter().map(say).collect();
            let w = commits(&was, &is, &mut t);
            (w.verdict, w.lines, String::from_utf8(w.path).unwrap())
        };
        let minor = |n| (Minor, n, String::new());
        let ask = |verdict, path: &str| (verdict, 0, path.to_owned());
        let with = |more: &[Vec<u8>]| [&both[..], more].concat();
        // A replay of the approved commits is nothing, in any order.
        assert_eq!(judge(&both), minor(0));
        assert_eq!(judge(&[second.clone(), first.clone()]), minor(0));
        // What cancels out in the end still lands: every commit counts.
        assert_eq!(judge(&with(&[x(&b, &c), x(&c, &b)])), minor(2));
        assert_eq!(
            judge(&with(&[x(&b, &six), x(&six, &b)])),
            (Lines, 6, String::new())
        );
        for (path, verdict) in [
            ("a/key/y", Protected),
            ("c/new.rs", Protected),
            ("b/other.rs", Untouched),
        ] {
            assert_eq!(judge(&with(&[new(path), gone(path)])), ask(verdict, path));
        }
        // An approved commit covers itself once.
        let again = with(&[gone("a/key"), second.clone()]);
        assert_eq!(judge(&again), ask(Protected, "a/key"));
        let redone = with(&[x(&b, &a), x(&a, &b)]);
        assert_eq!(judge(&redone), minor(4));
        let link = raw(&[("a/x.rs", (FILE, &b), ("120000", &c))]);
        let back = raw(&[("a/x.rs", ("120000", &c), (FILE, &b))]);
        assert_eq!(judge(&with(&[link, back])), ask(Mode, "a/x.rs"));
        let lost = "f".repeat(40);
        let gap = [x(&b, &lost), x(&lost, &b)];
        assert_eq!(judge(&with(&gap)), ask(Contents, "a/x.rs"));
    }

    #[test]
    fn a_landing_review_splits_into_its_commits() {
        let unlimited = Alloc::UNLIMITED;
        let one = raw(&[("a", (FILE, &"1".repeat(40)), (FILE, &"2".repeat(40)))]);
        let whole = [&one[..], &review(&[one.clone(), Vec::new(), one.clone()])].concat();
        let body = commit(AUTHOR, "Why\n");
        let bodies = |n| std::iter::repeat_n(&body[..], n);
        let (combined, steps) = series(&unlimited, &whole, bodies(3)).ok().unwrap();
        assert_eq!(combined, one);
        let raws: Vec<_> = steps.iter().map(|s| s.raw).collect();
        assert_eq!(raws, [&one[..], b"", &one]);
        assert!(steps
            .iter()
            .all(|s| s.author == b"A <a@x>" && s.text == b"\nWhy\n"));
        for n in [2, 4] {
            assert!(series(&unlimited, &whole, bodies(n)).is_err());
        }
        for bad in [whole.get(..whole.len() - 1).unwrap(), b":", b"x"] {
            assert!(series(&unlimited, bad, bodies(3)).is_err());
        }
    }

    #[test]
    fn lines_add_up_across_files() {
        let mut t = Texts::default();
        let (a, b) = (t.add("a\n"), t.add("a\n1\n2\n3\n"));
        let base = [
            ("a/x.rs", (FILE, a.as_str()), (FILE, a.as_str())),
            ("a/y.rs", (FILE, a.as_str()), (FILE, a.as_str())),
        ];
        let next = base.map(|(p, old, _)| (p, old, (FILE, b.as_str())));
        let w = judge(&raw(&base), b"", &raw(&next), &mut t);
        assert_eq!((w.verdict, w.lines), (Verdict::Lines, 6));
    }

    #[test]
    fn only_touched_files_their_tests_and_documents_are_covered() {
        use Verdict::*;
        let none = (NONE, "");
        for path in [
            "a/NOTES.md",
            "a/docs/x.md",
            "a/tests/x.rs",
            "a/tests/unit/x_tests.rs",
            "a/tests.rs",
            "a/y_test.rs",
            "a/x/tests.rs",
        ] {
            assert_eq!(also(path, none, (FILE, "1\n")).0, Minor, "{path}");
        }
        for path in [
            "a/y.rs",
            "a/test.rs",
            "a/x/test.rs",
            "a/tests/y.rs",
            "a/tests/x.txt",
            "a/tests/data/y.txt",
            "a/y/tests.rs",
            "a/x/y/tests.rs",
            "a/src/other/NOTES.md",
            "a/testsuite/y.rs",
            "a/src/latest.rs",
            "b/DESIGN.md",
            "b/tests/y.rs",
            "README.md",
            "tests",
        ] {
            assert_eq!(
                also(path, none, (FILE, "1\n")),
                (Untouched, path.to_owned())
            );
            assert_eq!(also(path, (FILE, "1\n"), none).0, Untouched, "{path}");
        }
        for (path, touched, cover) in [
            ("a/src/y/NOTES.md", "a/src/y/mod.rs", Some(Cover::Document)),
            ("a/tests/y.rs", "a/src/y/mod.rs", Some(Cover::Test)),
            ("a/src/y/tests.rs", "a/src/y.rs", Some(Cover::Test)),
            ("a/src/z/y/tests.rs", "a/src/y.rs", None),
            ("a/src/tests.rs", "a/src/y/x.rs", None),
            ("a/tests/y.rs", "b/src/y.rs", None),
            ("a/tests/y.rs", "a/data/y.txt", None),
        ] {
            assert!(
                belongs(path.as_bytes(), touched.as_bytes()) == cover,
                "{path}"
            );
        }
        // Without a directory in common, a root file covers only itself.
        let mut t = Texts::default();
        let (a, b) = (t.add("a\n"), t.add("b\n"));
        let approved = raw(&[("start", (FILE, &a), (FILE, &b))]);
        let pushed = raw(&[
            ("README.md", (FILE, &a), (FILE, &b)),
            ("start", (FILE, &a), (FILE, &b)),
        ]);
        assert_eq!(judge(&approved, b"", &pushed, &mut t).verdict, Untouched);
    }

    #[test]
    fn reserved_files_and_text_ask() {
        use Verdict::*;
        for path in [
            "a/key",
            "a/key/tests/x.rs",
            "c/new.rs",
            "a/Cargo.toml",
            "auto-land.policy",
        ] {
            assert_eq!(
                also(path, (FILE, "1\n"), (FILE, "2\n")),
                (Protected, path.to_owned())
            );
        }
        let nine = numbered(9);
        assert_eq!(edit(format!("{nine}unsafe {{ f() }}\n")).0, Text);
        // A safe line in a file that holds unsafe code.
        assert_eq!(
            also(
                "a/tests/x.rs",
                (FILE, "unsafe {\n1\n"),
                (FILE, "unsafe {\n2\n")
            )
            .0,
            Text
        );
        // Removed text asks as added text does.
        assert_eq!(also("a/x.md", (FILE, "unsafe\n1\n"), (FILE, "1\n")).0, Text);
        assert_eq!(
            also("a/x.md", (FILE, "unsafe\n1\n"), (FILE, "unsafe\n2\n")).0,
            Minor
        );
    }

    #[test]
    fn whatever_has_no_exact_line_count_asks() {
        use Verdict::*;
        assert_eq!(edit(b"\0binary").0, Contents);
        assert_eq!(edit(b"\xff\n").0, Contents);
        assert_eq!(edit("x\n".repeat(64 << 10) + "x").0, Contents);
        assert_eq!(edit("x\n".repeat(4097)).0, Contents);
        for (old, new) in [
            ((FILE, "1\n"), ("100755", "1\n")),
            (("100755", "1\n"), (FILE, "1\n")),
            ((NONE, ""), ("100755", "1\n")),
            ((FILE, "1\n"), ("120000", "x")),
            ((NONE, ""), ("120000", "x")),
            (("160000", ""), ("160000", "")),
        ] {
            assert_eq!(also("a/tests/x.rs", old, new).0, Mode, "{old:?} {new:?}");
        }
        assert_eq!(
            also("a/tests/x.rs", ("100755", "1\n"), ("100755", "1\n2\n")).0,
            Minor
        );
        // A comparison past its work bounds has no count.
        let (mut old, mut new) = (String::new(), String::new());
        for i in 0..1100 {
            old.push_str(&format!("o{i}\n"));
            new.push_str(&format!("n{i}\n"));
        }
        assert_eq!(also("a/tests/x.rs", (FILE, &old), (FILE, &new)).0, Contents);
        // Contents no closure holds.
        let mut t = Texts::default();
        let (a, b) = (t.add("a\n"), t.add("b\n"));
        let lost = "f".repeat(40);
        let approved = raw(&[("a/x.rs", (FILE, &a), (FILE, &lost))]);
        let pushed = raw(&[("a/x.rs", (FILE, &a), (FILE, &b))]);
        assert_eq!(judge(&approved, b"", &pushed, &mut t).verdict, Contents);
    }

    #[test]
    fn a_push_past_the_file_bound_asks() {
        let mut t = Texts::default();
        let a = t.add("a\n");
        let names: Vec<String> = (0..=MAX_FILES).map(|i| format!("a/{i:04}.rs")).collect();
        let empty = t.add("");
        let list: Vec<_> = names
            .iter()
            .map(|p| (p.as_str(), (FILE, a.as_str()), (FILE, empty.as_str())))
            .collect();
        assert_eq!(judge(&raw(&list), b"", b"", &mut t).verdict, Verdict::Files);
    }

    #[test]
    fn main_s_own_changes_are_replayed_not_counted() {
        use Verdict::*;
        let mut t = Texts::default();
        let ids = ["a\n", "b\n", "c\n", "d\n"].map(|s| t.add(s));
        let [a, b, c, d] = ids.each_ref().map(String::as_str);
        let approved = raw(&[("a/x.rs", (FILE, a), (FILE, b))]);
        // Main changed another file: the same change replays.
        let other = raw(&[("b/other", (FILE, c), (FILE, d))]);
        let w = judge(&approved, &other, &approved, &mut t);
        assert_eq!((w.verdict, w.lines), (Minor, 0));
        // The candidate undoing main's change elsewhere is its own change.
        let undo = raw(&[
            ("a/x.rs", (FILE, a), (FILE, b)),
            ("b/other", (FILE, d), (FILE, c)),
        ]);
        let w = judge(&approved, &other, &undo, &mut t);
        assert_eq!((w.verdict, w.path), (Untouched, b"b/other".to_vec()));
        // Main changed the approved file: nothing to compare with.
        let same = raw(&[("a/x.rs", (FILE, a), (FILE, c))]);
        let merged = raw(&[("a/x.rs", (FILE, c), (FILE, d))]);
        for candidate in [&merged[..], b""] {
            let w = judge(&approved, &same, candidate, &mut t);
            assert_eq!((w.verdict, w.path), (Moved, b"a/x.rs".to_vec()));
        }
        // Main took the very same change: nothing is left to land.
        let w = judge(&approved, &approved, b"", &mut t);
        assert_eq!((w.verdict, w.lines), (Minor, 0));
    }

    #[test]
    fn approved_commits_are_found_below_new_ones_by_id() {
        let step = |id| Step {
            at: 1,
            id,
            raw: b"",
            author: b"",
            text: b"",
        };
        let ids = |list: &[&'static [u8]]| list.iter().map(|id| step(id)).collect::<Vec<_>>();
        let count = |approved: &[&'static [u8]], candidate: &[&'static [u8]]| {
            on_top(&ids(approved), &ids(candidate)).map(|(below, new)| (below.len(), new.len()))
        };
        let approved: &[&[u8]] = &[b"1", b"2"];
        assert_eq!(count(approved, &[b"1", b"2", b"3"]), Some((2, 1)));
        assert_eq!(count(approved, approved), Some((2, 0)));
        assert_eq!(count(approved, &[b"1", b"4", b"3"]), None);
        assert_eq!(count(approved, &[b"0", b"1", b"2"]), None);
        assert_eq!(count(approved, &[b"1"]), None);
        assert_eq!(count(&[], approved), None);
    }

    #[test]
    fn paths_main_changed_before_and_after_the_approval() {
        let unlimited = Alloc::UNLIMITED;
        let mut t = Texts::default();
        let ids = ["a\n", "b\n", "c\n"].map(|s| t.add(s));
        let [a, b, c] = ids.each_ref().map(String::as_str);
        // From the fork to the approval to now: `after` a-a-b, `back` a-b-a,
        // `before` a-b-b and `both` a-b-c.
        let whole = raw(&[
            ("after", (FILE, a), (FILE, b)),
            ("before", (FILE, a), (FILE, b)),
            ("both", (FILE, a), (FILE, c)),
        ]);
        let moved = raw(&[
            ("after", (FILE, a), (FILE, b)),
            ("back", (FILE, b), (FILE, a)),
            ("both", (FILE, b), (FILE, c)),
        ]);
        let whole = records(&unlimited, &whole).ok().unwrap();
        let moved = records(&unlimited, &moved).ok().unwrap();
        let paths = twice(&unlimited, &whole, &moved).ok().unwrap();
        assert_eq!(paths, [&b"back"[..], b"both"]);
    }

    #[test]
    fn commits_on_top_add_up_path_by_path() {
        let unlimited = Alloc::UNLIMITED;
        let mut t = Texts::default();
        let ids = ["a\n", "b\n", "c\n"].map(|s| t.add(s));
        let [a, b, c] = ids.each_ref().map(String::as_str);
        let list = [
            raw(&[("x", (FILE, a), (FILE, b)), ("y", (FILE, a), (FILE, b))]),
            raw(&[("w", (FILE, a), (FILE, c)), ("x", (FILE, b), (FILE, c))]),
            raw(&[("y", (FILE, b), (FILE, a))]),
        ];
        let all = review(&list);
        let bodies = vec![commit(AUTHOR, "m\n"); list.len()];
        let (_, steps) = series(&unlimited, &all, bodies.iter().map(Vec::as_slice))
            .ok()
            .unwrap();
        let (deltas, fresh) = above(&unlimited, &steps).ok().unwrap();
        assert!(fresh.len() == 3 && fresh.iter().all(|f| f.was.is_none()));
        // What one commit undoes of another is no difference in the end.
        let net = raw(&[("w", (FILE, a), (FILE, c)), ("x", (FILE, a), (FILE, c))]);
        let net = records(&unlimited, &net).ok().unwrap();
        assert_eq!(deltas.len(), net.len());
        for (delta, want) in deltas.iter().zip(&net) {
            assert!(delta.path == want.path);
            assert!(delta.expected == want.old && delta.actual == want.new);
        }
    }

    #[test]
    fn an_approval_s_record_keeps_what_a_rewritten_branch_loses() {
        let unlimited = Alloc::UNLIMITED;
        let admission = &unlimited;
        let mut t = Texts::default();
        let (a, b) = (t.add("a\n"), t.add("b\n"));
        let binary = t.add(b"\0");
        let changes = raw(&[
            ("a/bin", (FILE, &a), (FILE, &binary)),
            ("a/gone", (FILE, &a), (NONE, &zero())),
            ("a/x.rs", (FILE, &a), (FILE, &b)),
        ]);
        let whole = [&changes[..], &review(std::slice::from_ref(&changes))].concat();
        let body = commit(AUTHOR, "Why\n");
        let bodies = std::iter::once(&body[..]);
        let data = record(admission, &whole, || bodies.clone(), &mut t)
            .ok()
            .unwrap();
        let read = Approved::parse(admission, &data).ok().unwrap();
        assert_eq!(read.changes.len(), 3);
        assert_eq!(read.steps.len(), 1);
        assert!(read.steps.iter().all(|s| s.text == b"\nWhy\n"));
        assert_eq!(read.text(&b), Some(&b"b\n"[..]));
        assert_eq!(read.text(&binary), None);
        assert_eq!(read.text(&a), None);
        for cut in [0, 5, MAGIC.len() + 3, data.len() - 1] {
            assert!(
                Approved::parse(admission, data.get(..cut).unwrap()).is_err(),
                "{cut}"
            );
        }
        // Records out of order would break every lookup.
        let swapped = raw(&[("b", (FILE, &a), (FILE, &b)), ("a", (FILE, &a), (FILE, &b))]);
        assert!(records(admission, &swapped).is_err());
    }

    #[test]
    fn verdict_names_round_trip() {
        for (verdict, name) in Verdict::ALL {
            assert_eq!(Verdict::parse(name), Some(*verdict));
            assert_eq!(verdict.name(), *name);
        }
        assert_eq!(Verdict::parse("fine"), None);
        for (basis, name) in Basis::ALL {
            assert_eq!(Basis::parse(name), Some(*basis));
            assert_eq!(basis.name(), *name);
        }
    }
}
