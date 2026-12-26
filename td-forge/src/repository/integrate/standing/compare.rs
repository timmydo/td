//! What a candidate changes beyond the change the owner approved, for the
//! page that shows it (DESIGN.md, "Standing approval").
use super::*;
use review::{field, Change, Side};
use td_git::pack::Error;

const MAGIC: &[u8] = b"td-forge approved change v1\n";
/// The record of an approval whose candidate could not be read or kept.
pub(super) const NOTHING: &[u8] = b"td-forge approved change unknown\n";
/// Contents an approval's record keeps. A file past them is not compared
/// once its repository copy is gone.
const MAX_KEPT: usize = 8 << 20;
/// The largest text kept, as large as one that td-git merges by lines.
const MAX_TEXT: usize = 2 << 20;
pub(super) const MAX_RECORD: usize = 32 << 20;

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

/// The commits on top of the approved ones, if those lie unchanged below. A
/// branch is linear, so the same last commit at the same place has the same
/// commits below it.
pub(super) fn on_top<'a, 'r>(
    approved: &[Step<'_>],
    candidate: &'r [Step<'a>],
) -> Option<&'r [Step<'a>]> {
    let (below, new) = candidate.split_at_checked(approved.len())?;
    (below.last()?.id == approved.last()?.id).then_some(new)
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
        // One file too many or too long leaves the others in the record.
        if data.len() > MAX_TEXT
            || kept.saturating_add(data.len()) > MAX_KEPT
            || review::readable(&data).is_none()
        {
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

    /// The commits of a candidate that are not approved ones, by place and
    /// by what alone differs from an approved one. Each commit is its raw
    /// changes and its object.
    fn left(
        approved: &[(Vec<u8>, Vec<u8>)],
        candidate: &[(Vec<u8>, Vec<u8>)],
    ) -> Vec<(usize, Option<&'static str>)> {
        let unlimited = Alloc::UNLIMITED;
        let split = |list: &[(Vec<u8>, Vec<u8>)]| {
            let raws: Vec<_> = list.iter().map(|c| c.0.clone()).collect();
            let bodies: Vec<_> = list.iter().map(|c| c.1.clone()).collect();
            (review(&raws), bodies)
        };
        let ((a, was), (b, is)) = (split(approved), split(candidate));
        let steps = |raw, bodies| -> Vec<Step<'_>> {
            let list: &Vec<Vec<u8>> = bodies;
            let steps = series(&unlimited, raw, list.iter().map(Vec::as_slice));
            steps.ok().unwrap().1
        };
        let (old, new) = (steps(&a, &was), steps(&b, &is));
        let fresh = unapproved(&unlimited, &old, &new).ok().unwrap();
        fresh.iter().map(|f| (f.step.at, f.reworded())).collect()
    }

    #[test]
    fn a_commit_is_an_approved_one_by_its_change_author_and_message() {
        let mut t = Texts::default();
        let (a, b, c) = (t.add("a\n"), t.add("b\n"), t.add("b\nc\n"));
        let x = |from: &str, to: &str| raw(&[("a/x.rs", (FILE, from), (FILE, to))]);
        let first = (x(&a, &b), commit(AUTHOR, "Say b\n\nWhy.\n"));
        let nothing = (Vec::new(), commit(AUTHOR, "Mark\n"));
        let both = [first.clone(), nothing.clone()];
        // A replay leaves them as they were, in any order.
        assert_eq!(left(&both, &both), []);
        assert_eq!(left(&both, &[nothing.clone(), first.clone()]), []);
        // A rebase sets the committer and the date, and nothing else.
        let text = String::from_utf8(first.1.clone()).unwrap();
        let rebased = text
            .replace("committer C <c@x> 2", "committer D <d@x> 9")
            .replace("<a@x> 1", "<a@x> 5");
        assert_eq!(left(&both, &[(first.0.clone(), rebased.into_bytes())]), []);
        for (author, message, what) in [
            (AUTHOR, "Say B\n\nWhy.\n", "message"),
            ("B <a@x>", "Say b\n\nWhy.\n", "author"),
            ("A <b@x>", "Say b\n\nWhy.\n", "author"),
            ("B <b@x>", "Say B\n", "author and message"),
        ] {
            let one = (first.0.clone(), commit(author, message));
            assert_eq!(left(&both, &[one]), [(1, Some(what))]);
        }
        // Each approved one stands for one, and what a later one undoes
        // shows too.
        let more = |from: &str, to: &str| (x(from, to), commit(AUTHOR, "More\n"));
        let list = [
            first.clone(),
            nothing.clone(),
            more(&b, &c),
            more(&c, &b),
            nothing,
        ];
        assert_eq!(left(&both, &list), [(3, None), (4, None), (5, None)]);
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

    /// The paths that differ from the approved change replayed, or the one
    /// that main changed too.
    fn differ(approved: &[u8], moved: &[u8], candidate: &[u8]) -> Result<Vec<String>, String> {
        let unlimited = Alloc::UNLIMITED;
        let list = |raw| records(&unlimited, raw).ok().unwrap();
        let (a, m, c) = (list(approved), list(moved), list(candidate));
        let name = |path: &[u8]| String::from_utf8(path.to_vec()).unwrap();
        match deltas(&unlimited, &a, &m, &c).ok().unwrap() {
            Ok(found) => Ok(found.iter().map(|d| name(d.path)).collect()),
            Err(path) => Err(name(path)),
        }
    }

    #[test]
    fn main_s_own_changes_are_left_out() {
        let mut t = Texts::default();
        let ids = ["a\n", "b\n", "c\n", "d\n"].map(|s| t.add(s));
        let [a, b, c, d] = ids.each_ref().map(String::as_str);
        let approved = raw(&[("a/x.rs", (FILE, a), (FILE, b))]);
        let none = Ok(Vec::new());
        assert_eq!(differ(&approved, b"", &approved), none);
        // Main changed another file: the same change replays.
        let other = raw(&[("b/other", (FILE, c), (FILE, d))]);
        assert_eq!(differ(&approved, &other, &approved), none);
        // The candidate undoing main's change elsewhere is its own change.
        let undo = raw(&[
            ("a/x.rs", (FILE, a), (FILE, b)),
            ("b/other", (FILE, d), (FILE, c)),
        ]);
        assert_eq!(
            differ(&approved, &other, &undo),
            Ok(vec!["b/other".to_owned()])
        );
        // Undoing the approved change is a change too.
        assert_eq!(differ(&approved, b"", b""), Ok(vec!["a/x.rs".to_owned()]));
        // Main changed the approved file: nothing to compare with.
        let same = raw(&[("a/x.rs", (FILE, a), (FILE, c))]);
        let merged = raw(&[("a/x.rs", (FILE, c), (FILE, d))]);
        for candidate in [&merged[..], b""] {
            assert_eq!(
                differ(&approved, &same, candidate),
                Err("a/x.rs".to_owned())
            );
        }
        // Main took the very same change: nothing is left to land.
        assert_eq!(differ(&approved, &approved, b""), none);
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
            on_top(&ids(approved), &ids(candidate)).map(<[_]>::len)
        };
        let approved: &[&[u8]] = &[b"1", b"2"];
        assert_eq!(count(approved, &[b"1", b"2", b"3"]), Some(1));
        assert_eq!(count(approved, approved), Some(0));
        assert_eq!(count(approved, &[b"1", b"4", b"3"]), None);
        assert_eq!(count(approved, &[b"0", b"1", b"2"]), None);
        assert_eq!(count(approved, &[b"1"]), None);
        assert_eq!(count(&[], approved), None);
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
}
