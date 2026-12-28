//! Read an entire linear submission before presenting its first record.
use super::*;
use crate::object::{Commit, Committer};

const MAX_COMMITS: usize = 1024;
const MAX_BODIES: usize = 16 << 20;

/// Exact Git commit bytes, including all headers and the original message.
#[derive(Debug)]
pub struct Revision {
    pub id: Id,
    pub body: Vec<u8>,
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id> Reader<'_, A, H> {
    /// Whether this tip's verified closure holds the object.
    pub fn contains(&self, id: Id) -> Result<bool, Error> {
        let found = match &self.source {
            Source::Memory(_, index) | Source::Indexed(_, index) => index.named(id),
            Source::Pinned(_, view) => view.named(id),
        };
        match found {
            Ok(_) => Ok(true),
            Err(Error::Missing) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Find the first commit on this linear submission reachable from
    /// the target. Each verified snapshot contains exactly its tip's
    /// closure. Only membership misses may extend the walk.
    pub fn review_base(&mut self, target: &mut Reader<'_, A, H>) -> Result<Id, Error> {
        Ok(self.review_walk(target, None, |_, _, _| Ok(()))?.0)
    }

    /// For subsequent landing operations on this reader, also stop
    /// at a trusted source prefix already replayed onto the target.
    /// Ordinary Git reachability and review_base remain unchanged.
    pub fn replay_after(&mut self, through: Id) -> Result<(), Error> {
        if through.as_bytes().len() != self.format.width() {
            return Err(Error::Tip);
        }
        self.replay_floor = Some(through);
        Ok(())
    }

    /// Append a commit held here and then its first `most - 1` ancestors that the
    /// target does not hold, newest first, stopping before a merge's
    /// parents. One the target holds is appended alone, and the answer is
    /// then false.
    pub fn unheld(
        &mut self,
        target: &Reader<'_, A, H>,
        mut id: Id,
        most: usize,
        output: &mut Vec<Id>,
    ) -> Result<bool, Error> {
        if self.format.ne(&target.format) {
            return Err(Error::Tip);
        }
        push_in(self.admission, output, id)?;
        let mut bytes = MAX_BODIES;
        if target.contains(id)? {
            return Ok(false);
        }
        for _ in 1..most {
            let body = self.lookup(id, Kind::Commit)?;
            bytes = bytes.checked_sub(body.len()).ok_or(Error::Limit)?;
            match linear_commit(self.format, &body) {
                Ok((_, Some(parent))) => id = parent,
                Ok((_, None)) | Err(Error::NonLinear) => break,
                Err(e) => return Err(e),
            }
            if target.contains(id)? {
                break;
            }
            push_in(self.admission, output, id)?;
        }
        Ok(true)
    }

    /// Read one commit held here.
    pub fn revision(&mut self, id: Id) -> Result<Revision, Error> {
        let body = self.lookup(id, Kind::Commit)?;
        Ok(Revision { id, body })
    }

    /// Append what `tip`, a commit held here, has on top of the target, each
    /// commit after its parents, and return the commit that is on top of. This
    /// is for reading only: unlike a replay it goes through merges, to where
    /// each side meets the target. Of several such commits it returns the one
    /// committed last, of two in one second the one that is on top of the
    /// other, and none if the two have no commit in common. The walk ends at
    /// `floor` too, and without a target nowhere else.
    pub fn own(
        &mut self,
        target: Option<&Reader<'_, A, H>>,
        tip: Id,
        floor: Option<Id>,
        output: &mut Vec<Revision>,
    ) -> Result<Option<Id>, Error> {
        if target.is_some_and(|t| self.format.ne(&t.format)) {
            return Err(Error::Tip);
        }
        let start = output.len();
        let result = self.climb(target, tip, floor, output);
        if result.is_err() {
            output.truncate(start);
        }
        result
    }

    fn climb(
        &mut self,
        target: Option<&Reader<'_, A, H>>,
        tip: Id,
        floor: Option<Id>,
        output: &mut Vec<Revision>,
    ) -> Result<Option<Id>, Error> {
        let (mut count, mut bytes) = (MAX_COMMITS, MAX_BODIES);
        let mut seen: Vec<Id> = Vec::new();
        // A commit comes back with its body once its parents are done.
        let mut left: Vec<(Id, Option<Vec<u8>>)> = Vec::new();
        let mut base: Option<(i64, Id)> = None;
        let mut near = (MAX_COMMITS, MAX_BODIES);
        push_in(self.admission, &mut left, (tip, None))?;
        while let Some((id, body)) = left.pop() {
            if let Some(body) = body {
                push_in(self.admission, output, Revision { id, body })?;
                continue;
            }
            let Err(at) = seen.binary_search(&id) else {
                continue;
            };
            push_in(self.admission, &mut seen, id)?;
            seen.get_mut(at..).ok_or(Error::Index)?.rotate_right(1);
            let body = self.lookup(id, Kind::Commit)?;
            bytes = bytes.checked_sub(body.len()).ok_or(Error::Limit)?;
            let commit = Commit::parse(self.format, &body).ok_or(Error::Malformed(Kind::Commit))?;
            let held = match target {
                Some(target) => target.contains(id)?,
                None => false,
            };
            if held || Some(id) == floor {
                let when = commit.committed();
                let later = match base {
                    Some((latest, other)) if when == latest => {
                        self.above(&commit, other, when, &mut near)?
                    }
                    Some((latest, _)) => when > latest,
                    None => true,
                };
                if later {
                    base = Some((when, id));
                }
                continue;
            }
            count = count.checked_sub(1).ok_or(Error::Limit)?;
            let first = left.len();
            for parent in commit.parents() {
                push_in(self.admission, &mut left, (parent, None))?;
            }
            // The first parent's side comes first.
            left.get_mut(first..).ok_or(Error::Index)?.reverse();
            push_in(self.admission, &mut left, (id, Some(body)))?;
            left.get_mut(first..).ok_or(Error::Index)?.rotate_right(1);
        }
        Ok(base.map(|(_, id)| id))
    }

    /// Whether `other` is an ancestor of `commit`, both committed at `when`.
    /// Only commits that are no older are searched. Where `near` ends, a count
    /// of commits and one of bytes, it is taken for none.
    fn above(
        &mut self,
        commit: &Commit<'_>,
        other: Id,
        when: i64,
        near: &mut (usize, usize),
    ) -> Result<bool, Error> {
        let mut seen: Vec<Id> = Vec::new();
        let mut left = Vec::new();
        for parent in commit.parents() {
            if parent == other {
                return Ok(true);
            }
            push_in(self.admission, &mut left, parent)?;
        }
        while let Some(id) = left.pop() {
            let Err(at) = seen.binary_search(&id) else {
                continue;
            };
            push_in(self.admission, &mut seen, id)?;
            seen.get_mut(at..).ok_or(Error::Index)?.rotate_right(1);
            if near.0 == 0 || near.1 == 0 {
                return Ok(false);
            }
            let body = self.lookup(id, Kind::Commit)?;
            let Some(bytes) = near.1.checked_sub(body.len()) else {
                // Spent for the ties that follow too.
                *near = (0, 0);
                return Ok(false);
            };
            *near = (near.0 - 1, bytes);
            let commit = Commit::parse(self.format, &body).ok_or(Error::Malformed(Kind::Commit))?;
            if commit.committed() >= when {
                for parent in commit.parents() {
                    if parent == other {
                        return Ok(true);
                    }
                    push_in(self.admission, &mut left, parent)?;
                }
            }
        }
        Ok(false)
    }

    pub(super) fn review_walk(
        &mut self,
        target: &mut Reader<'_, A, H>,
        floor: Option<Id>,
        visit: impl FnMut(Id, Id, Vec<u8>) -> Result<(), Error>,
    ) -> Result<(Id, Id), Error> {
        if self.format.ne(&target.format) {
            return Err(Error::Tip);
        }
        let base = walk(
            self.format,
            self.tip,
            |id| self.lookup(id, Kind::Commit),
            |id| Ok(Some(id) == floor || target.contains(id)?),
            visit,
            (MAX_COMMITS, MAX_BODIES),
        )?;
        // An index hit alone cannot vouch for either stored copy.
        let body = self.lookup(base, Kind::Commit)?;
        if (Some(base) != floor || target.contains(base)?)
            && body != target.lookup(base, Kind::Commit)?
        {
            return Err(Error::Checksum);
        }
        let commit = Commit::parse(self.format, &body).ok_or(Error::Malformed(Kind::Commit))?;
        Ok((base, commit.tree))
    }

    /// Append (base, tip] in replay order, refusing to omit merge parents.
    /// Leave the original records intact on failure.
    pub fn series(&mut self, base: Id, output: &mut Vec<Revision>) -> Result<(), Error> {
        self.range(base, output, |id, _, body| Revision { id, body })?;
        Ok(())
    }

    // Project each checked commit while its body is live. A path
    // comparison needs only the IDs and the starting tree.
    pub(super) fn range<T>(
        &mut self,
        base: Id,
        output: &mut Vec<T>,
        project: impl Fn(Id, Id, Vec<u8>) -> T,
    ) -> Result<Id, Error> {
        if base == self.tip {
            return Ok(self.root);
        }
        let tree = self.commit_tree(base)?;
        collect(
            self.admission,
            self.format,
            (self.tip, base),
            |id| self.lookup(id, Kind::Commit),
            project,
            output,
            (MAX_COMMITS, MAX_BODIES),
        )?;
        Ok(tree)
    }
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id + Copy> Reader<'_, A, H> {
    /// Build candidate commits and return the exclusive source base.
    pub fn landing_series(
        &mut self,
        target: &mut Reader<'_, A, H>,
        through: Id,
        who: Committer<'_>,
        output: &mut Vec<Revision>,
    ) -> Result<Id, ReplayError> {
        let replay = self.replay(target, through, true)?;
        let base = replay.base;
        self.rewrite(replay, target.tip, who, output)?;
        Ok(base)
    }

    pub(super) fn rewrite(
        &self,
        replay: super::replay::Replay,
        mut parent: Id,
        who: Committer<'_>,
        output: &mut Vec<Revision>,
    ) -> Result<(), ReplayError> {
        drop(replay.trees);
        if replay.steps.len() != replay.bodies.len() {
            return Err(Error::Index.into());
        }
        let fast_forward = replay.base == parent;
        let start = output.len();
        let mut scratch = Vec::new();
        let mut remaining = MAX_BODIES;
        let result = replay.steps.into_iter().zip(replay.bodies).try_for_each(
            |((id, tree), body)| -> Result<(), ReplayError> {
                let step = Step {
                    source: Revision { id, body },
                    tree,
                };
                let revision = if fast_forward {
                    step.source
                } else {
                    let body = reroot(
                        self.admission,
                        self.format,
                        &step,
                        parent,
                        who,
                        &mut remaining,
                    )?;
                    let id = identify(
                        self.admission,
                        &mut scratch,
                        self.format,
                        &self.hash,
                        Kind::Commit,
                        &body,
                    )?;
                    Revision { id, body }
                };
                parent = revision.id;
                push_in(self.admission, output, revision)?;
                Ok(())
            },
        );
        if result.is_err() {
            output.truncate(start);
        }
        result
    }
}

struct Step {
    source: Revision,
    tree: Id,
}

fn reroot(
    admission: &impl Reservations,
    format: Format,
    step: &Step,
    parent: Id,
    who: Committer<'_>,
    remaining: &mut usize,
) -> Result<Vec<u8>, ReplayError> {
    let raw = &step.source.body;
    let commit = Commit::parse(format, raw).ok_or(Error::Malformed(Kind::Commit))?;
    // Replaying would invalidate a signature. Refuse unknown header
    // semantics too, instead of dropping or misrepresenting them.
    if commit.extra_headers {
        return Err(ReplayError::ExtraHeaders(step.source.id));
    }
    let mut buf = [0; 160];
    let head = format_into(
        &mut buf,
        format_args!("tree {}\nparent {parent}\nauthor ", step.tree),
    )
    .map_err(|_| Error::Limit)?;
    let parts = [
        head.as_bytes(),
        commit.author,
        b"\ncommitter ",
        who.0,
        b"\n\n",
        commit.message,
    ];
    let len = parts.iter().map(|s| s.len()).sum::<usize>();
    *remaining = remaining.checked_sub(len).ok_or(Error::Limit)?;
    let mut body = with_capacity_in(admission, len)?;
    for part in parts {
        extend_from_slice_in(admission, &mut body, part)?;
    }
    Ok(body)
}

fn walk(
    format: Format,
    mut id: Id,
    mut read: impl FnMut(Id) -> Result<Vec<u8>, Error>,
    mut reached: impl FnMut(Id) -> Result<bool, Error>,
    mut visit: impl FnMut(Id, Id, Vec<u8>) -> Result<(), Error>,
    (mut count, mut bytes): (usize, usize),
) -> Result<Id, Error> {
    while !reached(id)? {
        count = count.checked_sub(1).ok_or(Error::Limit)?;
        let body = read(id)?;
        bytes = bytes.checked_sub(body.len()).ok_or(Error::Limit)?;
        let (tree, parent) = linear_commit(format, &body)?;
        let parent = parent.ok_or(Error::NonLinear)?;
        visit(id, tree, body)?;
        id = parent;
    }
    Ok(id)
}

fn collect<T>(
    admission: &impl Reservations,
    format: Format,
    (tip, base): (Id, Id),
    read: impl FnMut(Id) -> Result<Vec<u8>, Error>,
    project: impl Fn(Id, Id, Vec<u8>) -> T,
    output: &mut Vec<T>,
    limits: (usize, usize),
) -> Result<(), Error> {
    let start = output.len();
    let result = (|| {
        walk(
            format,
            tip,
            read,
            |id| Ok(id == base),
            |id, tree, body| Ok(push_in(admission, output, project(id, tree, body))?),
            limits,
        )?;
        output.get_mut(start..).ok_or(Error::Index)?.reverse();
        Ok(())
    })();
    if result.is_err() {
        output.truncate(start);
    }
    result
}

pub(super) fn linear_commit(format: Format, body: &[u8]) -> Result<(Id, Option<Id>), Error> {
    let commit = Commit::parse(format, body).ok_or(Error::Malformed(Kind::Commit))?;
    let mut parents = commit.parents();
    let parent = parents.next();
    if parents.next().is_some() {
        return Err(Error::NonLinear);
    }
    Ok((commit.tree, parent))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    use crate::pack::tests::{pack, whole, TIP};

    fn id(n: u8) -> Id {
        Id::Sha1([n; 20])
    }

    fn body(n: u8, merge: bool) -> Vec<u8> {
        let mut text = format!("tree {}\n", id(4));
        if n != 3 {
            text.push_str(&format!("parent {}\n", id(n + 1)));
        }
        if n == 1 && merge {
            text.push_str(&format!("parent {}\n", id(3)));
        }
        text.push_str("author A <a> 1 +0000\ncommitter B <b> 2 +0000\ngpgsig header\n continuation\n\nmessage\n");
        let mut data = text.into_bytes();
        data.extend([255, 0, n]);
        data
    }

    #[test]
    fn reroot_preserves_bytes_and_refuses_extension_headers() {
        let unlimited = Alloc::UNLIMITED;
        let who = Committer::parse(b"New <n> 3 +0000").unwrap();
        let mut step = Step {
            source: Revision {
                id: id(1),
                body: body(1, false),
            },
            tree: id(5),
        };
        let rewrite = |step: &Step, a: &Alloc, n: usize| {
            let mut left = n;
            reroot(a, Format::Sha1, step, id(9), who, &mut left)
        };
        assert!(
            matches!(rewrite(&step, &unlimited, MAX_BODIES), Err(ReplayError::ExtraHeaders(n)) if n == id(1))
        );
        let mut src = format!(
            "tree {}\nparent {}\nauthor A <a> 1 +0000\ncommitter B <b> 2 +0000\n\n",
            id(4),
            id(2)
        )
        .into_bytes();
        src.extend_from_slice(b"\xff\0message\n\nReviewed-by: foo");
        step.source.body = src;
        let mut expected = format!(
            "tree {}\nparent {}\nauthor A <a> 1 +0000\ncommitter New <n> 3 +0000\n\n",
            id(5),
            id(9)
        )
        .into_bytes();
        expected.extend_from_slice(b"\xff\0message\n\nReviewed-by: foo");
        assert!(matches!(
            rewrite(&step, &Alloc::new(0), expected.len()),
            Err(ReplayError::Invalid(Error::Allocation))
        ));
        assert!(matches!(
            rewrite(&step, &unlimited, expected.len() - 1),
            Err(ReplayError::Invalid(Error::Limit))
        ));
        assert_eq!(
            rewrite(&step, &unlimited, expected.len()).unwrap(),
            expected
        );
    }

    #[test]
    fn landing_series_rolls_back_on_every_refusal() {
        let a = Alloc::UNLIMITED;
        let who = Committer::parse(b"New <n> 3 +0000").unwrap();
        let mut base = Vec::new();
        whole(&mut base, 1, &body(3, false));
        whole(&mut base, 2, &[]);
        let mut left = base.clone();
        for n in [2, 1] {
            let mut bytes = format!(
                "tree {}\nparent {}\nauthor A <a> 1 +0000\ncommitter B <b> 2 +0000\n\n",
                id(4),
                id(n + 1)
            )
            .into_bytes();
            bytes.push(n);
            whole(&mut left, 1, &bytes);
        }
        let mut right = base.clone();
        let mut extra = format!(
            "tree {}\nparent {}\nauthor T <a> 1 +0000\ncommitter B <b> 2 +0000\n\n",
            id(4),
            id(3)
        )
        .into_bytes();
        extra.push(6);
        whole(&mut right, 1, &extra);
        let left = pack(4, &left);
        let right = pack(3, &right);
        let name = id(6).to_string();
        let onto = Tip { id: &name, ..TIP };
        let first = (0..256).find(|&n| {
            let limit = Alloc::new(n);
            let mut topic = TIP.reader(&a, &left, None, digest).unwrap();
            let mut target = onto.reader(&a, &right, None, digest).unwrap();
            topic.admission = &limit;
            target.admission = &limit;
            let mut out = vec![Revision {
                id: id(7),
                body: vec![42],
            }];
            let result = topic.landing_series(&mut target, id(1), who, &mut out);
            assert_eq!(out.first().unwrap().body, [42]);
            if matches!(result, Err(ReplayError::Invalid(Error::Allocation))) {
                assert_eq!(out.len(), 1);
                return false;
            }
            result.unwrap();
            assert_eq!(out.len(), 3);
            let mut parent = id(6);
            for rev in out.iter().skip(1) {
                let commit = Commit::parse(Format::Sha1, &rev.body).unwrap();
                assert!(commit.parents().eq([parent]));
                assert_eq!(commit.committer, who.0);
                parent = rev.id;
            }
            true
        });
        assert!(first.is_some_and(|n| n > 5));
    }

    fn fixture(merge: bool) -> Vec<u8> {
        let mut data = Vec::new();
        for n in 1..=3 {
            whole(&mut data, 1, &body(n, merge));
        }
        whole(&mut data, 2, b"");
        pack(4, &data)
    }

    fn digest(format: Format, data: &[u8]) -> Id {
        if format == Format::Sha256 {
            Id::Sha256([7; 32])
        } else if data.starts_with(b"commit ") {
            id(*data.last().unwrap())
        } else if data.starts_with(b"tree ") {
            id(4)
        } else {
            id(9)
        }
    }

    #[test]
    fn review_base_checks_both_copies_even_at_the_tip() {
        let a = Alloc::UNLIMITED;
        let full = fixture(false);
        let mut topic = TIP.reader(&a, &full, None, digest).unwrap();
        let mut target = TIP.reader(&a, &full, None, digest).unwrap();
        assert_eq!(topic.review_base(&mut target), Ok(id(1)));
        target.work.remaining = 0;
        assert_eq!(
            topic.review_base(&mut target),
            Err(Error::Exceeds(Bound::Reconstructed))
        );
        let mut target = TIP.reader(&a, &full, None, digest).unwrap();
        topic.work.remaining = 0;
        assert_eq!(
            topic.review_base(&mut target),
            Err(Error::Exceeds(Bound::Reconstructed))
        );

        // The fixture hash deliberately assigns the same ID to a
        // different commit. A common ID cannot hide a body mismatch.
        let merge = fixture(true);
        let mut other = TIP.reader(&a, &merge, None, digest).unwrap();
        assert_eq!(other.review_base(&mut target), Err(Error::Checksum));
        target.format = Format::Sha256;
        assert_eq!(other.review_base(&mut target), Err(Error::Tip));
    }

    #[test]
    fn replay_floor_keeps_git_reachability_separate() {
        let a = Alloc::UNLIMITED;
        let full = fixture(false);
        let mut topic = TIP.reader(&a, &full, None, digest).unwrap();
        let mut base = Vec::new();
        whole(&mut base, 1, &body(3, false));
        whole(&mut base, 2, &[]);
        let raw = pack(2, &base);
        let name = id(3).to_string();
        let mut target = Tip { id: &name, ..TIP }
            .reader(&a, &raw, None, digest)
            .unwrap();
        assert_eq!(topic.replay_after(Id::Sha256([7; 32])), Err(Error::Tip));
        topic.replay_after(id(2)).unwrap();
        assert_eq!(topic.replay(&mut target, id(1), false).unwrap().base, id(2));
        assert_eq!(topic.review_base(&mut target).unwrap(), id(3));
        let mut overlap = Vec::new();
        topic.review_overlap(&mut target, &mut overlap).unwrap();
        assert!(overlap.is_empty());

        let mut same = TIP.reader(&a, &full, None, digest).unwrap();
        assert_eq!(
            topic
                .review_walk(&mut same, Some(id(2)), |_, _, _| Ok(()))
                .unwrap()
                .0,
            id(1)
        );
        let merge = fixture(true);
        let mut collision = TIP.reader(&a, &merge, None, digest).unwrap();
        assert_eq!(
            topic.review_walk(&mut collision, Some(id(1)), |_, _, _| Ok(())),
            Err(Error::Checksum)
        );
    }

    #[test]
    fn unheld_commits_stop_at_the_target_a_merge_and_the_limit() {
        let a = Alloc::UNLIMITED;
        let full = fixture(false);
        let mut base = Vec::new();
        whole(&mut base, 1, &body(3, false));
        whole(&mut base, 2, &[]);
        let raw = pack(2, &base);
        let name = id(3).to_string();
        let bottom = Tip { id: &name, ..TIP };
        let target = bottom.reader(&a, &raw, None, digest).unwrap();
        let list = |data: &[u8], onto: &Reader<'_, Alloc, _>, most| {
            let mut out = Vec::new();
            let mut topic = TIP.reader(&a, data, None, digest).unwrap();
            let own = topic.unheld(onto, id(1), most, &mut out).unwrap();
            (own, out)
        };
        assert_eq!(list(&full, &target, 9), (true, vec![id(1), id(2)]));
        assert_eq!(list(&full, &target, 1), (true, vec![id(1)]));
        assert_eq!(list(&fixture(true), &target, 9), (true, vec![id(1)]));
        let same = TIP.reader(&a, &full, None, digest).unwrap();
        assert_eq!(list(&full, &same, 9), (false, vec![id(1)]));
    }

    #[test]
    fn own_commits_go_through_a_merge_to_the_latest_shared_one() {
        let a = Alloc::UNLIMITED;
        // 1 merges 2, which is on 3, and 3 itself.
        let (line, merge) = (fixture(false), fixture(true));
        let mut base = Vec::new();
        whole(&mut base, 1, &body(3, false));
        whole(&mut base, 2, &[]);
        let raw = pack(2, &base);
        let name = id(3).to_string();
        let bottom = Tip { id: &name, ..TIP };
        let target = bottom.reader(&a, &raw, None, digest).unwrap();
        let walk = |data: &[u8], onto: Option<&Reader<'_, Alloc, _>>, tip, floor| {
            let mut out = Vec::new();
            let mut topic = TIP.reader(&a, data, None, digest).unwrap();
            let base = topic.own(onto, tip, floor, &mut out).unwrap();
            (base, out.iter().map(|r| r.id).collect::<Vec<_>>())
        };
        for data in [&line, &merge] {
            // Parents first, each commit once.
            let all = (Some(id(3)), vec![id(2), id(1)]);
            assert_eq!(walk(data, Some(&target), id(1), None), all);
            assert_eq!(walk(data, None, id(1), Some(id(3))), all);
            let one = (Some(id(3)), vec![id(2)]);
            assert_eq!(walk(data, Some(&target), id(2), None), one);
            let none = (Some(id(3)), vec![]);
            assert_eq!(walk(data, Some(&target), id(3), None), none);
            // Without a commit to stop at, all of it is its own.
            let whole = (None, vec![id(3), id(2), id(1)]);
            assert_eq!(walk(data, None, id(1), None), whole);
        }
        assert_eq!(
            walk(&line, Some(&target), id(1), Some(id(2))),
            (Some(id(2)), vec![id(1)])
        );
        let mut topic = TIP.reader(&a, &line, None, digest).unwrap();
        topic.work.remaining = 0;
        let mut out = vec![Revision {
            id: id(7),
            body: vec![42],
        }];
        assert!(topic.own(Some(&target), id(1), None, &mut out).is_err());
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn of_two_shared_commits_in_one_second_the_upper_one_counts() {
        let a = Alloc::UNLIMITED;
        let commit = |n: u8, parents: &[u8], when: u8| {
            let mut text = format!("tree {}\n", id(4));
            for parent in parents {
                text.push_str(&format!("parent {}\n", id(*parent)));
            }
            text.push_str(&format!(
                "author A <a> 1 +0000\ncommitter B <b> {when} +0000\n\n"
            ));
            let mut data = text.into_bytes();
            data.push(n);
            data
        };
        // Main is 2 on 5 on 3, and 7 beside them. The push is 6 on one of
        // them, merged in 1 with another.
        let base = |onto: u8, parents: [u8; 2], when: u8| {
            let commits: [(u8, &[u8], u8); 7] = [
                (1, &parents, 2),
                (6, &[onto], 2),
                (8, &[2, 7], 2),
                (7, &[3], 2),
                (2, &[5], 2),
                (5, &[3], when),
                (3, &[], 2),
            ];
            // A pack holds what its tip reaches, here each after its children.
            let reached = |tip: u8| {
                let (mut held, mut data, mut count) = (vec![tip], Vec::new(), 1);
                for (n, parents, when) in commits {
                    if held.contains(&n) {
                        held.extend(parents);
                        whole(&mut data, 1, &commit(n, parents, when));
                        count += 1;
                    }
                }
                whole(&mut data, 2, &[]);
                pack(count, &data)
            };
            let (main, push) = (reached(8), reached(1));
            let name = id(8).to_string();
            let tip = Tip { id: &name, ..TIP };
            let target = tip.reader(&a, &main, None, digest).unwrap();
            let mut topic = TIP.reader(&a, &push, None, digest).unwrap();
            topic
                .own(Some(&target), id(1), None, &mut Vec::new())
                .unwrap()
        };
        for (upper, lower) in [(2, 3), (2, 5), (7, 3), (8, 2), (8, 3)] {
            for parents in [[6, upper], [upper, 6]] {
                let shared = base(lower, parents, 2);
                assert_eq!(shared, Some(id(upper)), "{upper} on {lower}, {parents:?}");
            }
        }
        // Neither is on the other: the first parent's side counts.
        assert_eq!(base(7, [6, 2], 2), Some(id(7)));
        assert_eq!(base(7, [2, 6], 2), Some(id(2)));
        // A later second counts before that, and one between does no harm.
        assert_eq!(base(5, [6, 2], 3), Some(id(5)));
        assert_eq!(base(3, [6, 2], 3), Some(id(2)));
        // The search ends at an older one between, and where it may read no
        // more: the first one found counts.
        assert_eq!(base(3, [6, 2], 1), Some(id(3)));
        assert_eq!(base(3, [2, 6], 1), Some(id(2)));
        let mut data = Vec::new();
        for (n, parents) in [(1, &[5][..]), (5, &[3]), (3, &[])] {
            whole(&mut data, 1, &commit(n, parents, 2));
        }
        whole(&mut data, 2, &[]);
        let data = pack(4, &data);
        let mut reader = TIP.reader(&a, &data, None, digest).unwrap();
        let body = reader.lookup(id(1), Kind::Commit).unwrap();
        let tip = Commit::parse(Format::Sha1, &body).unwrap();
        for (mut near, found) in [((1, 1000), true), ((0, 1000), false), ((9, 0), false)] {
            let above = reader.above(&tip, id(3), 2, &mut near).unwrap();
            assert_eq!(above, found, "{near:?}");
        }
        // Once one commit is over the bytes left, no later tie reads any.
        let mut near = (9, 9);
        assert_eq!(reader.above(&tip, id(3), 2, &mut near), Ok(false));
        reader.work.remaining = 0;
        assert_eq!(reader.above(&tip, id(3), 2, &mut near), Ok(false));
        // A parent is found without reading, whichever it is of a merge.
        for parents in [[3, 5], [5, 3]] {
            let body = commit(9, &parents, 2);
            let merge = Commit::parse(Format::Sha1, &body).unwrap();
            for mut near in [(0, 0), (9, 1000)] {
                let above = reader.above(&merge, id(3), 2, &mut near);
                assert_eq!(above, Ok(true), "{parents:?}");
            }
        }
    }

    #[test]
    fn review_base_does_not_walk_past_an_index_error() {
        let a = Alloc::UNLIMITED;
        let full = fixture(false);
        let mut index = TIP.snapshot_index(&a, &full, digest).unwrap();
        // The tip lookup does not inspect the final record. A search
        // for a commit above the largest ID visits it.
        index.records.last_mut().unwrap().offset = 0;
        let cache = CachedIndex {
            bytes: index.encode(&a, &[8; 32], |_| [7; 32]).unwrap(),
            digest: [8; 32],
        };
        let read = |at: usize, dst: &mut [u8]| {
            dst.copy_from_slice(full.get(at..at + dst.len()).unwrap());
            Ok(())
        };
        let mut target = TIP
            .indexed_reader(
                &a,
                full.first_chunk().unwrap(),
                full.len(),
                &cache,
                &read,
                digest,
            )
            .unwrap()
            .unwrap();
        let mut topic = TIP.reader(&a, &full, None, digest).unwrap();
        topic.tip = id(7);
        topic.work.remaining = 0;
        assert_eq!(topic.review_base(&mut target), Err(Error::Index));
    }

    #[test]
    fn review_overlap_shares_each_readers_lookup_limits_with_base_discovery() {
        let a = Alloc::UNLIMITED;
        let topic = fixture(false);
        let mut data = Vec::new();
        let mut sibling = body(2, false);
        *sibling.last_mut().unwrap() = 5;
        whole(&mut data, 1, &sibling);
        whole(&mut data, 1, &body(3, false));
        whole(&mut data, 2, b"");
        let target = pack(3, &data);
        let id_text = id(5).to_string();
        let onto = Tip {
            id: &id_text,
            ..TIP
        };
        let mut out = vec![42];
        // Each stored object costs one block. Finding commit 3 reads
        // 1, 2 and 3 from the topic and 3 from the target. Each diff
        // then reads the base once, with no trees needed for equal roots.
        for (left, right, expected) in [
            (3, 2, Err(Error::Exceeds(Bound::Blocks))),
            (4, 1, Err(Error::Exceeds(Bound::Blocks))),
            (4, 2, Ok(())),
        ] {
            let mut l = TIP.reader(&a, &topic, None, digest).unwrap();
            let mut r = onto.reader(&a, &target, None, digest).unwrap();
            l.work.inflation.blocks = left;
            r.work.inflation.blocks = right;
            assert_eq!(l.review_overlap(&mut r, &mut out), expected);
            assert_eq!(out, [42]);
        }
    }

    #[test]
    fn exact_limits_and_incomplete_series() {
        let bytes = body(1, false).len() + body(2, false).len();
        let run = |count, bytes| {
            let a = Alloc::UNLIMITED;
            let mut rows = Vec::new();
            collect(
                &a,
                Format::Sha1,
                (id(1), id(3)),
                |n| Ok(body(if n == id(1) { 1 } else { 2 }, false)),
                |id, tree, _| (id, tree),
                &mut rows,
                (count, bytes),
            )
        };
        assert_eq!(run(2, bytes), Ok(()));
        assert_eq!(run(1, bytes), Err(Error::Limit));
        assert_eq!(run(2, bytes - 1), Err(Error::Limit));
        assert_eq!(
            linear_commit(Format::Sha1, b"broken"),
            Err(Error::Malformed(Kind::Commit))
        );
        assert_eq!(
            linear_commit(Format::Sha1, &body(3, false)),
            Ok((id(4), None))
        );
    }

    #[test]
    fn reader_diff_series_orders_ids_and_preserves_prefix() {
        let full = fixture(false);
        let expected = format!("*{}\0{}\0", id(2), id(1));
        let a = Alloc::UNLIMITED;
        let first = (0..128).find(|&n| {
            let budget = Alloc::new(n);
            let mut reader = TIP.reader(&a, &full, None, digest).unwrap();
            reader.admission = &budget;
            let mut out = vec![42];
            match reader.diff_series(id(3), &mut out) {
                Err(Error::Allocation) => {
                    assert_eq!(out, [42]);
                    false
                }
                other => {
                    other.unwrap();
                    assert_eq!(out, expected.as_bytes());
                    true
                }
            }
        });
        assert!(first.is_some_and(|n| n > 0));
        let merge = fixture(true);
        let mut reader = TIP.reader(&a, &merge, None, digest).unwrap();
        let mut out = vec![42];
        assert_eq!(reader.diff_series(id(1), &mut out), Ok(()));
        assert_eq!(reader.diff_series(id(4), &mut out), Err(Error::WrongKind));
        assert_eq!(reader.diff_series(id(5), &mut out), Err(Error::Missing));
        assert_eq!(reader.diff_series(id(3), &mut out), Err(Error::NonLinear));
        reader.work.remaining = 0;
        assert_eq!(
            reader.diff_series(id(3), &mut out),
            Err(Error::Exceeds(Bound::Reconstructed))
        );
        assert_eq!(out, [42]);
    }

    #[test]
    fn single_commit_diff_covers_an_empty_root_and_rejects_merges() {
        let a = Alloc::UNLIMITED;
        let full = fixture(true);
        let mut reader = TIP.reader(&a, &full, None, digest).unwrap();
        let mut out = vec![42];
        assert_eq!(reader.diff_commit(id(3), &mut out), Ok(()));
        assert_eq!(reader.diff_commit(id(2), &mut out), Ok(()));
        assert_eq!(reader.diff_commit(id(1), &mut out), Err(Error::NonLinear));
        assert_eq!(reader.diff_commit(id(4), &mut out), Err(Error::WrongKind));
        assert_eq!(out, [42]);

        let denied = Alloc::new(0);
        assert_eq!(
            collect(
                &denied,
                Format::Sha1,
                (id(3), id(1)),
                |_| Ok(body(3, false)),
                |id, tree, _| (id, tree),
                &mut Vec::new(),
                (1, MAX_BODIES)
            ),
            Err(Error::NonLinear)
        );
    }

    #[test]
    fn reader_keeps_prior_records_under_refusal_and_rejects_merges() {
        let full = fixture(false);
        let first = (0..256).find(|&n| {
            let a = Alloc::new(n);
            let mut rows = vec![Revision {
                id: id(8),
                body: vec![42],
            }];
            let result = TIP
                .reader(&a, &full, None, digest)
                .and_then(|mut reader| reader.series(id(3), &mut rows));
            let (first, rest) = rows.split_first().unwrap();
            assert_eq!(first.id, id(8));
            assert_eq!(first.body, [42]);
            if result == Err(Error::Allocation) {
                assert!(rest.is_empty());
                return false;
            }
            result.unwrap();
            let [one, two]: &[Revision; 2] = rest.try_into().unwrap();
            assert_eq!((one.id, &one.body), (id(2), &body(2, false)));
            assert_eq!((two.id, &two.body), (id(1), &body(1, false)));
            true
        });
        assert!(first.is_some_and(|n| n > 0));

        let a = Alloc::UNLIMITED;
        let merge = fixture(true);
        let mut reader = TIP.reader(&a, &merge, None, digest).unwrap();
        let mut out = Vec::new();
        assert_eq!(reader.series(id(1), &mut out), Ok(()));
        assert_eq!(reader.series(id(4), &mut out), Err(Error::WrongKind));
        assert_eq!(reader.series(id(5), &mut out), Err(Error::Missing));
        assert_eq!(reader.series(id(3), &mut out), Err(Error::NonLinear));
        reader.work.remaining = 0;
        assert_eq!(
            reader.series(id(3), &mut out),
            Err(Error::Exceeds(Bound::Reconstructed))
        );
        assert!(out.is_empty());
    }
}
