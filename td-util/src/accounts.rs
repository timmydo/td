//! Unix account names from td's passwd and group files.
use crate::allocation::Alloc;
use std::fs::File;
use std::io::{self, ErrorKind, Read};

struct Account<'a> {
    name: &'a [u8],
    id: u32,
    gid: Option<u32>,
}

fn number(raw: &[u8]) -> Option<u32> {
    if !raw.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(raw)
        .ok()?
        .parse()
        .ok()
        .filter(|id| *id != u32::MAX)
}

fn parse_record(line: &[u8], user: bool) -> Option<Account<'_>> {
    let mut fields = line.split(|&b| b == b':');
    let name = fields.next()?;
    if name.is_empty() {
        return None;
    }
    let id = number(fields.nth(1)?)?;
    let gid = if user {
        let gid = number(fields.next()?)?;
        fields.nth(2)?;
        Some(gid)
    } else {
        fields.next()?;
        None
    };
    fields.next().is_none().then_some(Account { name, id, gid })
}

fn account<T>(
    a: &Alloc,
    user: bool,
    select: impl FnMut(Account<'_>) -> io::Result<Option<T>>,
) -> io::Result<Option<T>> {
    let file = File::open(if user { "/etc/passwd" } else { "/etc/group" })?;
    read_account(a, file, user, select)
}

fn read_account<T>(
    a: &Alloc,
    mut input: impl Read,
    user: bool,
    mut select: impl FnMut(Account<'_>) -> io::Result<Option<T>>,
) -> io::Result<Option<T>> {
    // Keep read errors intact for account callers, including the OS code.
    let mut record = |line: &[u8]| match parse_record(line, user) {
        Some(entry) => select(entry),
        None => Ok(None),
    };
    let mut split = Vec::new();
    let mut buf = [0; 8192];
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => return record(&split),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let block = buf.get(..n).ok_or(ErrorKind::InvalidData)?;
        for part in block.split_inclusive(|&b| b == b'\n') {
            let end = part.strip_suffix(b"\n");
            let line = if let (true, Some(line)) = (split.is_empty(), end) {
                line
            } else {
                crate::allocation::extend_from_slice_in(a, &mut split, end.unwrap_or(part))
                    .map_err(|_| ErrorKind::OutOfMemory)?;
                if end.is_none() {
                    continue;
                }
                &split
            };
            if let Some(found) = record(line)? {
                return Ok(Some(found));
            }
            split.clear();
        }
    }
}

pub(crate) fn lookup(a: &Alloc, user: bool, id: u32) -> io::Result<Option<Vec<u8>>> {
    account(a, user, |entry| {
        if entry.id != id {
            return Ok(None);
        }
        crate::allocation::copy_vec(a, entry.name)
            .map(Some)
            .map_err(|_| ErrorKind::OutOfMemory.into())
    })
}

pub(crate) fn resolve(a: &Alloc, user: bool, name: &[u8]) -> io::Result<Option<u32>> {
    account(a, user, |v| Ok((v.name == name).then_some(v.id)))
}

pub(crate) fn primary(a: &Alloc, name: &[u8], uid: Option<u32>) -> io::Result<Option<(u32, u32)>> {
    account(a, true, |v| {
        if uid.map_or(v.name == name, |n| n == v.id) {
            Ok(v.gid.map(|g| (v.id, g)))
        } else {
            Ok(None)
        }
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    struct Interrupted<'a>(&'a [u8], bool);
    impl Read for Interrupted<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.1 {
                self.1 = true;
                return Err(ErrorKind::Interrupted.into());
            }
            self.0
                .read(buf.get_mut(..2).ok_or(ErrorKind::InvalidInput)?)
        }
    }

    #[test]
    fn retry_interrupted_reads_and_validate_the_entire_record() {
        let a = Alloc::UNLIMITED;
        let records = b"::0:0::/:/bin/sh\nme:x:4294967295:1::/:/bin/sh\n\
                        me:x:2:bad::/:/bin/sh\nme:x:+1:34::/:/bin/sh\n\
                        me:x:2:3\nme:x:12:34::/:/bin/sh";
        let me = read_account(&a, Interrupted(records, false), true, |v| {
            Ok((v.name == b"me").then_some((v.id, v.gid)))
        });
        assert_eq!(me.unwrap(), Some((12, Some(34))));
        let groups = b"staff:x:1\nstaff:x:+0:\nstaff:x:123:one,two\n";
        let group = read_account(&a, groups.as_slice(), false, |v| {
            Ok((v.name == b"staff").then_some(v.id))
        });
        assert_eq!(group.unwrap(), Some(123));
    }

    #[test]
    fn read_failures_retain_the_os_error() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(5))
            }
        }
        let a = Alloc::UNLIMITED;
        let error = read_account(&a, Broken, true, |v| Ok(Some(v.id))).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(5));
    }

    #[test]
    fn split_record_refusals_are_distinct_from_unknown_names() {
        let records = b"staff:x:123:one,two\n";
        let mut limit = 0;
        loop {
            let found = read_account(
                &Alloc::new(limit),
                Interrupted(records, false),
                false,
                |v| Ok((v.name == b"staff").then_some(v.id)),
            );
            match found {
                Ok(group) => {
                    assert_eq!(group, Some(123));
                    break;
                }
                Err(e) => assert_eq!(e.kind(), ErrorKind::OutOfMemory),
            }
            limit += 1;
            assert!(limit < 32);
        }
        assert!(limit > 0);
        let unlimited = Alloc::UNLIMITED;
        let missing = read_account(&unlimited, records.as_slice(), false, |v| {
            Ok((v.name == b"other").then_some(v.id))
        });
        assert_eq!(missing.unwrap(), None);
    }
}
