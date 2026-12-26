//! Retain typed links while each delta result is live, then walk by ID.
use super::*;
use crate::object::{tree, Commit, Link, Tag};
use core::ops::Range;

/// The most links one operation on a sender's objects records or walks.
pub(super) const MAX_LINKS: usize = 1 << 23;

struct Node {
    id: Id,
    kind: Kind,
    children: Range<usize>,
    state: State,
}

enum State {
    Fresh,
    Visiting,
    Done,
}

// Bound repeated lookups into large, ID-sorted closures. A shared
// prefix still costs at most a binary search of the full table.
struct Fanout(Vec<u32>);
impl Fanout {
    fn prefix(id: &Id) -> Result<usize, Error> {
        Ok(usize::from(u16::from_be_bytes(
            *id.as_bytes().first_chunk().ok_or(Error::Missing)?,
        )))
    }
    fn new(admission: &impl Reservations, nodes: &[Node]) -> Result<Self, Error> {
        if nodes.len() < 4096 {
            return Ok(Self(Vec::new()));
        }
        let mut ends = td_alloc::filled_vec(admission, (1 << 16) + 1, 0u32)?;
        for node in nodes {
            *ends
                .get_mut(Self::prefix(&node.id)? + 1)
                .ok_or(Error::Missing)? += 1;
        }
        let mut total = 0;
        for end in &mut ends {
            total += *end;
            *end = total;
        }
        Ok(Self(ends))
    }
    fn range(&self, id: &Id, len: usize) -> Result<Range<usize>, Error> {
        if self.0.is_empty() {
            return Ok(0..len);
        }
        let start = Self::prefix(id)?;
        let [lo, hi] = self.0.get(start..start + 2).ok_or(Error::Missing)? else {
            return Err(Error::Missing);
        };
        Ok(*lo as usize..*hi as usize)
    }
}

pub(super) struct Graph {
    prior_links: usize,
    // How many more this operation may record.
    most: usize,
    nodes: Vec<Node>,
    links: Vec<Link>,
    prefixes: Vec<usize>,
}

impl Graph {
    // An index stores the count of the whole graph in 32 bits.
    pub(super) fn new(prior_links: usize, most: usize) -> Self {
        Self {
            prior_links,
            most: most.min((u32::MAX as usize).saturating_sub(prior_links)),
            nodes: Vec::new(),
            links: Vec::new(),
            prefixes: Vec::new(),
        }
    }

    pub(super) fn record(
        &mut self,
        admission: &impl Reservations,
        format: Format,
        id: Id,
        kind: Kind,
        body: &[u8],
    ) -> Result<(), Error> {
        let start = self.links.len();
        let mut add = |link| {
            if self.links.len() >= self.most {
                return Err(Error::Exceeds(Bound::Links));
            }
            push_in(admission, &mut self.links, link).map_err(Error::from)
        };
        match kind {
            Kind::Commit => {
                let commit = Commit::parse(format, body).ok_or(Error::Malformed(kind))?;
                add(Link {
                    kind: Kind::Tree,
                    id: commit.tree,
                })?;
                for id in commit.parents() {
                    add(Link {
                        kind: Kind::Commit,
                        id,
                    })?;
                }
            }
            Kind::Tree => tree(admission, &mut self.prefixes, format, body, |entry| {
                if let Some(link) = entry.link() {
                    add(link)?;
                }
                Ok(())
            })?,
            Kind::Tag => add(Tag::parse(format, body)
                .ok_or(Error::Malformed(kind))?
                .target)?,
            Kind::Blob => {}
        }
        push_in(
            admission,
            &mut self.nodes,
            Node {
                id,
                kind,
                children: start..self.links.len(),
                state: State::Fresh,
            },
        )?;
        Ok(())
    }

    fn find(&self, link: Link, fanout: &Fanout) -> Result<usize, Error> {
        let range = fanout.range(&link.id, self.nodes.len())?;
        let i = range.start
            + self
                .nodes
                .get(range)
                .ok_or(Error::Missing)?
                .binary_search_by_key(&link.id, |n| n.id)
                .map_err(|_| Error::Missing)?;
        if self.nodes.get(i).ok_or(Error::Missing)?.kind != link.kind {
            return Err(Error::WrongKind);
        }
        Ok(i)
    }

    pub(super) fn link_count(&self) -> usize {
        self.prior_links + self.links.len()
    }

    pub(super) fn check(
        mut self,
        admission: &impl Reservations,
        tip: Id,
        prior: Option<&SnapshotIndex>,
    ) -> Result<(), Error> {
        let mut reached = prior.is_none();
        self.nodes.sort_unstable_by_key(|n| n.id);
        let fanout = Fanout::new(admission, &self.nodes)?;
        let root = self
            .find(
                Link {
                    kind: Kind::Commit,
                    id: tip,
                },
                &fanout,
            )
            .map_err(|_| Error::Tip)?;
        let mut stack = Vec::new();
        push_in(admission, &mut stack, root)?;
        while let Some(&i) = stack.last() {
            let node = self.nodes.get_mut(i).ok_or(Error::Missing)?;
            node.state = State::Visiting;
            let Some(edge) = node.children.next() else {
                node.state = State::Done;
                stack.pop();
                continue;
            };
            let link = *self.links.get(edge).ok_or(Error::Missing)?;
            if let Some(index) = prior {
                if let Some(record) = index.find(link.id) {
                    if link.kind != record.kind {
                        return Err(Error::WrongKind);
                    }
                    // Only commit parents can reach a commit. Reaching the
                    // old tip covers its entire previously verified closure.
                    reached |= link.id == index.tip;
                    continue;
                }
            }
            let target = self.find(link, &fanout)?;
            match self.nodes.get(target).ok_or(Error::Missing)?.state {
                State::Done => {}
                State::Visiting => return Err(Error::Cycle),
                State::Fresh => push_in(admission, &mut stack, target)?,
            }
        }
        if !reached
            || self
                .nodes
                .iter()
                .any(|node| !matches!(node.state, State::Done))
        {
            return Err(Error::Unreachable);
        }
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

    #[test]
    fn narrow_large_closures_by_id_prefix_but_compare_full_ids() {
        let make = |prefix: u16, suffix: u8| {
            let mut bytes = [suffix; 20];
            *bytes.first_chunk_mut().unwrap() = prefix.to_be_bytes();
            Id::Sha1(bytes)
        };
        let a = Alloc::UNLIMITED;
        let root = make(65535, 1);
        let tree = make(65535, 2);
        let commit = format!("tree {tree}\nauthor T <a> 1 +0000\ncommitter T <a> 2 +0000\n\n");
        let build = |extra: Id| {
            let mut graph = Graph::new(0, MAX_LINKS);
            let mut body = Vec::new();
            for n in 0..4094 {
                let id = make((4093 - n) * 2, 1);
                graph.record(&a, Format::Sha1, id, Kind::Blob, &[]).unwrap();
                body.extend_from_slice(format!("100644 {n:04}\0").as_bytes());
                body.extend_from_slice(id.as_bytes());
            }
            body.extend_from_slice(b"100644 extra\0");
            body.extend_from_slice(extra.as_bytes());
            graph
                .record(&a, Format::Sha1, tree, Kind::Tree, &body)
                .unwrap();
            graph
                .record(&a, Format::Sha1, root, Kind::Commit, commit.as_bytes())
                .unwrap();
            graph
        };
        let valid = make(0, 1);
        assert_eq!(build(valid).check(&a, root, None), Ok(()));
        assert_eq!(
            build(valid).check(&Alloc::new(0), root, None),
            Err(Error::Allocation)
        );
        for missing in [make(1, 1), make(65535, 3)] {
            assert_eq!(build(missing).check(&a, root, None), Err(Error::Missing));
        }
        assert_eq!(build(tree).check(&a, root, None), Err(Error::WrongKind));
    }

    fn check(a: &Alloc, root: &[u8], extra: &[(Kind, u8, &[u8])]) -> Result<(), Error> {
        let mut graph = Graph::new(0, MAX_LINKS);
        let commit = format!(
            "tree {}\nauthor T <a> 1 +0000\ncommitter T <a> 2 +0000\n\n",
            "02".repeat(20)
        );
        graph.record(a, Format::Sha1, id(1), Kind::Commit, commit.as_bytes())?;
        graph.record(a, Format::Sha1, id(2), Kind::Tree, root)?;
        for &(kind, n, body) in extra {
            graph.record(a, Format::Sha1, id(n), kind, body)?;
        }
        graph.check(a, id(1), None)
    }

    #[test]
    fn merge_shares_an_ancestor_but_cannot_be_its_own_ancestor() {
        let a = Alloc::UNLIMITED;
        for cycle in [false, true] {
            let mut graph = Graph::new(0, MAX_LINKS);
            graph
                .record(&a, Format::Sha1, id(2), Kind::Tree, b"")
                .unwrap();
            for (n, parents) in [
                (1, &[3, 4][..]),
                (3, &[5]),
                (4, &[5]),
                (5, if cycle { &[1][..] } else { &[] }),
            ] {
                let mut commit = format!("tree {}\n", "02".repeat(20));
                for p in parents {
                    commit.push_str(&format!("parent {}\n", format!("{p:02x}").repeat(20)));
                }
                commit.push_str("author T <a> 1 +0000\ncommitter T <a> 2 +0000\n\n");
                graph
                    .record(&a, Format::Sha1, id(n), Kind::Commit, commit.as_bytes())
                    .unwrap();
            }
            assert_eq!(
                graph.check(&a, id(1), None),
                if cycle { Err(Error::Cycle) } else { Ok(()) }
            );
        }
    }

    #[test]
    fn typed_walk_rejects_cycles_and_distinguishes_shared_objects() {
        let a = Alloc::UNLIMITED;
        let edge = |field: &[u8], n: u8| [field, id(n).as_bytes()].concat();
        let file = edge(b"100644 a\0", 3);
        let child = edge(b"40000 a\0", 3);
        let gitlink = edge(b"160000 b\0", 4);
        assert_eq!(check(&a, &file, &[]), Err(Error::Missing));
        assert_eq!(
            check(&a, &file, &[(Kind::Tree, 3, b"")]),
            Err(Error::WrongKind)
        );
        assert_eq!(
            check(&a, &child, &[(Kind::Tree, 3, &edge(b"40000 x\0", 2))]),
            Err(Error::Cycle)
        );
        assert_eq!(check(&a, &gitlink, &[]), Ok(()));
        assert_eq!(
            check(&a, &gitlink, &[(Kind::Blob, 4, b"extra")]),
            Err(Error::Unreachable)
        );
        let root = [file, edge(b"100755 b\0", 3)].concat();
        let mut passed = false;
        for n in 0..32 {
            match check(&Alloc::new(n), &root, &[(Kind::Blob, 3, b"data")]) {
                Err(Error::Allocation) => continue,
                result => {
                    assert!(n > 0);
                    result.unwrap();
                    passed = true;
                    break;
                }
            }
        }
        assert!(passed);
        check(&a, &root, &[(Kind::Blob, 3, b"data")]).unwrap();
    }
}
