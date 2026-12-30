//! Unix credentials from the kernel's process status and local accounts.
use crate::accounts;
use crate::allocation::Alloc;
use crate::text::{self, Error, Status, Work};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};

const STATUS: &str = "/proc/self/status";
const MISSING: &str = "missing credentials in /proc/self/status";

fn pair(raw: &[u8]) -> Work<(u32, u32)> {
    let text = std::str::from_utf8(raw).map_err(|_| Error::Usage(MISSING))?;
    let mut fields = text.split_ascii_whitespace();
    let mut next = || {
        fields
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or(Error::Usage(MISSING))
    };
    Ok((next()?, next()?))
}

fn effective_name(
    a: &Alloc,
    mut status: impl Read,
    lookup: impl FnOnce(u32) -> io::Result<Option<Vec<u8>>>,
) -> Work<Vec<u8>> {
    let mut uid = None;
    text::records(a, &mut status, b'\n', |line| {
        if let Some(raw) = line.strip_prefix(b"Uid:") {
            uid = Some(pair(raw)?.1);
        }
        Ok(uid.is_none())
    })?;
    lookup(uid.ok_or(Error::Usage(MISSING))?)?.ok_or(Error::Usage("no name for effective user"))
}

pub fn whoami(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = text::info(args, "whoami", "") {
        return info;
    }
    text::run("whoami", |out| {
        if !text::no_options(args).is_empty() {
            return Err(Error::Usage("usage: whoami"));
        }
        let name = effective_name(a, File::open(STATUS)?, |uid| accounts::lookup(a, true, uid))?;
        out.write_all(&name)?;
        out.write_all(b"\n")?;
        Ok(0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whoami_reports_refusal_without_formatting_a_second_error() {
        assert_eq!(whoami(&Alloc::new(0), &[]), Ok(1));
        assert_eq!(whoami(&Alloc::new(0), &["extra".into()]), Ok(1));
    }

    #[test]
    fn the_effective_uid_selects_the_name_even_across_read_boundaries() {
        let a = Alloc::UNLIMITED;
        let status = || b"Name:\t\xff\nUi".chain(b"d:\t12 17 0 0\n".as_slice());
        let name = effective_name(&a, status(), |uid| Ok((uid == 17).then(|| b"me".to_vec())));
        assert_eq!(name.ok().as_deref(), Some(b"me".as_slice()));
        assert!(matches!(
            effective_name(&a, status(), |_| Ok(None)),
            Err(Error::Usage("no name for effective user"))
        ));
        assert!(matches!(
            effective_name(&a, status(), |_| Err(io::ErrorKind::PermissionDenied.into())),
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::PermissionDenied
        ));
        assert!(matches!(
            effective_name(&Alloc::new(0), status(), |_| Ok(None)),
            Err(Error::Memory)
        ));
    }
}
