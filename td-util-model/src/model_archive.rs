//! Decode newc archives completely before the caller applies any member.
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_preserve_raw_relative_spelling() {
        assert_eq!(target(b"//dir/./file"), Some("dir/./file"));
        assert_eq!(target(b"/dir//../file"), None);
        assert_eq!(target(&[255]), None);
    }
}
