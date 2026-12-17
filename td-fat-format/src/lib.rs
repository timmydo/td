//! On-disk FAT32 structures for the ESP layout in td-fat/DESIGN.md.
#![no_std]
#![forbid(unsafe_code)]

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Space { needed: u32, available: u32 },
    Volume(&'static str),
    Damaged(&'static str),
    Foreign(&'static str),
    Input(&'static str),
}

type Result<T> = core::result::Result<T, Error>;

/// The four names an update touches, as 11-byte short-name fields.
pub const KERNEL: [u8; 11] = *b"BOOTX64 EFI";
pub const INITRD: [u8; 11] = *b"INITRD     ";
pub const STAGED_KERNEL: [u8; 11] = *b"BOOTX64 NEW";
pub const STAGED_INITRD: [u8; 11] = *b"INITRD  NEW";
pub const EFI_DIR: [u8; 11] = *b"EFI        ";
pub const BOOT_DIR: [u8; 11] = *b"BOOT       ";
pub const DOT: [u8; 11] = *b".          ";
pub const DOTDOT: [u8; 11] = *b"..         ";

/// FAT32's floor: below it a volume is FAT16 whatever its BPB says.
pub const MIN_CLUSTERS: u32 = 65_525;
/// td-fat's ceiling, which bounds the two FATs it holds (4 MiB each) and its
/// reachability map. td's 512 MiB ESP has about 65 536.
pub const MAX_CLUSTERS: u32 = 1 << 20;
/// Directory nesting walked below the root.
pub const MAX_DEPTH: usize = 8;
/// Directory entries walked in all, deleted and long-name ones included.
pub const MAX_ENTRIES: usize = 1 << 16;
/// The largest cluster FAT allows.
pub const MAX_CLUSTER_BYTES: u32 = 32 * 1024;

pub const ENTRY: usize = 32;
/// Every entry an update writes lies in the directory's first 512 bytes,
/// the smallest logical sector a device has, so a commit's one changed unit
/// is whole on power loss whatever sector size the BPB claims.
const ATOMIC_ENTRIES: usize = 512 / ENTRY;
const MASK: u32 = 0x0fff_ffff;
pub const BAD: u32 = 0x0fff_fff7;
const EOC_MIN: u32 = 0x0fff_fff8;
pub const EOC: u32 = 0x0fff_ffff;
const ATTR_VOLUME: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LONG_NAME: u8 = 0x0f;
/// The attribute bits a long-name entry's test reads: an entry is one only
/// when these are exactly `ATTR_LONG_NAME`, so a directory or archive bit
/// beside the low four leaves it to `kind`, which calls it damage.
const ATTR_LONG_NAME_MASK: u8 = 0x3f;
pub const DELETED: u8 = 0xe5;
pub const END: u8 = 0x00;
/// 1980-01-01, the write date td's layout gives every entry
/// (`engine/src/fat.rs`'s `FAT_EPOCH_DATE`).
const FAT_EPOCH_DATE: u16 = 0x0021;
pub const FSINFO_SECTOR: u32 = 1;
pub const BACKUP_BOOT_SECTOR: u32 = 6;
pub const FSINFO_UNKNOWN: u32 = 0xffff_ffff;

/// One file entry of `EFI/BOOT`'s first sector.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileEntry {
    /// Index of the 32-byte entry within the first sector.
    pub index: usize,
    pub first_cluster: u32,
    pub size: u32,
}

/// A kernel and initramfs pair.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Pair {
    pub kernel: FileEntry,
    pub initrd: FileEntry,
}

#[derive(Clone, Copy, Debug)]
pub struct Geometry {
    bps: u32,
    spc: u32,
    reserved: u32,
    fat_sectors: u32,
    clusters: u32,
    root: u32,
}

impl Geometry {
    pub fn cluster_bytes(&self) -> u32 {
        self.bps.saturating_mul(self.spc)
    }

    /// Offset of the FAT `which` (0 or 1) from the volume's start.
    pub fn fat_offset(&self, which: u32) -> Option<u64> {
        u64::from(self.reserved)
            .checked_add(u64::from(which).checked_mul(u64::from(self.fat_sectors))?)?
            .checked_mul(u64::from(self.bps))
    }

    pub fn cluster_offset(&self, cluster: u32) -> Option<u64> {
        let index = cluster.checked_sub(2)?;
        if index >= self.clusters {
            return None;
        }
        u64::from(self.reserved)
            .checked_add(u64::from(self.fat_sectors).checked_mul(2)?)?
            .checked_mul(u64::from(self.bps))?
            .checked_add(u64::from(index).checked_mul(u64::from(self.cluster_bytes()))?)
    }

    /// Validate the entire chain before exposing any run for I/O. Adjacent
    /// clusters can share a transfer up to one MiB.
    pub fn runs<'a>(&'a self, chain: &'a [u32]) -> Result<impl Iterator<Item = (u64, u64)> + 'a> {
        for &c in chain {
            self.cluster_offset(c)
                .ok_or(Error::Damaged("a cluster lies outside the volume"))?;
        }
        let cb = u64::from(self.cluster_bytes());
        let mut offsets = chain.iter().map(|&c| self.cluster_offset(c)).peekable();
        Ok(core::iter::from_fn(move || {
            let start = offsets.next()??;
            let mut len = cb;
            while let Some(&Some(next)) = offsets.peek() {
                if len.saturating_add(cb) > 1 << 20 || start.checked_add(len) != Some(next) {
                    break;
                }
                offsets.next();
                len += cb;
            }
            Some((start, len))
        }))
    }

    pub fn last_cluster(&self) -> u32 {
        self.clusters.saturating_add(1)
    }

    /// Clusters a file of `len` bytes occupies.
    pub fn clusters_for(&self, len: u64) -> Option<u32> {
        let cb = u64::from(self.cluster_bytes());
        u32::try_from(len.checked_add(cb.checked_sub(1)?)? / cb).ok()
    }

    pub fn bytes_per_sector(&self) -> u32 {
        self.bps
    }
    pub fn cluster_count(&self) -> u32 {
        self.clusters
    }
    pub fn root_cluster(&self) -> u32 {
        self.root
    }

    /// Zero denotes an empty chain. Stop on the first invalid link.
    pub fn chain<'a>(
        &'a self,
        fats: [&'a [u8]; 2],
        first: u32,
    ) -> impl Iterator<Item = Result<u32>> + 'a {
        let mut current = (first != 0).then_some(first);
        let mut visited = 0;
        core::iter::from_fn(move || {
            let c = current.take()?;
            Some(self.next(fats, c, visited).map(|next| {
                current = next;
                visited += 1;
                c
            }))
        })
    }

    /// Verify all named chains against the completed directory walk before
    /// reclassifying any staged cluster as replaceable.
    pub fn mark_boot(
        &self,
        fats: [&[u8]; 2],
        reach: &mut [u8],
        boot: u32,
        pair: Pair,
        staged: Option<Pair>,
    ) -> Result<()> {
        for first in [
            Some(boot),
            Some(pair.kernel.first_cluster),
            Some(pair.initrd.first_cluster),
            staged.map(|p| p.kernel.first_cluster),
            staged.map(|p| p.initrd.first_cluster),
        ]
        .into_iter()
        .flatten()
        {
            let mut reached = true;
            for c in self.chain(fats, first) {
                reached &= reach.get(c? as usize) == Some(&1);
            }
            if !reached {
                return Err(Error::Damaged("the walk did not reach EFI/BOOT"));
            }
        }
        if let Some(pair) = staged {
            for file in [pair.kernel, pair.initrd] {
                for c in self.chain(fats, file.first_cluster) {
                    *reach
                        .get_mut(c? as usize)
                        .ok_or(Error::Damaged("the walk did not reach EFI/BOOT"))? = 2;
                }
            }
        }
        Ok(())
    }

    /// Both copies must agree at every reachable cluster.
    pub fn next(&self, fats: [&[u8]; 2], c: u32, visited: usize) -> Result<Option<u32>> {
        if c < 2 || c > self.last_cluster() {
            return Err(Error::Damaged("a chain leaves the volume"));
        }
        if visited >= self.clusters as usize {
            return Err(Error::Damaged("a chain loops"));
        }
        let [first, second] = fats;
        let next = entry(first, c);
        if entry(second, c) != next {
            return Err(Error::Damaged(
                "the two FATs disagree on a reachable cluster",
            ));
        }
        if next >= EOC_MIN {
            return Ok(None);
        }
        if next == BAD || next < 2 {
            return Err(Error::Damaged("a chain reaches a bad or free cluster"));
        }
        Ok(Some(next))
    }
}

pub fn entry(fat: &[u8], c: u32) -> u32 {
    let at = (c as usize).saturating_mul(4);
    fat.get(at..at.saturating_add(4))
        .and_then(|b| b.try_into().ok())
        .map_or(BAD, u32::from_le_bytes)
        & MASK
}

/// Preserve the reserved high bits of each copy.
pub fn set_entry(fat: &mut [u8], at: usize, value: u32) -> Result<()> {
    let slot = fat
        .get_mut(at..at.saturating_add(4))
        .ok_or(Error::Damaged("a cluster lies outside the FAT"))?;
    let old = u32::from_le_bytes(four(slot)?);
    slot.copy_from_slice(&((old & !MASK) | (value & MASK)).to_le_bytes());
    Ok(())
}

pub fn geometry(head: &[u8; 512], len: u64) -> Result<Geometry> {
    let u16_at = |at: usize| -> Result<u32> {
        Ok(u32::from(u16::from_le_bytes(two(head
            .get(at..at + 2)
            .ok_or(Error::Volume("short boot sector"))?)?)))
    };
    let u32_at = |at: usize| -> Result<u32> {
        Ok(u32::from_le_bytes(four(
            head.get(at..at + 4)
                .ok_or(Error::Volume("short boot sector"))?,
        )?))
    };
    let byte = |at: usize| -> u32 { u32::from(head.get(at).copied().unwrap_or(0)) };
    if !matches!(head.first(), Some(0xeb) | Some(0xe9)) {
        return Err(Error::Volume("no jump at the boot sector's start"));
    }
    if head.get(510..512) != Some(&[0x55, 0xaa][..]) {
        return Err(Error::Volume("no boot sector signature"));
    }
    let bps = u16_at(11)?;
    if !matches!(bps, 512 | 1024 | 2048 | 4096) {
        return Err(Error::Volume("unsupported bytes per sector"));
    }
    let spc = byte(13);
    if spc == 0 || !spc.is_power_of_two() || bps.saturating_mul(spc) > MAX_CLUSTER_BYTES {
        return Err(Error::Volume("unsupported sectors per cluster"));
    }
    let reserved = u16_at(14)?;
    if byte(16) != 2 {
        return Err(Error::Volume("not two FATs"));
    }
    if u16_at(17)? != 0 || u16_at(19)? != 0 || u16_at(22)? != 0 {
        return Err(Error::Volume("FAT12 or FAT16 fields are set"));
    }
    let total = u32_at(32)?;
    let fat_sectors = u32_at(36)?;
    if u16_at(40)? != 0 {
        return Err(Error::Volume("the FATs are not both live"));
    }
    if u16_at(42)? != 0 {
        return Err(Error::Volume("an unknown FAT32 version"));
    }
    let root = u32_at(44)?;
    if u16_at(48)? != FSINFO_SECTOR || u16_at(50)? != BACKUP_BOOT_SECTOR {
        return Err(Error::Volume(
            "FSInfo or the backup boot sector is not where td puts it",
        ));
    }
    if reserved <= BACKUP_BOOT_SECTOR + 1 {
        return Err(Error::Volume("too few reserved sectors"));
    }
    if head.get(82..90) != Some(&b"FAT32   "[..]) {
        return Err(Error::Volume("not labelled FAT32"));
    }
    let bytes = u64::from(total)
        .checked_mul(u64::from(bps))
        .ok_or(Error::Volume("the volume size overflows"))?;
    if total == 0 || bytes > len {
        return Err(Error::Volume("the volume is larger than its partition"));
    }
    let data = total
        .checked_sub(reserved)
        .and_then(|s| s.checked_sub(fat_sectors.checked_mul(2)?))
        .ok_or(Error::Volume("the metadata exceeds the volume"))?;
    let clusters = data / spc;
    if clusters < MIN_CLUSTERS {
        return Err(Error::Volume("too few clusters for FAT32"));
    }
    if clusters > MAX_CLUSTERS {
        return Err(Error::Volume("more clusters than td-fat holds"));
    }
    if u64::from(fat_sectors) * u64::from(bps) / 4 < u64::from(clusters) + 2 {
        return Err(Error::Volume("the FAT cannot address every cluster"));
    }
    if root < 2 || root > clusters + 1 {
        return Err(Error::Volume("the root cluster lies outside the volume"));
    }
    Ok(Geometry {
        bps,
        spc,
        reserved,
        fat_sectors,
        clusters,
        root,
    })
}

pub fn validate_fsinfo(sector: &[u8]) -> Result<()> {
    if sector.get(0..4) != Some(&b"RRaA"[..])
        || sector.get(484..488) != Some(&b"rrAa"[..])
        || sector.get(508..512) != Some(&[0, 0, 0x55, 0xaa][..])
    {
        return Err(Error::Volume("FSInfo's signatures are wrong"));
    }

    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct DirEntry {
    pub name: [u8; 11],
    attr: u8,
    pub first_cluster: u32,
    pub size: u32,
}

/// What a live short-name entry is. One answer serves both the walk and
/// the search for `EFI` and `BOOT`, so a name it finds is always walked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Label,
    Directory,
    File,
}

/// Locate a unique child directory without changing the order in which
/// the caller checks the rest of the volume.
pub fn directory(entries: &[DirEntry], name: [u8; 11]) -> Result<Option<u32>> {
    let mut first = None;
    for e in entries {
        if e.name == name && e.kind()? == Kind::Directory {
            if first.is_some() {
                return Err(Error::Foreign(if name == EFI_DIR {
                    "two EFI directories"
                } else if name == BOOT_DIR {
                    "two BOOT directories"
                } else {
                    "duplicate directory"
                }));
            }
            first = Some(e.first_cluster);
        }
    }
    Ok(first)
}

/// The caller must discard the reachability map on any walk error.
pub fn claim(reach: &mut [u8], chain: &[u32]) -> Result<()> {
    for &c in chain {
        let slot = reach
            .get_mut(c as usize)
            .ok_or(Error::Damaged("a chain leaves the volume"))?;
        if *slot != 0 {
            return Err(Error::Damaged("two entries share a cluster"));
        }
        *slot = 1;
    }
    Ok(())
}

pub enum Child {
    Directory,
    File(u32),
}
impl Child {
    pub fn check(&self, geo: &Geometry, len: usize, depth: usize) -> Result<()> {
        match self {
            Self::Directory if depth > MAX_DEPTH => Err(Error::Volume("directories nest too deep")),
            Self::Directory if len == 0 => Err(Error::Damaged("a directory has no cluster")),
            Self::Directory => Ok(()),
            Self::File(bytes) => {
                let want = geo
                    .clusters_for(u64::from(*bytes))
                    .ok_or(Error::Damaged("a file's size overflows"))?;
                if len != want as usize {
                    return Err(Error::Damaged("a file's chain does not match its size"));
                }
                Ok(())
            }
        }
    }
}

impl DirEntry {
    pub fn child(&self) -> Result<Option<Child>> {
        let kind = self.kind()?;
        if kind == Kind::Label || self.name == DOT || self.name == DOTDOT {
            return Ok(None);
        }
        Ok(Some(if kind == Kind::Directory {
            Child::Directory
        } else {
            Child::File(self.size)
        }))
    }

    pub fn long_name(&self) -> bool {
        self.attr & ATTR_LONG_NAME_MASK == ATTR_LONG_NAME
    }

    /// A volume label is the volume bit alone, perhaps with the archive bit,
    /// and owns no cluster; any other entry with the volume bit is damage.
    pub fn kind(&self) -> Result<Kind> {
        if self.attr & ATTR_VOLUME != 0 {
            if self.attr & !(ATTR_VOLUME | ATTR_ARCHIVE) != 0
                || self.first_cluster != 0
                || self.size != 0
            {
                return Err(Error::Damaged("an entry is a volume label and more"));
            }
            return Ok(Kind::Label);
        }
        if self.attr & ATTR_DIRECTORY != 0 {
            return Ok(Kind::Directory);
        }
        Ok(Kind::File)
    }

    pub fn parse(raw: &[u8]) -> Result<Self> {
        let field = |range: core::ops::Range<usize>| {
            raw.get(range)
                .ok_or(Error::Damaged("a directory entry is short"))
        };
        let mut name = [0u8; 11];
        name.copy_from_slice(field(0..11)?);
        let attr = *field(11..12)?
            .first()
            .ok_or(Error::Damaged("no attribute"))?;
        let hi = u16::from_le_bytes(two(field(20..22)?)?);
        let lo = u16::from_le_bytes(two(field(26..28)?)?);
        let size = u32::from_le_bytes(four(field(28..32)?)?);
        Ok(Self {
            name,
            attr,
            first_cluster: (u32::from(hi) << 16) | u32::from(lo),
            size,
        })
    }
}

pub struct BootSector {
    found: [Option<FileEntry>; 4],
    ended: bool,
}

impl BootSector {
    pub fn parse(sector: &[u8], first: u32, efi: u32) -> Result<Self> {
        if !matches!(sector.len(), 512 | 1024 | 2048 | 4096) {
            return Err(Error::Foreign("invalid directory sector size"));
        }
        let mut ended = false;
        let mut found: [Option<FileEntry>; 4] = [None; 4];
        for (index, raw) in sector.as_chunks::<ENTRY>().0.iter().enumerate() {
            let lead = raw.first().copied().unwrap_or(END);
            if ended {
                if lead != END {
                    return Err(Error::Foreign("an entry follows its end marker"));
                }
                continue;
            }
            if lead == END {
                ended = true;
                continue;
            }
            if index < 2 {
                let e = DirEntry::parse(raw)?;
                let (name, cluster) = if index == 0 {
                    (DOT, first)
                } else {
                    (DOTDOT, efi)
                };
                if e.name != name || e.attr & ATTR_DIRECTORY == 0 || e.first_cluster != cluster {
                    return Err(Error::Foreign("its . and .. are not td's"));
                }
                continue;
            }
            if lead == DELETED {
                continue;
            }
            if index >= ATOMIC_ENTRIES {
                return Err(Error::Foreign("a boot file lies past its first 512 bytes"));
            }
            let e = DirEntry::parse(raw)?;
            let slot = [KERNEL, INITRD, STAGED_KERNEL, STAGED_INITRD]
                .iter()
                .position(|n| *n == e.name)
                .ok_or(Error::Foreign("it holds a file td does not write"))?;
            if e.attr & !ATTR_ARCHIVE != 0 {
                return Err(Error::Foreign("a boot file is not a plain file"));
            }
            if e.size == 0 {
                return Err(Error::Foreign("a boot file is empty"));
            }
            let place = found
                .get_mut(slot)
                .ok_or(Error::Foreign("it holds a file td does not write"))?;
            if place.is_some() {
                return Err(Error::Foreign("a boot file appears twice"));
            }
            *place = Some(FileEntry {
                index,
                first_cluster: e.first_cluster,
                size: e.size,
            });
        }

        Ok(Self { found, ended })
    }

    pub fn finish(self) -> Result<(Pair, Option<Pair>)> {
        let [Some(kernel), Some(initrd), staged_kernel, staged_initrd] = self.found else {
            return Err(Error::Foreign("it lacks BOOTX64.EFI or INITRD"));
        };
        let staged = match (staged_kernel, staged_initrd) {
            (Some(kernel), Some(initrd)) => Some(Pair { kernel, initrd }),
            (None, None) => None,
            _ => return Err(Error::Foreign("it holds half a staged pair")),
        };

        Ok((Pair { kernel, initrd }, staged))
    }

    pub fn check_rest(&mut self, bytes: &[u8]) -> Result<()> {
        if !bytes.len().is_multiple_of(ENTRY) {
            return Err(Error::Foreign("a partial directory entry"));
        }
        for raw in bytes.as_chunks::<ENTRY>().0 {
            let lead = raw.first().copied().unwrap_or(END);
            if self.ended {
                if lead != END {
                    return Err(Error::Foreign("an entry follows its end marker"));
                }
            } else if lead == END {
                self.ended = true;
            } else if lead != DELETED {
                return Err(Error::Foreign("an entry lies past its first sector"));
            }
        }
        Ok(())
    }
}

/// Slots after removal of any previously staged pair.
pub fn staging_slots(sector: &[u8], staged: Option<Pair>) -> Result<(usize, usize)> {
    let mut slots = (2..ATOMIC_ENTRIES.min(sector.len() / ENTRY)).filter(|&index| {
        staged.is_some_and(|pair| index == pair.kernel.index || index == pair.initrd.index)
            || matches!(sector.get(index * ENTRY), Some(&END) | Some(&DELETED))
    });
    slots.next().zip(slots.next()).ok_or(Error::Foreign(
        "no room for two entries in its first 512 bytes",
    ))
}

/// Largest sector admitted by the BPB and directory parsers.
pub const MAX_SECTOR: usize = 4096;

/// One change to an admitted directory. The caller publishes the full
/// logical sector only after both files have been updated in scratch.
pub enum BootEdit {
    Stage {
        slots: (usize, usize),
        kernel: (u32, u32),
        initrd: (u32, u32),
    },
    Direct {
        live: Pair,
        kernel: (u32, u32),
        initrd: (u32, u32),
    },
    Commit {
        live: Pair,
        staged: Pair,
    },
    Discard(Pair),
}

impl BootEdit {
    pub fn render<'a>(self, current: &[u8], out: &'a mut [u8]) -> Result<&'a [u8]> {
        if !matches!(current.len(), 512 | 1024 | 2048 | MAX_SECTOR) {
            return Err(Error::Foreign("invalid directory sector size"));
        }
        let sector = out
            .get_mut(..current.len())
            .ok_or(Error::Input("short directory buffer"))?;
        sector.copy_from_slice(current);
        let entries = sector
            .first_chunk_mut::<512>()
            .ok_or(Error::Foreign("short directory sector"))?;
        let target = |entry: FileEntry| (entry.first_cluster, entry.size);
        match self {
            Self::Stage {
                slots: (k, i),
                kernel,
                initrd,
            } => {
                put_entry(entries, k, &STAGED_KERNEL, kernel)?;
                put_entry(entries, i, &STAGED_INITRD, initrd)?;
            }
            Self::Direct {
                live,
                kernel,
                initrd,
            } => {
                set_target(entries, live.kernel.index, kernel)?;
                set_target(entries, live.initrd.index, initrd)?;
            }
            Self::Commit { live, staged } => {
                set_target(entries, live.kernel.index, target(staged.kernel))?;
                set_target(entries, live.initrd.index, target(staged.initrd))?;
                discard(entries, staged)?;
            }
            Self::Discard(staged) => discard(entries, staged)?,
        }
        Ok(sector)
    }
}

fn discard(entries: &mut [u8], staged: Pair) -> Result<()> {
    delete_entry(entries, staged.kernel.index)?;
    delete_entry(entries, staged.initrd.index)
}

/// A new regular file's entry, as td's layout writes one: the archive
/// attribute, no creation or access stamp and FAT's epoch as its write date.
fn put_entry(
    sector: &mut [u8],
    index: usize,
    name: &[u8; 11],
    (cluster, size): (u32, u32),
) -> Result<()> {
    let mut e = [0u8; ENTRY];
    put(&mut e, 0, name)?;
    put(&mut e, 11, &[ATTR_ARCHIVE])?;
    put(&mut e, 24, &FAT_EPOCH_DATE.to_le_bytes())?;
    let at = index.saturating_mul(ENTRY);
    sector
        .get_mut(at..at.saturating_add(ENTRY))
        .ok_or(Error::Foreign("an entry lies outside its sector"))?
        .copy_from_slice(&e);
    set_target(sector, index, (cluster, size))
}

/// Point the entry at `index` at a first cluster and a size.
fn set_target(sector: &mut [u8], index: usize, (cluster, size): (u32, u32)) -> Result<()> {
    let at = index.saturating_mul(ENTRY);
    let e = sector
        .get_mut(at..at.saturating_add(ENTRY))
        .ok_or(Error::Foreign("an entry lies outside its sector"))?;
    put(e, 20, &((cluster >> 16) as u16).to_le_bytes())?;
    put(e, 26, &((cluster & 0xffff) as u16).to_le_bytes())?;
    put(e, 28, &size.to_le_bytes())
}

fn delete_entry(sector: &mut [u8], index: usize) -> Result<()> {
    let slot = sector
        .get_mut(index.saturating_mul(ENTRY))
        .ok_or(Error::Foreign("an entry lies outside its sector"))?;
    *slot = DELETED;
    Ok(())
}

pub fn put(buf: &mut [u8], at: usize, bytes: &[u8]) -> Result<()> {
    buf.get_mut(at..at.saturating_add(bytes.len()))
        .ok_or(Error::Damaged("a field lies outside its buffer"))?
        .copy_from_slice(bytes);
    Ok(())
}

/// A kernel followed by an initrd in a single selection of free clusters.
pub struct Placement<'a> {
    pub kernel: &'a [u32],
    pub initrd: &'a [u32],
}
impl<'a> Placement<'a> {
    /// The caller supplies the first kernel + initrd free clusters in order.
    pub fn split(selected: &'a [u32], kernel: u32, initrd: u32) -> Result<Self> {
        let missing = Error::Damaged("free clusters disappeared during the update");
        let (kernel, tail) = selected.split_at_checked(kernel as usize).ok_or(missing)?;
        if tail.len() != initrd as usize {
            return Err(missing);
        }
        Ok(Self {
            kernel,
            initrd: tail,
        })
    }
    /// Emit each chain's final marker separately, even for adjacent files.
    pub fn links(&self) -> impl Iterator<Item = (u32, u32)> + 'a {
        [self.kernel, self.initrd].into_iter().flat_map(|chain| {
            chain
                .iter()
                .copied()
                .zip(chain.iter().copied().skip(1).chain(core::iter::once(EOC)))
        })
    }
    pub fn starts(&self) -> (u32, u32) {
        (
            self.kernel.first().copied().unwrap_or(0),
            self.initrd.first().copied().unwrap_or(0),
        )
    }
}

/// Borrowed allocation view. Reachability marks come from the complete
/// directory walk, with 2 reserved for an earlier staged pair.
pub struct Allocation<'a> {
    pub geo: &'a Geometry,
    pub fats: [&'a [u8]; 2],
    pub reach: &'a [u8],
}

impl Allocation<'_> {
    fn bad(&self, c: u32) -> bool {
        self.fats.iter().any(|fat| entry(fat, c) == BAD)
    }
    fn free(&self, c: u32) -> bool {
        self.fats.iter().all(|fat| entry(fat, c) == 0)
    }
    pub fn free_clusters(&self) -> impl Iterator<Item = u32> + '_ {
        (2..=self.geo.last_cluster()).filter(|&c| self.free(c))
    }
    pub fn reclaimable(&self, c: u32) -> bool {
        (2..=self.geo.last_cluster()).contains(&c)
            && self.reach.get(c as usize) == Some(&0)
            && !self.free(c)
            && !self.bad(c)
    }
    pub fn lost(&self) -> u32 {
        (2..=self.geo.last_cluster())
            .filter(|&c| self.reclaimable(c))
            .fold(0u32, |n, _| n.saturating_add(1))
    }
    /// Count what will be free after deleting any staged pair and reclaiming.
    pub fn clusters_needed(&self, kernel: u64, initrd: u64) -> Result<((u32, u32), (u32, u32))> {
        let klen = file_len(kernel)?;
        let ilen = file_len(initrd)?;
        let kc = self
            .geo
            .clusters_for(u64::from(klen))
            .ok_or(Error::Input("its size overflows"))?;
        let ic = self
            .geo
            .clusters_for(u64::from(ilen))
            .ok_or(Error::Input("its size overflows"))?;
        let needed = kc
            .checked_add(ic)
            .ok_or(Error::Input("its size overflows"))?;
        let available = (2..=self.geo.last_cluster())
            .filter(|&c| matches!(self.reach.get(c as usize), Some(0 | 2)) && !self.bad(c))
            .fold(0u32, |n, _| n.saturating_add(1));
        if needed > available {
            return Err(Error::Space { needed, available });
        }
        Ok(((klen, kc), (ilen, ic)))
    }
}

pub fn file_len(len: u64) -> Result<u32> {
    if len == 0 {
        return Err(Error::Input("it is empty"));
    }
    u32::try_from(len).map_err(|_| Error::Input("it exceeds FAT32's 4 GiB file limit"))
}

fn two(b: &[u8]) -> Result<[u8; 2]> {
    b.try_into().map_err(|_| Error::Damaged("a field is short"))
}

fn four(b: &[u8]) -> Result<[u8; 4]> {
    b.try_into().map_err(|_| Error::Damaged("a field is short"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_files_keep_separate_chains() -> Result<()> {
        let plan = Placement::split(&[3, 6, 7, 8], 2, 2)?;
        assert!(plan.links().eq([(3, 6), (6, EOC), (7, 8), (8, EOC)]));
        assert_eq!(plan.starts(), (3, 7));
        let plan = Placement::split(&[2], 0, 1)?;
        assert!(plan.links().eq([(2, EOC)]));
        assert_eq!(plan.starts(), (0, 2));
        assert!(Placement::split(&[2], 1, 1).is_err());
        assert!(Placement::split(&[], 1, 0).is_err());
        Ok(())
    }
    #[test]
    fn directory_claims_and_depth_are_bounded() -> Result<()> {
        let geo = Geometry {
            bps: 512,
            spc: 1,
            reserved: 32,
            fat_sectors: 1,
            clusters: 5,
            root: 2,
        };
        let mut reach = [0; 7];
        claim(&mut reach, &[2, 3])?;
        assert!(claim(&mut reach, &[3]).is_err());
        assert!(claim(&mut reach, &[7]).is_err());
        assert!(Child::Directory.check(&geo, 1, MAX_DEPTH).is_ok());
        assert!(Child::Directory.check(&geo, 1, MAX_DEPTH + 1).is_err());
        assert!(Child::Directory.check(&geo, 0, 1).is_err());
        assert!(Child::File(513).check(&geo, 1, 1).is_err());
        assert!(Child::File(513).check(&geo, 2, 1).is_ok());
        Ok(())
    }

    #[test]
    fn both_fat_copies_and_reachability_govern_reclamation() {
        let geo = Geometry {
            bps: 512,
            spc: 1,
            reserved: 32,
            fat_sectors: 1,
            clusters: 5,
            root: 2,
        };
        let mut first = [0; 28];
        let mut second = first;
        for at in [8, 12, 16] {
            set_entry(&mut first, at, EOC).unwrap();
        }
        set_entry(&mut second, 20, BAD).unwrap();
        let view = Allocation {
            geo: &geo,
            fats: [&first, &second],
            reach: &[0, 0, 1, 2, 0, 0, 0],
        };
        assert!(view.free_clusters().eq([6]));
        assert!(view.reclaimable(4));
        assert_eq!(view.lost(), 1);
        assert_eq!(view.clusters_needed(513, 512), Ok(((513, 2), (512, 1))));
        assert_eq!(
            view.clusters_needed(513, 513),
            Err(Error::Space {
                needed: 4,
                available: 3
            })
        );
    }
    #[test]
    fn runs_preserve_chain_order_and_limit_each_transfer() {
        let geo = Geometry {
            bps: 4096,
            spc: 8,
            reserved: 32,
            fat_sectors: 1,
            clusters: 40,
            root: 2,
        };
        let mut chain = [0; 34];
        for (c, n) in chain.iter_mut().zip(2u32..) {
            *c = n;
        }
        let base = 34 * 4096;
        let cb = 32768;
        assert!(geo
            .runs(&chain)
            .unwrap()
            .eq([(base, 1 << 20), (base + (1 << 20), 2 * cb)]));
        assert!(geo
            .runs(&[4, 2, 3])
            .unwrap()
            .eq([(base + 2 * cb, cb), (base, 2 * cb)]));
        assert!(geo.runs(&[2, 3, 42]).is_err());
    }
    #[test]
    fn chains_terminate_after_the_first_invalid_link() -> Result<()> {
        let geo = Geometry {
            bps: 512,
            spc: 1,
            reserved: 32,
            fat_sectors: 1,
            clusters: 2,
            root: 2,
        };
        let mut fat = [0; 16];
        set_entry(&mut fat, 8, 3)?;
        set_entry(&mut fat, 12, EOC)?;
        assert!(geo.chain([&fat, &fat], 0).next().is_none());
        assert!(geo.chain([&fat, &fat], 2).eq([Ok(2), Ok(3)]));
        set_entry(&mut fat, 12, 2)?;
        assert!(geo.chain([&fat, &fat], 2).eq([
            Ok(2),
            Ok(3),
            Err(Error::Damaged("a chain loops"))
        ]));
        Ok(())
    }
    #[test]
    fn fat_entries_preserve_reserved_bits_and_check_both_copies() {
        let mut first = [0u8; 12];
        let mut second = first;
        first[11] = 0xa0;
        set_entry(&mut first, 8, EOC).unwrap();
        assert_eq!(first[11], 0xaf);
        let geo = Geometry {
            bps: 512,
            spc: 1,
            reserved: 32,
            fat_sectors: 1,
            clusters: 1,
            root: 2,
        };
        assert!(matches!(
            geo.next([&first, &second], 2, 0),
            Err(Error::Damaged(_))
        ));
        set_entry(&mut second, 8, EOC).unwrap();
        assert_eq!(geo.next([&first, &second], 2, 0), Ok(None));
        assert!(geo.next([&first, &second], 2, 1).is_err());
        assert!(set_entry(&mut second, usize::MAX, 0).is_err());
    }

    #[test]
    fn commit_changes_only_the_pair_in_the_atomic_region() -> Result<()> {
        let entry = |index, first_cluster| FileEntry {
            index,
            first_cluster,
            size: first_cluster + 10,
        };
        let live = Pair {
            kernel: entry(2, 4),
            initrd: entry(3, 5),
        };
        let staged = Pair {
            kernel: entry(6, 42),
            initrd: entry(5, 43),
        };
        let mut src = [0; MAX_SECTOR];
        src[513] = 0xa5;
        put_entry(&mut src, 2, &KERNEL, (4, 14))?;
        put_entry(&mut src, 3, &INITRD, (5, 15))?;
        let mut out = [1; MAX_SECTOR];
        let result = BootEdit::Commit { live, staged }.render(&src, &mut out)?;
        let kernel = DirEntry::parse(&result[2 * ENTRY..3 * ENTRY])?;
        let initrd = DirEntry::parse(&result[3 * ENTRY..4 * ENTRY])?;
        assert_eq!((kernel.first_cluster, kernel.size), (42, 52));
        assert_eq!((initrd.first_cluster, initrd.size), (43, 53));
        assert_eq!(result[5 * ENTRY], DELETED);
        assert_eq!(result[6 * ENTRY], DELETED);
        assert_eq!(result[512..], src[512..]);
        assert!(BootEdit::Discard(staged)
            .render(&src, &mut [0; 512])
            .is_err());
        let invalid = Pair {
            initrd: entry(16, 7),
            ..staged
        };
        assert!(BootEdit::Discard(invalid).render(&src, &mut out).is_err());
        Ok(())
    }

    #[test]
    fn slots_reuse_staged_entries_in_directory_order_without_clearing_them() {
        let mut sector = [1; 512];
        sector[3 * ENTRY] = DELETED;
        assert!(staging_slots(&sector, None).is_err());
        let entry = |index| FileEntry {
            index,
            first_cluster: 5,
            size: 1,
        };
        let staged = Pair {
            kernel: entry(6),
            initrd: entry(2),
        };
        assert_eq!(staging_slots(&sector, Some(staged)), Ok((2, 3)));
        assert_eq!(sector[2 * ENTRY], 1);
    }
}
