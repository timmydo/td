//! Reading a single-device Btrfs filesystem: superblock, chunk map and
//! whole trees, each block verified as it is read.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::format::*;

pub use crate::fstree::ReadItem;
pub use td_btrfs_format::superblock::{Super, TREE_LOG, TREE_LOG_FIXUP};

pub use crate::tree::Block;

/// A tree block visited by a walk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Visited {
    pub address: u64,
    pub level: u8,
    pub owner: u64,
}

/// The blocks every walk sharing this record has visited. A block is read
/// once: a second reach, from any tree, refuses the walk before the block's
/// subtree is read again.
#[derive(Default)]
pub struct Visits {
    pub blocks: Vec<Visited>,
    owners: HashMap<u64, u64>,
}

pub struct Volume {
    file: File,
    pub size: u64,
    pub sb: Super,
    pub chunks: Vec<Chunk>,
    pub chunk_tree_uuid: [u8; 16],
}

impl Volume {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path).map_err(|error| {
            io::Error::new(error.kind(), format!("{}: {error}", path.display()))
        })?;
        let size = device_size(&file)?;
        let mut raw = vec![0u8; SUPER_SIZE];
        file.read_exact_at(&mut raw, SUPER_OFFSET)?;
        let sb = Super::parse(&raw, SUPER_OFFSET).map_err(format_error)?;
        if sb.total_bytes > size || sb.dev_total_bytes > size {
            return Err(invalid(format!(
                "the filesystem records {} bytes but the device has {size}",
                sb.total_bytes
            )));
        }
        // The system chunks map the chunk tree's own walk, so they are held
        // to the same geometry before it.
        if let Some(chunk) = sb.sys_chunks.iter().find(|chunk| !chunk_fits(chunk)) {
            return Err(invalid(format!(
                "system chunk {} has an impossible length",
                chunk.logical
            )));
        }
        let mut volume = Self {
            file,
            size,
            chunks: sb.sys_chunks.clone(),
            sb,
            chunk_tree_uuid: [0; 16],
        };
        let root = volume.block(volume.sb.chunk_root)?;
        volume.chunk_tree_uuid = root.chunk_tree_uuid;
        let mut visited = Visits::default();
        let items = volume.walk(
            volume.sb.chunk_root,
            volume.sb.chunk_root_level,
            CHUNK_TREE,
            Some(volume.sb.chunk_root_generation),
            &mut visited,
        )?;
        let mut chunks = Vec::new();
        for item in &items {
            if item.key.kind == CHUNK_ITEM {
                let (chunk, len) =
                    Chunk::decode(item.key.offset, &item.data, 0).map_err(format_error)?;
                if len != item.data.len() {
                    return Err(invalid(format!(
                        "chunk item {} has trailing bytes",
                        chunk.logical
                    )));
                }
                chunks.push(chunk);
            }
        }
        for sys in &volume.sb.sys_chunks {
            if !chunks.contains(sys) {
                return Err(invalid(format!(
                    "system chunk {} is not in the chunk tree",
                    sys.logical
                )));
            }
        }
        if let Some(chunk) = chunks.iter().find(|chunk| !chunk_fits(chunk)) {
            return Err(invalid(format!(
                "chunk {} has an impossible length",
                chunk.logical
            )));
        }
        chunks.sort_by_key(|chunk| chunk.logical);
        for pair in chunks.windows(2) {
            if let [a, b] = pair {
                if a.logical + a.length > b.logical {
                    return Err(invalid(format!(
                        "chunks {} and {} overlap",
                        a.logical, b.logical
                    )));
                }
            }
        }
        for chunk in &chunks {
            let profile = chunk.flags & !(BG_DATA | BG_SYSTEM | BG_METADATA);
            let stripes = match profile {
                0 => 1,
                BG_DUP => 2,
                _ => {
                    return Err(invalid(format!(
                        "chunk {} uses an unsupported profile {profile:#x}",
                        chunk.logical
                    )))
                }
            };
            if chunk.stripes.len() != stripes
                || chunk
                    .stripes
                    .iter()
                    .any(|s| s.devid != 1 || s.offset + chunk.length > size)
            {
                return Err(invalid(format!(
                    "chunk {} has invalid stripes",
                    chunk.logical
                )));
            }
        }
        volume.chunks = chunks;
        Ok(volume)
    }

    pub fn chunk(&self, logical: u64) -> Option<&Chunk> {
        self.chunks
            .iter()
            .find(|chunk| chunk_holds(chunk, logical, 1))
    }

    /// Read `len` bytes at `logical` from every stripe that holds them.
    pub fn read_copies(&self, logical: u64, len: usize) -> io::Result<Vec<Vec<u8>>> {
        let chunk = self
            .chunk(logical)
            .filter(|chunk| chunk_holds(chunk, logical, len as u64))
            .ok_or_else(|| invalid(format!("logical range {logical}+{len} is in no chunk")))?;
        let mut copies = Vec::with_capacity(chunk.stripes.len());
        for stripe in &chunk.stripes {
            let mut buffer = vec![0u8; len];
            self.file
                .read_exact_at(&mut buffer, stripe.offset + (logical - chunk.logical))?;
            copies.push(buffer);
        }
        Ok(copies)
    }

    /// Read from the first stripe into `out`.
    pub fn read_into(&self, logical: u64, out: &mut [u8]) -> io::Result<()> {
        self.read_stripe_into(logical, 0, out)
    }

    /// Read from stripe `copy` into `out`.
    pub fn read_stripe_into(&self, logical: u64, copy: usize, out: &mut [u8]) -> io::Result<()> {
        let chunk = self
            .chunk(logical)
            .filter(|chunk| chunk_holds(chunk, logical, out.len() as u64))
            .ok_or_else(|| {
                invalid(format!(
                    "logical range {logical}+{} is in no chunk",
                    out.len()
                ))
            })?;
        let stripe = chunk
            .stripes
            .get(copy)
            .ok_or_else(|| invalid(format!("chunk {} has no stripe {copy}", chunk.logical)))?;
        self.file
            .read_exact_at(out, stripe.offset + (logical - chunk.logical))
    }

    /// Read and verify the block at `logical`, every copy of it.
    pub fn block(&self, logical: u64) -> io::Result<Block> {
        if !logical.is_multiple_of(u64::from(SECTORSIZE)) {
            return Err(invalid(format!(
                "tree block {logical} is not sector aligned"
            )));
        }
        let copies = self.read_copies(logical, NODESIZE as usize)?;
        Block::verify(logical, self.sb.fsid, self.chunk_tree_uuid, copies).map_err(format_error)
    }

    /// Every item of the tree rooted at `root`, in key order, verifying each
    /// block's structure. Visited blocks are recorded in `visited`.
    pub fn walk(
        &self,
        root: u64,
        level: u8,
        owner: u64,
        generation: Option<u64>,
        visited: &mut Visits,
    ) -> io::Result<Vec<ReadItem>> {
        let mut items = Vec::new();
        self.descend(
            root, level, owner, generation, None, None, &mut items, visited,
        )?;
        Ok(items)
    }

    #[allow(clippy::too_many_arguments)]
    fn descend(
        &self,
        address: u64,
        level: u8,
        owner: u64,
        generation: Option<u64>,
        low: Option<Key>,
        high: Option<Key>,
        items: &mut Vec<ReadItem>,
        visited: &mut Visits,
    ) -> io::Result<()> {
        if let Some(previous) = visited.owners.insert(address, owner) {
            return Err(invalid(format!(
                "tree block {address} is reached twice, from trees {previous} and {owner} \
                 (shared blocks and snapshots are not supported)"
            )));
        }
        let block = self.block(address)?;
        let problem = |why| invalid(format!("tree {owner} block {address} {why}"));
        block
            .check_parent(level, owner, generation, self.sb.generation)
            .map_err(problem)?;
        visited.blocks.push(Visited {
            address,
            level,
            owner,
        });
        let bounds = crate::tree::Bounds { low, high };
        if level == 0 {
            return block
                .leaf(bounds, |key, data| {
                    items.push(ReadItem {
                        key,
                        data: data.to_vec(),
                        leaf: address,
                    })
                })
                .map_err(problem);
        }
        for (index, child) in block.children(bounds).map_err(problem)?.enumerate() {
            let child = child.map_err(problem)?;
            let first = items.len();
            self.descend(
                child.address,
                level - 1,
                owner,
                Some(child.generation),
                Some(child.key),
                child.high,
                items,
                visited,
            )?;
            if items.get(first).is_some_and(|item| item.key != child.key) {
                return Err(invalid(format!(
                    "tree {owner} block {address} pointer {index}'s key is not its child's first key"
                )));
            }
        }
        Ok(())
    }
}

/// A regular file's length, or a block device's.
pub fn device_size(file: &File) -> io::Result<u64> {
    use std::io::{Seek, SeekFrom};
    let mut handle = file.try_clone()?;
    handle.seek(SeekFrom::End(0))
}

/// The ROOT_ITEMs of the root tree, by objectid.
pub fn roots(items: &[ReadItem]) -> io::Result<Vec<(u64, Root)>> {
    items
        .iter()
        .filter(|item| item.key.kind == ROOT_ITEM)
        .map(|item| {
            Ok((
                item.key.objectid,
                Root::decode(&item.data).map_err(format_error)?,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chunk ending at the top of the address space holds no block whose
    /// end would be past it, and is not admitted at all.
    #[test]
    fn a_range_ending_past_u64_max_is_in_no_chunk() {
        let length = 0x80_0000;
        let chunk = Chunk {
            logical: u64::MAX - length,
            length,
            flags: 0,
            stripes: Vec::new(),
        };
        assert!(!chunk_fits(&chunk));
        let aligned = Chunk {
            logical: u64::MAX - length - 4095,
            ..chunk.clone()
        };
        assert!(chunk_fits(&aligned));
        let node = u64::from(NODESIZE);
        assert!(chunk_holds(&chunk, chunk.logical, node));
        assert!(chunk_holds(&chunk, u64::MAX - node, node));
        assert!(!chunk_holds(&chunk, 0xffff_ffff_ffff_f000, node));
        assert!(!chunk_holds(&chunk, chunk.logical - 1, 1));
    }
}
