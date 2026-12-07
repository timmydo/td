//! A transaction's write set (DESIGN.md §12): the puts and deletes its
//! program made, in key order, and the trees it created or dropped,
//! consulted before the group's trees by every read of the transaction
//! and applied whole once the program passed. Everything is allocated
//! at open, sized from the transaction bounds.
//!
//! Rows live in an arena, entries in a table, and their order in an
//! array of entry indexes kept sorted by (tree, key): a new key is put in
//! place by a binary search and one move of the indexes after it, at most
//! 128 KiB for the largest transaction, nothing when keys come in order.
//! A tree created or dropped gets a new epoch, which makes its earlier
//! rows stale: they read as absent and are not applied.

use crate::btree::{Direction, Start};
use crate::error::Error;
use std::cmp::Ordering;

const NO_ID: u64 = u64::MAX;

/// A fixed map from tree id to a small value, for the trees one group
/// or transaction touches, so that each op finds its tree in constant
/// expected time: Fibonacci hashing and linear probing in at least
/// twice as many slots as entries, cleared through the slots it filled.
pub(crate) struct IdTable {
    keys: Vec<u64>,
    vals: Vec<u32>,
    filled: Vec<usize>,
    cap: usize,
    mask: usize,
}

impl IdTable {
    pub(crate) fn new(
        admission: &(impl td_alloc::Reservations + ?Sized),
        entries: usize,
    ) -> Result<Self, Error> {
        let slots = entries
            .checked_mul(2)
            .and_then(usize::checked_next_power_of_two)
            .ok_or(Error::Invalid("id table"))?;
        Ok(Self {
            keys: td_alloc::filled_vec(admission, slots, NO_ID)?,
            vals: td_alloc::filled_vec(admission, slots, 0)?,
            filled: td_alloc::with_capacity_in(admission, entries)?,
            cap: entries,
            mask: slots - 1,
        })
    }

    /// The slot holding `id`, or the empty slot where it would go.
    fn slot(&self, id: u32) -> usize {
        let mut i = (u64::from(id).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32) as usize & self.mask;
        // At most half the slots are filled, so an empty one is near.
        for _ in 0..=self.mask {
            match self.keys.get(i) {
                Some(&k) if k != NO_ID && k != u64::from(id) => i = (i + 1) & self.mask,
                _ => break,
            }
        }
        i
    }

    pub(crate) fn get(&self, id: u32) -> Option<u32> {
        let i = self.slot(id);
        if self.keys.get(i) == Some(&u64::from(id)) {
            self.vals.get(i).copied()
        } else {
            None
        }
    }

    /// Set `id` to `val`; `Busy` when the table holds its capacity.
    pub(crate) fn set(&mut self, id: u32, val: u32) -> Result<(), Error> {
        let i = self.slot(id);
        let key = self.keys.get_mut(i).ok_or(Error::Invalid("id table"))?;
        if *key != u64::from(id) {
            if self.filled.len() >= self.cap {
                return Err(Error::Busy("too many trees"));
            }
            td_alloc::push_in(&td_alloc::Alloc::new(0), &mut self.filled, i)?;
            *key = u64::from(id);
        }
        if let Some(v) = self.vals.get_mut(i) {
            *v = val;
        }
        Ok(())
    }

    pub(crate) fn clear(&mut self) {
        for &i in &self.filled {
            if let Some(k) = self.keys.get_mut(i) {
                *k = NO_ID;
            }
        }
        self.filled.clear();
    }
}

/// A tree the transaction created or dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TreeState {
    pub(crate) tree: u32,
    /// It exists after the transaction's tree operations so far.
    pub(crate) exists: bool,
    pub(crate) kind: u8,
    /// Its rows written before the last creation or drop are stale.
    pub(crate) epoch: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct Entry {
    tree: u32,
    epoch: u32,
    key_at: u32,
    key_len: u32,
    val_at: u32,
    val_len: u32,
    delete: bool,
}

/// A live row of the write set: a put's value, or a delete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Row<'a> {
    pub(crate) tree: u32,
    pub(crate) key: &'a [u8],
    pub(crate) value: Option<&'a [u8]>,
}

#[derive(Default)]
pub(crate) struct Overlay {
    entries: Vec<Entry>,
    /// Entry indexes in (tree, key) order.
    order: Vec<u32>,
    arena: Vec<u8>,
    trees: Vec<TreeState>,
    /// Tree id to its index in `trees`.
    tree_ix: Option<IdTable>,
}

impl Overlay {
    /// Room for `entries` distinct keys, `bytes` of keys and values and
    /// `trees` created or dropped trees.
    pub(crate) fn new(
        admission: &(impl td_alloc::Reservations + ?Sized),
        entries: usize,
        bytes: usize,
        trees: usize,
    ) -> Result<Self, Error> {
        Ok(Self {
            entries: td_alloc::with_capacity_in(admission, entries)?,
            order: td_alloc::with_capacity_in(admission, entries)?,
            arena: td_alloc::with_capacity_in(admission, bytes)?,
            trees: td_alloc::with_capacity_in(admission, trees)?,
            tree_ix: Some(IdTable::new(admission, trees)?),
        })
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.arena.clear();
        self.trees.clear();
        if let Some(t) = self.tree_ix.as_mut() {
            t.clear();
        }
    }

    /// The trees created or dropped, in the order first changed.
    pub(crate) fn trees(&self) -> &[TreeState] {
        &self.trees
    }

    pub(crate) fn tree(&self, tree: u32) -> Option<TreeState> {
        let i = self.tree_ix.as_ref()?.get(tree)?;
        self.trees.get(i as usize).copied()
    }

    /// Record a creation (`kind`) or a drop (`None`) of `tree`.
    pub(crate) fn change_tree(&mut self, tree: u32, kind: Option<u8>) -> Result<(), Error> {
        let next = |epoch: u32| TreeState {
            tree,
            exists: kind.is_some(),
            kind: kind.unwrap_or(0),
            epoch: epoch.saturating_add(1),
        };
        match self.tree(tree) {
            Some(old) => {
                let i = self
                    .tree_ix
                    .as_ref()
                    .and_then(|t| t.get(tree))
                    .ok_or(Error::Invalid("overlay tree"))?;
                let s = self
                    .trees
                    .get_mut(i as usize)
                    .ok_or(Error::Invalid("overlay tree"))?;
                *s = next(old.epoch);
            }
            None => {
                if self.trees.len() >= self.trees.capacity() {
                    return Err(Error::Budget);
                }
                let i = u32::try_from(self.trees.len()).map_err(|_| Error::Budget)?;
                self.tree_ix
                    .as_mut()
                    .ok_or(Error::Invalid("overlay tree"))?
                    .set(tree, i)?;
                td_alloc::push_in(&td_alloc::Alloc::new(0), &mut self.trees, next(0))?;
            }
        }
        Ok(())
    }

    fn epoch(&self, tree: u32) -> u32 {
        self.tree(tree).map_or(0, |t| t.epoch)
    }

    fn key(&self, e: &Entry) -> &[u8] {
        let at = e.key_at as usize;
        self.arena
            .get(at..at + e.key_len as usize)
            .unwrap_or_default()
    }

    fn row(&self, e: &Entry) -> Row<'_> {
        let at = e.val_at as usize;
        let value = (!e.delete).then(|| {
            self.arena
                .get(at..at + e.val_len as usize)
                .unwrap_or_default()
        });
        Row {
            tree: e.tree,
            key: self.key(e),
            value,
        }
    }

    fn entry(&self, pos: usize) -> Option<&Entry> {
        let i = *self.order.get(pos)?;
        self.entries.get(i as usize)
    }

    fn cmp(&self, e: &Entry, tree: u32, key: &[u8]) -> Ordering {
        e.tree.cmp(&tree).then_with(|| self.key(e).cmp(key))
    }

    /// The first position whose entry is at or after (`tree`, `key`),
    /// or after it if `past`.
    fn bound(&self, tree: u32, key: &[u8], past: bool) -> usize {
        self.order.partition_point(|&i| {
            self.entries.get(i as usize).is_some_and(|e| {
                let c = self.cmp(e, tree, key);
                c == Ordering::Less || (past && c == Ordering::Equal)
            })
        })
    }

    /// The first position after every entry of `tree`.
    fn tree_end(&self, tree: u32) -> usize {
        self.order
            .partition_point(|&i| self.entries.get(i as usize).is_some_and(|e| e.tree <= tree))
    }

    /// `Some(row)` if the write set holds a live row for `key`: the
    /// value of a put, `None` for a delete.
    pub(crate) fn find(&self, tree: u32, key: &[u8]) -> Option<Option<&[u8]>> {
        let pos = self.bound(tree, key, false);
        let e = self.entry(pos)?;
        if self.cmp(e, tree, key) != Ordering::Equal || e.epoch != self.epoch(tree) {
            return None;
        }
        Some(self.row(e).value)
    }

    /// Put `value`, or a delete for `None`. `Budget` when the arena or
    /// the table is full; the counts the caller keeps come first.
    pub(crate) fn write(
        &mut self,
        tree: u32,
        key: &[u8],
        value: Option<&[u8]>,
    ) -> Result<(), Error> {
        let epoch = self.epoch(tree);
        let pos = self.bound(tree, key, false);
        let found = self
            .entry(pos)
            .is_some_and(|e| self.cmp(e, tree, key) == Ordering::Equal);
        let vlen = value.map_or(0, <[u8]>::len);
        let room = self.arena.capacity() - self.arena.len();
        let need = vlen + if found { 0 } else { key.len() };
        if need > room || (!found && self.entries.len() >= self.entries.capacity()) {
            return Err(Error::Budget);
        }
        let len32 = |n: usize| u32::try_from(n).map_err(|_| Error::Budget);
        let val_at = len32(self.arena.len() + if found { 0 } else { key.len() })?;
        let (key_at, i) = if found {
            let i = *self.order.get(pos).ok_or(Error::Budget)?;
            let at = self.entries.get(i as usize).ok_or(Error::Budget)?.key_at;
            (at, i)
        } else {
            let at = len32(self.arena.len())?;
            // Within the capacity checked above, so nothing grows.
            td_alloc::extend_from_slice_in(&td_alloc::Alloc::new(0), &mut self.arena, key)?;
            (at, len32(self.entries.len())?)
        };
        if let Some(v) = value {
            td_alloc::extend_from_slice_in(&td_alloc::Alloc::new(0), &mut self.arena, v)?;
        }
        let e = Entry {
            tree,
            epoch,
            key_at,
            key_len: len32(key.len())?,
            val_at,
            val_len: len32(vlen)?,
            delete: value.is_none(),
        };
        if found {
            if let Some(slot) = self.entries.get_mut(i as usize) {
                *slot = e;
            }
        } else {
            td_alloc::push_in(&td_alloc::Alloc::new(0), &mut self.entries, e)?;
            td_alloc::push_in(&td_alloc::Alloc::new(0), &mut self.order, 0)?;
            let n = self.order.len();
            self.order.copy_within(pos..n - 1, pos + 1);
            if let Some(slot) = self.order.get_mut(pos) {
                *slot = i;
            }
        }
        Ok(())
    }

    /// The live row of `tree` nearest `from` in direction `dir`: the
    /// first at or after (forward) or at or before (reverse) an included
    /// key, strictly past an excluded one, the first or last from the
    /// edge. `passed` counts the stale entries it stepped over.
    pub(crate) fn seek(
        &self,
        tree: u32,
        from: Start<'_>,
        dir: Direction,
        passed: &mut u64,
    ) -> Option<Row<'_>> {
        let epoch = self.epoch(tree);
        let live = |e: &Entry| e.tree == tree && e.epoch == epoch;
        match dir {
            Direction::Forward => {
                let mut pos = match from {
                    Start::Edge => self.bound(tree, &[], false),
                    Start::Included(k) => self.bound(tree, k, false),
                    Start::Excluded(k) => self.bound(tree, k, true),
                };
                while let Some(e) = self.entry(pos) {
                    if e.tree != tree {
                        return None;
                    }
                    if live(e) {
                        return Some(self.row(e));
                    }
                    *passed += 1;
                    pos += 1;
                }
                None
            }
            Direction::Reverse => {
                let mut end = match from {
                    Start::Edge => self.tree_end(tree),
                    Start::Included(k) => self.bound(tree, k, true),
                    Start::Excluded(k) => self.bound(tree, k, false),
                };
                while let Some(pos) = end.checked_sub(1) {
                    let e = self.entry(pos)?;
                    if e.tree != tree {
                        return None;
                    }
                    if live(e) {
                        return Some(self.row(e));
                    }
                    *passed += 1;
                    end = pos;
                }
                None
            }
        }
    }

    /// Every live row, in (tree, key) order.
    pub(crate) fn rows(&self) -> impl Iterator<Item = Row<'_>> + '_ {
        self.order.iter().filter_map(move |&i| {
            let e = self.entries.get(i as usize)?;
            (e.epoch == self.epoch(e.tree)).then(|| self.row(e))
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    type Model = BTreeMap<(u32, Vec<u8>), Option<Vec<u8>>>;

    fn rows(o: &Overlay) -> Vec<(u32, Vec<u8>, Option<Vec<u8>>)> {
        o.rows()
            .map(|r| (r.tree, r.key.to_vec(), r.value.map(<[u8]>::to_vec)))
            .collect()
    }

    /// Random writes, tree changes and seeks agree with a map.
    #[test]
    fn overlay_matches_a_map() {
        let mut rng = crate::sim::Rng::new(3);
        let mut o = Overlay::new(&td_alloc::Alloc::UNLIMITED, 512, 1 << 16, 8).unwrap();
        for round in 0..20 {
            o.clear();
            let mut m = Model::new();
            for _ in 0..400 {
                let tree = 16 + rng.below(3) as u32;
                let key = vec![rng.below(40) as u8; 1 + rng.below(3) as usize];
                match rng.below(20) {
                    0 => {
                        let kind = (rng.below(2) == 0).then_some(7);
                        o.change_tree(tree, kind).unwrap();
                        m.retain(|(t, _), _| *t != tree);
                    }
                    1..=4 => {
                        o.write(tree, &key, None).unwrap();
                        m.insert((tree, key), None);
                    }
                    _ => {
                        let v = vec![round as u8; rng.below(5) as usize];
                        o.write(tree, &key, Some(&v)).unwrap();
                        m.insert((tree, key), Some(v));
                    }
                }
                let probe = vec![rng.below(40) as u8; 1 + rng.below(3) as usize];
                let want = m.get(&(tree, probe.clone())).cloned();
                assert_eq!(o.find(tree, &probe).map(|v| v.map(<[u8]>::to_vec)), want);
                let after = |incl: bool| {
                    m.range((tree, probe.clone())..)
                        .find(|((t, k), _)| *t == tree && (incl || *k != probe))
                        .map(|((_, k), v)| (k.clone(), v.clone()))
                };
                let before = |incl: bool| {
                    m.range(..=(tree, probe.clone()))
                        .rev()
                        .find(|((t, k), _)| *t == tree && (incl || *k != probe))
                        .map(|((_, k), v)| (k.clone(), v.clone()))
                };
                let got = |from, dir| {
                    o.seek(tree, from, dir, &mut 0)
                        .map(|r| (r.key.to_vec(), r.value.map(<[u8]>::to_vec)))
                };
                assert_eq!(
                    got(Start::Included(&probe), Direction::Forward),
                    after(true)
                );
                assert_eq!(
                    got(Start::Excluded(&probe), Direction::Forward),
                    after(false)
                );
                assert_eq!(
                    got(Start::Included(&probe), Direction::Reverse),
                    before(true)
                );
                assert_eq!(
                    got(Start::Excluded(&probe), Direction::Reverse),
                    before(false)
                );
                let first = m
                    .iter()
                    .find(|((t, _), _)| *t == tree)
                    .map(|((_, k), v)| (k.clone(), v.clone()));
                let last = m
                    .iter()
                    .rev()
                    .find(|((t, _), _)| *t == tree)
                    .map(|((_, k), v)| (k.clone(), v.clone()));
                assert_eq!(got(Start::Edge, Direction::Forward), first);
                assert_eq!(got(Start::Edge, Direction::Reverse), last);
            }
            let want: Vec<_> = m.into_iter().map(|((t, k), v)| (t, k, v)).collect();
            assert_eq!(rows(&o), want);
        }
    }

    #[test]
    fn id_table_maps_and_clears() {
        let mut t = IdTable::new(&td_alloc::Alloc::UNLIMITED, 100).unwrap();
        for id in 0..100u32 {
            t.set(id * 7919, id).unwrap();
        }
        assert_eq!(t.set(5, 0), Err(Error::Busy("too many trees")));
        t.set(7919 * 3, 42).unwrap();
        for id in 0..100u32 {
            let want = if id == 3 { 42 } else { id };
            assert_eq!(t.get(id * 7919), Some(want));
        }
        assert_eq!(t.get(1), None);
        t.clear();
        assert_eq!((t.filled.len(), t.get(7919)), (0, None));
        assert!(t.keys.iter().all(|&k| k == NO_ID));
        t.set(u32::MAX, 1).unwrap();
        assert_eq!(t.get(u32::MAX), Some(1));
    }

    #[test]
    fn a_full_overlay_refuses_with_budget() {
        let mut o = Overlay::new(&td_alloc::Alloc::UNLIMITED, 2, 7, 1).unwrap();
        o.write(16, b"a", Some(b"12")).unwrap();
        // A replaced value takes new arena bytes; the key does not.
        o.write(16, b"a", Some(b"34")).unwrap();
        assert_eq!(o.write(16, b"bb", Some(b"5")), Err(Error::Budget));
        o.write(16, b"b", None).unwrap();
        assert_eq!(o.write(16, b"c", None), Err(Error::Budget));
        assert_eq!(rows(&o).len(), 2);
        o.change_tree(17, Some(1)).unwrap();
        assert_eq!(o.change_tree(18, None), Err(Error::Budget));
    }
}
