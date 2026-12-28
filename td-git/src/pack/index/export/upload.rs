//! What a fetch sends: the objects of the wanted tip's closure that a
//! client holding some of its commits lacks.
//!
//! A caller decides which haves are common through the snapshot index:
//! a commit of this closure is held with its whole closure. The commits
//! to send are those reachable from the tip and from none of the common
//! commits, found by Git's date-ordered walk: both sides are painted
//! down from their seeds, newest first, until no commit still to visit
//! is unpainted by a common one, and a few steps past that so paint
//! crosses a short clock skew. Paint spreads only along parent links,
//! so a commit counted as held is an ancestor of a common commit; skew
//! can only leave a held commit unpainted and send it again. The walk
//! keeps about the ID width plus 24 bytes per visited commit, nothing
//! after the request, and stops past MAX_MISSING unheld commits. Each such commit is then written, parents first,
//! as a landing writes it: the commit whole, and what its tree adds over
//! its first parent's tree, a delta of the same path where that is small.
//! Every first parent is either written earlier or held by the client,
//! so each delta base is in the pack or, in a thin pack, held.
use super::*;

/// The most commits a walk may visit.
const MAX_WALK: usize = MAX_ENTRIES;

/// The most commits a selection writes. Each costs reading and
/// comparing what it changed, 5 to 10 ms on td-written history and
/// about 25 ms under Git's deep delta chains; a client further behind
/// gets the whole snapshot, which costs the server a copy.
pub(crate) const MAX_MISSING: usize = 512;

// Painted by a common commit: held by the client.
const HELD: u8 = 1;
// Parents painted while it was unheld.
const EXPANDED: u8 = 2;
// Parents painted held.
const SPREAD: u8 = 4;
const QUEUED: u8 = 8;
// Placed in the order commits are written.
const ORDERED: u8 = 16;
const SLOP: usize = 5;

// Commits to write, each with its first parent.
type Order = Vec<(Id, Option<Id>)>;

struct Node {
    id: Id,
    date: u64,
    flags: u8,
    // `parents[first..first + count]`, once read.
    first: u32,
    count: Option<u32>,
}

/// Commits numbered as first named; a commit is read when queued.
struct Walk<'a, A> {
    admission: &'a A,
    ids: IdSet,
    nodes: Vec<Node>,
    parents: Vec<u32>,
    // A max-heap of (date, node).
    heap: Vec<(u64, u32)>,
    // Queued nodes not held.
    live: usize,
}

impl<A: Reservations> Walk<'_, A> {
    fn node(&self, i: u32) -> Result<&Node, Error> {
        self.nodes.get(i as usize).ok_or(Error::Index)
    }

    fn node_mut(&mut self, i: u32) -> Result<&mut Node, Error> {
        self.nodes.get_mut(i as usize).ok_or(Error::Index)
    }

    fn number(&mut self, id: Id) -> Result<u32, Error> {
        let (i, fresh) = self.ids.add(self.admission, id)?;
        if fresh {
            if self.nodes.len() >= MAX_WALK {
                return Err(Error::Exceeds(Bound::Entries));
            }
            push_in(
                self.admission,
                &mut self.nodes,
                Node {
                    id,
                    date: 0,
                    flags: 0,
                    first: 0,
                    count: None,
                },
            )?;
        }
        if i + 1 > self.nodes.len() {
            return Err(Error::Index);
        }
        u32::try_from(i).map_err(|_| Error::Limit)
    }

    fn read(&self, i: u32) -> bool {
        self.nodes
            .get(i as usize)
            .is_some_and(|n| n.count.is_some())
    }

    // Read commit `i` from the snapshot, paint it and queue it.
    fn visit<H: Fn(Format, &[u8]) -> Id>(
        &mut self,
        reader: &mut Reader<'_, A, H>,
        i: u32,
        flags: u8,
    ) -> Result<(), Error> {
        let id = self.node(i)?.id;
        let body = reader.lookup(id, Kind::Commit)?;
        let commit = crate::object::Commit::parse(reader.format, &body)
            .ok_or(Error::Malformed(Kind::Commit))?;
        let first = u32::try_from(self.parents.len()).map_err(|_| Error::Limit)?;
        let mut count = 0u32;
        for parent in commit.parents() {
            let p = self.number(parent)?;
            push_in(self.admission, &mut self.parents, p)?;
            count += 1;
        }
        let date = committer_time(commit.committer);
        let node = self.node_mut(i)?;
        node.date = date;
        node.flags = flags;
        node.first = first;
        node.count = Some(count);
        self.enqueue(i)
    }

    fn enqueue(&mut self, i: u32) -> Result<(), Error> {
        let node = self.node_mut(i)?;
        if node.flags & QUEUED != 0 {
            return Ok(());
        }
        node.flags |= QUEUED;
        let (date, held) = (node.date, node.flags & HELD != 0);
        if !held {
            self.live += 1;
        }
        push_in(self.admission, &mut self.heap, (date, i))?;
        let mut at = self.heap.len() - 1;
        while at > 0 {
            let up = (at - 1) / 2;
            if self.heap.get(up) >= self.heap.get(at) {
                break;
            }
            self.heap.swap(up, at);
            at = up;
        }
        Ok(())
    }

    fn pop(&mut self) -> Option<u32> {
        let last = self.heap.len().checked_sub(1)?;
        self.heap.swap(0, last);
        let (_, top) = self.heap.pop()?;
        let mut at = 0;
        loop {
            let (left, right) = (2 * at + 1, 2 * at + 2);
            let mut big = at;
            if left < self.heap.len() && self.heap.get(left) > self.heap.get(big) {
                big = left;
            }
            if right < self.heap.len() && self.heap.get(right) > self.heap.get(big) {
                big = right;
            }
            if big == at {
                break;
            }
            self.heap.swap(at, big);
            at = big;
        }
        Some(top)
    }

    fn parent(&self, i: u32, n: usize) -> Result<Option<u32>, Error> {
        let node = self.node(i)?;
        if n >= node.count.ok_or(Error::Index)? as usize {
            return Ok(None);
        }
        let at = (node.first as usize).checked_add(n).ok_or(Error::Index)?;
        self.parents.get(at).copied().map(Some).ok_or(Error::Index)
    }

    // Paint parent `p` of a held commit held.
    fn hold<H: Fn(Format, &[u8]) -> Id>(
        &mut self,
        reader: &mut Reader<'_, A, H>,
        p: u32,
    ) -> Result<(), Error> {
        if !self.read(p) {
            return self.visit(reader, p, HELD);
        }
        let node = self.node_mut(p)?;
        if node.flags & HELD != 0 {
            return Ok(());
        }
        node.flags |= HELD;
        if node.flags & QUEUED != 0 {
            self.live -= 1;
        } else if node.flags & EXPANDED != 0 {
            // Painted unheld before; spread the new paint too.
            self.enqueue(p)?;
        }
        Ok(())
    }

    fn held(&self, i: u32) -> Result<bool, Error> {
        Ok(!self.read(i) || self.node(i)?.flags & HELD != 0)
    }
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id> Reader<'_, A, H> {
    /// Whether `id` names a commit of this tip's closure. A snapshot
    /// index answers from its typed records; a pack index answers by
    /// membership alone, and a held object that is not a commit is
    /// dropped when a walk reads it.
    pub fn holds_commit(&self, id: Id) -> Result<bool, Error> {
        match self.stored_kind(id) {
            Ok(Some(kind)) => Ok(kind == Kind::Commit),
            Ok(None) => self.contains(id),
            Err(Error::Missing) => Ok(false),
            Err(e) => Err(e),
        }
    }

    // The kind a snapshot index records for `id`, without reading it.
    fn stored_kind(&self, id: Id) -> Result<Option<Kind>, Error> {
        match &self.source {
            Source::Pinned(_, view) => view.find(id).map(|record| Some(record.kind)),
            Source::Memory(..) | Source::Indexed(..) => Ok(None),
        }
    }

    /// How many commits of this closure a client holding `common`
    /// lacks, or None past MAX_MISSING: a caller holding a stored pack
    /// of exactly what one held commit lacks can tell whether it serves.
    pub fn count_missing(&mut self, common: &[Id]) -> Result<Option<usize>, Error> {
        Ok(self.missing_commits(common)?.map(|order| order.len()))
    }

    // The commits reachable from the tip and from none of `common`,
    // each with its first parent, parents first, or None past MAX_MISSING.
    fn missing_commits(&mut self, common: &[Id]) -> Result<Option<Order>, Error> {
        let admission = self.admission;
        let mut walk = Walk {
            admission,
            ids: IdSet::default(),
            nodes: Vec::new(),
            parents: Vec::new(),
            heap: Vec::new(),
            live: 0,
        };
        for &id in common {
            let i = walk.number(id)?;
            if walk.read(i) {
                continue;
            }
            // A held object that is not a commit names nothing to walk.
            let kind = match self.stored_kind(id)? {
                Some(kind) => kind,
                None => self.object(id)?.0,
            };
            if kind == Kind::Commit {
                walk.visit(self, i, HELD)?;
            }
        }
        let root = walk.number(self.tip)?;
        if walk.read(root) {
            return Ok(Some(Vec::new()));
        }
        let mut expanded = 0usize;
        walk.visit(self, root, 0)?;
        // Git's slop: a few held commits more once every queued one is
        // held, to spread paint past a short clock skew.
        let mut slop = SLOP;
        loop {
            if walk.live > 0 {
                slop = SLOP;
            } else if slop == 0 {
                break;
            } else {
                slop -= 1;
            }
            let Some(i) = walk.pop() else {
                break;
            };
            let node = walk.node_mut(i)?;
            node.flags &= !QUEUED;
            let flags = node.flags;
            if flags & HELD != 0 {
                if flags & SPREAD == 0 {
                    walk.node_mut(i)?.flags |= SPREAD;
                    let mut n = 0;
                    while let Some(p) = walk.parent(i, n)? {
                        walk.hold(self, p)?;
                        n += 1;
                    }
                }
                continue;
            }
            walk.live -= 1;
            if flags & EXPANDED != 0 {
                continue;
            }
            walk.node_mut(i)?.flags |= EXPANDED;
            // Late paint under clock skew can only lower the true count
            // below this one: the cap bounds work, and may send whole a
            // client slightly under it.
            expanded += 1;
            if expanded > MAX_MISSING {
                return Ok(None);
            }
            let mut n = 0;
            while let Some(p) = walk.parent(i, n)? {
                if !walk.read(p) {
                    walk.visit(self, p, 0)?;
                }
                n += 1;
            }
        }
        // The unheld commits, parents first.
        let mut order = Vec::new();
        let mut stack = Vec::new();
        push_in(admission, &mut stack, (root, false))?;
        while let Some((i, expanded)) = stack.pop() {
            if expanded {
                let first = match walk.parent(i, 0)? {
                    Some(p) => Some(walk.node(p)?.id),
                    None => None,
                };
                push_in(admission, &mut order, (walk.node(i)?.id, first))?;
                continue;
            }
            let node = walk.node_mut(i)?;
            if node.flags & ORDERED != 0 {
                continue;
            }
            node.flags |= ORDERED;
            push_in(admission, &mut stack, (i, true))?;
            let mut n = 0;
            while let Some(p) = walk.parent(i, n)? {
                if !walk.held(p)? && walk.node(p)?.flags & ORDERED == 0 {
                    push_in(admission, &mut stack, (p, false))?;
                }
                n += 1;
            }
        }
        Ok(Some(order))
    }
}

// The committer's seconds since the epoch, or zero.
fn committer_time(committer: &[u8]) -> u64 {
    let Some(end) = committer.iter().rposition(|&b| b == b'>') else {
        return 0;
    };
    let rest = committer.get(end + 1..).unwrap_or_default().trim_ascii();
    let digits = rest.split(|&b| b == b' ').next().unwrap_or_default();
    let mut time = 0u64;
    for &b in digits {
        if !b.is_ascii_digit() {
            return 0;
        }
        time = time.saturating_mul(10).saturating_add(u64::from(b - b'0'));
    }
    time
}

/// The objects a fetch writes: new ones from the snapshot; a delta base
/// outside the pack is a commit's first parent's object, which the
/// client holds, usable only in a thin pack. Such an object is never
/// written too: a revert would write it as a delta of the object that
/// names it as its base, and Git follows that circle without end.
struct Missing<'r, 's, A, H> {
    reader: &'r mut Reader<'s, A, H>,
    thin: bool,
    // The objects given as bases from outside the pack.
    held: IdSet,
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id> Objects for Missing<'_, '_, A, H> {
    fn format(&self) -> Format {
        self.reader.format
    }

    // As far as is known without reading what the client holds.
    fn in_base(&mut self, id: Id) -> Result<bool, Error> {
        Ok(self.held.find(id).is_some())
    }

    fn base(&mut self, id: Id) -> Result<(Kind, Vec<u8>, Shape), Error> {
        self.held.add(self.reader.admission, id)?;
        // The client resolves a thin base from its own objects, whole.
        if self.thin {
            let (kind, body, _) = self.reader.shaped(id)?;
            return Ok((kind, body, Shape::default()));
        }
        // Without thin-pack no delta may name it, so only a tree, which
        // is compared entry by entry, need be read.
        let unusable = Shape {
            depth: DEPTH,
            chain: 0,
        };
        if self.reader.stored_kind(id)? == Some(Kind::Blob) {
            return Ok((Kind::Blob, Vec::new(), unusable));
        }
        let (kind, body, _) = self.reader.shaped(id)?;
        Ok((kind, body, unusable))
    }

    fn read(&mut self, id: Id, kind: Kind) -> Result<Vec<u8>, Error> {
        self.reader.lookup(id, kind)
    }

    fn entry(&mut self, id: Id, out: &mut Vec<u8>) -> Result<Option<(Option<Id>, usize)>, Error> {
        self.reader.entry_stream(id, out).map(Some)
    }

    fn inflate(&mut self, stream: &[u8], len: usize) -> Result<Vec<u8>, Error> {
        self.reader.inflate_stream(stream, len)
    }

    fn identify(&mut self, object: &[u8], body: usize) -> Result<Id, Error> {
        self.reader.identify_object(object, body)
    }
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id + Copy> Reader<'_, A, H> {
    /// Append to `out` a complete pack of what a client holding
    /// `common`, commits of this closure, lacks of this tip's closure,
    /// and return the number of commits it carries, or None, writing
    /// nothing, when more than MAX_MISSING are missing. `thin` lets
    /// deltas name objects the client holds. The whole selection is one
    /// read request, charged against this reader's budget; an error
    /// leaves `out` as it was. Every object written was read verified.
    pub fn export_missing(
        &mut self,
        common: &[Id],
        thin: bool,
        out: &mut Vec<u8>,
    ) -> Result<Option<usize>, Error> {
        let start = out.len();
        let result = self.write_missing(common, thin, out);
        if result.is_err() {
            out.truncate(start);
        }
        result
    }

    fn write_missing(
        &mut self,
        common: &[Id],
        thin: bool,
        out: &mut Vec<u8>,
    ) -> Result<Option<usize>, Error> {
        let Some(commits) = self.missing_commits(common)? else {
            return Ok(None);
        };
        let admission = self.admission;
        let format = self.format;
        let hash = self.hash;
        let mut export = Export::new(admission, Writer::new(admission, out, MAX_PACK)?);
        let mut objects = Missing {
            reader: self,
            thin,
            held: IdSet::default(),
        };
        for &(id, parent) in &commits {
            let body = objects.reader.lookup(id, Kind::Commit)?;
            let tree = crate::object::Commit::parse(format, &body)
                .ok_or(Error::Malformed(Kind::Commit))?
                .tree;
            let parent = match parent {
                Some(p) => Some(objects.reader.commit_tree(p)?),
                None => None,
            };
            export.commit(&mut objects, id, body)?;
            export.root(&mut objects, tree, parent)?;
        }
        export.finish(format, &hash)?;
        Ok(Some(commits.len()))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::pack::tests::{pack, whole};
    use td_alloc::Alloc;

    mod histories;

    // Distinct content, distinct ID; every pack trailer is [9; 20].
    fn digest(_: Format, data: &[u8]) -> Id {
        if data.starts_with(b"PACK") {
            return Id::Sha1([9; 20]);
        }
        let mut out = [0; 20];
        for (seed, chunk) in out.chunks_mut(8).enumerate() {
            let mut h = 0xcbf2_9ce4_8422_2325u64 ^ seed as u64;
            for b in data {
                h = (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3);
            }
            chunk.copy_from_slice(&h.to_be_bytes()[..chunk.len()]);
        }
        Id::Sha1(out)
    }

    fn id(kind: &str, body: &[u8]) -> Id {
        let mut data = format!("{kind} {}\0", body.len()).into_bytes();
        data.extend_from_slice(body);
        digest(Format::Sha1, &data)
    }

    // A text the next version edits in one line, so a delta pays.
    fn text(n: u32) -> Vec<u8> {
        let mut body = b"a file with several lines of text\n".repeat(5);
        body.extend(format!("version {n}\n").bytes());
        body
    }

    /// A history whose commits each change file `f`, written whole in
    /// one pack, oldest first.
    #[derive(Default)]
    struct History {
        data: Vec<u8>,
        count: u32,
        commits: Vec<Id>,
        blobs: Vec<Id>,
    }

    impl History {
        fn add(&mut self, kind: u8, body: &[u8]) {
            whole(&mut self.data, kind, body);
            self.count += 1;
        }

        // A commit of version `n` with these parents, dated `date`.
        fn commit(&mut self, n: u32, parents: &[Id], date: u64) -> Id {
            let blob = text(n);
            let blob_id = id("blob", &blob);
            let mut tree = b"100644 f\0".to_vec();
            tree.extend_from_slice(blob_id.as_bytes());
            let mut body = format!("tree {}\n", id("tree", &tree));
            for p in parents {
                body.push_str(&format!("parent {p}\n"));
            }
            body.push_str(&format!(
                "author T <a> {date} +0000\ncommitter T <a> {date} +0000\n\n{n}\n"
            ));
            // A version that was there before brings no new object.
            if !self.blobs.contains(&blob_id) {
                self.add(3, &blob);
                self.blobs.push(blob_id);
                self.add(2, &tree);
            }
            self.add(1, body.as_bytes());
            let commit = id("commit", body.as_bytes());
            self.commits.push(commit);
            commit
        }

        fn pack(&self) -> Vec<u8> {
            pack(self.count, &self.data)
        }
    }

    fn tip(id: &str) -> Tip<'_> {
        Tip {
            format: Format::Sha1,
            id,
            reference: "refs/heads/main",
            allowance: Allowance::Bounded,
        }
    }

    // c0 - c1 - c2 - c3 - c4 - c5, and s1 off c1 merged by c4.
    fn merged() -> (History, [Id; 7]) {
        let mut h = History::default();
        let c0 = h.commit(0, &[], 100);
        let c1 = h.commit(1, &[c0], 110);
        let s1 = h.commit(10, &[c1], 115);
        let c2 = h.commit(2, &[c1], 120);
        let c3 = h.commit(3, &[c2], 130);
        let c4 = h.commit(4, &[c3, s1], 140);
        let c5 = h.commit(5, &[c4], 150);
        (h, [c0, c1, c2, c3, c4, c5, s1])
    }

    fn missing(h: &History, tip_id: Id, common: &[Id]) -> Result<Vec<Id>, Error> {
        let a = Alloc::UNLIMITED;
        let bytes = h.pack();
        let name = tip_id.to_string();
        let mut reader = tip(&name).reader(&a, &bytes, None, digest)?;
        let commits = reader.missing_commits(common)?.ok_or(Error::Limit)?;
        Ok(commits.into_iter().map(|(id, _)| id).collect())
    }

    #[test]
    fn the_walk_stops_at_every_line_the_client_holds() {
        let (h, [c0, c1, c2, c3, c4, c5, s1]) = merged();
        assert_eq!(missing(&h, c5, &[c3]).unwrap(), [s1, c4, c5]);
        assert_eq!(missing(&h, c5, &[s1]).unwrap(), [c2, c3, c4, c5]);
        assert_eq!(missing(&h, c5, &[c3, s1]).unwrap(), [c4, c5]);
        // A held commit's ancestors are held whatever else is.
        assert_eq!(missing(&h, c5, &[c1, c3]).unwrap(), [s1, c4, c5]);
        assert_eq!(missing(&h, c5, &[c5]).unwrap(), []);
        assert_eq!(missing(&h, c5, &[c4, c0]).unwrap(), [c5]);
        let bytes = h.pack();
        let name = c5.to_string();
        let a = Alloc::UNLIMITED;
        let mut reader = tip(&name).reader(&a, &bytes, None, digest).unwrap();
        assert_eq!(reader.count_missing(&[c1, c3]), Ok(Some(3)));
        assert_eq!(missing(&h, c5, &[]).unwrap(), [c0, c1, s1, c2, c3, c4, c5]);
        // A held object that is not a commit is no common commit.
        let blob = id("blob", &text(3));
        assert_eq!(missing(&h, c5, &[blob, c4]).unwrap(), [c5]);
        // Every common commit comes from this closure.
        let stranger = Id::Sha1([5; 20]);
        assert_eq!(missing(&h, c5, &[stranger]), Err(Error::Missing));
    }

    #[test]
    fn clock_skew_can_only_send_more() {
        // c3 claims to predate the commits below it, so the walk paints
        // them unheld before it pops c3. A few more steps spread its
        // paint over a short skew; past them they would travel again.
        let mut h = History::default();
        let c0 = h.commit(0, &[], 100);
        let c1 = h.commit(1, &[c0], 110);
        let c2 = h.commit(2, &[c1], 120);
        let c3 = h.commit(3, &[c2], 50);
        let c4 = h.commit(4, &[c3], 140);
        let s = h.commit(9, &[c1], 200);
        let m = h.commit(5, &[c4, s], 210);
        assert_eq!(missing(&h, m, &[c3]).unwrap(), [s, c4, m]);
        let mut deep = History::default();
        let mut line = vec![deep.commit(0, &[], 100)];
        for n in 1..12 {
            line.push(deep.commit(n, &[line[n as usize - 1]], 100 + u64::from(n)));
        }
        let held = deep.commit(12, &[line[11]], 50);
        let top = deep.commit(13, &[held], 300);
        let side = deep.commit(14, &[line[0]], 290);
        let m = deep.commit(15, &[top, side], 310);
        let got = missing(&deep, m, &[held]).unwrap();
        assert!(got.ends_with(&[m]) && got.contains(&side) && got.contains(&top));
        assert!(got.contains(&line[0]) && !got.contains(&held));
    }

    // The objects of a pack, by kind tag, and the base of each REF delta.
    fn entries(out: &[u8]) -> Vec<(u8, Option<Id>)> {
        let a = Alloc::UNLIMITED;
        let mut input = &out[12..out.len() - 20];
        let mut found = Vec::new();
        while !input.is_empty() {
            let tag = (input[0] >> 4) & 7;
            let (base, _) = entry(
                &a,
                Format::Sha1,
                &mut input,
                12,
                &mut Budget::bounded().inflation,
            )
            .unwrap();
            let base = match base {
                Base::Reference(id) => Some(id),
                _ => None,
            };
            found.push((tag, base));
        }
        found
    }

    #[test]
    fn a_thin_pack_extends_exactly_the_held_closure() {
        let a = Alloc::UNLIMITED;
        let mut h = History::default();
        for n in 0..6 {
            let parents: Vec<Id> = h.commits.last().copied().into_iter().collect();
            h.commit(n, &parents, 100 + u64::from(n));
        }
        let held = h.commits[2];
        let top = *h.commits.last().unwrap();
        let mut older = History::default();
        for n in 0..3 {
            let parents: Vec<Id> = older.commits.last().copied().into_iter().collect();
            older.commit(n, &parents, 100 + u64::from(n));
        }
        assert_eq!(older.commits.last(), Some(&held));
        let full = h.pack();
        let name = top.to_string();
        for thin in [true, false] {
            let mut reader = tip(&name).reader(&a, &full, None, digest).unwrap();
            let mut out = vec![7];
            assert_eq!(reader.export_missing(&[held], thin, &mut out), Ok(Some(3)));
            assert_eq!(out[0], 7);
            let sent = &out[1..];
            let kinds = entries(sent);
            assert_eq!(kinds.len(), 9);
            // The first new blob is a delta against the held one only in
            // a thin pack; later ones against blobs the pack carries.
            let first = kinds.iter().find(|k| k.0 != 1 && k.0 != 2).unwrap();
            if thin {
                assert_eq!(first.1, Some(h.blobs[2]));
            } else {
                assert_eq!(*first, (3, None));
            }
            assert!(kinds
                .iter()
                .filter_map(|k| k.1)
                .all(|base| { (thin && base == h.blobs[2]) || h.blobs[3..].contains(&base) }));
            // The held closure and the pack make the tip's closure, with
            // nothing sent twice.
            let base = older.pack();
            let body = &base[..base.len() - 20];
            let pushed = tip(&name);
            let update = pushed.increment(sent, digest).unwrap();
            let index = update.rebuild_index(&a, held, body, digest).unwrap();
            assert_eq!(index.tip, top);
        }
        // Nothing missing writes an empty pack; a crossed cap leaves the
        // caller's bytes as they were.
        let mut reader = tip(&name).reader(&a, &full, None, digest).unwrap();
        let mut out = Vec::new();
        assert_eq!(reader.export_missing(&[top], true, &mut out), Ok(Some(0)));
        assert_eq!(out.get(8..12), Some(&[0; 4][..]));
        let mut out = vec![1, 2, 3];
        let stranger = Id::Sha1([5; 20]);
        assert_eq!(
            reader.export_missing(&[held, stranger], true, &mut out),
            Err(Error::Missing)
        );
        assert_eq!(out, [1, 2, 3]);
    }

    #[test]
    fn a_revert_to_what_the_client_holds_writes_no_circle() {
        let a = Alloc::UNLIMITED;
        // Versions 1 and 2 are held. The rest changes the file, puts the
        // held version back, changes it otherwise and puts it back again.
        let mut h = History::default();
        let mut older = History::default();
        for (n, version) in [1, 2, 3, 2, 4, 2].into_iter().enumerate() {
            let parents: Vec<Id> = h.commits.last().copied().into_iter().collect();
            h.commit(version, &parents, 100 + n as u64);
            if n < 2 {
                older.commit(version, &parents, 100 + n as u64);
            }
        }
        let held = h.commits[1];
        let name = h.commits.last().unwrap().to_string();
        let full = h.pack();
        for thin in [true, false] {
            let mut reader = tip(&name).reader(&a, &full, None, digest).unwrap();
            let mut out = Vec::new();
            assert_eq!(reader.export_missing(&[held], thin, &mut out), Ok(Some(4)));
            // Four commits, and a tree and a blob for each new version.
            assert_eq!(entries(&out).len(), 8, "thin: {thin}");
            let base = older.pack();
            let pushed = tip(&name);
            let update = pushed.increment(&out, digest).unwrap();
            let index = update
                .rebuild_index(&a, held, &base[..base.len() - 20], digest)
                .unwrap();
            assert_eq!(index.tip.to_string(), name);
        }
    }

    #[test]
    fn a_client_too_far_behind_gets_nothing_selected() {
        let a = Alloc::UNLIMITED;
        let mut h = History::default();
        for n in 0..MAX_MISSING as u32 + 2 {
            let parents: Vec<Id> = h.commits.last().copied().into_iter().collect();
            h.commit(n, &parents, 100 + u64::from(n));
        }
        let full = h.pack();
        let top = *h.commits.last().unwrap();
        let name = top.to_string();
        let mut reader = tip(&name).reader(&a, &full, None, digest).unwrap();
        let mut out = vec![7];
        assert_eq!(
            reader.export_missing(&[h.commits[0]], true, &mut out),
            Ok(None)
        );
        assert_eq!(out, [7]);
        let mut reader = tip(&name).reader(&a, &full, None, digest).unwrap();
        assert_eq!(
            reader.export_missing(&[h.commits[1]], true, &mut out),
            Ok(Some(MAX_MISSING))
        );
    }

    #[test]
    fn committer_time_reads_the_seconds_after_the_address() {
        assert_eq!(committer_time(b"A B <a@b> 1700000000 +0100"), 1_700_000_000);
        assert_eq!(committer_time(b"A <a> 12x +0000"), 0);
        assert_eq!(committer_time(b"no address"), 0);
        assert_eq!(committer_time(b"A <a>"), 0);
        assert_eq!(
            committer_time(b"A <a> 99999999999999999999999 +0000"),
            u64::MAX
        );
    }
}
