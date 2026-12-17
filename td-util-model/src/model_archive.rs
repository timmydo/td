//! Archive operands and complete newc decoding before extraction.
use crate::allocation::{push_in, Reservations};
use td_std::prelude::*;
#[derive(Debug)]
pub enum Error<'a> {
    Header(usize),
    Magic(usize),
    Field(usize),
    Name(usize),
    Empty(usize),
    Nul(usize),
    Padding(usize),
    Data(&'a [u8]),
    Memory,
}
pub const HEADER: usize = 110;
#[derive(Clone, Copy)]
pub enum Mode {
    Extract,
    Create,
}

pub struct Tar<'a> {
    pub mode: Mode,
    pub archive: Option<&'a str>,
    pub directory: Option<&'a str>,
    pub gzip: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub enum TarError {
    Memory,
    Missing(char),
    Directory,
    Duplicate(char),
    Unsupported(char),
    Mode,
}
impl core::fmt::Display for TarError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Memory => f.write_str("out of memory"),
            Self::Missing(flag) => write!(f, "-{flag} requires a value"),
            Self::Directory => f.write_str("-C comes before the PATHs it applies to"),
            Self::Duplicate(flag) => write!(f, "duplicate -{flag}"),
            Self::Unsupported(flag) => {
                write!(f, "unsupported or duplicate option -{flag}; see tar --help")
            }
            Self::Mode => f.write_str("-x or -c is required; see tar --help"),
        }
    }
}
pub fn tar_options<'a>(
    admission: &impl Reservations,
    mut args: impl Iterator<Item = &'a str>,
    paths: &mut Vec<&'a str>,
) -> Result<Tar<'a>, TarError> {
    let start = paths.len();
    let result = (|| {
        let mut mode = None;
        let mut gzip = false;
        let mut archive = None;
        let mut directory = None;

        let mut options = true;

        while let Some(arg) = args.next() {
            if options && arg == "--" {
                options = false;
                continue;
            }
            let Some(flags) = arg
                .strip_prefix('-')
                .filter(|flags| options && !flags.is_empty())
            else {
                push_in(admission, paths, arg).map_err(|_| TarError::Memory)?;
                continue;
            };
            for (offset, flag) in flags.char_indices() {
                match flag {
                    'x' if mode.is_none() => mode = Some(Mode::Extract),
                    'c' if mode.is_none() => mode = Some(Mode::Create),
                    'z' if !gzip => gzip = true,
                    'f' | 'C' => {
                        let rest = arg.get(offset + 2..).unwrap_or("");
                        let value = if rest.is_empty() {
                            args.next().ok_or(TarError::Missing(flag))?
                        } else {
                            rest
                        };
                        if flag == 'C' && paths.len() != start {
                            return Err(TarError::Directory);
                        }
                        let slot = if flag == 'f' {
                            &mut archive
                        } else {
                            &mut directory
                        };
                        if slot.is_some() {
                            return Err(TarError::Duplicate(flag));
                        }
                        *slot = Some(value);
                        break;
                    }
                    _ => return Err(TarError::Unsupported(flag)),
                }
            }
        }

        Ok(Tar {
            mode: mode.ok_or(TarError::Mode)?,
            archive,
            directory,
            gzip,
        })
    })();
    if result.is_err() {
        paths.truncate(start);
    }
    result
}

#[derive(Debug, PartialEq, Eq)]
pub enum NameError<'a> {
    Empty,
    Invalid(&'a str),
    Memory,
}
/// Normalize Linux create operands before the caller opens the destination.
/// The empty member represents the base directory itself.
pub fn create_names<'a>(
    admission: &impl Reservations,
    paths: &[&'a str],
    names: &mut Vec<Vec<u8>>,
) -> Result<(), NameError<'a>> {
    let start = names.len();
    for &path in paths {
        let result = if path.is_empty() {
            Err(NameError::Empty)
        } else if path.starts_with('/') || path.split('/').any(|p| p == "..") {
            Err(NameError::Invalid(path))
        } else {
            append_name(admission, path, names).map_err(|_| NameError::Memory)
        };
        if let Err(e) = result {
            names.truncate(start);
            return Err(e);
        }
    }
    Ok(())
}
fn append_name(
    a: &impl Reservations,
    path: &str,
    names: &mut Vec<Vec<u8>>,
) -> Result<(), crate::allocation::Error> {
    let mut name = Vec::new();
    for part in path.split('/').filter(|p| !matches!(*p, "" | ".")) {
        if !name.is_empty() {
            push_in(a, &mut name, b'/')?;
        }
        crate::allocation::extend_from_slice_in(a, &mut name, part.as_bytes())?;
    }
    push_in(a, names, name)
}

const TRAILER: &[u8] = b"TRAILER!!!";
/// One member as the archive describes it.
pub struct Member<'a> {
    pub name: &'a [u8],
    pub ino: u32,
    pub mode: u32,
    pub nlink: u32,
    pub mtime: u32,
    /// The device the inode was on, which with `ino` names a hard-link group.
    pub dev: (u32, u32),
    pub data: &'a [u8],
}

/// Every member of a newc archive up to its trailer.
pub fn members<'a>(
    a: &impl Reservations,
    archive: &'a [u8],
    out: &mut Vec<Member<'a>>,
) -> Result<(), Error<'a>> {
    let before = out.len();
    let result = decode(a, archive, out);
    if result.is_err() {
        out.truncate(before);
    }
    result
}
fn decode<'a>(
    a: &impl Reservations,
    archive: &'a [u8],
    out: &mut Vec<Member<'a>>,
) -> Result<(), Error<'a>> {
    let mut at = 0usize;
    loop {
        let h = archive.get(at..at + HEADER).ok_or(Error::Header(at))?;
        let magic = h.get(..6).unwrap_or(&[]);
        if magic != b"070701" && magic != b"070702" {
            return Err(Error::Magic(at));
        }
        let field = |i: usize| -> Result<u32, Error<'a>> {
            let hex = h.get(6 + i * 8..14 + i * 8).unwrap_or(&[]);
            let text = core::str::from_utf8(hex).map_err(|_| Error::Field(at))?;
            u32::from_str_radix(text, 16).map_err(|_| Error::Field(at))
        };
        let ino = field(0)?;
        let mode = field(1)?;
        let nlink = field(4)?;
        let mtime = field(5)?;
        let dev = (field(7)?, field(8)?);
        let size = field(6)? as usize;
        let namesize = field(11)? as usize;
        let name_start = at + HEADER;
        // The whole name field, NUL included, as newc requires: a stream cut
        // inside the trailer's name or its terminator is not a whole archive.
        let (nul, name) = archive
            .get(name_start..name_start.checked_add(namesize).ok_or(Error::Name(at))?)
            .ok_or(Error::Name(at))?
            .split_last()
            .ok_or(Error::Empty(at))?;
        if *nul != 0 {
            return Err(Error::Nul(at));
        }
        let data_start = align4(name_start.checked_add(namesize).ok_or(Error::Name(at))?);
        if name == TRAILER {
            if archive.len() < data_start {
                return Err(Error::Padding(at));
            }
            return Ok(());
        }
        let data = archive
            .get(data_start..data_start.checked_add(size).ok_or(Error::Data(name))?)
            .ok_or(Error::Data(name))?;
        push_in(
            a,
            out,
            Member {
                name,
                ino,
                mode,
                nlink,
                mtime,
                dev,
                data,
            },
        )
        .map_err(|_| Error::Memory)?;
        at = align4(data_start.checked_add(size).ok_or(Error::Data(name))?);
    }
}

/// A symlink member's target: its data up to the first NUL, since
/// `gen_init_cpio` stores the target with its C string terminator.
pub fn link_target(data: &[u8]) -> &[u8] {
    data.iter()
        .position(|b| *b == 0)
        .and_then(|n| data.get(..n))
        .unwrap_or(data)
}

fn align4(n: usize) -> usize {
    n.saturating_add(3) & !3
}

/// Where an archive name lands under the current directory, or None for a
/// name that would leave it.
pub fn target(name: &[u8]) -> Option<&str> {
    let text = core::str::from_utf8(name).ok()?;
    let rel = text.trim_start_matches('/');
    if rel.is_empty() || rel == "." {
        return None;
    }

    if rel.split('/').any(|part| part == "..") {
        return None;
    }
    Some(rel)
}

#[derive(Debug, Eq, PartialEq)]
pub enum MaskError {
    Missing,
    Invalid(core::num::ParseIntError),
    Range,
}

pub fn process_mask(status: &str) -> Result<u32, MaskError> {
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))
        .ok_or(MaskError::Missing)?;
    let mask = u32::from_str_radix(value.trim(), 8).map_err(MaskError::Invalid)?;
    if mask > 0o777 {
        return Err(MaskError::Range);
    }
    Ok(mask)
}

fn components(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.split(|b| *b == b'/')
        .filter(|part| !part.is_empty() && *part != b".")
}

/// Match raw Unix path components, retaining parent components literally.
/// The extractor independently validates every output path.
fn includes(member: &[u8], path: &[u8]) -> bool {
    if member.is_empty() {
        return false;
    }
    if member.starts_with(b"/") && !path.starts_with(b"/") {
        return false;
    }
    let mut parts = components(path);
    if !member.starts_with(b"/") && path.starts_with(b"/") && components(member).next().is_some() {
        return false;
    }
    components(member).all(|part| parts.next() == Some(part))
}

/// Mark every matching operand, including duplicates and overlapping prefixes.
pub fn select_member(path: &[u8], members: &[&str], found: &mut [bool]) -> bool {
    let mut selected = false;
    for (member, seen) in members.iter().zip(found) {
        if includes(member.as_bytes(), path) {
            *seen = true;
            selected = true;
        }
    }
    selected
}

#[cfg(test)]
mod tests {
    #[test]
    fn extraction_mask_must_be_octal_permission_bits() {
        assert_eq!(process_mask("Name: test\nUmask:\t0027\n"), Ok(0o27));
        assert_eq!(process_mask("Name: test"), Err(MaskError::Missing));
        assert_eq!(process_mask("Umask: 1000"), Err(MaskError::Range));
        assert!(matches!(
            process_mask("Umask: 8"),
            Err(MaskError::Invalid(_))
        ));
    }
    #[test]
    fn extraction_selects_every_matching_component_prefix() {
        let members = ["a", "./a///b", "a", "ab", "a/bb", "", "."];
        let mut found = [false; 7];
        assert!(select_member(b"./a/./b/\xff", &members, &mut found));
        assert_eq!(found, [true, true, true, false, false, false, true]);
        for member in [
            "", "a", "./", ".", "../a", "/a", "/", "a/b", "././a", "a//./b/",
        ] {
            for path in [
                "", ".", "./a", "a", "ab", "/a", "../a/b", "a/./b", "a/b/c", "a//b/",
            ] {
                let p = std::path::Path::new(path);
                let m = std::path::Path::new(member);
                let expected = !member.is_empty()
                    && p.strip_prefix(".")
                        .unwrap_or(p)
                        .starts_with(m.strip_prefix(".").unwrap_or(m));
                assert_eq!(
                    includes(member.as_bytes(), path.as_bytes()),
                    expected,
                    "{member:?} {path:?}"
                );
            }
        }
    }
    #[test]
    fn create_operands_normalize_only_relative_components() {
        use crate::allocation::Alloc;
        let run = |a: &Alloc| {
            let mut names = vec![b"keep".to_vec()];
            let r = create_names(a, &["./", "a//./b/", ".../.x"], &mut names);
            if r.is_err() {
                assert_eq!(r, Err(NameError::Memory));
                assert_eq!(names, [b"keep".to_vec()]);
            } else {
                assert_eq!(names, [b"keep".as_slice(), b"", b"a/b", b".../.x"]);
            }
            r
        };
        assert!(matches!(
            (0..32).position(|n| run(&Alloc::new(n)).is_ok()),
            Some(1..)
        ));
        let a = Alloc::UNLIMITED;
        assert_eq!(run(&a), Ok(()));
        for bad in ["/a", "a/../b", "..", "//", ""] {
            let mut names = vec![b"prefix".to_vec()];
            assert!(create_names(&a, &["ok", bad], &mut names).is_err());
            assert_eq!(names, [b"prefix".to_vec()]);
        }
    }
    #[test]
    fn tar_flags_end_at_a_value_and_fail_atomically() {
        let run = |a: &crate::allocation::Alloc| {
            let mut paths = vec!["kept"];
            let r = tar_options(
                a,
                ["-czfout", "-C", "base", "--", "-x"].into_iter(),
                &mut paths,
            );
            if let Ok(t) = r.as_ref() {
                assert!(matches!(t.mode, Mode::Create) && t.gzip);
                assert_eq!((t.archive, t.directory), (Some("out"), Some("base")));
                assert_eq!(paths, ["kept", "-x"]);
            } else {
                assert_eq!(paths, ["kept"]);
            }
            r.map(|_| ())
        };
        assert_eq!(
            run(&crate::allocation::Alloc::new(0)),
            Err(TarError::Memory)
        );
        assert_eq!(run(&crate::allocation::Alloc::new(1)), Ok(()));
        let a = crate::allocation::Alloc::UNLIMITED;
        assert_eq!(run(&a), Ok(()));
        let mut paths = vec!["prefix"];
        assert!(matches!(
            tar_options(&a, ["-x", "a", "-Cb"].into_iter(), &mut paths),
            Err(TarError::Directory)
        ));
        assert_eq!(paths, ["prefix"]);
    }
    use super::*;
    #[test]
    fn names_preserve_raw_relative_spelling() {
        assert_eq!(target(b"//dir/./file"), Some("dir/./file"));
        assert_eq!(target(b"/dir//../file"), None);
        assert_eq!(target(&[255]), None);
    }
}
