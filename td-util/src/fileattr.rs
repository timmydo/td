//! Apply the requested attributes only after parsing the entire specification.
use crate::allocation::{self, Alloc};
use crate::fileops::{invalid, options, Status};
use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(super) fn parse_mode(spec: &str) -> Result<u32, ()> {
    if !spec.bytes().all(|b| matches!(b, b'0'..=b'7')) {
        return Err(());
    }
    u32::from_str_radix(spec, 8)
        .ok()
        .filter(|&bits| bits <= 0o7777)
        .ok_or(())
}

pub(super) fn symbolic(spec: &str, mut mode: u32, dir: bool, mask: u32) -> Option<u32> {
    for clause in spec.split(',') {
        let mut bytes = clause.bytes().peekable();
        let mut who = 0;
        while let Some(&b) = bytes.peek() {
            who |= match b {
                b'u' => 0o4700,
                b'g' => 0o2070,
                b'o' => 0o1007,
                b'a' => 0o7777,
                _ => break,
            };
            bytes.next();
        }
        let selected = if who == 0 { 0o7777 } else { who };
        let allowed = if who == 0 { selected & !mask } else { selected };
        loop {
            let op = bytes.next()?;
            let mut bits = 0;
            if let Some(class @ (b'u' | b'g' | b'o')) = bytes.peek().copied() {
                bytes.next();
                let shift = match class {
                    b'u' => 6,
                    b'g' => 3,
                    _ => 0,
                };
                bits = ((mode >> shift) & 7) * 0o111;
            } else {
                while let Some(&ch) = bytes.peek() {
                    bits |= match ch {
                        b'r' => 0o444,
                        b'w' => 0o222,
                        b'x' => 0o111,
                        b'X' if dir || mode & 0o111 != 0 => 0o111,
                        b'X' => 0,
                        b's' => 0o6000,
                        b't' => 0o1000,
                        b'+' | b'-' | b'=' => break,
                        _ => return None,
                    };
                    bytes.next();
                }
            }
            // Assignment clears the whole class before the umask limits
            // what may be granted. A directory keeps set-ID until removed.
            let clear = if dir { selected & !0o6000 } else { selected };
            mode = match op {
                b'=' => (mode & !clear) | (bits & allowed),
                b'+' => mode | (bits & allowed),
                b'-' => mode & !(bits & allowed),
                _ => return None,
            };
            if bytes.peek().is_none() {
                break;
            }
        }
    }
    Some(mode)
}

fn parse_owner(a: &Alloc, spec: &str) -> io::Result<(Option<u32>, Option<u32>)> {
    fn number(s: &str) -> io::Result<u32> {
        s.parse::<u32>()
            .ok()
            .filter(|v| *v != u32::MAX)
            .ok_or_else(|| ErrorKind::InvalidInput.into())
    }
    fn resolve(a: &Alloc, user: bool, id: &str) -> io::Result<Option<u32>> {
        if id.is_empty() {
            return Ok(None);
        }
        let n = if id.bytes().all(|b| b.is_ascii_digit()) {
            number(id)?
        } else {
            crate::accounts::resolve(a, user, id.as_bytes())?.ok_or(ErrorKind::InvalidInput)?
        };
        Ok(Some(n))
    }
    let (u, g) = spec.split_once(':').unwrap_or((spec, ""));
    if u.is_empty() && g.is_empty() || g.contains(':') {
        return Err(ErrorKind::InvalidInput.into());
    }
    if spec.ends_with(':') {
        let uid = u
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| number(u))
            .transpose()?;
        let (uid, gid) =
            crate::accounts::primary(a, u.as_bytes(), uid)?.ok_or(ErrorKind::InvalidInput)?;
        return Ok((Some(uid), Some(gid)));
    }
    Ok((resolve(a, true, u)?, resolve(a, false, g)?))
}

fn pinned<'a>(file: &fs::File, buf: &'a mut [u8; 48]) -> io::Result<&'a Path> {
    let name = allocation::format_into(buf, format_args!("/proc/self/fd/{}", file.as_raw_fd()))
        .map_err(|_| ErrorKind::InvalidInput)?;
    Ok(Path::new(name))
}

struct Directory {
    children: fs::ReadDir,
    held: fs::File,
    pending: Option<fs::Metadata>,
}

fn visit(
    path: &Path,
    access: Option<&Path>,
    chmod: bool,
    apply: &mut impl FnMut(&Path, &Path, &fs::Metadata) -> io::Result<()>,
    report: &mut impl FnMut(&Path, io::Error) -> io::Result<()>,
) -> io::Result<Option<Directory>> {
    let name = access.unwrap_or(path);
    const O_PATH: i32 = 0o10000000;
    const O_NOFOLLOW: i32 = 0o400000;
    let flags = if !chmod || access.is_some() {
        O_PATH | O_NOFOLLOW
    } else {
        O_PATH
    };
    let file = fs::File::options()
        .read(true)
        .custom_flags(flags)
        .open(name)?;
    let meta = file.metadata()?;
    if chmod && meta.is_symlink() {
        return Ok(None);
    }
    let mut buf = [0; 48];
    let target = pinned(&file, &mut buf)?;
    if !meta.is_dir() {
        apply(path, target, &meta)?;
        return Ok(None);
    }
    // Grant missing read/search before descent. Otherwise wait
    // until the last child so removing search cannot strand it.
    let grant = chmod && meta.mode() & 0o500 != 0o500;
    if grant {
        // The caller can still have access through another class even
        // when it lacks permission to change the directory itself.
        if let Err(e) = apply(path, target, &meta) {
            if e.kind() == ErrorKind::OutOfMemory {
                return Err(e);
            }
            report(path, e)?;
        }
    }
    let children = match fs::read_dir(target) {
        Ok(children) => children,
        Err(e) if !grant && e.kind() != ErrorKind::OutOfMemory => {
            report(path, e)?;
            apply(path, target, &meta)?;
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    Ok(Some(Directory {
        children,
        held: file,
        pending: (!grant).then_some(meta),
    }))
}

// Ownership walks act on links themselves. For mode changes follow only
// an explicit operand and pin each inode across inspection and mutation.
fn walk(
    a: &Alloc,
    root: &Path,
    chmod: bool,
    mut apply: impl FnMut(&Path, &Path, &fs::Metadata) -> io::Result<()>,
    mut report: impl FnMut(&Path, io::Error) -> io::Result<()>,
) -> io::Result<()> {
    let mut stack: Vec<(PathBuf, Directory)> = Vec::new();
    let mut next = Some((
        crate::fileops::child(a, Path::new(""), root.as_os_str())?,
        None,
    ));
    loop {
        if let Some((path, access)) = next.take() {
            allocation::reserve_vec(a, &mut stack, 1).map_err(|_| ErrorKind::OutOfMemory)?;
            match visit(&path, access.as_deref(), chmod, &mut apply, &mut report) {
                Ok(Some(dir)) => {
                    allocation::push_in(a, &mut stack, (path, dir))
                        .map_err(|_| ErrorKind::OutOfMemory)?;
                }
                Ok(None) => (),
                Err(e) => report(&path, e)?,
            }
        }
        let Some((display, top)) = stack.last_mut() else {
            return Ok(());
        };
        match top.children.next() {
            Some(Ok(entry)) => {
                let name = entry.file_name();
                let path = crate::fileops::child(a, display, &name)?;
                let mut buf = [0; 48];
                let child = crate::fileops::child(a, pinned(&top.held, &mut buf)?, &name)?;
                next = Some((path, Some(child)));
            }
            Some(Err(e)) => report(display, e)?,
            None => {
                if let Some(meta) = top.pending.take() {
                    let mut buf = [0; 48];
                    if let Err(e) = apply(display, pinned(&top.held, &mut buf)?, &meta) {
                        report(display, e)?;
                    }
                }
                stack.pop();
            }
        }
    }
}

pub fn chmod(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "chmod", "[-R] MODE PATH...") {
        return info;
    }
    match chmod_paths(a, args) {
        Err(msg) if msg.is_empty() => Ok(1),
        other => other,
    }
}

fn chmod_paths(a: &Alloc, args: &[OsString]) -> Status {
    let opt = options(a, args, "R", crate::fileops::CHMOD_MODE)?;
    let Some((spec, paths)) = opt
        .paths
        .split_first()
        .filter(|(_, paths)| !paths.is_empty())
    else {
        return Err(invalid(a, "usage: chmod [-R] MODE PATH..."));
    };
    let spec = spec.to_str().ok_or_else(|| invalid(a, "invalid mode"))?;
    let numeric = parse_mode(spec.strip_prefix(['+', '-', '=']).unwrap_or(spec)).ok();
    let mut mask = 0;
    if numeric.is_none() {
        symbolic(spec, 0, false, 0).ok_or_else(|| invalid(a, "invalid symbolic mode"))?;
        if spec.split(',').any(|s| s.starts_with(['+', '-', '='])) {
            mask = crate::tar::process_umask().map_err(|e| invalid(a, e))?;
        }
    }
    let mut mask_status = 0;
    let change = |display: &Path, path: &Path, meta: &fs::Metadata| -> io::Result<()> {
        let old = meta.mode() & 0o7777;
        let dir = meta.is_dir();
        let mode = if let Some(bits) = numeric {
            match spec.as_bytes().first() {
                Some(b'+') => old | bits,
                Some(b'-') => old & !bits,
                Some(b'=') => bits,
                _ if dir && spec.len() <= 4 => bits | (old & 0o6000),
                _ => bits,
            }
        } else {
            symbolic(spec, old, dir, mask).ok_or(ErrorKind::InvalidInput)?
        };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        if mask != 0 && symbolic(spec, old, dir, 0).is_some_and(|unmasked| mode & !unmasked != 0) {
            let _ = writeln!(
                io::stderr().lock(),
                "chmod: {}: umask {mask:03o} retained permissions, applied {mode:04o}",
                display.display()
            );
            mask_status = 1;
        }
        Ok(())
    };
    let status = attributes(a, paths, opt.has(b'R'), true, change)?;
    Ok(status | mask_status)
}

fn attributes(
    a: &Alloc,
    paths: &[&Path],
    recursive: bool,
    chmod: bool,
    mut change: impl FnMut(&Path, &Path, &fs::Metadata) -> io::Result<()>,
) -> Status {
    let command = if chmod { "chmod" } else { "chown" };
    let mut status = 0;
    for path in paths {
        let result = if recursive {
            walk(a, path, chmod, &mut change, |p, e| {
                if e.kind() == ErrorKind::OutOfMemory {
                    return Err(e);
                }
                let _ = writeln!(io::stderr().lock(), "{command}: {}: {e}", p.display());
                status = 1;
                Ok(())
            })
        } else {
            let meta = if chmod {
                fs::metadata(path)
            } else {
                fs::symlink_metadata(path)
            };
            meta.and_then(|m| change(path, path, &m))
        };
        if let Err(e) = result {
            if e.kind() == ErrorKind::OutOfMemory {
                crate::emit_err("td-util: out of memory\n");
                return Ok(1);
            }
            let _ = writeln!(io::stderr().lock(), "{command}: {}: {e}", path.display());
            status = 1;
        }
    }
    Ok(status)
}

pub fn chown(a: &Alloc, args: &[OsString]) -> Status {
    if let Some(info) = crate::text::info(args, "chown", "[-Rh] OWNER[:GROUP] PATH...") {
        return info;
    }
    match chown_paths(a, args) {
        Err(msg) if msg.is_empty() => Ok(1),
        other => other,
    }
}

fn chown_paths(a: &Alloc, args: &[OsString]) -> Status {
    let opt = options(a, args, "Rh", 0)?;
    let Some((spec, paths)) = opt
        .paths
        .split_first()
        .filter(|(_, paths)| !paths.is_empty())
    else {
        return Err(invalid(a, "usage: chown [-Rh] OWNER[:GROUP] PATH..."));
    };
    let spec = spec
        .to_str()
        .ok_or_else(|| invalid(a, "invalid owner or group"))?;
    let (uid, gid) = match parse_owner(a, spec) {
        Ok(ids) => ids,
        Err(e) if e.kind() == ErrorKind::OutOfMemory => {
            crate::emit_err("td-util: out of memory\n");
            return Ok(1);
        }
        Err(e) if e.kind() == ErrorKind::InvalidInput => {
            return Err(invalid(a, "invalid owner or group"))
        }
        Err(e) => return Err(invalid(a, format_args!("account lookup: {e}"))),
    };
    let recursive = opt.has(b'R');
    attributes(a, paths, recursive, false, |_, p, _| {
        // A recursive O_PATH | O_NOFOLLOW descriptor pins even a symlink
        // itself. Follow its procfs handle to that inode.
        if !recursive && opt.has(b'h') {
            std::os::unix::fs::lchown(p, uid, gid)
        } else {
            std::os::unix::fs::chown(p, uid, gid)
        }
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(|a| OsString::from(*a)).collect()
    }

    /// Validate the octal value, including an explicit leading zero.
    #[test]
    fn only_octal_modes_are_accepted() {
        for (spec, want) in [
            ("0755", 0o755),
            ("0700", 0o700),
            ("0644", 0o644),
            ("600", 0o600),
            ("00755", 0o755),
        ] {
            assert_eq!(parse_mode(spec), Ok(want), "{spec}");
        }
        for bad in ["u+x", "", "8", "0o755", "010000", "-rwx", "a=r"] {
            assert!(
                parse_mode(bad).is_err(),
                "'{bad}' was accepted as a mode; a misparse silently mis-permissions a boot path"
            );
        }
    }

    #[test]
    fn owners_reject_invalid_and_no_change_sentinel() {
        let admission = Alloc::UNLIMITED;
        assert_eq!(
            parse_owner(&admission, "0:0").ok(),
            Some((Some(0), Some(0)))
        );
        assert_eq!(
            parse_owner(&admission, "1000").ok(),
            Some((Some(1000), None))
        );
        assert_eq!(
            parse_owner(&admission, ":1000").ok(),
            Some((None, Some(1000)))
        );
        for spec in ["", ":", "0:0:0", "4294967295", "-1:0"] {
            assert!(parse_owner(&admission, spec).is_err(), "{spec}");
        }
    }

    #[test]
    fn an_operand_is_required() {
        let admission = Alloc::UNLIMITED;
        assert!(
            chmod(&admission, &args(&["0755"])).is_err(),
            "a mode with no path is a usage error"
        );
        assert!(
            chown(&admission, &args(&["0:0"])).is_err(),
            "an owner with no path is a usage error"
        );
        assert!(chmod(&admission, &args(&[])).is_err());
        assert!(chown(&admission, &args(&[])).is_err());
    }

    #[test]
    fn omitted_classes_mask_add_and_remove_but_assignment_clears_all() {
        for (spec, old, mask, new) in [
            ("=r", 0o666, 0o022, 0o444),
            ("=rw", 0o644, 0o077, 0o600),
            ("=", 0o755, 0o077, 0),
            ("+w", 0o444, 0o022, 0o644),
            ("-w", 0o666, 0o022, 0o466),
            ("a=rw", 0o644, 0o077, 0o666),
            ("g=u,o=g", 0o600, 0o077, 0o666),
            ("u+rw-x", 0o555, 0o077, 0o655),
        ] {
            assert_eq!(symbolic(spec, old, false, mask), Some(new), "{spec}");
        }
        for bad in ["u", "u+gX", "g=ur", "o=r,g", "a+r,", ",g+r", "a+r--Q"] {
            assert_eq!(symbolic(bad, 0o777, false, 0), None, "{bad}");
        }
    }

    #[test]
    fn chmod_refusals_do_not_return_an_empty_diagnostic_to_main() {
        let d = td_fs::TempDir::new("chmod-budget").unwrap();
        let f = d.join("operand");
        fs::write(&f, b"x").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        let args = args(&["0755", &f.to_string_lossy()]);
        let mut limit = 0;
        loop {
            let result = chmod(&Alloc::new(limit), &args);
            if result == Ok(0) {
                break;
            }
            assert_eq!(result, Ok(1));
            assert_eq!(fs::metadata(&f).unwrap().mode() & 0o777, 0o600);
            limit += 1;
            assert!(limit <= 8);
        }
        assert!(limit > 0);
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(chmod(&unlimited, &args), Ok(0));
    }

    #[test]
    fn report_failing_children_and_continue_the_walk() {
        let d = td_fs::TempDir::new("chmod-errors").unwrap();
        let root = d.join("root");
        fs::create_dir(&root).unwrap();
        let mut expected = vec![root.join("bad"), root.join("other")];
        for path in &expected {
            fs::write(path, b"x").unwrap();
        }
        let mut failures = Vec::new();
        let mut finished = false;
        let unlimited = Alloc::UNLIMITED;
        walk(
            &unlimited,
            &root,
            true,
            |_, _, m| {
                if m.is_dir() {
                    finished = true;
                    Ok(())
                } else {
                    Err(ErrorKind::PermissionDenied.into())
                }
            },
            |p, e| {
                assert_eq!(e.kind(), ErrorKind::PermissionDenied);
                failures.push(p.to_path_buf());
                Ok(())
            },
        )
        .unwrap();
        failures.sort();
        expected.sort();
        assert_eq!(failures, expected);
        assert!(finished);
    }

    #[test]
    fn recursive_refusals_stop_before_visiting_the_next_file() {
        let d = td_fs::TempDir::new("chmod-walk-budget").unwrap();
        let file = d.join("file");
        fs::write(&file, b"x").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let paths = args(&["-R", "0700", &d.to_string_lossy()]);
        for limit in 0..32 {
            let status = chmod(&Alloc::new(limit), &paths);
            if status == Ok(0) {
                assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o700);
                assert!(limit > 2);
                return;
            }
            assert_eq!(status, Ok(1));
            assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        }
        assert_eq!(chmod(&Alloc::new(32), &paths), Ok(0));
    }

    #[test]
    fn a_failed_directory_grant_still_visits_accessible_children() {
        let d = td_fs::TempDir::new("chmod-grant-failure").unwrap();
        let root = d.join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), b"x").unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o066)).unwrap();
        let mut visited = false;
        let mut failed = false;
        let admission = Alloc::UNLIMITED;
        walk(
            &admission,
            &root,
            true,
            |_, path, m| {
                if m.is_dir() {
                    // Simulate a directory which remains searchable despite
                    // an error while changing it.
                    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
                    return Err(ErrorKind::PermissionDenied.into());
                }
                visited = true;
                Ok(())
            },
            |path, e| {
                assert_eq!(path, root);
                assert_eq!(e.kind(), ErrorKind::PermissionDenied);
                failed = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(failed);
        assert!(visited);
    }

    #[test]
    fn physical_walk_applies_to_links_including_the_operand() {
        let d = td_fs::TempDir::new("chmod-physical").unwrap();
        let root = d.join("root");
        fs::create_dir(&root).unwrap();
        let link = root.join("dangling");
        std::os::unix::fs::symlink("missing", &link).unwrap();
        let admission = Alloc::UNLIMITED;
        for p in [&root, &link] {
            let mut seen = false;
            walk(
                &admission,
                p,
                false,
                |name, actual, meta| {
                    if meta.is_symlink() {
                        assert_eq!(name, link);
                        assert_eq!(fs::metadata(actual)?.ino(), meta.ino());
                        seen = true;
                    }
                    Ok(())
                },
                |_, e| Err(e),
            )
            .unwrap();
            assert!(seen);
        }
    }

    /// ...and the mode is really applied.
    #[test]
    fn chmod_sets_the_mode_it_was_given() {
        let admission = Alloc::UNLIMITED;
        let d = td_fs::TempDir::new("td-util-chmod").unwrap();
        let f = d.join("f");
        std::fs::write(&f, b"x").unwrap();
        assert_eq!(
            chmod(&admission, &args(&["0600", &f.to_string_lossy()])),
            Ok(0)
        );
        let mode = std::fs::metadata(&f).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600, "chmod did not apply the mode");
    }

    /// A missing path is a status, not a stop: `chmod 0755 a b` must still reach b.
    #[test]
    fn a_missing_path_sets_the_status() {
        let admission = Alloc::UNLIMITED;
        let missing = format!("/nonexistent/td-util-{}", std::process::id());
        assert_eq!(chmod(&admission, &args(&["0755", &missing])), Ok(1));
        assert_eq!(chown(&admission, &args(&["0:0", &missing])), Ok(1));
    }

    #[test]
    fn chown_refusals_are_statuses() {
        let d = td_fs::TempDir::new("chown-budget").unwrap();
        let f = d.join("f");
        fs::write(&f, b"test").unwrap();
        let uid = fs::metadata(&f).unwrap().uid().to_string();
        for args in [
            args(&[&uid, &f.to_string_lossy()]),
            args(&["-R", &uid, &d.to_string_lossy()]),
        ] {
            let mut limit = 0;
            loop {
                let result = chown(&Alloc::new(limit), &args);
                if result == Ok(0) {
                    break;
                }
                assert_eq!(result, Ok(1));
                limit += 1;
                assert!(limit < 32);
            }
            assert!(limit > 0);
        }
    }

    #[test]
    fn physical_walk_visits_unreadable_directory_and_siblings() {
        let d = td_fs::TempDir::new("chown-walk").unwrap();
        let locked = d.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(d.join("file"), b"x").unwrap();
        fs::write(d.join("other"), b"x").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let mut changed = Vec::new();
        let mut failed = Vec::new();
        let a = Alloc::UNLIMITED;
        walk(
            &a,
            &d,
            false,
            |p, _, m| {
                changed.push(p.to_path_buf());
                if m.is_file() {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                Ok(())
            },
            |p, _| {
                failed.push(p.to_path_buf());
                Ok(())
            },
        )
        .unwrap();
        assert!(changed.contains(&locked));
        assert!(failed.contains(&d.join("file")));
        assert!(failed.contains(&d.join("other")));
        if fs::read_dir(&locked).is_err() {
            assert!(failed.contains(&locked));
        }
    }
}
