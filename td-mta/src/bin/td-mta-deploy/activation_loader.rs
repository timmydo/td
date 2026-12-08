//! What td glibc's loader loads for the closure on this host. The launcher
//! resolved every NEEDED name from the outputs; here the host's own loader
//! lists each program the controller runs and each shared object the server
//! can load, before any of them runs.
use super::{in_store, Closure, PROGRAMS, STORE};
use crate::{
    common::{child_in, store_basename, Host},
    isolation::files,
    R,
};
use std::{
    fs::{self, File},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const ET_DYN: u16 = 3;
const PT_INTERP: u32 = 3;
const HEADER: usize = 64;

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}
fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

/// An x86-64 ELF64 little-endian header: its type and where its program
/// header table lies (offset, entry size, count). None for anything else.
pub(super) fn header(bytes: &[u8]) -> Option<(u16, u64, usize, usize)> {
    if bytes.get(..4)? != b"\x7fELF" || bytes.get(4..6)? != [2, 1] || u16_at(bytes, 18)? != 62 {
        return None;
    }
    Some((
        u16_at(bytes, 16)?,
        u64_at(bytes, 32)?,
        usize::from(u16_at(bytes, 54)?),
        usize::from(u16_at(bytes, 56)?),
    ))
}

/// PT_INTERP's file offset and size in a program header table.
pub(super) fn interp_segment(table: &[u8], entry: usize) -> Option<(u64, u64)> {
    if entry < 56 {
        return None;
    }
    table.chunks_exact(entry).find_map(|row| {
        (u32_at(row, 0)? == PT_INTERP).then_some((u64_at(row, 8)?, u64_at(row, 32)?))
    })
}

fn read_header(file: &File) -> R<Option<(u16, u64, usize, usize)>> {
    let mut bytes = [0u8; HEADER];
    match file.read_exact_at(&mut bytes, 0) {
        Ok(()) => Ok(header(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The interpreter an x86-64 ELF program names, if any.
pub(super) fn interpreter(admission: &td_alloc::Alloc, path: &Path) -> R<Option<String>> {
    let file = File::open(path)?;
    let Some((_, offset, entry, count)) = read_header(&file)? else {
        return Err(td_alloc::format_in(
            admission,
            format_args!("{} is not an x86-64 ELF file", path.display()),
        )?
        .into());
    };
    if count > 256 || entry > 256 {
        return Err("ELF program header table".into());
    }
    let mut table = td_alloc::filled_vec(admission, entry * count, 0u8)?;
    file.read_exact_at(&mut table, offset)?;
    let Some((at, size)) = interp_segment(&table, entry) else {
        return Ok(None);
    };
    if !(2..=4096).contains(&size) {
        return Err("ELF interpreter size".into());
    }
    drop(table);
    let mut name = td_alloc::filled_vec(admission, usize::try_from(size)?, 0u8)?;
    file.read_exact_at(&mut name, at)?;
    if name.pop() != Some(0) {
        return Err("ELF interpreter".into());
    }
    Ok(Some(String::from_utf8(name)?))
}

/// The paths an `ld.so --list` report says the loader opened; refuses a
/// library it did not find.
pub(super) fn listed<'a>(admission: &td_alloc::Alloc, report: &'a str) -> R<Vec<&'a str>> {
    let mut paths = Vec::new();
    for line in report.lines() {
        let line = line.trim();
        if line.is_empty() || line == "statically linked" {
            continue;
        }
        let path = match line.split_once(" => ") {
            Some((name, rest)) => {
                let path = rest.split_once(" (").map_or(rest, |(path, _)| path);
                if !path.starts_with('/') {
                    return Err(td_alloc::format_in(
                        admission,
                        format_args!("td glibc's loader cannot find {name}"),
                    )?
                    .into());
                }
                path
            }
            None => {
                let (path, _) = line.split_once(" (").ok_or("unexpected loader listing")?;
                if !path.starts_with('/') {
                    // The kernel's vDSO is mapped into every process.
                    if !path.starts_with("linux-vdso.so.") {
                        return Err("unexpected loader listing".into());
                    }
                    continue;
                }
                path
            }
        };
        td_alloc::push_in(admission, &mut paths, path)?;
    }
    Ok(paths)
}

// Every regular x86-64 shared object under `dir`, debug companions aside.
fn shared_objects(
    admission: &td_alloc::Alloc,
    dir: &Path,
    debug: &Path,
    out: &mut Vec<PathBuf>,
) -> R<()> {
    for item in fs::read_dir(dir)? {
        let item = item?;
        let kind = item.file_type()?;
        let path = item.path();
        if kind.is_dir() && path != debug {
            shared_objects(admission, &path, debug, out)?;
        } else if kind.is_file()
            && read_header(&File::open(&path)?)?.is_some_and(|(kind, ..)| kind == ET_DYN)
        {
            td_alloc::push_in(admission, out, path)?;
        }
    }
    Ok(())
}

/// The validated basename of the store output containing `path`.
pub(super) fn store_name<'a>(path: &'a str, stem: &str) -> R<&'a str> {
    let rest = path
        .strip_prefix("/td/store/")
        .ok_or("not a td store path")?;
    let name = rest.split_once('/').map_or(rest, |(name, _)| name);
    store_basename(name, stem)?;
    Ok(name)
}

pub(super) fn store_root(admission: &td_alloc::Alloc, path: &str, stem: &str) -> R<PathBuf> {
    child_in(admission, Path::new(STORE), store_name(path, stem)?)
}

/// td glibc's loader, run with no environment, lists every program in
/// PROGRAMS and every shared object of the PostgreSQL output, and every path
/// it opens lies inside the closure, symbolic links followed.
pub(super) fn check_loading(host: &Host, closure: &Closure) -> R<()> {
    let admission = host.admission();
    let names = closure.basenames();
    let loader = interpreter(admission, &closure.postgres(admission)?)?
        .ok_or("the td-built server names no loader")?;
    if !in_store(&loader, &[&closure.glibc.basename]) {
        return Err("the td-built server's loader is not td glibc's".into());
    }
    let loader = Path::new(&loader);
    files::trusted_binary(admission, loader)?;
    let bin = closure.bin(admission)?;
    let mut objects = Vec::new();
    for program in PROGRAMS {
        let path = child_in(admission, &bin, program)?;
        if interpreter(admission, &path)?.as_deref() != loader.to_str() {
            return Err("a td-built program names another loader".into());
        }
        td_alloc::push_in(admission, &mut objects, path)?;
    }
    let output = child_in(admission, Path::new(STORE), &closure.postgres.basename)?;
    let lib = child_in(admission, &output, "lib")?;
    shared_objects(
        admission,
        &lib,
        &child_in(admission, &lib, "debug")?,
        &mut objects,
    )?;
    for object in &objects {
        let mut list = Command::new(loader);
        list.env_clear().arg("--list").arg(object);
        let out = host.exec(&mut list, &[], Duration::from_secs(40), true)?;
        for path in listed(admission, std::str::from_utf8(&out.stdout)?)? {
            let real = fs::canonicalize(path)?;
            if !in_store(path, &names) || !real.to_str().is_some_and(|r| in_store(r, &names)) {
                return Err(td_alloc::format_in(
                    admission,
                    format_args!(
                        "{} loads {path}, outside the PostgreSQL closure",
                        object.display()
                    ),
                )?
                .into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_object_discovery_charges_only_retained_objects() -> R<()> {
        let dir = td_fs::TempDir::new("td-mta-shared-objects")?;
        let debug = dir.path().join("debug");
        let lib = dir.path().join("lib");
        fs::create_dir(&debug)?;
        fs::create_dir(&lib)?;
        let mut header = [0; HEADER];
        header[..6].copy_from_slice(b"\x7fELF\x02\x01");
        header[16..18].copy_from_slice(&ET_DYN.to_le_bytes());
        header[18..20].copy_from_slice(&62u16.to_le_bytes());
        let object = lib.join("server.so");
        fs::write(&object, header)?;
        fs::write(debug.join("server.so"), header)?;
        td_alloc::with_reservation_limit(0, || -> R<()> {
            let mut out = Vec::new();
            assert!(
                shared_objects(&td_alloc::Alloc::new(0), dir.path(), &debug, &mut out)
                    .is_err_and(|e| e.is::<td_alloc::Error>())
            );
            assert!(out.is_empty());
            shared_objects(&td_alloc::Alloc::new(1), dir.path(), &debug, &mut out)?;
            assert_eq!(out, [object]);
            Ok(())
        })
    }
}
