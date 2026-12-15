//! Conservative three-way tree replay over two verified closures.
use super::*;
use crate::object::{Mode, TreeEntry};

const MAX_TREE_WORK: usize = 128 << 20;
const MAX_GENERATED: usize = 8192;
const MAX_ITEMS: usize = 1 << 20;

#[derive(Debug)]
pub enum ReplayError {
    Invalid(Error),
    NoSelection,
    CandidateMismatch,
    ExtraHeaders(Id),
    Conflict { commit: Id, path: Vec<u8> },
}

impl From<Error> for ReplayError {
    fn from(e: Error) -> Self {
        Self::Invalid(e)
    }
}
impl From<td_alloc::Error> for ReplayError {
    fn from(_: td_alloc::Error) -> Self {
        Self::Invalid(Error::Allocation)
    }
}

pub(super) struct Replay {
    pub base: Id,
    pub bodies: Vec<Vec<u8>>,
    pub steps: Vec<(Id, Id)>,
    pub trees: Vec<(Id, Vec<u8>)>,
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id + Copy> Reader<'_, A, H> {
    /// Replay the nonempty prefix ending at through. The rest of the
    /// submission must also be linear. Never expose a partial preview.
    pub fn landing_trees(
        &mut self,
        target: &mut Reader<'_, A, H>,
        through: Id,
        output: &mut Vec<(Id, Id)>,
    ) -> Result<(), ReplayError> {
        let replay = self.replay(target, through, false)?;
        Ok(extend_from_slice_in(self.admission, output, &replay.steps)?)
    }

    pub(super) fn pair_tree(
        &mut self,
        target: &mut Reader<'_, A, H>,
        id: Id,
    ) -> Result<Vec<u8>, Error> {
        if self.contains(id)? {
            self.lookup(id, Kind::Tree)
        } else {
            target.lookup(id, Kind::Tree)
        }
    }

    pub(super) fn replay(
        &mut self,
        target: &mut Reader<'_, A, H>,
        through: Id,
        retain_bodies: bool,
    ) -> Result<Replay, ReplayError> {
        let admission = self.admission;
        let mut steps = Vec::new();
        let mut selected = false;
        let mut bodies = Vec::new();
        let (base, mut old) = self.review_walk(target, self.replay_floor, |id, tree, body| {
            selected |= id == through;
            if selected {
                push_in(admission, &mut steps, (id, tree))?;
                if retain_bodies {
                    push_in(admission, &mut bodies, body)?;
                }
            }
            Ok(())
        })?;
        if !selected {
            return Err(ReplayError::NoSelection);
        }
        steps.reverse();
        bodies.reverse();
        let mut onto = target.root;
        let mut merge = Merge::new(self.admission, self.format, self.hash);
        for (id, tree) in &mut steps {
            let new = *tree;
            if old == onto || onto == new {
                onto = new;
            } else if old != new {
                onto = merge
                    .directory([Some(old), Some(new), Some(onto)], *id, 0, &mut |id| {
                        self.pair_tree(target, id)
                    })?
                    .ok_or(Error::Index)?;
            }
            old = new;
            *tree = onto;
        }
        Ok(Replay {
            base,
            bodies,
            steps,
            trees: merge.generated,
        })
    }
}

struct Merge<'a, A, H> {
    admission: &'a A,
    format: Format,
    hash: H,
    generated: Vec<(Id, Vec<u8>)>,
    path: Vec<u8>,
    scratch: Vec<u8>,
    bytes: usize,
    items: usize,
}

impl<'a, A: Reservations, H: Fn(Format, &[u8]) -> Id> Merge<'a, A, H> {
    fn new(admission: &'a A, format: Format, hash: H) -> Self {
        Self {
            admission,
            format,
            hash,
            generated: Vec::new(),
            path: Vec::new(),
            scratch: Vec::new(),
            bytes: MAX_TREE_WORK,
            items: MAX_ITEMS,
        }
    }

    fn charge(&mut self, n: usize) -> Result<(), Error> {
        self.bytes = self.bytes.checked_sub(n).ok_or(Error::Limit)?;
        Ok(())
    }

    fn load(
        &mut self,
        id: Option<Id>,
        read: &mut impl FnMut(Id) -> Result<Vec<u8>, Error>,
    ) -> Result<Vec<u8>, Error> {
        let Some(id) = id else {
            return Ok(Vec::new());
        };
        if let Ok(i) = self.generated.binary_search_by_key(&id, |v| v.0) {
            let (_, body) = self.generated.get(i).ok_or(Error::Index)?;
            self.bytes = self.bytes.checked_sub(body.len()).ok_or(Error::Limit)?;
            return Ok(td_alloc::copy_vec(self.admission, body)?);
        }
        let body = read(id)?;
        self.charge(body.len())?;
        Ok(body)
    }

    fn directory(
        &mut self,
        [base, topic, target]: [Option<Id>; 3],
        commit: Id,
        depth: usize,
        read: &mut impl FnMut(Id) -> Result<Vec<u8>, Error>,
    ) -> Result<Option<Id>, ReplayError> {
        if depth >= MAX_COMPONENTS || self.path.len() >= MAX_PATH {
            return Err(Error::Limit.into());
        }
        let bodies = [
            self.load(base, read)?,
            self.load(topic, read)?,
            self.load(target, read)?,
        ];
        // Directory sort keys end in '/'. Group by literal name first
        // so that a file and directory cannot slip past one another.
        let mut entries = Vec::new();
        for (side, body) in bodies.iter().enumerate() {
            let mut input = body.as_slice();
            while !input.is_empty() {
                self.items = self.items.checked_sub(1).ok_or(Error::Limit)?;
                let entry =
                    TreeEntry::read(self.format, &mut input).ok_or(Error::Malformed(Kind::Tree))?;
                push_in(self.admission, &mut entries, (side, entry))?;
            }
        }
        entries.sort_unstable_by(|a, b| a.1.name.cmp(b.1.name));
        let mut merged = Vec::new();
        for group in entries.chunk_by(|a, b| a.1.name == b.1.name) {
            let mut sides = [None; 3];
            for &(side, entry) in group {
                let slot = sides.get_mut(side).ok_or(Error::Index)?;
                if slot.is_some() {
                    return Err(Error::Duplicate.into());
                }
                *slot = Some(entry);
            }
            if let Some(entry) = self.resolve(sides, commit, depth, read)? {
                push_in(self.admission, &mut merged, entry)?;
            }
        }
        if depth > 0 && merged.is_empty() {
            return Ok(None);
        }
        merged.sort_unstable_by(|a, b| a.key().cmp(b.key()));
        let mut body = Vec::new();
        for e in merged {
            let mode = match e.mode {
                Mode::Directory => b"40000 ".as_slice(),
                Mode::File => b"100644 ",
                Mode::Executable => b"100755 ",
                Mode::Gitlink => b"160000 ",
                Mode::Symlink => b"120000 ",
            };
            let n = mode.len() + e.name.len() + 1 + e.id.as_bytes().len();
            if body.len() + n > MAX_OBJECT {
                return Err(Error::Limit.into());
            }
            self.charge(n)?;
            extend_from_slice_in(self.admission, &mut body, mode)?;
            extend_from_slice_in(self.admission, &mut body, e.name)?;
            push_in(self.admission, &mut body, 0)?;
            extend_from_slice_in(self.admission, &mut body, e.id.as_bytes())?;
        }
        let id = identify(
            self.admission,
            &mut self.scratch,
            self.format,
            &self.hash,
            Kind::Tree,
            &body,
        )?;
        match self.generated.binary_search_by_key(&id, |v| v.0) {
            Ok(i) => {
                if self.generated.get(i).ok_or(Error::Index)?.1 != body {
                    return Err(Error::Checksum.into());
                }
            }
            Err(i) => {
                if self.generated.len() >= MAX_GENERATED {
                    return Err(Error::Limit.into());
                }
                push_in(self.admission, &mut self.generated, (id, body))?;
                self.generated
                    .get_mut(i..)
                    .ok_or(Error::Index)?
                    .rotate_right(1);
            }
        }
        Ok(Some(id))
    }

    fn resolve<'b>(
        &mut self,
        [old, new, onto]: [Option<TreeEntry<'b>>; 3],
        commit: Id,
        depth: usize,
        read: &mut impl FnMut(Id) -> Result<Vec<u8>, Error>,
    ) -> Result<Option<TreeEntry<'b>>, ReplayError> {
        if new == old {
            return Ok(onto);
        }
        if old == onto || new == onto {
            return Ok(new);
        }
        let name = new.or(old).ok_or(Error::Index)?.name;
        let prefix = self.path.len();
        if prefix + name.len() > MAX_PATH {
            return Err(Error::Limit.into());
        }
        let conflict = new.is_none()
            || onto.is_none()
            || [old, new, onto]
                .iter()
                .flatten()
                .any(|e| e.mode != Mode::Directory);
        if !conflict && (depth + 1 >= MAX_COMPONENTS || prefix + name.len() + 1 >= MAX_PATH) {
            return Err(Error::Limit.into());
        }
        extend_from_slice_in(self.admission, &mut self.path, name)?;
        if conflict {
            return Err(ReplayError::Conflict {
                commit,
                path: core::mem::take(&mut self.path),
            });
        }
        push_in(self.admission, &mut self.path, b'/')?;
        let ids = [old, new, onto].map(|item| item.map(|e| e.id));
        let id = self.directory(ids, commit, depth + 1, read)?;
        self.path.truncate(prefix);
        Ok(id.map(|id| TreeEntry {
            name,
            mode: Mode::Directory,
            id,
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    fn id(byte: u8) -> Id {
        Id::Sha1([byte; 20])
    }

    fn entry(mode: Mode, n: u8) -> Option<TreeEntry<'static>> {
        Some(TreeEntry {
            name: b"a",
            mode,
            id: id(n),
        })
    }

    #[test]
    fn exhaust_leaf_combinations() {
        let a = Alloc::UNLIMITED;
        let variants = [
            None,
            entry(Mode::File, 1),
            entry(Mode::File, 2),
            entry(Mode::Executable, 1),
            entry(Mode::Symlink, 1),
            entry(Mode::Gitlink, 3),
            entry(Mode::Directory, 4),
        ];
        for old in variants {
            for new in variants {
                for onto in variants {
                    let mut m = Merge::new(&a, Format::Sha1, |_, _| id(8));
                    let r = m.resolve([old, new, onto], id(7), 0, &mut |_| Err(Error::Read));
                    if old == new {
                        assert_eq!(r.unwrap(), onto);
                    } else if old == onto || new == onto {
                        assert_eq!(r.unwrap(), new);
                    } else {
                        assert!(
                            matches!(r, Err(ReplayError::Conflict { commit, path }) if commit == id(7) && path == b"a")
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn reject_ambiguous_or_excessive_directory_work() {
        let a = Alloc::UNLIMITED;
        let mut m = Merge::new(&a, Format::Sha1, |_, _| id(8));
        let dirs = [None, entry(Mode::Directory, 2), entry(Mode::Directory, 3)];
        let mut fail = |_| Err(Error::Read);
        let replaced = [
            entry(Mode::File, 1),
            entry(Mode::Directory, 2),
            entry(Mode::Directory, 3),
        ];
        assert!(matches!(
            m.resolve(replaced, id(7), 0, &mut fail),
            Err(ReplayError::Conflict { .. })
        ));
        assert!(matches!(
            m.resolve(dirs, id(7), MAX_COMPONENTS - 1, &mut fail),
            Err(ReplayError::Invalid(Error::Limit))
        ));
        m.path.resize(MAX_PATH - 2, b'a');
        assert!(matches!(
            m.resolve(dirs, id(7), 0, &mut fail),
            Err(ReplayError::Invalid(Error::Limit))
        ));
        assert_eq!(m.path.len(), MAX_PATH - 2);
        m.path.clear();
        let ids = [None, Some(id(2)), None];
        let file = [b"100644 file\0".as_slice(), &[1; 20]].concat();
        assert!(matches!(
            m.directory(ids, id(7), 0, &mut |_| Ok(file.repeat(2))),
            Err(ReplayError::Invalid(Error::Duplicate))
        ));
        m.directory(ids, id(7), 0, &mut |_| Ok(file.clone()))
            .unwrap();
        assert!(matches!(
            m.directory(ids, id(7), 0, &mut |_| Ok(Vec::new())),
            Err(ReplayError::Invalid(Error::Checksum))
        ));
        m.generated.clear();
        m.generated
            .resize_with(MAX_GENERATED, || (id(7), Vec::new()));
        assert!(matches!(
            m.directory(ids, id(7), 0, &mut |_| Ok(Vec::new())),
            Err(ReplayError::Invalid(Error::Limit))
        ));
    }

    #[test]
    fn tree_limits_and_failed_reads() {
        let a = Alloc::UNLIMITED;
        let make = |a| Merge::new(a, Format::Sha1, |_, _| id(8));
        let ids = [None, Some(id(2)), Some(id(3))];
        let mut read = |_| Ok([b"100644 file\0".as_slice(), &[1; 20]].concat());
        let mut m = make(&a);
        m.bytes = 95;
        assert!(matches!(
            m.directory(ids, id(7), 0, &mut read),
            Err(ReplayError::Invalid(Error::Limit))
        ));
        let mut m = make(&a);
        m.bytes = 96;
        assert_eq!(m.directory(ids, id(7), 0, &mut read).unwrap(), Some(id(8)));
        let mut m = make(&a);
        m.items = 1;
        assert!(matches!(
            m.directory(ids, id(7), 0, &mut read),
            Err(ReplayError::Invalid(Error::Limit))
        ));
        let refused = Alloc::new(0);
        let mut m = make(&refused);
        assert!(matches!(
            m.directory(ids, id(7), 0, &mut read),
            Err(ReplayError::Invalid(Error::Allocation))
        ));
        let mut m = make(&a);
        assert!(matches!(
            m.directory(ids, id(7), 0, &mut |_| Err(Error::Read)),
            Err(ReplayError::Invalid(Error::Read))
        ));
        assert!(matches!(
            m.directory(ids, id(7), MAX_COMPONENTS, &mut |_| Err(Error::Read)),
            Err(ReplayError::Invalid(Error::Limit))
        ));
    }
}
