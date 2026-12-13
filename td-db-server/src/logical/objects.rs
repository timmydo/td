//! External content addressed by the rows of one verified logical export.
use super::{destination, export_schema, malformed, read_export, Temp, VERIFY_EXPORT_BUDGET};
use crate::audit::Hex;
use crate::file::FileError;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use td_alloc::{format_into, Budget, BudgetVec};
use td_db::error::Error;
use td_db::export::{self, Col, Item, BODY_MAX};
use td_db_types::{Type, Value};
use td_primitives::sha::{Digest, Sha256};

const COLUMNS: &[Col<'static>] = &[
    Col {
        name: "digest",
        ty: Type::Bytes(32),
        nullable: false,
    },
    Col {
        name: "size",
        ty: Type::U64,
        nullable: false,
    },
];

struct Stage(Temp);

impl Stage {
    fn new(target: &Path) -> io::Result<Self> {
        match target.symlink_metadata() {
            Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let parent = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
        for i in 0..64 {
            let mut buf = [0; 64];
            let name = format_into(
                &mut buf,
                format_args!(".objects-{}-{i}", std::process::id()),
            )
            .map_err(|_| io::ErrorKind::InvalidInput)?;
            let dir = Temp::joined(parent, name.as_ref()).ok_or(io::ErrorKind::InvalidInput)?;
            if dir.path() == target {
                continue;
            }
            match fs::DirBuilder::new().mode(0o700).create(dir.path()) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // This private directory contains only flat, fixed-length names.
        if let Ok(entries) = self.0.path().read_dir() {
            for file in entries.flatten() {
                let _ = fs::remove_file(file.path());
            }
        }
        let _ = fs::remove_dir(self.0.path());
    }
}

fn object(
    source: &Path,
    dest: Option<&Path>,
    id: &[u8; 32],
    size: u64,
    buf: &mut [u8],
) -> io::Result<()> {
    let mut name = [0; 64];
    let name = format_into(&mut name, format_args!("{}", Hex(id)))
        .map_err(|_| io::ErrorKind::InvalidData)?;
    let path = |dir: &Path| Temp::joined(dir, name.as_ref()).ok_or(io::ErrorKind::InvalidInput);
    let (file, meta) = td_fs::open_real_file(path(source)?.path(), "external object")?;
    if meta.len() != size {
        return Err(io::Error::other("external object length mismatch"));
    }
    let mut out = dest
        .map(|dir| -> io::Result<_> {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path(dir)?.path())
        })
        .transpose()?;
    let mut input = file;
    let mut left = size;
    let mut hash = Sha256::new();
    while left != 0 {
        let n = left.min(buf.len() as u64) as usize;
        let piece = buf.get_mut(..n).ok_or(io::ErrorKind::InvalidData)?;
        input.read_exact(piece)?;
        left -= n as u64;
        hash.update(piece);
        if let Some(o) = &mut out {
            o.write_all(piece)?;
        }
    }
    match input.read_exact(&mut [0]) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {}
        Err(e) => return Err(e),
        Ok(()) => return Err(io::Error::other("external object grew")),
    }
    if hash.finalize() != *id {
        return Err(io::Error::other("external object digest mismatch"));
    }
    if let Some(o) = out {
        o.sync_all()?;
    }
    Ok(())
}

/// Read the same export twice, checking the schema before opening any
/// objects. Never take a path from a row. Publish only the complete set.
pub fn objects(
    input: &Path,
    source: &Path,
    dest: Option<&Path>,
    line: &mut dyn FnMut(std::fmt::Arguments<'_>) -> bool,
) -> Result<u64, FileError> {
    let budget = Budget::new(VERIFY_EXPORT_BUDGET).map_err(|_| FileError::Schema("memory"))?;
    let (mut file, _) =
        td_fs::open_real_file(input, "export").map_err(|e| FileError::Io("open export", e))?;
    let summary = {
        let x = read_export(&file, &budget)?;
        export_schema(&x, &budget)?
            .and_then(|s| s.table("external_objects"))
            .ok_or(FileError::Schema("missing external_objects table"))?;
        x.summary
    };
    let io = |e| FileError::Io("external objects", e);
    if !source.metadata().map_err(io)?.is_dir() {
        return Err(io(io::ErrorKind::NotADirectory.into()));
    }
    let target = dest.map(|p| destination(p, line)).transpose()?;
    let mut stage = None;
    let memory = |_| FileError::Schema("memory");
    let mut buf = BudgetVec::filled(&budget, BODY_MAX, 0u8).map_err(memory)?;
    let mut scratch = BudgetVec::filled(&budget, 64 << 10, 0u8).map_err(memory)?;
    let mut previous = None::<[u8; 32]>;
    let mut count = 0u64;
    let mut selected = false;
    let mut found = false;
    let mut failure = None;
    file.seek(SeekFrom::Start(0)).map_err(io)?;
    let result = export::read(&file, &mut buf, &mut |item| {
        match item {
            Item::Table(t) => {
                selected = t.name == "external_objects";
                if selected {
                    if t.columns() != COLUMNS || found {
                        return Err(Error::Invalid("external_objects columns"));
                    }
                    found = true;
                    if let Some(t) = &target {
                        match Stage::new(t.path()) {
                            Ok(dir) => stage = Some(dir),
                            Err(e) => {
                                failure = Some(e);
                                return Err(Error::Invalid("stage external objects"));
                            }
                        }
                    }
                }
            }
            Item::Row(row) if selected => {
                let [Value::Bytes(id), Value::Uint(size)] = row else {
                    return Err(Error::Invalid("external object row"));
                };
                let digest =
                    <[u8; 32]>::try_from(*id).map_err(|_| Error::Invalid("external object ID"))?;
                if previous.is_some_and(|p| digest <= p) {
                    return Err(Error::Invalid("external object ID order"));
                }
                previous = Some(digest);
                if let Err(e) = object(
                    source,
                    stage.as_ref().map(|s| s.0.path()),
                    &digest,
                    *size,
                    &mut scratch,
                ) {
                    failure = Some(e);
                    return Err(Error::Invalid("external object"));
                }
                count += 1;
            }
            Item::TableEnd => selected = false,
            _ => {}
        }
        Ok(())
    });
    if let Some(e) = failure {
        return Err(io(e));
    }
    if result.map_err(FileError::Export)? != summary {
        return Err(malformed("export changed"));
    }
    if !found {
        return Err(FileError::Schema("missing external_objects table"));
    }
    if let (Some(stage), Some(target)) = (stage, target) {
        let dst =
            File::open(target.path().parent().ok_or(malformed("target path"))?).map_err(io)?;
        File::open(stage.0.path())
            .and_then(|d| d.sync_all())
            .map_err(io)?;
        td_fs::rename_entry(
            &dst,
            stage.0.path().file_name().ok_or(malformed("stage path"))?,
            &dst,
            target.path().file_name().ok_or(malformed("target path"))?,
        )
        .map_err(io)?;
        // The old name is free for reuse immediately.
        std::mem::forget(stage);
        dst.sync_all()
            .map_err(|e| FileError::Io("objects published, directory sync failed", e))?;
    }
    Ok(count)
}
