//! Unix credentials from the kernel's process status and local accounts.
use crate::accounts::{self, Database};
use crate::allocation::{self, Alloc};
use crate::text::{self, Error, Status, Work};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;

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

const USAGE: &str = "usage: id [-ugG] [-nrz] [USER...]";

#[derive(Default)]
struct Mode {
    which: Option<u8>,
    names: bool,
    real: bool,
    zero: bool,
}

impl Mode {
    fn parse(mut args: &[OsString]) -> Work<(Self, &[OsString])> {
        let mut mode = Self::default();
        while let Some((arg, rest)) = args.split_first() {
            let bytes = arg.as_bytes();
            if !bytes.starts_with(b"-") || bytes == b"-" {
                break;
            }
            args = rest;
            let flags: &[u8] = match bytes {
                b"--" => break,
                b"--user" => b"u",
                b"--group" => b"g",
                b"--groups" => b"G",
                b"--name" => b"n",
                b"--real" => b"r",
                b"--zero" => b"z",
                b"--ignore" => b"a",
                _ => bytes.get(1..).ok_or(Error::Usage(USAGE))?,
            };
            for &flag in flags {
                match flag {
                    b'u' | b'g' | b'G' if mode.which.is_none_or(|n| n == flag) => {
                        mode.which = Some(flag)
                    }
                    b'n' => mode.names = true,
                    b'r' => mode.real = true,
                    b'z' => mode.zero = true,
                    b'a' => (),
                    _ => return Err(Error::Usage(USAGE)),
                }
            }
        }
        if mode.which.is_none() && (mode.names || mode.real || mode.zero) {
            return Err(Error::Usage(USAGE));
        }
        Ok((mode, args))
    }

    fn groups(&self) -> bool {
        matches!(self.which, None | Some(b'G'))
    }
}

struct Credentials {
    uid: u32,
    gid: u32,
    euid: u32,
    egid: u32,
    name: Option<Vec<u8>>,
    extra: Vec<u32>,
}

impl Credentials {
    fn process(a: &Alloc, mut status: impl Read, groups: bool) -> Work<Self> {
        let (mut users, mut primary) = (None, None);
        let mut extra = Vec::new();
        let mut need_groups = groups;
        text::records(a, &mut status, b'\n', |line| {
            if let Some(raw) = line.strip_prefix(b"Uid:") {
                users = Some(pair(raw)?);
            } else if let Some(raw) = line.strip_prefix(b"Gid:") {
                primary = Some(pair(raw)?);
            } else if let Some(raw) = line.strip_prefix(b"Groups:").filter(|_| need_groups) {
                let values = std::str::from_utf8(raw).map_err(|_| Error::Usage(MISSING))?;
                for value in values.split_ascii_whitespace() {
                    allocation::push_in(
                        a,
                        &mut extra,
                        value.parse().map_err(|_| Error::Usage(MISSING))?,
                    )?;
                }
                need_groups = false;
            }
            Ok(users.is_none() || primary.is_none() || need_groups)
        })?;
        let (uid, euid) = users.ok_or(Error::Usage(MISSING))?;
        let (gid, egid) = primary.ok_or(Error::Usage(MISSING))?;
        if need_groups {
            return Err(Error::Usage(MISSING));
        }
        Ok(Self {
            uid,
            gid,
            euid,
            egid,
            name: None,
            extra,
        })
    }

    fn named(a: &Alloc, db: &Database<'_>, operand: &[u8], groups: bool) -> Work<Option<Self>> {
        let Some(user) = db.user(a, operand)? else {
            return Ok(None);
        };
        let mut extra = Vec::new();
        if groups {
            db.memberships(a, &user.name, |gid| {
                allocation::push_in(a, &mut extra, gid)
                    .map_err(|_| io::ErrorKind::OutOfMemory.into())
            })?;
        }
        Ok(Some(Self {
            uid: user.uid,
            gid: user.gid,
            euid: user.uid,
            egid: user.gid,
            name: Some(user.name),
            extra,
        }))
    }

    fn groups(&mut self) -> impl Iterator<Item = u32> + '_ {
        self.extra.sort_unstable();
        self.extra.dedup();
        std::iter::once(self.gid)
            .chain((self.gid != self.egid).then_some(self.egid))
            .chain(
                self.extra
                    .iter()
                    .copied()
                    .filter(|&g| g != self.gid && g != self.egid),
            )
    }
}

struct Output<'a> {
    a: &'a Alloc,
    db: &'a Database<'a>,
    mode: &'a Mode,
    out: &'a mut dyn Write,
    failed: bool,
}

impl Output<'_> {
    fn show(&mut self, user: bool, id: u32, matched: Option<&[u8]>) -> Work {
        let full = self.mode.which.is_none();
        let lookup;
        let name = if !full && !self.mode.names {
            None
        } else if matched.is_some() {
            matched
        } else {
            lookup = match self.db.lookup(self.a, user, id) {
                Ok(name) => name,
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            lookup.as_deref()
        };
        if !self.mode.names || name.is_none() {
            let mut buf = [0u8; 10];
            let number = allocation::format_into(&mut buf, format_args!("{id}"))
                .map_err(|_| Error::Usage("invalid ID"))?;
            self.out.write_all(number.as_bytes())?;
        }
        if let Some(name) = name {
            if full {
                self.out.write_all(b"(")?;
            }
            self.out.write_all(name)?;
            if full {
                self.out.write_all(b")")?;
            }
        } else if self.mode.names {
            let label = if user { "user" } else { "group" };
            let _ = writeln!(io::stderr().lock(), "id: no name for {label} ID {id}");
            self.failed = true;
        }
        Ok(())
    }

    fn print(&mut self, mut ids: Credentials) -> Work {
        let name = ids.name.as_deref();
        let full = self.mode.which.is_none();
        if full {
            self.out.write_all(b"uid=")?;
            self.show(true, ids.uid, name)?;
            self.out.write_all(b" gid=")?;
            self.show(false, ids.gid, None)?;
            if ids.uid != ids.euid {
                self.out.write_all(b" euid=")?;
                self.show(true, ids.euid, None)?;
            }
            if ids.gid != ids.egid {
                self.out.write_all(b" egid=")?;
                self.show(false, ids.egid, None)?;
            }
            self.out.write_all(b" groups=")?;
        }
        if self.mode.groups() {
            let sep = if full {
                b","
            } else if self.mode.zero {
                b"\0"
            } else {
                b" "
            };
            for (index, gid) in ids.groups().enumerate() {
                if index > 0 {
                    self.out.write_all(sep)?;
                }
                self.show(false, gid, None)?;
            }
        } else if self.mode.which == Some(b'u') {
            self.show(true, if self.mode.real { ids.uid } else { ids.euid }, name)?;
        } else {
            self.show(false, if self.mode.real { ids.gid } else { ids.egid }, None)?;
        }
        self.out
            .write_all(if self.mode.zero { b"\0" } else { b"\n" })?;
        Ok(())
    }
}

fn run_id<R: Read>(
    a: &Alloc,
    args: &[OsString],
    db: &Database<'_>,
    status: impl FnOnce() -> io::Result<R>,
    out: &mut dyn Write,
) -> Work<u8> {
    let (mode, users) = Mode::parse(args)?;
    let mut output = Output {
        a,
        db,
        mode: &mode,
        out,
        failed: false,
    };
    if users.is_empty() {
        output.print(Credentials::process(a, status()?, mode.groups())?)?;
    }
    for user in users {
        if let Some(ids) = Credentials::named(a, db, user.as_bytes(), mode.groups())? {
            output.print(ids)?;
            if mode.which == Some(b'G') && mode.zero && users.len() > 1 {
                output.out.write_all(b"\0")?;
            }
        } else {
            let mut err = io::stderr().lock();
            let _ = err.write_all(b"id: ");
            let _ = err.write_all(user.as_bytes());
            let _ = err.write_all(b": no such user\n");
            output.failed = true;
        }
    }
    Ok(u8::from(output.failed))
}

pub fn id(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = text::info(args, "id", "[-ugG] [-nrz] [USER...]") {
        return info;
    }
    text::run("id", |out| {
        run_id(a, args, &accounts::system(), || File::open(STATUS), out)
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

#[cfg(test)]
mod id_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::fs;
    use td_fs::TempDir;

    const STATUS_BYTES: &[u8] =
        b"Name:\t\xff\nUid:\t12 17 0 0\nGid:\t29 5 0 0\nGroups:\t5 12 12 29\n";
    const USERS: &[u8] = b"me:x:12:29::/:/bin/sh\nalias:x:12:5::/:/bin/sh\nother:x:17:5::/:/bin/sh\nroot:x:0:0::/:/bin/sh\n";
    const GROUPS: &[u8] = b"first:x:29:\nsecond:x:5:me,alias\nbad:x:+1:alias\nbad:x:4294967295:alias\n\xff:x:a:alias\nextra:x:12:me,alias\nmore:x:27:me\nlast:x:88:alias";

    fn with_accounts(test: impl FnOnce(&Database<'_>)) {
        let d = TempDir::new("id-accounts").unwrap();
        let passwd = d.join("passwd");
        let group = d.join("group");
        fs::write(&passwd, USERS).unwrap();
        fs::write(&group, GROUPS).unwrap();
        test(&Database {
            passwd: &passwd,
            group: &group,
        })
    }

    fn run(a: &Alloc, db: &Database<'_>, flags: &[&str]) -> Work<(u8, Vec<u8>)> {
        let args: Vec<_> = flags.iter().map(OsString::from).collect();
        let mut out = Vec::new();
        let status = run_id(a, &args, db, || Ok(STATUS_BYTES), &mut out)?;
        Ok((status, out))
    }

    fn check(db: &Database<'_>, flags: &[&str], bytes: &[u8]) {
        let a = Alloc::UNLIMITED;
        let (code, out) = run(&a, db, flags).unwrap();
        assert_eq!(code, 0, "{flags:?}");
        assert_eq!(out, bytes, "{flags:?}");
    }

    #[test]
    fn process_snapshot_keeps_real_effective_and_supplementary_ids() {
        with_accounts(|db| {
            check(db,&[],b"uid=12(me) gid=29(first) euid=17(other) egid=5(second) groups=29(first),5(second),12(extra)\n");
            check(db, &["-G"], b"29 5 12\n");
            check(db, &["--real", "--name", "--user"], b"me\n");
            check(db, &["-gn"], b"second\n");
            check(
                db,
                &["--groups", "--name", "--zero"],
                b"first\x00second\x00extra\x00",
            );
            check(db, &["--real", "--group"], b"29\n");
            check(db, &["-Gz"], b"29\x005\x0012\x00");
            let a = Alloc::new(0);
            assert_eq!(run(&a, db, &["-u"]).unwrap(), (0, b"17\n".to_vec()));
        });
    }

    #[test]
    fn named_memberships_use_the_matched_name_not_the_first_uid_alias() {
        with_accounts(|db| {
            check(
                db,
                &["alias"],
                b"uid=12(alias) gid=5(second) groups=5(second),12(extra),88(last)\n",
            );
            check(db, &["-Gn", "alias"], b"second extra last\n");
            check(db, &["-un", "alias"], b"alias\n");
            check(db, &["-G", "12"], b"29 5 12 27\n");
            check(db, &["-u", "+0", "+12"], b"0\n12\n");
            check(
                db,
                &["-Gz", "root", "alias"],
                b"0\x00\x005\x0012\x0088\x00\x00",
            );
            let a = Alloc::UNLIMITED;
            for bad in ["unknown", "++0", "4294967295"] {
                assert_eq!(run(&a, db, &[bad]).unwrap(), (1, Vec::new()));
            }
            assert_eq!(
                run(&a, db, &["-u", "missing", "me"]).unwrap(),
                (1, b"12\n".to_vec())
            );
        });
    }

    #[test]
    fn missing_groups_keep_primary_gid_and_numeric_queries_do_not_open_group() {
        with_accounts(|db| {
            fs::remove_file(db.group).unwrap();
            check(db, &["-G", "alias"], b"5\n");
            check(db, &["alias"], b"uid=12(alias) gid=5 groups=5\n");
            let a = Alloc::UNLIMITED;
            assert_eq!(
                run(&a, db, &["-gn", "alias"]).unwrap(),
                (1, b"5\n".to_vec())
            );
            fs::create_dir(db.group).unwrap();
            check(db, &["-g", "alias"], b"5\n");
            check(db, &["-u", "12"], b"12\n");
            assert!(matches!(run(&a, db, &["-G", "alias"]), Err(Error::Io(_))));
        });
    }

    #[test]
    fn id_reports_reservation_refusal_without_an_empty_error() {
        assert_eq!(id(&Alloc::new(0), &["-Gn".into()]), Ok(1));
        with_accounts(|db| {
            for flags in [
                &[][..],
                &["-un"],
                &["-gn"],
                &["-Gn"],
                &["alias"],
                &["-Gn", "alias"],
            ] {
                let mut limit = 0;
                loop {
                    match run(&Alloc::new(limit), db, flags) {
                        Ok((status, out)) => {
                            assert_eq!(status, 0);
                            assert!(!out.is_empty());
                            let a = Alloc::UNLIMITED;
                            assert_eq!(run(&a, db, flags).unwrap(), (status, out));
                            break;
                        }
                        Err(e) => assert!(
                            matches!(&e, Error::Memory)
                                || matches!(&e, Error::Io(io) if io.kind() == io::ErrorKind::OutOfMemory),
                            "{flags:?}: {e}"
                        ),
                    }
                    limit += 1;
                    assert!(limit < 64);
                }
                assert!(limit > 0, "{flags:?}");
            }
        });
    }
}
