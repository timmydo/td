//! One operator-owned immutable directory. The head is the commit point.
use super::{bundle, directory, hash, invalid, require_eof, serve, Failure};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt};
use std::path::Path;
use td_alloc::{filled_vec, format_into, Reservations};
use td_git::pack::{self, Id, Index};
use td_git::Tip;
use td_primitives::sha::{Digest, Sha256};

const HEAD: &str = "snapshot.head";
const PACK: &str = "snapshot.pack";
const INDEX: &str = "snapshot.idx";

fn binding(header: &[u8], size: u64, trailer: &[u8]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(header);
    digest.update(&size.to_be_bytes());
    digest.update(trailer);
    digest.finalize()
}

fn open(dir: &File, name: &str) -> io::Result<(File, u64)> {
    let mut buf = [0; 96];
    let path = format_into(
        &mut buf,
        format_args!("/proc/self/fd/{}/{name}", dir.as_raw_fd()),
    )
    .map_err(|_| invalid())?;
    let (file, meta) = td_fs::open_real_file(Path::new(path), name)?;
    Ok((file, meta.len()))
}

fn install(directory: &File, mode: u32, name: &str, data: &[u8], suffix: &[u8]) -> io::Result<()> {
    td_fs::replace_stream(
        directory,
        name.as_ref(),
        0o600,
        |f| {
            f.write_all(data)?;
            f.write_all(suffix)?;
            if mode == 0o640 {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(fs::Permissions::from_mode(mode))?;
            }
            Ok(())
        },
        |stage, dest| fs::rename(stage, dest),
    )
}

pub(super) fn import(
    admission: &(impl Reservations + Sync),
    source: &Path,
    dest: &Path,
) -> Result<(), Failure> {
    let (file, meta) = td_fs::open_real_file(source, "bundle")?;
    let mut buf = [0; 512];
    let (tip, pack) = bundle(admission, file, meta.len(), &mut buf)?;
    let index = tip
        .time_bounded()
        .verify_with(admission, &pack, hash, &crate::workers::Threads)?
        .encode_index(admission)?;
    let format = tip.format();
    let header = buf
        .get(..meta.len() as usize - pack.len())
        .ok_or_else(invalid)?;
    let dir = create(dest, 0o700)?;
    store(&dir, 0o600, header, &pack, &index, format)
}

fn parent(dest: &Path) -> io::Result<File> {
    directory(
        dest.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )
}

fn create(dest: &Path, mode: u32) -> io::Result<File> {
    let parent = parent(dest)?;
    fs::DirBuilder::new().mode(mode).create(dest)?;
    let dir = directory(dest)?;
    // A restrictive umask may mask the reader's access on creation.
    // The caller verifies owner, group and setgid before installing data.
    if mode == 0o750 {
        use std::os::unix::fs::PermissionsExt;
        if dir.metadata()?.permissions().mode() & 0o050 != 0o050 {
            dir.set_permissions(fs::Permissions::from_mode(0o2750))?;
        }
    }
    // Match td-fs on filesystems without directory sync.
    match parent.sync_all() {
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {}
        result => result?,
    }
    Ok(dir)
}

fn store(
    dir: &File,
    mode: u32,
    header: &[u8],
    pack: &[u8],
    index: &[u8],
    format: td_git::Format,
) -> Result<(), Failure> {
    let start = pack.len().checked_sub(format.width()).ok_or_else(invalid)?;
    let digest = binding(
        header,
        pack.len() as u64,
        pack.get(start..).ok_or_else(invalid)?,
    );
    install(dir, mode, PACK, pack, &[])?;
    install(dir, mode, INDEX, index, &[])?;
    install(dir, mode, HEAD, header, &digest)?;
    Ok(())
}

struct Snapshot<'a> {
    pack: File,
    size: usize,
    tip: Tip<'a>,
    header: &'a [u8],
    trailer: [u8; 32],
}

fn snapshot<'a>(dir: &File, buf: &'a mut [u8; 512]) -> Result<Snapshot<'a>, Failure> {
    let (mut head, length) = open(dir, HEAD)?;
    let n = length.checked_sub(32).ok_or_else(invalid)?;
    if n > buf.len() as u64 {
        return Err(invalid().into());
    }
    let header = buf.get_mut(..n as usize).ok_or_else(invalid)?;
    head.read_exact(header)?;
    let mut expected = [0; 32];
    head.read_exact(&mut expected)?;
    require_eof(head)?;
    let tip = Tip::from_bundle(header).ok_or_else(invalid)?;
    let width = tip.format().width();
    let (pack, size) = open(dir, PACK)?;
    if size > pack::MAX_SNAPSHOT as u64 || size <= (12 + width) as u64 {
        return Err(invalid().into());
    }
    let mut trailer = [0; 32];
    let raw = trailer.get_mut(..width).ok_or_else(invalid)?;
    pack.read_exact_at(raw, size - width as u64)?;
    if expected != binding(header, size, raw) {
        return Err(pack::Error::Checksum.into());
    }
    Ok(Snapshot {
        pack,
        size: size as usize,
        header,
        tip,
        trailer,
    })
}

pub(super) fn upload(dir: &File, input: impl Read, out: impl Write) -> Result<(), Failure> {
    let mut buf = [0; 512];
    let snapshot = snapshot(dir, &mut buf)?;
    send(snapshot, input, out)
}

fn send(snapshot: Snapshot<'_>, input: impl Read, out: impl Write) -> Result<(), Failure> {
    let size = (snapshot.size + snapshot.header.len()) as u64;
    Ok(serve(
        snapshot.header.chain(snapshot.pack),
        size,
        input,
        out,
    )?)
}

pub(super) fn cat(
    admission: &impl Reservations,
    dir: &File,
    text: &str,
    mut out: impl Write,
) -> Result<(), Failure> {
    let mut buf = [0; 512];
    let snapshot = snapshot(dir, &mut buf)?;
    let format = snapshot.tip.format();
    let id = Id::from_hex(format, text).ok_or_else(invalid)?;
    let (file, len) = open(dir, INDEX)?;
    let index = read_index(admission, &snapshot, file, len)?;
    let (_, body) = index.lookup(
        admission,
        id,
        |offset, target| {
            snapshot
                .pack
                .read_exact_at(target, offset as u64)
                .map_err(|_| pack::Error::Read)
        },
        hash,
    )?;
    out.write_all(&body)?;
    Ok(out.flush()?)
}

fn read_index(
    admission: &impl Reservations,
    snapshot: &Snapshot<'_>,
    mut file: File,
    len: u64,
) -> Result<Index, Failure> {
    let format = snapshot.tip.format();
    let mut prefix = [0; 12];
    snapshot.pack.read_exact_at(&mut prefix, 0)?;
    let len = usize::try_from(len).map_err(|_| pack::Error::Index)?;
    if !snapshot
        .tip
        .index_lengths(&prefix, snapshot.size)?
        .contains(&len)
    {
        return Err(pack::Error::Index.into());
    }
    let mut bytes = filled_vec(admission, len, 0).map_err(|_| pack::Error::Allocation)?;
    file.read_exact(&mut bytes)?;
    require_eof(file)?;
    let trailer = snapshot.trailer.get(..format.width()).ok_or_else(invalid)?;
    Ok(Index::open(
        admission,
        snapshot.tip,
        bytes,
        &prefix,
        snapshot.size,
        trailer,
        hash,
    )?)
}
