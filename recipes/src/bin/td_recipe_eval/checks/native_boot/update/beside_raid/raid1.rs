//! Two disk images that together hold one Btrfs filesystem with data and
//! metadata in RAID1, as a person's old system left them.
//!
//! td-btrfs makes a filesystem on one device only, with its metadata twice
//! on it. This turns such an image into two members: the second starts as a
//! copy of the first, so both hold every byte of each block group's first
//! copy at one offset, and the trees that say where things are then name
//! that offset on both members. td-btrfs knows crc32c only, so another
//! checksum is put into every tree block, every data checksum and the
//! superblocks. An older system's filesystem has neither the tree of block
//! groups nor that of free space; both are taken out again. The guest's
//! kernel, which refuses a device, a chunk or a device extent that does not
//! fit the others, is the judge.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use td_engine::allocation::{self, Alloc};
use td_engine::gpt;

type Result<T> = std::result::Result<T, String>;

/// What the filesystem takes of each member.
pub(super) const BYTES: u64 = 1 << 30;
/// Each disk: large enough that the wizard offers it.
const DISK: u64 = 8 << 30;
const SECTOR: u64 = 512;
/// Where a partition starts.
const START: u64 = 1 << 20;

const NODE: usize = 16384;
const HEADER: usize = 101;
const ITEM: usize = 25;
const SUPER: usize = 4096;
/// What one checksum of data covers.
const DATA: usize = 4096;
/// The superblock's copies that a device of `BYTES` holds.
const SUPERS: &[u64] = &[64 << 10, 64 << 20];
const SYSTEM_CHUNKS: usize = 811;
const BACKUP_ROOT: usize = SYSTEM_CHUNKS + 2048;
/// The generation of the free space cache in files, zero without one.
const CACHE_GENERATION: usize = 555;
const NO_HOLES: u64 = 1 << 9;

const EXTENT_TREE: u64 = 2;
const DEV_TREE: u64 = 4;
const FS_TREE: u64 = 5;
const CSUM_TREE: u64 = 7;
const FREE_SPACE_TREE: u64 = 10;
const BLOCK_GROUP_TREE: u64 = 11;
/// The object of the root tree's items that name each cached block group.
const CACHES: u64 = 11u64.wrapping_neg();
const INODE_ITEM: u8 = 1;
const EXTENT_CSUM: u8 = 128;
const ROOT_ITEM: u8 = 132;
const METADATA_ITEM: u8 = 169;
const BLOCK_GROUP: u8 = 192;
const DEV_EXTENT: u8 = 204;
const DEV_ITEM: u8 = 216;
const CHUNK: u8 = 228;
const PERSISTENT: u8 = 249;
const DUP: u64 = 1 << 5;
const RAID1: u64 = 1 << 4;
/// The installed system's first user, whom td-login gives this UID and GID.
const OWNER: u32 = 1000;
/// The second member's own UUID.
const SECOND: [u8; 16] = [0x2d; 16];

/// How the members lie on their disks.
#[derive(Clone, Copy, Debug)]
pub(super) enum Layout {
    Whole,
    /// Each in its disk's one partition.
    Partitioned,
}

/// Where the filesystem says what is free.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Space {
    /// In a tree, with the block groups in one of their own.
    Tree,
    /// In a cache file for each block group, which the first kernel that
    /// writes to it makes; the block groups are among the extents.
    Cache,
}

/// What the filesystem's blocks and data are sealed with.
#[derive(Clone, Copy, Debug)]
pub(super) enum Sums {
    Crc32c,
    Xxhash64,
}

impl Sums {
    /// The kernel's name for it.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Crc32c => "crc32c",
            Self::Xxhash64 => "xxhash64",
        }
    }

    fn kind(self) -> u16 {
        match self {
            Self::Crc32c => 0,
            Self::Xxhash64 => 1,
        }
    }

    /// As the first bytes of a block's checksum field, zeros behind it.
    fn of(self, bytes: &[u8]) -> [u8; 8] {
        match self {
            Self::Crc32c => u64::from(crc32c(bytes)),
            Self::Xxhash64 => xxhash64(bytes),
        }
        .to_le_bytes()
    }
}

/// XXH64 with seed 0.
fn xxhash64(bytes: &[u8]) -> u64 {
    const P: [u64; 5] = [
        0x9e37_79b1_85eb_ca87,
        0xc2b2_ae3d_27d4_eb4f,
        0x1656_67b1_9e37_79f9,
        0x85eb_ca77_c2b2_ae63,
        0x27d4_eb2f_1656_67c5,
    ];
    let [p1, p2, p3, p4, p5] = P;
    let round = |lane: u64, word: u64| {
        let lane = lane.wrapping_add(word.wrapping_mul(p2));
        lane.rotate_left(31).wrapping_mul(p1)
    };
    let mix = |hash: u64, part: u64, bits: u32, by: u64, plus: u64| {
        let hash = (hash ^ part).rotate_left(bits);
        hash.wrapping_mul(by).wrapping_add(plus)
    };
    let (stripes, rest) = bytes.as_chunks::<32>();
    let mut hash = p5;
    if !stripes.is_empty() {
        let mut lanes = [p1.wrapping_add(p2), p2, 0, p1.wrapping_neg()];
        for stripe in stripes {
            for (lane, word) in lanes.iter_mut().zip(stripe.as_chunks().0) {
                *lane = round(*lane, u64::from_le_bytes(*word));
            }
        }
        let turned = lanes.iter().zip([1, 7, 12, 18]);
        hash = turned.fold(0, |sum: u64, (lane, bits)| {
            sum.wrapping_add(lane.rotate_left(bits))
        });
        for lane in lanes {
            hash = mix(hash, round(0, lane), 0, p1, p4);
        }
    }
    hash = hash.wrapping_add(bytes.len() as u64);
    let (words, rest) = rest.as_chunks();
    for word in words {
        hash = mix(hash, round(0, u64::from_le_bytes(*word)), 27, p1, p4);
    }
    let (halves, rest) = rest.as_chunks();
    for half in halves {
        let half = u64::from(u32::from_le_bytes(*half));
        hash = mix(hash, half.wrapping_mul(p1), 23, p2, p3);
    }
    for byte in rest {
        hash = mix(hash, u64::from(*byte).wrapping_mul(p5), 11, p1, 0);
    }
    hash = (hash ^ (hash >> 33)).wrapping_mul(p2);
    hash = (hash ^ (hash >> 29)).wrapping_mul(p3);
    hash ^ (hash >> 32)
}

fn crc32c(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |crc: u32, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0x82f6_3b78 & 0u32.wrapping_sub(crc & 1))
        })
    })
}

fn seal(block: &mut [u8], sums: Sums) -> Result<()> {
    let sum = sums.of(block.get(32..).ok_or("a short block")?);
    put(block, 0, &[0; 32])?;
    put(block, 0, &sum)
}

fn read_at(file: &File, bytes: &mut [u8], at: u64) -> Result<()> {
    file.read_exact_at(bytes, at)
        .map_err(|e| format!("read the filesystem at {at}: {e}"))
}

fn field<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N]> {
    bytes
        .get(at..)
        .and_then(|rest| rest.first_chunk())
        .copied()
        .ok_or_else(|| format!("the filesystem has no {N} bytes at {at}"))
}

fn long(bytes: &[u8], at: usize) -> Result<u64> {
    field(bytes, at).map(u64::from_le_bytes)
}

fn put(bytes: &mut [u8], at: usize, value: &[u8]) -> Result<()> {
    bytes
        .get_mut(at..)
        .and_then(|rest| rest.get_mut(..value.len()))
        .ok_or_else(|| format!("the filesystem has no {} bytes at {at}", value.len()))?
        .copy_from_slice(value);
    Ok(())
}

/// A key in the order the trees keep: object, kind, offset.
type Key = (u64, u8, u64);

fn key(bytes: &[u8], at: usize) -> Result<Key> {
    let [kind] = field(bytes, at + 8)?;
    Ok((long(bytes, at)?, kind, long(bytes, at + 9)?))
}

/// A tree that is one leaf, which every tree here is.
struct Leaf {
    header: [u8; HEADER],
    items: Vec<(Key, Vec<u8>)>,
}

impl Leaf {
    fn read(file: &File, at: u64, sums: Sums) -> Result<Self> {
        let mut block = vec![0; NODE];
        read_at(file, &mut block, at)?;
        let mut sealed = block.clone();
        seal(&mut sealed, sums)?;
        let header: [u8; HEADER] = field(&block, 0)?;
        if sealed != block || header.last() != Some(&0) {
            return Err(format!("no leaf of a tree at {at}"));
        }
        let count = u32::from_le_bytes(field(&header, 96)?);
        let items = (0..count as usize)
            .map(|index| {
                let at = HEADER + index * ITEM;
                let start = HEADER + u32::from_le_bytes(field(&block, at + 17)?) as usize;
                let length = u32::from_le_bytes(field(&block, at + 21)?) as usize;
                let data = block
                    .get(start..start.saturating_add(length))
                    .ok_or("an item outside its leaf")?;
                Ok((key(&block, at)?, data.to_vec()))
            })
            .collect::<Result<_>>()?;
        Ok(Self { header, items })
    }

    fn block(&mut self, sums: Sums) -> Result<Vec<u8>> {
        self.items.sort_by_key(|(key, _)| *key);
        let mut block = vec![0; NODE];
        put(&mut block, 0, &self.header)?;
        put(&mut block, 96, &(self.items.len() as u32).to_le_bytes())?;
        let mut end = NODE;
        for (index, ((object, kind, offset), data)) in self.items.iter().enumerate() {
            let at = HEADER + index * ITEM;
            end = end
                .checked_sub(data.len())
                .filter(|end| *end >= at + ITEM)
                .ok_or("a leaf overflows")?;
            put(&mut block, at, &object.to_le_bytes())?;
            put(&mut block, at + 8, &[*kind])?;
            put(&mut block, at + 9, &offset.to_le_bytes())?;
            put(&mut block, at + 17, &((end - HEADER) as u32).to_le_bytes())?;
            put(&mut block, at + 21, &(data.len() as u32).to_le_bytes())?;
            put(&mut block, end, data)?;
        }
        seal(&mut block, sums)?;
        Ok(block)
    }
}

/// A block group: where it is for the trees, and on both members.
struct Group {
    logical: u64,
    length: u64,
    offset: u64,
}

/// A chunk item of one device made RAID1 over both at its first offset.
fn mirror(logical: u64, item: &mut Vec<u8>, first: &[u8; 16]) -> Result<Group> {
    let group = Group {
        logical,
        length: long(item, 0)?,
        offset: long(item, 56)?,
    };
    let flags = long(item, 24)? & !DUP | RAID1;
    item.truncate(48);
    put(item, 24, &flags.to_le_bytes())?;
    put(item, 44, &2u16.to_le_bytes())?;
    for (device, uuid) in [(1u64, first), (2, &SECOND)] {
        item.extend(device.to_le_bytes());
        item.extend(group.offset.to_le_bytes());
        item.extend(uuid);
    }
    Ok(group)
}

/// Give every file to `OWNER` with the usual modes: td-btrfs takes both from
/// the account and umask that run the check.
fn own(files: &mut Leaf) -> Result<()> {
    for ((_, kind, _), item) in &mut files.items {
        if *kind == INODE_ITEM {
            let mode = u32::from_le_bytes(field(item, 52)?) & 0o170_000;
            let mode = mode | if mode == 0o040_000 { 0o755 } else { 0o644 };
            for (at, value) in [(44, OWNER), (48, OWNER), (52, mode)] {
                put(item, at, &value.to_le_bytes())?;
            }
        }
    }
    Ok(())
}

/// Give every data sector its xxhash64 for td-btrfs's crc32c. `read` fills
/// its buffer from a logical address.
fn resum(tree: &mut Leaf, read: impl Fn(u64, &mut [u8]) -> Result<()>) -> Result<()> {
    for ((_, kind, logical), item) in &mut tree.items {
        (*kind == EXTENT_CSUM)
            .then_some(())
            .ok_or("the checksum tree holds something else")?;
        let (sums, rest) = item.as_chunks::<4>();
        if !rest.is_empty() {
            return Err("a checksum item ends inside a checksum".into());
        }
        let mut told = vec![0; item.len() * 2];
        let sums = sums.iter().zip(told.as_chunks_mut().0);
        for (at, (old, new)) in (*logical..).step_by(DATA).zip(sums) {
            let mut sector = [0; DATA];
            read(at, &mut sector)?;
            (crc32c(&sector).to_le_bytes() == *old)
                .then_some(())
                .ok_or("a data sector fails its checksum")?;
            *new = xxhash64(&sector).to_le_bytes();
        }
        *item = told;
    }
    Ok(())
}

/// Give the second member the device extents of the first, without the
/// second copies that the one device held.
fn extents(tree: &mut Leaf, groups: &[Group]) {
    tree.items.retain(|((_, kind, offset), _)| {
        *kind != DEV_EXTENT || groups.iter().any(|group| group.offset == *offset)
    });
    let twins: Vec<_> = tree
        .items
        .iter()
        .filter_map(|((object, kind, offset), item)| match *kind {
            DEV_EXTENT => Some(((2, DEV_EXTENT, *offset), item.clone())),
            PERSISTENT => Some(((*object, PERSISTENT, 2), item.clone())),
            _ => None,
        })
        .collect();
    tree.items.extend(twins);
}

fn profiles(tree: &mut Leaf) -> Result<()> {
    for ((_, kind, _), item) in &mut tree.items {
        if *kind == BLOCK_GROUP {
            let flags = long(item, 16)? & !DUP | RAID1;
            put(item, 16, &flags.to_le_bytes())?;
        }
    }
    Ok(())
}

/// A tree by its number, with where its one leaf is for the trees.
type Tree = (u64, u64, Leaf);

/// Take the trees of block groups and of free space out, as if the
/// filesystem were made before there were any.
fn age(trees: &mut Vec<Tree>, roots: &mut Leaf, block: &mut [u8]) -> Result<()> {
    let newer = |tree: u64| matches!(tree, FREE_SPACE_TREE | BLOCK_GROUP_TREE);
    roots
        .items
        .retain(|((tree, kind, _), _)| *kind != ROOT_ITEM || !newer(*tree));
    let mut take = |tree: u64| {
        let index = trees.iter().position(|(number, ..)| *number == tree);
        index
            .map(|index| trees.remove(index))
            .ok_or("no tree of block groups or none of free space")
    };
    let (_, space, _) = take(FREE_SPACE_TREE)?;
    let (_, place, Leaf { items: groups, .. }) = take(BLOCK_GROUP_TREE)?;
    let mut groups = groups;
    let freed = [space, place];
    for ((start, _, length), item) in &mut groups {
        let gone = freed.iter().filter(|at| {
            at.checked_sub(*start)
                .is_some_and(|within| within < *length)
        });
        let used = (long(item, 0)?.checked_sub(gone.count() as u64 * NODE as u64))
            .ok_or("a block group holds more than it uses")?;
        put(item, 0, &used.to_le_bytes())?;
    }
    let (.., extents) = trees
        .iter_mut()
        .find(|(number, ..)| *number == EXTENT_TREE)
        .ok_or("no tree of extents")?;
    let before = extents.items.len();
    extents
        .items
        .retain(|((at, kind, _), _)| *kind != METADATA_ITEM || !freed.contains(at));
    if extents.items.len() + freed.len() != before {
        return Err("a tree's block is no extent".into());
    }
    for group in groups {
        allocation::push_in(&Alloc::UNLIMITED, &mut extents.items, group)
            .map_err(|_| String::new())?;
    }
    let used = long(block, 120)?.saturating_sub(freed.len() as u64 * NODE as u64);
    let features = long(block, 188)? & !NO_HOLES;
    let generation = long(block, 72)?;
    for (at, value) in [
        (120, used),
        (180, 0),
        (188, features),
        (CACHE_GENERATION, generation),
    ] {
        put(block, at, &value.to_le_bytes())?;
    }
    Ok(())
}

/// How many block groups have their free space in a cache file on this
/// member, by its superblock and its root tree.
pub(super) fn cached(member: &Path, sums: Sums) -> Result<usize> {
    let file = File::open(member).map_err(|_| "a member does not open")?;
    let mut block = [0; SUPER];
    read_at(&file, &mut block, 64 << 10)?;
    if long(&block, 180)? != 0 || long(&block, CACHE_GENERATION)? != long(&block, 72)? {
        return Err("the filesystem does not keep its free space in files".into());
    }
    let device = long(&block, 201)?;
    // Where a chunk with this item has `logical` on this member.
    let place = |start: u64, item: &[u8], logical: u64| -> Result<Option<u64>> {
        let within = logical.checked_sub(start);
        let Some(within) = within.filter(|within| long(item, 0).is_ok_and(|all| *within < all))
        else {
            return Ok(None);
        };
        for at in [48, 80] {
            if long(item, at)? == device {
                return Ok(Some(long(item, at + 8)? + within));
            }
        }
        Err("a chunk is not on both members".into())
    };
    let (_, _, start) = key(&block, SYSTEM_CHUNKS)?;
    let system = block.get(SYSTEM_CHUNKS + 17..).ok_or("no system chunk")?;
    let at = place(start, system, long(&block, 88)?)?.ok_or("the chunk tree is elsewhere")?;
    let root = long(&block, 80)?;
    for ((_, kind, start), item) in &Leaf::read(&file, at, sums)?.items {
        if *kind != CHUNK {
            continue;
        }
        if let Some(at) = place(*start, item, root)? {
            let roots = Leaf::read(&file, at, sums)?;
            let caches = roots.items.iter();
            return Ok(caches
                .filter(|((object, kind, _), _)| (*object, *kind) == (CACHES, 0))
                .count());
        }
    }
    Err("no chunk holds the root tree".into())
}

/// Make the two members out of a filesystem on `first` and its copy.
fn split(first: &File, second: &File, sums: Sums, space: Space) -> Result<()> {
    let mut block = vec![0; SUPER];
    read_at(first, &mut block, 64 << 10)?;
    let mut sealed = block.clone();
    seal(&mut sealed, Sums::Crc32c)?;
    if sealed != block || long(&block, 136)? != 1 || long(&block, 112)? != BYTES {
        return Err("not the filesystem that was made".into());
    }
    let uuid: [u8; 16] = field(&block, 201 + 66)?;

    // The superblock names the one system group, in which the chunk tree is.
    let length = u32::from_le_bytes(field(&block, 160)?) as usize;
    let (_, _, logical) = key(&block, SYSTEM_CHUNKS)?;
    let mut system = block
        .get(SYSTEM_CHUNKS + 17..SYSTEM_CHUNKS + length)
        .ok_or("no system chunk")?
        .to_vec();
    let group = mirror(logical, &mut system, &uuid)?;
    if system.len() + 17 != length {
        return Err("more than one system chunk".into());
    }
    put(&mut block, SYSTEM_CHUNKS + 17, &system)?;
    let place = |groups: &[Group], logical: u64| {
        groups
            .iter()
            .find_map(|group| {
                let within = logical.checked_sub(group.logical)?;
                (within < group.length).then_some(group.offset + within)
            })
            .ok_or_else(|| format!("no block group holds {logical}"))
    };
    let at = place(&[group], long(&block, 88)?)?;
    let mut chunks = Leaf::read(first, at, Sums::Crc32c)?;
    let mut groups = Vec::new();
    for ((_, kind, offset), item) in &mut chunks.items {
        if *kind == CHUNK {
            groups.push(mirror(*offset, item, &uuid)?);
        }
    }
    let used: u64 = groups.iter().map(|group| group.length).sum();
    let mut device = chunks
        .items
        .iter()
        .find(|((_, kind, _), _)| *kind == DEV_ITEM)
        .map(|(_, item)| item.clone())
        .ok_or("no device item")?;
    put(&mut device, 16, &used.to_le_bytes())?;
    let mut other = device.clone();
    put(&mut other, 0, &2u64.to_le_bytes())?;
    put(&mut other, 66, &SECOND)?;
    chunks.items.retain(|((_, kind, _), _)| *kind != DEV_ITEM);
    chunks.items.push(((1, DEV_ITEM, 1), device.clone()));
    chunks.items.push(((1, DEV_ITEM, 2), other.clone()));
    let chunks = (at, chunks.block(sums)?);
    let at = place(&groups, long(&block, 80)?)?;
    let mut roots = Leaf::read(first, at, Sums::Crc32c)?;
    let mut trees: Vec<Tree> = Vec::new();
    for ((tree, kind, _), item) in &roots.items {
        if *kind == ROOT_ITEM {
            let logical = long(item, 176)?;
            let leaf = Leaf::read(first, place(&groups, logical)?, Sums::Crc32c)?;
            allocation::push_in(&Alloc::UNLIMITED, &mut trees, (*tree, logical, leaf))
                .map_err(|_| String::new())?;
        }
    }
    if space == Space::Cache {
        age(&mut trees, &mut roots, &mut block)?;
    }
    let mut blocks = vec![chunks, (at, roots.block(sums)?)];

    for (tree, logical, mut leaf) in trees {
        let at = place(&groups, logical)?;
        match tree {
            DEV_TREE => extents(&mut leaf, &groups),
            EXTENT_TREE | BLOCK_GROUP_TREE => profiles(&mut leaf)?,
            FS_TREE => own(&mut leaf)?,
            CSUM_TREE if matches!(sums, Sums::Xxhash64) => {
                resum(&mut leaf, |logical, sector| {
                    read_at(first, sector, place(&groups, logical)?)
                })?;
            }
            _ => {}
        }
        blocks.push((at, leaf.block(sums)?));
    }

    put(&mut block, 196, &sums.kind().to_le_bytes())?;
    for (at, count) in [(112, 2 * BYTES), (136, 2)] {
        put(&mut block, at, &count.to_le_bytes())?;
    }
    for (at, count) in [(96, 2 * BYTES), (112, 2)] {
        put(&mut block, BACKUP_ROOT + at, &count.to_le_bytes())?;
    }
    for (file, device) in [(first, device), (second, other)] {
        let write = |bytes: &[u8], at: u64| {
            file.write_all_at(bytes, at)
                .map_err(|e| format!("write a member: {e}"))
        };
        for (at, leaf) in &blocks {
            write(leaf, *at)?;
        }
        put(&mut block, 201, &device)?;
        for at in SUPERS {
            put(&mut block, 48, &at.to_le_bytes())?;
            seal(&mut block, sums)?;
            write(&block, *at)?;
        }
        file.sync_all().map_err(|e| format!("sync a member: {e}"))?;
    }
    Ok(())
}

/// The member in `image` as the one partition of a new disk, whose GPT has
/// identities of its own by `number`.
fn partition(image: &Path, disk: &Path, number: u8) -> Result<()> {
    let sectors = DISK / SECTOR;
    let table = gpt::build(&gpt::Layout {
        sector_size: SECTOR,
        disk_sectors: sectors,
        disk_guid: gpt::Guid([0x40 + number; 16]),
        align_sectors: START / SECTOR,
        partitions: vec![gpt::Partition {
            type_guid: gpt::TYPE_LINUX_FS,
            unique_guid: gpt::Guid([0x70 + number; 16]),
            start_lba: START / SECTOR,
            end_lba: (START + BYTES) / SECTOR - 1,
            attributes: 0,
            name: "raid".into(),
        }],
    })?;
    let copy = || -> std::io::Result<()> {
        let from = File::open(image)?;
        let to = File::create_new(disk)?;
        to.set_len(sectors * SECTOR)?;
        to.write_all_at(&table.primary, table.primary_offset)?;
        to.write_all_at(&table.backup, table.backup_offset)?;
        let mut part = vec![0; 1 << 20];
        for at in (0..BYTES).step_by(part.len()) {
            from.read_exact_at(&mut part, at)?;
            if part.iter().any(|byte| *byte != 0) {
                to.write_all_at(&part, START + at)?;
            }
        }
        to.sync_all()
    };
    copy().map_err(|e| format!("make a partitioned disk: {e}"))
}

/// The two disks in `dir`, which hold the files in `files`.
pub(super) fn make(
    mkfs: &Path,
    uuid: &str,
    files: &Path,
    dir: &Path,
    layout: Layout,
    (sums, space): (Sums, Space),
) -> Result<Vec<PathBuf>> {
    let members = [dir.join("member-1.img"), dir.join("member-2.img")];
    let [first, second] = &members;
    File::create_new(first)
        .and_then(|file| file.set_len(BYTES))
        .map_err(|e| format!("create {}: {e}", first.display()))?;
    let made = Command::new(mkfs)
        .args(["-q", "-U", uuid, "-L", "raid", "-b"])
        .arg(BYTES.to_string())
        .arg("-r")
        .arg(files)
        .arg(first)
        .output()
        .map_err(|e| format!("run {}: {e}", mkfs.display()))?;
    if !made.status.success() {
        return Err(format!(
            "make the filesystem: {}",
            String::from_utf8_lossy(&made.stderr)
        ));
    }
    fs::copy(first, second).map_err(|e| format!("copy the first member: {e}"))?;
    let open = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("open {}: {e}", path.display()))
    };
    split(&open(first)?, &open(second)?, sums, space)?;
    match layout {
        Layout::Whole => {
            for member in &members {
                open(member)?
                    .set_len(DISK)
                    .map_err(|e| format!("lengthen {}: {e}", member.display()))?;
            }
            Ok(members.into())
        }
        Layout::Partitioned => members
            .iter()
            .zip(1..)
            .map(|(member, number)| {
                let disk = dir.join(format!("disk-{number}.img"));
                partition(member, &disk, number)?;
                fs::remove_file(member).map_err(|e| format!("remove a member: {e}"))?;
                Ok(disk)
            })
            .collect(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn both_checksums_match_published_values() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        // xxHash's XSUM_XXH64_testdata over the buffer its sanity test fills.
        let mut state = 0x9e37_79b1u64;
        let data: Vec<u8> = (0..4064)
            .map(|_| {
                let byte = (state >> 56) as u8;
                state = state.wrapping_mul(0x9e37_79b1_85eb_ca8d);
                byte
            })
            .collect();
        for (length, sum) in [(14, 0x8282_dcc4_994e_35c8), (4064, 0x2d35_94f5_da50_cb02)] {
            assert_eq!(xxhash64(data.get(..length).unwrap()), sum);
        }
    }

    #[test]
    fn data_checksums_are_made_anew_from_the_data() {
        let read = |at: u64, sector: &mut [u8]| {
            sector.fill((at >> 12) as u8);
            Ok(())
        };
        let old = |first: u8| [first, first + 1].map(|byte| crc32c(&[byte; DATA]).to_le_bytes());
        let mut tree = Leaf {
            header: [0; HEADER],
            items: vec![((0, EXTENT_CSUM, 7 << 12), old(7).as_flattened().into())],
        };
        resum(&mut tree, read).unwrap();
        let new = [7u8, 8].map(|byte| xxhash64(&[byte; DATA]).to_le_bytes());
        let new = new.as_flattened().into();
        assert_eq!(tree.items, [((0, EXTENT_CSUM, 7 << 12), new)]);
        tree.items = vec![((0, EXTENT_CSUM, 6 << 12), old(7).as_flattened().into())];
        assert!(resum(&mut tree, read).is_err());
        let mut short = old(7).as_flattened().to_vec();
        short.pop();
        tree.items = vec![((0, EXTENT_CSUM, 7 << 12), short)];
        assert!(resum(&mut tree, read).is_err());
    }

    #[test]
    fn a_leaf_comes_back_as_it_was_written() {
        let dir = super::super::super::super::release_delivery::fixture_temp::TempDir::new(
            "td-raid-leaf",
        )
        .unwrap();
        let mut leaf = Leaf {
            header: [0; HEADER],
            items: vec![((2, 1, 0), vec![7; 9]), ((1, 9, 5), vec![3; 40])],
        };
        let path = dir.path().join("leaf");
        fs::write(&path, leaf.block(Sums::Crc32c).unwrap()).unwrap();
        let read = Leaf::read(&File::open(&path).unwrap(), 0, Sums::Crc32c).unwrap();
        assert_eq!(
            read.items,
            [((1, 9, 5), vec![3; 40]), ((2, 1, 0), vec![7; 9])]
        );
    }

    #[test]
    fn an_older_filesystem_has_its_block_groups_among_the_extents() {
        let node = NODE as u64;
        let leaf = |items| Leaf {
            header: [0; HEADER],
            items,
        };
        let group = |used: u64| [used.to_le_bytes(), [0; 8], [0; 8]].concat();
        let root = |tree| ((tree, ROOT_ITEM, 0), vec![0; 4]);
        let mut trees = vec![
            (
                EXTENT_TREE,
                0,
                leaf(vec![
                    ((0, METADATA_ITEM, 0), vec![1]),
                    ((node, METADATA_ITEM, 0), vec![2]),
                    ((2 * node, METADATA_ITEM, 0), vec![3]),
                ]),
            ),
            (FREE_SPACE_TREE, node, leaf(vec![((0, 198, 9), vec![])])),
            (
                BLOCK_GROUP_TREE,
                2 * node,
                leaf(vec![
                    ((0, BLOCK_GROUP, 8 * node), group(3 * node)),
                    ((8 * node, BLOCK_GROUP, 8 * node), group(5)),
                ]),
            ),
        ];
        let mut roots = leaf([2, 10, 11].map(root).into());
        let mut block = vec![0; SUPER];
        for (at, value) in [(72, 7), (120, 3 * node + 5), (180, 11), (188, 0x361)] {
            put(&mut block, at, &u64::to_le_bytes(value)).unwrap();
        }
        age(&mut trees, &mut roots, &mut block).unwrap();
        let [(EXTENT_TREE, 0, extents)] = trees.as_slice() else {
            panic!("other trees are left");
        };
        assert_eq!(
            extents.items,
            [
                ((0, METADATA_ITEM, 0), vec![1]),
                ((0, BLOCK_GROUP, 8 * node), group(node)),
                ((8 * node, BLOCK_GROUP, 8 * node), group(5)),
            ]
        );
        assert_eq!(roots.items, [root(EXTENT_TREE)]);
        for (at, value) in [
            (120, node + 5),
            (180, 0),
            (188, 0x161),
            (CACHE_GENERATION, 7),
        ] {
            assert_eq!(long(&block, at).unwrap(), value, "{at}");
        }
        assert!(age(&mut trees, &mut roots, &mut block).is_err());
    }

    /// Whoever ran the check, and under whatever umask.
    #[test]
    fn the_files_are_the_installed_users() {
        let inode = |mode: u32| {
            let mut item = vec![0; 160];
            put(&mut item, 44, &98_304u32.to_le_bytes()).unwrap();
            put(&mut item, 48, &98_304u32.to_le_bytes()).unwrap();
            put(&mut item, 52, &mode.to_le_bytes()).unwrap();
            item
        };
        let mut files = Leaf {
            header: [0; HEADER],
            items: vec![
                ((256, INODE_ITEM, 0), inode(0o040_700)),
                ((257, INODE_ITEM, 0), inode(0o100_600)),
                ((257, 12, 256), vec![9; 14]),
            ],
        };
        own(&mut files).unwrap();
        let told: Vec<_> = files
            .items
            .iter()
            .filter(|((_, kind, _), _)| *kind == INODE_ITEM)
            .map(|(_, item)| [44, 48, 52].map(|at| u32::from_le_bytes(field(item, at).unwrap())))
            .collect();
        assert_eq!(told, [[1000, 1000, 0o040_755], [1000, 1000, 0o100_644]]);
        assert_eq!(files.items.last().unwrap().1, [9; 14]);
    }

    #[test]
    fn a_chunk_is_named_on_both_members() {
        let mut item = vec![0; 48 + 2 * 32];
        put(&mut item, 0, &4096u64.to_le_bytes()).unwrap();
        put(&mut item, 24, &(DUP | 4).to_le_bytes()).unwrap();
        put(&mut item, 56, &(1u64 << 20).to_le_bytes()).unwrap();
        let group = mirror(77, &mut item, &[1; 16]).unwrap();
        assert_eq!(
            (group.logical, group.length, group.offset),
            (77, 4096, 1 << 20)
        );
        assert_eq!(long(&item, 24).unwrap(), RAID1 | 4);
        assert_eq!((long(&item, 48).unwrap(), long(&item, 80).unwrap()), (1, 2));
        assert_eq!(
            (long(&item, 56).unwrap(), long(&item, 88).unwrap()),
            (1 << 20, 1 << 20)
        );
        assert_eq!(item.len(), 48 + 2 * 32);
    }
}
