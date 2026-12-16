//! Atomic selection of an independently verified, wholly public main.
use super::*;
use td_git::refs;
mod increments;
pub(crate) use increments::MAX_SUFFIX;
pub(crate) mod web;

const CURRENT: &str = "current";

fn slot(root: &File, name: char, init: bool) -> io::Result<File> {
    let mut buf = [0; 64];
    let path = Path::new(
        format_into(
            &mut buf,
            format_args!("/proc/self/fd/{}/{name}", root.as_raw_fd()),
        )
        .map_err(|_| invalid())?,
    );
    if init {
        return create(path);
    }
    use std::os::unix::fs::MetadataExt;
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() {
        return Err(invalid());
    }
    let file = directory(path)?;
    let opened = file.metadata()?;
    if meta.dev() != opened.dev() || meta.ino() != opened.ino() {
        return Err(invalid());
    }
    Ok(file)
}

pub(crate) fn init(path: &Path) -> Result<(), Failure> {
    let root = create(path)?;
    slot(&root, 'a', true)?;
    slot(&root, 'b', true)?;
    install(&root, CURRENT, b"-\n", &[])?;
    root.sync_all()?;
    Ok(())
}

struct Active<'a> {
    boundaries: increments::Boundaries,
    name: char,
    id: Id,
    dir: File,
    data: Snapshot<'a>,
}

fn active<'a>(root: &File, buf: &'a mut [u8; 512]) -> Result<Option<Active<'a>>, Failure> {
    let (mut file, len) = open(root, CURRENT)?;
    let mut value = [0; increments::LIMIT];
    let raw = value
        .get_mut(..usize::try_from(len).map_err(|_| invalid())?)
        .ok_or_else(invalid)?;
    file.read_exact(raw)?;
    require_eof(file)?;
    if raw == b"-\n" {
        return Ok(None);
    }
    let [name @ (b'a' | b'b'), b' ', tail @ ..] = &*raw else {
        return Err(invalid().into());
    };
    let text = tail.split(|&c| c == b'\n').next().ok_or_else(invalid)?;
    let name = char::from(*name);
    let dir = slot(root, name, false)?;
    let data = snapshot(&dir, buf)?;
    if data.tip.reference() != "refs/heads/main" || data.tip.id().as_bytes() != text {
        return Err(invalid().into());
    }
    let id = Id::from_hex(data.tip.format(), data.tip.id()).ok_or_else(invalid)?;
    let boundaries = increments::Boundaries::decode(&data, raw)?;
    Ok(Some(Active {
        boundaries,
        name,
        id,
        dir,
        data,
    }))
}

pub(crate) fn publish(
    admission: &(impl Reservations + Sync),
    path: &Path,
    old: Option<Id>,
    tip: Tip<'_>,
    header: &[u8],
    bytes: &[u8],
    parts: &[(Id, usize, u32)],
) -> Result<(), Failure> {
    let root = directory(path)?;
    // Slot A is permanent. Serialize publishers without blocking readers.
    let a = slot(&root, 'a', false)?;
    a.lock()?;
    // Make a previous interrupted rename durable before recycling a slot.
    root.sync_all()?;
    let mut buf = [0; 512];
    let before = active(&root, &mut buf)?;
    let id = Id::from_hex(tip.format(), tip.id()).ok_or_else(invalid)?;
    if before.as_ref().map(|p| p.id) != old || old == Some(id) {
        return Err(refs::Error::Stale.into());
    }
    let verified = tip.verify_with(admission, bytes, hash, &crate::workers::Threads)?;
    if old.is_some_and(|previous| {
        !verified
            .objects()
            .iter()
            .any(|o| o.id == previous && o.kind == pack::Kind::Commit)
    }) {
        return Err(refs::Error::Stale.into());
    }
    let name = if before.is_some_and(|p| p.name == 'a') {
        'b'
    } else {
        'a'
    };
    let mut text = [0; increments::LIMIT];
    let selector = increments::encode(&mut text, name, id, bytes, verified.objects(), parts)?;
    let index = verified.encode_index(admission)?;
    drop(verified);
    let target = slot(&root, name, false)?;
    store(&target, header, bytes, &index, tip.format())?;
    target.sync_all()?;
    root.lock()?;
    let result = install(&root, CURRENT, selector, &[]);
    drop(root);
    Ok(result?)
}

fn pin<'a>(path: &Path, buf: &'a mut [u8; 512]) -> Result<Option<Active<'a>>, Failure> {
    let root = directory(path)?;
    root.lock_shared()?;
    active(&root, buf)
}

pub(crate) fn status(path: &Path, mut out: impl Write) -> Result<(), Failure> {
    let mut buf = [0; 512];
    if let Some(active) = pin(path, &mut buf)? {
        let data = active.data;
        writeln!(out, "{} {}", data.tip.format().name(), data.tip.id())?;
    } else {
        writeln!(out, "-")?;
    }
    Ok(out.flush()?)
}

pub(crate) fn upload(
    admission: &impl Reservations,
    path: &Path,
    input: impl Read,
    out: impl Write,
) -> Result<(), Failure> {
    let mut buf = [0; 512];
    let active = pin(path, &mut buf)?.ok_or(Failure::MissingBranch)?;
    let data = active.data;
    let mut out = out;
    let mut prefix = [0; 12];
    data.pack.read_exact_at(&mut prefix, 0)?;
    if !data.tip.accepts_pack(&prefix, data.size as u64) {
        return Err(invalid().into());
    }
    match crate::negotiate(data.tip, active.boundaries.bases(), input, &mut out)? {
        crate::Transfer::Finish => Ok(()),
        crate::Transfer::Full => Ok(crate::copy_exact(data.pack, data.size as u64, &mut out)?),
        crate::Transfer::Since(i) => {
            let bytes = active.boundaries.pack(admission, &data, i)?;
            out.write_all(&bytes)?;
            Ok(out.flush()?)
        }
    }
}

struct Indexed<'a> {
    boundaries: increments::Boundaries,
    data: Snapshot<'a>,
    index: File,
    len: u64,
}

fn indexed<'a>(
    path: &Path,
    expected: &str,
    buf: &'a mut [u8; 512],
) -> Result<Indexed<'a>, Failure> {
    if !valid_id(expected) {
        return Err(Failure::Usage);
    }
    select(path, Some(expected), buf)
}

fn valid_id(expected: &str) -> bool {
    [td_git::Format::Sha1, td_git::Format::Sha256]
        .into_iter()
        .any(|f| Id::from_hex(f, expected).is_some())
}

fn select<'a>(
    path: &Path,
    expected: Option<&str>,
    buf: &'a mut [u8; 512],
) -> Result<Indexed<'a>, Failure> {
    let root = directory(path)?;
    root.lock_shared()?;
    let active = active(&root, buf)?.ok_or(Failure::MissingBranch)?;
    if expected.is_some_and(|id| active.data.tip.id() != id) {
        return Err(Failure::StaleTip);
    }
    let (index, len) = open(&active.dir, INDEX)?;
    Ok(Indexed {
        boundaries: active.boundaries,
        data: active.data,
        index,
        len,
    })
}

pub(crate) fn verify(
    admission: &(impl Reservations + Sync),
    path: &Path,
    expected: &str,
) -> Result<(), Failure> {
    let mut buf = [0; 512];
    let Indexed {
        boundaries,
        mut data,
        mut index,
        len,
    } = indexed(path, expected, &mut buf)?;
    let mut prefix = [0; 12];
    data.pack.read_exact_at(&mut prefix, 0)?;
    if len != data.tip.index_length(&prefix, data.size)? as u64 {
        return Err(pack::Error::Index.into());
    }
    let mut bytes = filled_vec(admission, data.size, 0).map_err(|_| pack::Error::Allocation)?;
    data.pack.read_exact(&mut bytes)?;
    require_eof(data.pack)?;
    let verified = data
        .tip
        .verify_with(admission, &bytes, hash, &crate::workers::Threads)?;
    boundaries.verify(&bytes, data.tip.format().width(), verified.objects())?;
    let encoded = verified.encode_index(admission)?;
    if len != encoded.len() as u64 {
        return Err(pack::Error::Index.into());
    }
    let mut scratch = [0; 16384];
    for chunk in encoded.chunks(scratch.len()) {
        let part = scratch.get_mut(..chunk.len()).ok_or_else(invalid)?;
        index.read_exact(part)?;
        if part != chunk {
            return Err(pack::Error::Index.into());
        }
    }
    Ok(require_eof(index)?)
}

impl Indexed<'_> {
    fn inspect<A: Reservations, T>(
        self,
        admission: &A,
        op: impl FnOnce(&mut pack::Reader<'_, A, fn(td_git::Format, &[u8]) -> Id>) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let index = read_index(admission, &self.data, self.index, self.len)?;
        let read = |offset: usize, dst: &mut [u8]| {
            self.data
                .pack
                .read_exact_at(dst, offset as u64)
                .map_err(|_| pack::Error::Read)
        };
        let hash: fn(td_git::Format, &[u8]) -> Id = hash;
        let mut reader = self.data.tip.v2_reader(admission, index, &read, hash)?;
        op(&mut reader)
    }
}

pub(crate) fn browse(
    admission: &impl Reservations,
    path: &Path,
    expected: &str,
    entry: Option<pack::RepoPath<'_>>,
    tree: bool,
    mut out: impl Write,
) -> Result<(), Failure> {
    let mut buf = [0; 512];
    let bytes = indexed(path, expected, &mut buf)?.inspect(admission, |reader| {
        if tree {
            let mut rows = Vec::new();
            reader.list_tree(entry, &mut rows)?;
            Ok(rows)
        } else {
            Ok(reader.read_path(entry.ok_or(Failure::Usage)?)?.1)
        }
    })?;
    out.write_all(&bytes)?;
    Ok(out.flush()?)
}
