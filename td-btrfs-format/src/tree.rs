//! Building a whole B-tree from its sorted items at once.
//!
//! A tree's shape (which items fill which leaf, which children each node
//! holds) depends only on its items, so a writer can count every tree's
//! blocks, assign them addresses, and only then serialize, filling each
//! node's child pointers.

use crate::{Error, Result};
use core::ops::Range;
use td_std::prelude::*;

use crate::crc32c;
use crate::format::{
    invalid, place, put32, put64, Header, Item, Key, BLOCK_FLAGS, HEADER_SIZE, ITEM_SIZE,
    LEAF_DATA, MAX_LEVEL, NODESIZE, NODE_PTRS,
};

/// One verified tree block.
#[derive(Clone, Debug)]
pub struct Block {
    pub bytes: Vec<u8>,
    pub generation: u64,
    pub owner: u64,
    pub level: u8,
    pub nritems: usize,
    pub chunk_tree_uuid: [u8; 16],
}

impl Block {
    /// Check every copy before interpreting the first. A zero chunk tree
    /// UUID is the bootstrap case, before the volume has learned it.
    pub fn verify(
        logical: u64,
        fsid: [u8; 16],
        expected_tree: [u8; 16],
        copies: impl IntoIterator<Item = Vec<u8>>,
    ) -> Result<Self> {
        use crate::format::{bytes, get32, get64, get8};
        let mut first: Option<Vec<u8>> = None;
        for (index, copy) in copies.into_iter().enumerate() {
            if copy.len() != NODESIZE as usize {
                return Err(Error::Block(logical, " has the wrong size"));
            }
            let body = copy.get(32..).ok_or_else(|| invalid("short block"))?;
            if get32(&copy, 0)? != crc32c::checksum(body) {
                return Err(Error::BlockChecksum(logical, index));
            }
            match &first {
                Some(raw) if *raw != copy => return Err(Error::Block(logical, "'s copies differ")),
                Some(_) => {}
                None => first = Some(copy),
            }
        }
        let raw = first.ok_or_else(|| invalid("no copy read"))?;
        if get64(&raw, 48)? != logical {
            return Err(Error::Block(logical, " records another address"));
        }
        if bytes::<16>(&raw, 32)? != fsid {
            return Err(Error::Block(logical, " belongs to another filesystem"));
        }
        let chunk_tree_uuid = bytes::<16>(&raw, 64)?;
        if expected_tree != [0; 16] && expected_tree != chunk_tree_uuid {
            return Err(Error::Block(logical, " names another chunk tree"));
        }
        Ok(Self {
            generation: get64(&raw, 80)?,
            owner: get64(&raw, 88)?,
            level: get8(&raw, 100)?,
            nritems: get32(&raw, 96)? as usize,
            chunk_tree_uuid,
            bytes: raw,
        })
    }
}

/// The parent supplies an inclusive lower bound and an exclusive upper bound.
#[derive(Clone, Copy, Debug, Default)]
pub struct Bounds {
    pub low: Option<Key>,
    pub high: Option<Key>,
}
impl Bounds {
    fn contains(self, key: Key) -> bool {
        self.low.is_none_or(|low| key >= low) && self.high.is_none_or(|high| key < high)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Child {
    pub key: Key,
    pub address: u64,
    pub generation: u64,
    pub high: Option<Key>,
}

/// Structural errors relative to a tree and block address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Problem {
    Level(u8, u8),
    Owner(u64),
    Generation(u64, u64),
    Future,
    TooMany,
    ItemOrder(usize),
    Misplaced(usize),
    Overlap,
    EmptyLeaf,
    Pointers(usize),
    PointerOrder(usize),
    Field(Error),
}
impl From<Error> for Problem {
    fn from(e: Error) -> Self {
        Self::Field(e)
    }
}
impl core::fmt::Display for Problem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Level(actual, expected) => write!(f, "is level {actual}, not {expected}"),
            Self::Owner(actual) => write!(f, "is owned by {actual}"),
            Self::Generation(actual, expected) => {
                write!(f, "is generation {actual}, its parent expects {expected}")
            }
            Self::Future => f.write_str("is from a future generation"),
            Self::TooMany => f.write_str("claims too many items"),
            Self::ItemOrder(i) => write!(f, "keys are out of order at item {i}"),
            Self::Misplaced(i) => write!(f, "item {i} data is misplaced"),
            Self::Overlap => f.write_str("item data overlaps its item headers"),
            Self::EmptyLeaf => f.write_str("is an empty non-root leaf"),
            Self::Pointers(n) => write!(f, "holds {n} pointers"),
            Self::PointerOrder(i) => write!(f, "keys are out of order at pointer {i}"),
            Self::Field(e) => write!(f, "{e}"),
        }
    }
}

impl Block {
    /// A log tree can name the generation being committed.
    pub fn check_parent(
        &self,
        level: u8,
        owner: u64,
        generation: Option<u64>,
        current: u64,
    ) -> core::result::Result<(), Problem> {
        if self.level != level {
            return Err(Problem::Level(self.level, level));
        }
        if self.owner != owner {
            return Err(Problem::Owner(self.owner));
        }
        if let Some(expected) = generation.filter(|&g| g != self.generation) {
            return Err(Problem::Generation(self.generation, expected));
        }
        if self.generation > current.saturating_add(u64::from(owner == crate::superblock::TREE_LOG))
        {
            return Err(Problem::Future);
        }
        Ok(())
    }

    /// Visit packed data in key order. Discard partial visits on failure.
    pub fn leaf<'a>(
        &'a self,
        bounds: Bounds,
        mut item: impl FnMut(Key, &'a [u8]),
    ) -> core::result::Result<(), Problem> {
        use crate::format::{get32, slice};
        if self.level != 0 {
            return Err(Problem::Level(self.level, 0));
        }
        if self.nritems > LEAF_DATA / ITEM_SIZE {
            return Err(Problem::TooMany);
        }
        let mut end = LEAF_DATA;
        let mut previous = None;
        for index in 0..self.nritems {
            let at = HEADER_SIZE + index * ITEM_SIZE;
            let key = Key::decode(&self.bytes, at)?;
            let offset = get32(&self.bytes, at + 17)? as usize;
            let size = get32(&self.bytes, at + 21)? as usize;
            if previous.is_some_and(|prev| prev >= key) || !bounds.contains(key) {
                return Err(Problem::ItemOrder(index));
            }
            if offset.checked_add(size) != Some(end) {
                return Err(Problem::Misplaced(index));
            }
            end = offset;
            previous = Some(key);
            item(key, slice(&self.bytes, HEADER_SIZE + offset, size)?);
        }
        if end < self.nritems * ITEM_SIZE {
            return Err(Problem::Overlap);
        }
        if self.nritems == 0 && bounds.low.is_some() {
            return Err(Problem::EmptyLeaf);
        }
        Ok(())
    }

    /// Decode one child and use the next key to bound its subtree.
    /// Exhaust the iterator and discard all visits on failure. A child's
    /// upper bound is checked against its parent on the next step.
    pub fn children(
        &self,
        bounds: Bounds,
    ) -> core::result::Result<
        impl Iterator<Item = core::result::Result<Child, Problem>> + '_,
        Problem,
    > {
        use crate::format::{get64, KEY_PTR_SIZE};
        if self.level == 0 || self.nritems == 0 || self.nritems > NODE_PTRS {
            return Err(Problem::Pointers(self.nritems));
        }
        Ok((0..self.nritems).map(move |index| {
            let at = HEADER_SIZE + index * KEY_PTR_SIZE;
            let key = Key::decode(&self.bytes, at)?;
            let high = if index + 1 < self.nritems {
                Some(Key::decode(&self.bytes, at + KEY_PTR_SIZE)?)
            } else {
                bounds.high
            };
            if !bounds.contains(key) || high.is_some_and(|next| next <= key) {
                return Err(Problem::PointerOrder(index));
            }
            Ok(Child {
                key,
                address: get64(&self.bytes, at + 17)?,
                generation: get64(&self.bytes, at + 25)?,
                high,
            })
        }))
    }
}

/// Which items each leaf holds, and which children each node above holds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Shape {
    leaves: Vec<Range<usize>>,
    /// `levels[n]` are the nodes at level `n + 1`, each a range of the
    /// level below.
    levels: Vec<Vec<Range<usize>>>,
}

impl Shape {
    /// Pack `items` (sorted, unique keys) greedily into leaves, then nodes.
    pub fn of(items: &[Item]) -> Result<Self> {
        let mut leaves = Vec::new();
        let mut start = 0;
        let mut used = 0;
        for (index, item) in items.iter().enumerate() {
            let cost = ITEM_SIZE + item.data.len();
            if cost > LEAF_DATA {
                return Err(Error::OversizedItem(item.key, item.data.len()));
            }
            if used + cost > LEAF_DATA {
                leaves.push(start..index);
                start = index;
                used = 0;
            }
            used += cost;
        }
        leaves.push(start..items.len());
        let mut levels: Vec<Vec<Range<usize>>> = Vec::new();
        let mut below = leaves.len();
        while below > 1 {
            let nodes: Vec<Range<usize>> = (0..below)
                .step_by(NODE_PTRS)
                .map(|first| first..(first + NODE_PTRS).min(below))
                .collect();
            below = nodes.len();
            levels.push(nodes);
        }
        if levels.len() > usize::from(MAX_LEVEL) {
            return Err(invalid("tree is deeper than Btrfs allows"));
        }
        Ok(Self { leaves, levels })
    }

    pub fn blocks(&self) -> usize {
        self.leaves.len() + self.levels.iter().map(Vec::len).sum::<usize>()
    }

    /// The root's level.
    pub fn level(&self) -> u8 {
        self.levels.len() as u8
    }

    /// Each block's level, in serialization order: leaves first, then each
    /// level of nodes, the root last.
    pub fn block_levels(&self) -> Vec<u8> {
        let mut out = vec![0; self.leaves.len()];
        for (index, nodes) in self.levels.iter().enumerate() {
            out.extend(core::iter::repeat_n(index as u8 + 1, nodes.len()));
        }
        out
    }

    /// Serialize every block. `addresses` gives each block's logical address
    /// in the order `block_levels` lists them.
    pub fn serialize(
        &self,
        items: &[Item],
        addresses: &[u64],
        header: &Header,
    ) -> Result<Vec<Vec<u8>>> {
        if addresses.len() != self.blocks() {
            return Err(invalid("tree addresses do not match its shape"));
        }
        let mut blocks = Vec::with_capacity(self.blocks());
        // The first key under each block of the level just written.
        let mut firsts = Vec::with_capacity(self.leaves.len());
        let mut next = 0;
        for range in &self.leaves {
            let leaf = items
                .get(range.clone())
                .ok_or_else(|| invalid("leaf range outside the items"))?;
            let address = *addresses.get(next).ok_or_else(|| invalid("no address"))?;
            blocks.push(leaf_block(leaf, address, header)?);
            firsts.push(leaf.first().map(|item| item.key).unwrap_or_default());
            next += 1;
        }
        let mut below = 0;
        for (level, nodes) in self.levels.iter().enumerate() {
            let mut keys = Vec::with_capacity(nodes.len());
            for range in nodes {
                let address = *addresses.get(next).ok_or_else(|| invalid("no address"))?;
                let children = range.clone().map(|child| {
                    let key = firsts.get(child).copied();
                    let pointer = addresses.get(below + child).copied();
                    key.zip(pointer)
                        .ok_or_else(|| invalid("node child outside the level below"))
                });
                let children = children.collect::<Result<Vec<_>>>()?;
                keys.push(children.first().map(|(key, _)| *key).unwrap_or_default());
                blocks.push(node_block(&children, level as u8 + 1, address, header)?);
                next += 1;
            }
            below = next - nodes.len();
            firsts = keys;
        }
        Ok(blocks)
    }
}

fn header_bytes(header: &Header, address: u64, nritems: usize, level: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(NODESIZE as usize);
    out.extend_from_slice(&[0; 32]);
    out.extend_from_slice(&header.fsid);
    put64(&mut out, address);
    put64(&mut out, BLOCK_FLAGS);
    out.extend_from_slice(&header.chunk_tree_uuid);
    put64(&mut out, header.generation);
    put64(&mut out, header.owner);
    put32(&mut out, nritems as u32);
    out.push(level);
    out
}

fn leaf_block(items: &[Item], address: u64, header: &Header) -> Result<Vec<u8>> {
    let mut block = header_bytes(header, address, items.len(), 0);
    let mut end = LEAF_DATA;
    let mut data = Vec::with_capacity(items.len());
    for item in items {
        end = end
            .checked_sub(item.data.len())
            .ok_or_else(|| invalid("leaf overflow"))?;
        item.key.encode(&mut block);
        put32(&mut block, end as u32);
        put32(&mut block, item.data.len() as u32);
        data.push((end, &item.data));
    }
    if block.len() > HEADER_SIZE + end {
        return Err(invalid("leaf items overlap their data"));
    }
    block.resize(NODESIZE as usize, 0);
    for (at, bytes) in data {
        place(&mut block, HEADER_SIZE + at, bytes)?;
    }
    seal(&mut block)?;
    Ok(block)
}

fn node_block(
    children: &[(Key, u64)],
    level: u8,
    address: u64,
    header: &Header,
) -> Result<Vec<u8>> {
    let mut block = header_bytes(header, address, children.len(), level);
    for (key, pointer) in children {
        key.encode(&mut block);
        put64(&mut block, *pointer);
        put64(&mut block, header.generation);
    }
    if block.len() > NODESIZE as usize {
        return Err(invalid("node overflow"));
    }
    block.resize(NODESIZE as usize, 0);
    seal(&mut block)?;
    Ok(block)
}

/// Store a block's CRC-32C over everything after the checksum field.
pub fn seal(block: &mut [u8]) -> Result<()> {
    let sum = crc32c::checksum(block.get(32..).ok_or_else(|| invalid("short block"))?);
    place(block, 0, &[0; 32])?;
    place(block, 0, &sum.to_le_bytes())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::format::KEY_PTR_SIZE;

    fn items(count: usize, size: usize) -> Vec<Item> {
        (0..count)
            .map(|n| Item::new(Key::new(n as u64, 1, 0), vec![n as u8; size]))
            .collect()
    }

    #[test]
    fn parent_generation_and_child_bounds_follow_the_disk_keys() {
        let h = Header {
            fsid: [1; 16],
            chunk_tree_uuid: [2; 16],
            generation: 3,
            owner: 5,
        };
        let k = |n| Key::new(n, 1, 0);
        let verify = |bytes| Block::verify(4096, h.fsid, h.chunk_tree_uuid, [bytes]).unwrap();
        let mut node = verify(node_block(&[(k(2), 8), (k(5), 9)], 1, 4096, &h).unwrap());
        assert_eq!(node.check_parent(1, 5, None, 2), Err(Problem::Future));
        node.owner = crate::superblock::TREE_LOG;
        assert_eq!(node.check_parent(1, node.owner, None, 2), Ok(()));
        assert_eq!(
            node.check_parent(1, node.owner, Some(4), 3),
            Err(Problem::Generation(3, 4))
        );
        let bounds = Bounds {
            low: Some(k(2)),
            high: Some(k(9)),
        };
        let mut children = node.children(bounds).unwrap();
        let first = children.next().unwrap().unwrap();
        assert_eq!(
            (first.key, first.address, first.high),
            (k(2), 8, Some(k(5)))
        );
        assert_eq!(children.next().unwrap().unwrap().high, bounds.high);
        let bad = verify(node_block(&[(k(5), 8), (k(5), 9)], 1, 4096, &h).unwrap());
        assert!(matches!(
            bad.children(bounds).unwrap().next(),
            Some(Err(Problem::PointerOrder(0)))
        ));
        let leaf = verify(leaf_block(&items(2, 2), 4096, &h).unwrap());
        assert_eq!(leaf.leaf(bounds, |_, _| {}), Err(Problem::ItemOrder(0)));
        let mut n = 0;
        leaf.leaf(Bounds::default(), |_, bytes| n += bytes.len())
            .unwrap();
        assert_eq!(n, 4);
    }

    #[test]
    fn copies_must_agree_even_when_individually_valid() {
        let h = Header {
            fsid: [1; 16],
            chunk_tree_uuid: [2; 16],
            generation: 3,
            owner: 5,
        };
        let original = leaf_block(&[], 4096, &h).unwrap();
        let verify = |copies| Block::verify(4096, h.fsid, h.chunk_tree_uuid, copies);
        let good = verify(vec![original.clone(), original.clone()]).unwrap();
        assert_eq!(
            (good.level, good.nritems, good.owner, good.generation),
            (0, 0, 5, 3)
        );
        let mut other = original.clone();
        other[80] ^= 1;
        assert_eq!(
            verify(vec![original.clone(), other.clone()]).unwrap_err(),
            Error::BlockChecksum(4096, 1)
        );
        seal(&mut other).unwrap();
        assert_eq!(
            verify(vec![original.clone(), other]).unwrap_err(),
            Error::Block(4096, "'s copies differ")
        );
        assert!(Block::verify(0, h.fsid, [0; 16], [original.clone()]).is_err());
        assert!(Block::verify(4096, [9; 16], [0; 16], [original.clone()]).is_err());
        assert!(Block::verify(4096, h.fsid, [9; 16], [original.clone()]).is_err());
        assert!(Block::verify(4096, h.fsid, [0; 16], [original]).is_ok());
        assert!(verify(vec![Vec::new()]).is_err());
        assert!(verify(Vec::new()).is_err());
    }

    #[test]
    fn an_empty_tree_is_one_empty_leaf() {
        let shape = Shape::of(&[]).unwrap();
        assert_eq!((shape.blocks(), shape.level()), (1, 0));
    }

    #[test]
    fn leaves_fill_greedily_and_nodes_stack() {
        // 1000-byte items: 16 fit a leaf (16 * 1025 = 16400 > 16283).
        let shape = Shape::of(&items(15, 1000)).unwrap();
        assert_eq!(shape.blocks(), 1);
        let shape = Shape::of(&items(16, 1000)).unwrap();
        assert_eq!((shape.blocks(), shape.level()), (3, 1));
        // 493 leaves fit one node; 494 need a second level.
        let per_leaf = 15;
        let shape = Shape::of(&items(per_leaf * 493, 1000)).unwrap();
        assert_eq!((shape.blocks(), shape.level()), (494, 1));
        let shape = Shape::of(&items(per_leaf * 494, 1000)).unwrap();
        assert_eq!((shape.blocks(), shape.level()), (494 + 2 + 1, 2));
        assert_eq!(shape.block_levels().last(), Some(&2));
    }

    #[test]
    fn an_oversized_item_is_refused() {
        assert!(Shape::of(&items(1, LEAF_DATA)).is_err());
        assert!(Shape::of(&items(1, LEAF_DATA - ITEM_SIZE)).is_ok());
    }

    #[test]
    fn serialized_blocks_carry_their_header_and_checksum() {
        let all = items(16, 1000);
        let shape = Shape::of(&all).unwrap();
        let header = Header {
            fsid: [1; 16],
            chunk_tree_uuid: [2; 16],
            generation: 3,
            owner: 5,
        };
        let blocks = shape.serialize(&all, &[100, 200, 300], &header).unwrap();
        assert_eq!(blocks.len(), 3);
        let root = &blocks[2];
        assert_eq!(crate::format::get64(root, 48).unwrap(), 300);
        assert_eq!(crate::format::get32(root, 96).unwrap(), 2);
        assert_eq!(root[100], 1);
        // Second child pointer: key of item 15, address 200.
        let second = HEADER_SIZE + KEY_PTR_SIZE;
        assert_eq!(Key::decode(root, second).unwrap(), Key::new(15, 1, 0));
        assert_eq!(crate::format::get64(root, second + 17).unwrap(), 200);
        for block in &blocks {
            let sum = crate::format::get32(block, 0).unwrap();
            assert_eq!(sum, crc32c::checksum(&block[32..]));
        }
        assert!(shape.serialize(&all, &[1, 2], &header).is_err());
    }
}
