//! Retain typed links while each delta result is live, then walk by ID.
use super::*;
use crate::object::{tree, Commit, Link, Tag};
use core::ops::Range;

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

#[derive(Default)]
pub(super) struct Graph {
    prior_links: usize,
    nodes: Vec<Node>,
    links: Vec<Link>,
    prefixes: Vec<usize>,
}

impl Graph {
    pub(super) fn with_prior_links(prior_links: usize) -> Self {
        Self {
            prior_links,
            ..Self::default()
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
            if self.prior_links + self.links.len() >= MAX_LINKS {
                return Err(Error::Limit);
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

    fn find(&self, link: Link) -> Result<usize, Error> {
        let i = self
            .nodes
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
        let root = self
            .find(Link {
                kind: Kind::Commit,
                id: tip,
            })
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
            let target = self.find(link)?;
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

    fn check(a: &Alloc, root: &[u8], extra: &[(Kind, u8, &[u8])]) -> Result<(), Error> {
        let mut graph = Graph::default();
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
            let mut graph = Graph::default();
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
