//! Compare trees within one verified closure in Git's raw -r -z order.
use super::*;
use crate::object::{Mode, TreeEntry};
use core::cmp::Ordering;

const MAX_OUTPUT: usize = 16 << 20;
const MAX_TREES: usize = 128 << 20;
enum DiffView {
    Combined,
    Series,
    Step(usize),
}

fn mode_bits(mode: Mode) -> u32 {
    match mode {
        Mode::File => 0o100644,
        Mode::Executable => 0o100755,
        Mode::Symlink => 0o120000,
        Mode::Gitlink => 0o160000,
        Mode::Directory => 0o040000,
    }
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id> Reader<'_, A, H> {
    /// Append one git ls-tree -z listing. The caller retains its
    /// original bytes on error.
    pub fn list_tree(
        &mut self,
        path: Option<RepoPath<'_>>,
        output: &mut Vec<u8>,
    ) -> Result<(), Error> {
        self.list_with_limit(path, output, MAX_OUTPUT)
    }

    pub(super) fn list_with_limit(
        &mut self,
        path: Option<RepoPath<'_>>,
        output: &mut Vec<u8>,
        limit: usize,
    ) -> Result<(), Error> {
        let start = output.len();
        let admission = self.admission;
        let result = self.visit_tree(path, |entry| {
            let kind = match entry.mode {
                Mode::Directory => "tree",
                Mode::Gitlink => "commit",
                _ => "blob",
            };
            let mut buf = [0; 96];
            let line = format_into(
                &mut buf,
                format_args!("{:06o} {kind} {}\t", mode_bits(entry.mode), entry.id),
            )
            .map_err(|_| Error::Limit)?;
            if output.len() - start + line.len() + entry.name.len() + 1 > limit {
                return Err(Error::Limit);
            }
            extend_from_slice_in(admission, output, line.as_bytes())?;
            extend_from_slice_in(admission, output, entry.name)?;
            push_in(admission, output, 0)?;
            Ok(())
        });
        if result.is_err() {
            output.truncate(start);
        }
        result
    }

    /// Append raw NUL-delimited changes from a reachable base to the tip.
    /// Leave the caller's original bytes intact on failure.
    pub fn diff_paths(&mut self, base: Id, output: &mut Vec<u8>) -> Result<(), Error> {
        let old = self.commit_tree(base)?;
        self.changes(Some(old), self.root, output)
    }

    /// Append the topic's net changed paths that overlap target changes
    /// since the review base. Include file/directory collisions and exact
    /// matches, even if both tips contain identical file bytes.
    pub fn review_overlap(
        &mut self,
        target: &mut Reader<'_, A, H>,
        output: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let base = self.review_base(target)?;
        if base == self.tip || base == target.tip {
            return Ok(());
        }
        let mut submitted = Vec::new();
        let mut upstream = Vec::new();
        self.diff_paths(base, &mut submitted)?;
        target.diff_paths(base, &mut upstream)?;
        overlap(self.admission, &submitted, &upstream, output)
    }

    /// Diff the replay result against the pinned target. Per-step
    /// headers identify the original commits, even for empty changes.
    pub fn landing_diff(
        &mut self,
        target: &mut Reader<'_, A, H>,
        through: Id,
        per_step: bool,
        output: &mut Vec<u8>,
    ) -> Result<(), ReplayError>
    where
        H: Copy,
    {
        let replay = self.replay(target, through, false)?;
        self.replay_diff(
            target,
            &replay,
            if per_step {
                DiffView::Series
            } else {
                DiffView::Combined
            },
            output,
        )
    }

    /// Replay once. Append combined changes then the per-commit stream,
    /// or just the requested view (zero for combined, one-based otherwise).
    /// Both outputs retain their prefixes on failure.
    pub fn landing_review(
        &mut self,
        target: &mut Reader<'_, A, H>,
        through: Id,
        who: crate::object::Committer<'_>,
        step: Option<usize>,
        commits: &mut Vec<Revision>,
        output: &mut Vec<u8>,
    ) -> Result<Id, ReplayError>
    where
        H: Copy,
    {
        let replay = self.replay(target, through, true)?;
        let base = replay.base;
        let start = output.len();
        let result = (|| {
            if step.is_none_or(|n| n == 0) {
                self.replay_diff(target, &replay, DiffView::Combined, output)?;
            }
            match step {
                None => self.replay_diff(target, &replay, DiffView::Series, output)?,
                Some(0) => (),
                Some(n) => self.replay_diff(target, &replay, DiffView::Step(n - 1), output)?,
            }
            self.rewrite(replay, target.tip, who, commits)?;
            Ok(base)
        })();
        if result.is_err() {
            output.truncate(start);
        }
        result
    }

    fn replay_diff(
        &mut self,
        target: &mut Reader<'_, A, H>,
        replay: &replay::Replay,
        view: DiffView,
        output: &mut Vec<u8>,
    ) -> Result<(), ReplayError>
    where
        H: Copy,
    {
        let old = target.root;
        let admission = self.admission;
        let diff = Diff::new(admission, self.format, output);
        let read = |id| {
            if let Ok(i) = replay.trees.binary_search_by_key(&id, |v| v.0) {
                let (_, body) = replay.trees.get(i).ok_or(Error::Index)?;
                Ok(td_alloc::copy_vec(admission, body)?)
            } else {
                self.pair_tree(target, id)
            }
        };
        match view {
            DiffView::Series => diff.series(old, replay.steps.iter().copied(), read)?,
            DiffView::Step(index) => {
                let selected = *replay.steps.get(index).ok_or(ReplayError::NoSelection)?;
                let parent = match index.checked_sub(1) {
                    Some(i) => replay.steps.get(i).ok_or(Error::Index)?.1,
                    None => old,
                };
                diff.series(parent, [selected], read)?;
            }
            DiffView::Combined => {
                let new = replay.steps.last().ok_or(Error::Index)?.1;
                if old != new {
                    diff.compare(Some(old), Some(new), read)?;
                }
            }
        }
        Ok(())
    }

    /// Compare a reachable commit with its sole parent or an empty tree
    /// for a root commit. There is no implicit choice of merge parent.
    pub fn diff_commit(&mut self, id: Id, output: &mut Vec<u8>) -> Result<(), Error> {
        let (tree, parent) = series::linear_commit(self.format, &self.lookup(id, Kind::Commit)?)?;
        let old = parent.map(|id| self.commit_tree(id)).transpose()?;
        self.changes(old, tree, output)
    }

    /// Append the raw changes from one commit held here to another. Without
    /// the first, every path of the second is new.
    pub fn diff_between(
        &mut self,
        base: Option<Id>,
        id: Id,
        output: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let old = base.map(|id| self.commit_tree(id)).transpose()?;
        let new = self.commit_tree(id)?;
        self.changes(old, new, output)
    }

    /// Append one NUL-terminated ID and its raw changes per commit.
    /// A failed range or tree walk leaves the caller's prefix intact.
    pub fn diff_series(&mut self, base: Id, output: &mut Vec<u8>) -> Result<(), Error> {
        let mut commits = Vec::new();
        let old = self.range(base, &mut commits, |id, tree, _| (id, tree))?;
        Diff::new(self.admission, self.format, output)
            .series(old, commits, |id| self.lookup(id, Kind::Tree))
    }

    fn changes(&mut self, old: Option<Id>, new: Id, output: &mut Vec<u8>) -> Result<(), Error> {
        if old != Some(new) {
            Diff::new(self.admission, self.format, output)
                .compare(old, Some(new), |id| self.lookup(id, Kind::Tree))?;
        }
        Ok(())
    }
}

// Our raw diff emits one header and one path per leaf, each terminated
// by NUL, in byte order of the full paths. There are no rename records.
fn paths(raw: &[u8]) -> impl Iterator<Item = &[u8]> {
    raw.split(|&byte| byte == 0).skip(1).step_by(2)
}

fn intersects(path: &[u8], names: &[&[u8]]) -> bool {
    if names.binary_search(&path).is_ok() {
        return true;
    }
    for (i, &byte) in path.iter().enumerate() {
        if byte == b'/'
            && path
                .get(..i)
                .is_some_and(|ancestor| names.binary_search(&ancestor).is_ok())
        {
            return true;
        }
    }
    // Seek to path + '/' directly. Siblings like a.c sort between a and a/b.
    let at = names.partition_point(|&name| match name.strip_prefix(path) {
        Some(rest) => rest < b"/".as_slice(),
        None => name < path,
    });
    names
        .get(at)
        .and_then(|name| name.strip_prefix(path))
        .is_some_and(|suffix| suffix.starts_with(b"/"))
}

fn overlap(
    admission: &impl Reservations,
    submitted: &[u8],
    upstream: &[u8],
    output: &mut Vec<u8>,
) -> Result<(), Error> {
    if submitted.is_empty() || upstream.is_empty() {
        return Ok(());
    }
    let mut names = with_capacity_in(admission, paths(upstream).count())?;
    for name in paths(upstream) {
        push_in(admission, &mut names, name)?;
    }
    let start = output.len();
    for path in paths(submitted) {
        if intersects(path, &names) {
            let result = extend_from_slice_in(admission, output, path)
                .and_then(|_| push_in(admission, output, 0));
            if let Err(error) = result {
                output.truncate(start);
                return Err(error.into());
            }
        }
    }
    Ok(())
}

struct Diff<'a, A> {
    admission: &'a A,
    format: Format,
    path: [u8; MAX_PATH],
    len: usize,
    output: &'a mut Vec<u8>,
    start: usize,
    remaining: usize,
}

fn next<'a>(format: Format, input: &mut &'a [u8]) -> Result<Option<TreeEntry<'a>>, Error> {
    if input.is_empty() {
        return Ok(None);
    }
    // The verifier checked ordering and uniqueness. Each lookup
    // checks that we reconstructed exactly that tree.
    TreeEntry::read(format, input)
        .map(Some)
        .ok_or(Error::Malformed(Kind::Tree))
}

impl<'a, A: Reservations> Diff<'a, A> {
    fn new(admission: &'a A, format: Format, output: &'a mut Vec<u8>) -> Self {
        Self {
            admission,
            format,
            path: [0; MAX_PATH],
            len: 0,
            start: output.len(),
            output,
            remaining: MAX_TREES,
        }
    }

    fn series(
        mut self,
        mut old: Id,
        commits: impl IntoIterator<Item = (Id, Id)>,
        mut read: impl FnMut(Id) -> Result<Vec<u8>, Error>,
    ) -> Result<(), Error> {
        let result = (|| {
            for (id, new) in commits {
                let mut buf = [0; 65];
                let header =
                    format_into(&mut buf, format_args!("{id}\0")).map_err(|_| Error::Limit)?;
                if self.output.len() - self.start + header.len() > MAX_OUTPUT {
                    return Err(Error::Limit);
                }
                extend_from_slice_in(self.admission, self.output, header.as_bytes())?;
                if new != old {
                    self.walk(Some(old), Some(new), 0, &mut read)?;
                }
                old = new;
            }
            Ok(())
        })();
        if result.is_err() {
            self.output.truncate(self.start);
        }
        result
    }

    fn compare(
        mut self,
        old: Option<Id>,
        new: Option<Id>,
        mut read: impl FnMut(Id) -> Result<Vec<u8>, Error>,
    ) -> Result<(), Error> {
        let result = self.walk(old, new, 0, &mut read);
        if result.is_err() {
            self.output.truncate(self.start);
        }
        result
    }

    fn walk(
        &mut self,
        old: Option<Id>,
        new: Option<Id>,
        depth: usize,
        read: &mut impl FnMut(Id) -> Result<Vec<u8>, Error>,
    ) -> Result<(), Error> {
        let mut load = |id: Option<Id>| {
            let body = id.map(&mut *read).transpose()?.unwrap_or_default();
            self.remaining = self.remaining.checked_sub(body.len()).ok_or(Error::Limit)?;
            Ok::<_, Error>(body)
        };
        let (before, after) = (load(old)?, load(new)?);
        let (mut left, mut right) = (before.as_slice(), after.as_slice());
        let mut a = next(self.format, &mut left)?;
        let mut b = next(self.format, &mut right)?;
        loop {
            let order = match (a, b) {
                (None, None) => break,
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(l), Some(r)) => l.key().cmp(r.key()),
            };
            let old = if order.is_gt() {
                None
            } else {
                core::mem::replace(&mut a, next(self.format, &mut left)?)
            };
            let new = if order.is_lt() {
                None
            } else {
                core::mem::replace(&mut b, next(self.format, &mut right)?)
            };
            if matches!((old, new), (Some(l), Some(r)) if l.mode == r.mode && l.id == r.id) {
                continue;
            }
            let entry = old.or(new).ok_or(Error::Index)?;
            let prefix = self.len;
            self.len += entry.name.len();
            self.path
                .get_mut(prefix..self.len)
                .ok_or(Error::Limit)?
                .copy_from_slice(entry.name);
            if entry.mode == Mode::Directory {
                if self.len + 1 >= MAX_PATH || depth + 1 >= MAX_COMPONENTS {
                    return Err(Error::Limit);
                }
                *self.path.get_mut(self.len).ok_or(Error::Limit)? = b'/';
                self.len += 1;
                self.walk(old.map(|e| e.id), new.map(|e| e.id), depth + 1, read)?;
            } else {
                self.record(old, new)?;
            }
            self.len = prefix;
        }
        Ok(())
    }

    fn record(
        &mut self,
        old: Option<TreeEntry<'_>>,
        new: Option<TreeEntry<'_>>,
    ) -> Result<(), Error> {
        let fields = |item: Option<TreeEntry<'_>>| {
            let Some(entry) = item else {
                let null = match self.format {
                    Format::Sha1 => Id::Sha1([0; 20]),
                    Format::Sha256 => Id::Sha256([0; 32]),
                };
                return (0, null);
            };
            (mode_bits(entry.mode), entry.id)
        };
        let (from, a) = fields(old);
        let (to, b) = fields(new);
        let status = if from == 0 {
            'A'
        } else if to == 0 {
            'D'
        } else if from & 0o170000 != to & 0o170000 {
            'T'
        } else {
            'M'
        };
        let mut buf = [0; 160];
        let header = format_into(
            &mut buf,
            format_args!(":{from:06o} {to:06o} {a} {b} {status}\0"),
        )
        .map_err(|_| Error::Limit)?;
        if self.output.len() - self.start + header.len() + self.len + 1 > MAX_OUTPUT {
            return Err(Error::Limit);
        }
        extend_from_slice_in(self.admission, self.output, header.as_bytes())?;
        extend_from_slice_in(
            self.admission,
            self.output,
            self.path.get(..self.len).ok_or(Error::Limit)?,
        )?;
        push_in(self.admission, self.output, 0)?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    fn id(n: u8) -> Id {
        Id::Sha1([n; 20])
    }

    fn entry(name: &[u8], n: u8) -> Vec<u8> {
        [name, &[0], &[n; 20]].concat()
    }

    #[test]
    fn overlap_search_matches_component_boundaries_on_sorted_byte_paths() {
        let paths: &[&[u8]] = &[
            b"a", b"a.c", b"a/b", b"a/b.c", b"a/b/c", b"a/bc", b"a0", b"b\n", b"\xff", b"\xff/a",
        ];
        for mask in 0..1 << paths.len() {
            let names: Vec<_> = paths
                .iter()
                .copied()
                .enumerate()
                .filter_map(|(i, name)| (mask & (1 << i) != 0).then_some(name))
                .collect();
            for &path in paths {
                let expected = names.iter().any(|&name| {
                    let mut left = name.split(|&b| b == b'/');
                    let mut right = path.split(|&b| b == b'/');
                    left.by_ref().zip(right.by_ref()).all(|(a, b)| a == b)
                });
                assert_eq!(intersects(path, &names), expected, "{path:?} {names:?}");
            }
        }
    }

    #[test]
    fn overlap_keeps_the_output_prefix_under_allocation_refusal() {
        let submitted = b"h\0a\0h\0a.c\0h\0b\0h\0b/f\0h\0\xff\0";
        let upstream = b"h\0a.c~\0h\0a/file\0h\0b\0h\0\xff\0";
        let mut unchanged = vec![42];
        overlap(&Alloc::new(0), &[], upstream, &mut unchanged).unwrap();
        overlap(&Alloc::new(0), submitted, &[], &mut unchanged).unwrap();
        assert_eq!(unchanged, [42]);
        let first = (0..32).find(|&attempts| {
            let mut out = vec![42];
            let a = Alloc::new(attempts);
            match overlap(&a, submitted, upstream, &mut out) {
                Err(Error::Allocation) => {
                    assert_eq!(out, [42]);
                    false
                }
                result => {
                    result.unwrap();
                    assert_eq!(out, b"*a\0b\0b/f\0\xff\0");
                    true
                }
            }
        });
        assert!(first.is_some_and(|n| n >= 3));
    }

    #[test]
    fn generated_tree_diff_shares_reader_work_and_rolls_back() {
        use crate::pack::tests::{pack, whole, TIP};
        fn digest(format: Format, data: &[u8]) -> Id {
            if format == Format::Sha256 {
                return Id::Sha256([7; 32]);
            }
            if data.starts_with(b"PACK") {
                return id(9);
            }
            if data.starts_with(b"tree ") {
                return id(match (data.contains(&8), data.contains(&9)) {
                    (false, false) => 4,
                    (true, false) => 5,
                    (false, true) => 6,
                    (true, true) => 7,
                });
            }
            id(*data.last().unwrap())
        }
        fn fixture(n: u8, file: &str, blob: u8) -> Vec<u8> {
            let mut data = Vec::new();
            for (tree, marker, parent) in [
                (4, 3, String::new()),
                (n + 4, n, format!("parent {}\n", id(3))),
            ] {
                let mut commit = format!(
                    "tree {}\n{parent}author A <a> 1 +0000\ncommitter A <a> 1 +0000\n\n",
                    id(tree)
                )
                .into_bytes();
                commit.push(marker);
                whole(&mut data, 1, &commit);
            }
            whole(&mut data, 2, &[]);
            whole(&mut data, 2, &entry(file.as_bytes(), blob));
            whole(&mut data, 3, &[blob]);
            pack(5, &data)
        }
        let a = Alloc::UNLIMITED;
        let left = fixture(1, "100644 a", 8);
        let right = fixture(2, "100644 b", 9);
        let name = id(2).to_string();
        let onto = Tip { id: &name, ..TIP };
        let review = |limit: &Alloc, step| {
            let mut topic = TIP.reader(&a, &left, None, digest).unwrap();
            let mut target = onto.reader(&a, &right, None, digest).unwrap();
            topic.admission = limit;
            target.admission = limit;
            topic.work.inflation.blocks = 4;
            target.work.inflation.blocks = 4;
            let who = crate::object::Committer::parse(b"New <n> 3 +0000").unwrap();
            let mut raw = vec![42];
            let mut commits = Vec::new();
            let result =
                topic.landing_review(&mut target, id(1), who, step, &mut commits, &mut raw);
            if result.is_err() {
                assert_eq!(raw, [42]);
                assert!(commits.is_empty());
            } else {
                assert_eq!(commits.len(), 1);
                assert_eq!(
                    raw.split(|b| *b == 0).filter(|s| *s == b"a").count(),
                    if step.is_none() { 2 } else { 1 }
                );
            }
            result
        };
        assert!(matches!(review(&a, Some(2)), Err(ReplayError::NoSelection)));
        for step in [None, Some(0), Some(1)] {
            let first = (0..256).find(|&n| match review(&Alloc::new(n), step) {
                Err(ReplayError::Invalid(Error::Allocation)) => false,
                other => {
                    assert_eq!(other.unwrap(), id(3));
                    true
                }
            });
            assert!(first.is_some_and(|n| n > 4));
        }
        for per_step in [true, false] {
            let run = |limit: &Alloc, topic_blocks, target_blocks| {
                let mut topic = TIP.reader(&a, &left, None, digest).unwrap();
                let mut target = onto.reader(&a, &right, None, digest).unwrap();
                topic.admission = limit;
                target.admission = limit;
                topic.work.inflation.blocks = topic_blocks;
                target.work.inflation.blocks = target_blocks;
                let mut out = vec![42];
                let result = topic.landing_diff(&mut target, id(1), per_step, &mut out);
                if result.is_err() {
                    assert_eq!(out, [42]);
                } else {
                    assert!(out.ends_with(b"\0a\0"));
                }
                result
            };
            assert!(matches!(
                run(&a, 3, 3),
                Err(ReplayError::Invalid(Error::Exceeds(Bound::Blocks)))
            ));
            assert!(matches!(
                run(&a, 4, 2),
                Err(ReplayError::Invalid(Error::Exceeds(Bound::Blocks)))
            ));
            run(&a, 4, 3).unwrap();
            let first = (0..256).find(|&n| match run(&Alloc::new(n), 4, 3) {
                Err(ReplayError::Invalid(Error::Allocation)) => false,
                result => {
                    result.unwrap();
                    true
                }
            });
            assert!(first.is_some_and(|n| n > 4));
        }
    }

    #[test]
    fn sha256_series_headers_share_the_output_limit() {
        let a = Alloc::UNLIMITED;
        let tree = Id::Sha256([1; 32]);
        let commit = Id::Sha256([2; 32]);
        let header = format!("{commit}\0");
        assert_eq!(header.len(), 65);
        let mut out = Vec::with_capacity(MAX_OUTPUT + 1);
        for extra in [0, 1] {
            out.clear();
            out.push(42);
            let d = Diff::new(&a, Format::Sha256, &mut out);
            d.output.resize(1 + MAX_OUTPUT - header.len() + extra, 0);
            let result = d.series(tree, [(commit, tree)], |_| Err(Error::Read));
            if extra == 0 {
                assert_eq!(result, Ok(()));
                assert_eq!(out.len(), MAX_OUTPUT + 1);
                assert!(out.ends_with(header.as_bytes()));
            } else {
                assert_eq!(result, Err(Error::Limit));
                assert_eq!(out, [42]);
            }
        }
    }

    #[test]
    fn series_rolls_back_earlier_commits_on_late_failure() {
        let file = entry(b"100644 f", 5);
        let commits = [(id(6), id(2)), (id(7), id(2)), (id(8), id(3))];
        let run = |a: &Alloc, bytes, fail| {
            let mut out = vec![42];
            let mut d = Diff::new(a, Format::Sha1, &mut out);
            d.remaining = bytes;
            let result = d.series(id(1), commits, |tree| {
                if tree == id(3) && fail {
                    return Err(Error::Checksum);
                }
                Ok(if tree == id(2) {
                    file.clone()
                } else {
                    Vec::new()
                })
            });
            if result.is_err() {
                assert_eq!(out, [42]);
            }
            result?;
            Ok(out)
        };
        let budget = 2 * file.len();
        let a = Alloc::UNLIMITED;
        assert_eq!(run(&a, budget - 1, false), Err(Error::Limit));
        assert_eq!(run(&a, budget, true), Err(Error::Checksum));
        let out = run(&a, budget, false).unwrap();
        let adjacent = format!("{}\0{}\0", id(7), id(8));
        assert!(out
            .windows(adjacent.len())
            .any(|w| w == adjacent.as_bytes()));
        let success = (0..64).find(|&n| match run(&Alloc::new(n), budget, false) {
            Err(Error::Allocation) => false,
            result => {
                assert_eq!(result.unwrap(), out);
                true
            }
        });
        assert!(success.is_some_and(|n| n > 0));
    }

    #[test]
    fn prune_equal_subtrees_and_charge_shared_trees_per_path() {
        let a = Alloc::UNLIMITED;
        let common = entry(b"40000 same", 3);
        let before = common.clone();
        let after = [entry(b"40000 a", 4), entry(b"40000 b", 4), common].concat();
        let file = entry(b"100644 f", 5);
        let size = before.len() + after.len() + 2 * file.len();
        let walk = |a: &Alloc, n| {
            let mut out = vec![1, 2];
            let mut d = Diff::new(a, Format::Sha1, &mut out);
            d.remaining = n;
            let result = d.compare(Some(id(1)), Some(id(2)), |key| {
                if key == id(1) {
                    Ok(before.clone())
                } else if key == id(2) {
                    Ok(after.clone())
                } else if key == id(4) {
                    Ok(file.clone())
                } else {
                    Err(Error::Missing)
                }
            });
            if result.is_err() {
                assert_eq!(out, [1, 2]);
            }
            result?;
            Ok(out)
        };
        assert_eq!(walk(&a, size - 1), Err(Error::Limit));
        let out = walk(&a, size).unwrap();
        assert!(out.windows(5).any(|s| s == b"\0a/f\0"));
        assert!(out.ends_with(b"\0b/f\0"));
        assert!((0..32).any(|n| match walk(&Alloc::new(n), size) {
            Err(Error::Allocation) => false,
            result => {
                assert_eq!(result.unwrap(), out);
                true
            }
        }));
    }

    #[test]
    fn exact_depth_path_and_output_limits() {
        let a = Alloc::UNLIMITED;
        let walk = |levels, name_len| {
            let mut level = 0;
            Diff::new(&a, Format::Sha1, &mut Vec::new()).compare(None, Some(id(1)), |_| {
                level += 1;
                assert!(level <= MAX_COMPONENTS);
                if level < levels {
                    Ok(entry(b"40000 d", 1))
                } else {
                    Ok(entry(
                        &[b"100644 ".as_slice(), &vec![b'x'; name_len]].concat(),
                        2,
                    ))
                }
            })
        };
        assert!(walk(64, 4096 - 126).is_ok());
        assert_eq!(walk(65, 1), Err(Error::Limit));
        assert_eq!(walk(64, 4096 - 125), Err(Error::Limit));
        let mut out = vec![1];
        let mut d = Diff::new(&a, Format::Sha1, &mut out);
        let file = entry(b"100644 f", 2);
        let add = |d: &mut Diff<'_, Alloc>| d.walk(None, Some(id(1)), 0, &mut |_| Ok(file.clone()));
        add(&mut d).unwrap();
        d.output.resize(MAX_OUTPUT + 2 - d.output.len(), 0);
        add(&mut d).unwrap();
        assert_eq!(d.output.len(), MAX_OUTPUT + 1);
        assert_eq!(add(&mut d), Err(Error::Limit));
    }
}
