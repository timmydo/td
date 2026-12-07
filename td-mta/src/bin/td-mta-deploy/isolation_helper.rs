//! File operations performed with the service's own credentials.
use super::{role, Account, Role, BASE, BIN, NOTIFY, ROLES};
use crate::common::{child_in, file_matches, require_in};
use crate::R;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path};
use std::process::Command;
use td_alloc::Alloc;
use td_json::Json;

const NOTIFICATION_LIMIT: usize = 3 * 1024 * 1024;
const JOURNAL_SIZE: usize = 96;
#[path = "isolation_path_sys.rs"]
mod path_sys;

fn proc_path<'a>(file: &File, bytes: &'a mut [u8; 32]) -> R<&'a Path> {
    Ok(Path::new(td_alloc::format_into(
        bytes,
        format_args!("/proc/self/fd/{}", file.as_raw_fd()),
    )?))
}

pub(super) fn effective_account(mut status: impl Read) -> R<Account> {
    let mut uid = None;
    let mut gid = None;
    let mut chunk = [0; 512];
    // Uid and Gid each carry four decimal u32s. Ignore long unrelated lines.
    let mut line = [0; 64];
    let mut used = 0;
    loop {
        let read = match status.read(&mut chunk) {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            other => other?,
        };
        if read == 0 {
            return Err("missing process credential field".into());
        }
        for &byte in chunk.get(..read).ok_or("invalid status read")? {
            if byte != b'\n' {
                if let Some(slot) = line.get_mut(used) {
                    *slot = byte;
                }
                used = used.saturating_add(1);
                continue;
            }
            if let Some(field) = line.get(..used) {
                let id = |values: &[u8]| -> R<u32> {
                    Ok(std::str::from_utf8(values)?
                        .split_whitespace()
                        .nth(1)
                        .ok_or("missing effective identity")?
                        .parse()?)
                };
                if let Some(values) = field.strip_prefix(b"Uid:") {
                    uid = Some(id(values)?);
                } else if let Some(values) = field.strip_prefix(b"Gid:") {
                    gid = Some(id(values)?);
                }
            }
            if let (Some(uid), Some(gid)) = (uid, gid) {
                return Ok(Account { uid, gid });
            }
            used = 0;
        }
    }
}

fn normal_name(component: Component<'_>) -> R<&str> {
    if let Component::Normal(name) = component {
        return name.to_str().ok_or("invalid clock path component".into());
    }
    Err("invalid clock path component".into())
}

fn private_runtime(root: &File, relative: &Path, uid: u32) -> R<File> {
    let mut current = root.try_clone()?;
    for component in relative.components() {
        let next = path_sys::directory(&current, normal_name(component)?)?;
        let metadata = next.metadata()?;
        if (metadata.uid() != 0 && metadata.uid() != uid) || metadata.mode() & 0o022 != 0 {
            return Err(std::io::Error::from(ErrorKind::PermissionDenied).into());
        }
        current = next;
    }
    let metadata = current.metadata()?;
    if metadata.uid() != uid || metadata.mode() & 0o7777 != 0o700 {
        return Err(std::io::Error::from(ErrorKind::PermissionDenied).into());
    }
    Ok(current)
}

fn private_mode(m: &Metadata, uid: u32) -> bool {
    m.is_file() && m.uid() == uid && m.nlink() == 1 && m.mode() & 0o7777 == 0o600
}

fn publish(admission: &Alloc, directory: &Path, name: &str, bytes: &[u8]) -> R<()> {
    let destination = child_in(admission, directory, name)?;
    let mut nonce = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let mut name = [0; 64];
    let staged = td_alloc::format_into(
        &mut name,
        format_args!(".td-mta-pending-{:032x}", u128::from_be_bytes(nonce)),
    )?;
    let temporary = child_in(admission, directory, staged)?;
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| -> R<()> {
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&temporary, destination)?;
        File::open(directory)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        match fs::remove_file(temporary) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    result
}

pub(super) fn read_clock(root: &File, path: &Path, uid: u32) -> R<Option<[u8; JOURNAL_SIZE]>> {
    let read = || -> R<Option<[u8; JOURNAL_SIZE]>> {
        let directory = private_runtime(root, path, uid)?;
        let inode = path_sys::journal(&directory)?;
        let m = inode.metadata()?;
        if !private_mode(&m, uid) || m.len() != JOURNAL_SIZE as u64 {
            return Ok(None);
        }
        let mut data = [0; JOURNAL_SIZE];
        let mut f = File::open(proc_path(&inode, &mut [0; 32])?)?;
        match f.read_exact(&mut data) {
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
            other => other?,
        }
        Ok((f.read(&mut [0])? == 0).then_some(data))
    };
    match read() {
        Err(e)
            if e.downcast_ref::<std::io::Error>().is_some_and(|e| {
                matches!(
                    e.kind(),
                    ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied
                ) || e.raw_os_error() == Some(40)
            }) =>
        {
            Ok(None)
        }
        result => result,
    }
}
pub(super) fn write_clock(
    admission: &Alloc,
    root: &File,
    path: &Path,
    uid: u32,
    bytes: &[u8],
) -> R<()> {
    let directory = private_runtime(root, path, uid)?;
    let mut bytes_path = [0; 32];
    let path = proc_path(&directory, &mut bytes_path)?;
    if bytes.is_empty() {
        match fs::remove_file(child_in(admission, path, "queue-clock")?) {
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            other => other?,
        }
        File::open(path)?.sync_all()?;
    } else {
        require_in(
            admission,
            bytes.len() == JOURNAL_SIZE,
            "invalid clock transfer size",
        )?;
        publish(admission, path, "queue-clock", bytes)?;
    }
    Ok(())
}

fn status_arguments(
    role: &Role,
    performance: bool,
    isolated: bool,
) -> impl Iterator<Item = &'static str> {
    let prefix = ["/usr/bin/sudo", "-n", "-u", role.user, "--"];
    prefix
        .into_iter()
        .take(if isolated { prefix.len() } else { 0 })
        .chain([BIN])
        .chain(super::files::status_args(performance).iter().copied())
        .chain([
            "--runtime",
            if isolated {
                role.runtime
            } else {
                role.legacy_runtime
            },
        ])
}

pub(super) fn notification_config(admission: &Alloc, config: &mut Json) -> R<()> {
    let Some(Json::Arr(checks)) = config.get_mut("checks") else {
        return Err("missing notification checks".into());
    };
    let mut changes = [const { None }; 2 * ROLES.len()];
    let mut next = changes.iter_mut();
    for role in ROLES.iter().filter(|role| role.name != "acme") {
        for (prefix, performance) in [("mail-", false), ("performance-", true)] {
            let mut matches = checks.iter().enumerate().filter(|(_, check)| {
                check
                    .get("name")
                    .and_then(Json::as_str)
                    .and_then(|name| name.strip_prefix(prefix))
                    == Some(role.name)
            });
            let (index, check) = matches.next().ok_or("missing legacy notification check")?;
            require_in(
                admission,
                matches.next().is_none(),
                "duplicate notification check",
            )?;
            let argv = check.get("argv").ok_or("missing notification command")?;
            let mut expected = status_arguments(role, performance, false);
            require_in(
                admission,
                argv.as_arr().is_some_and(|words| {
                    let mut found = words.iter();
                    expected.all(|word| found.next().and_then(Json::as_str) == Some(word))
                        && found.next().is_none()
                }),
                "unexpected legacy notification command",
            )?;
            let words = status_arguments(role, performance, true);
            let mut argv = td_alloc::with_capacity_in(admission, words.size_hint().0)?;
            for word in words {
                td_alloc::push_in(
                    admission,
                    &mut argv,
                    Json::Str(td_alloc::string_in(admission, word)?),
                )?;
            }
            *next.next().ok_or("too many notification changes")? = Some((index, Json::Arr(argv)));
        }
    }
    for (index, argv) in changes.into_iter().flatten() {
        *checks
            .get_mut(index)
            .and_then(|check| check.get_mut("argv"))
            .ok_or("missing notification command")? = argv;
    }
    Ok(())
}

pub(super) fn notifications(admission: &Alloc, dir: &Path, uid: u32) -> R<()> {
    let file = child_in(admission, dir, "config.json")?;
    let (mut file, meta) = td_fs::open_real_file(&file, "notification configuration")?;
    require_in(
        admission,
        meta.len() <= NOTIFICATION_LIMIT as u64,
        "oversized notification configuration",
    )?;
    let mut source = td_alloc::filled_vec(admission, usize::try_from(meta.len())?, 0)?;
    file.read_exact(&mut source)?;
    require_in(
        admission,
        file.read(&mut [0])? == 0,
        "notification configuration changed while reading",
    )?;
    let mut config = td_json::parse(std::str::from_utf8(&source)?)
        .map_err(|_| "invalid notification configuration")?;
    notification_config(admission, &mut config)?;
    let encoded = td_alloc::format_in(admission, format_args!("{config}\n"))?;
    require_in(
        admission,
        encoded.len() <= NOTIFICATION_LIMIT,
        "oversized isolated notification configuration",
    )?;
    let dest = child_in(admission, dir, "isolated.json")?;
    match td_fs::open_real_file(&dest, "isolated notification configuration") {
        Ok((f, m)) => {
            require_in(
                admission,
                private_mode(&m, uid),
                "invalid isolated notification configuration",
            )?;
            if m.len() == encoded.len() as u64
                && file_matches(f, encoded.as_bytes(), NOTIFICATION_LIMIT)?
            {
                return Ok(());
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    publish(admission, dir, "isolated.json", encoded.as_bytes())
}

fn private_entry(admission: &Alloc, path: &Path, account: Account, directory: bool) -> R<()> {
    let m = fs::symlink_metadata(path)?;
    require_in(
        admission,
        m.uid() == account.uid
            && m.gid() == account.gid
            && if directory {
                m.is_dir() && m.mode() & 0o7777 == 0o700
            } else {
                m.is_file() && m.nlink() == 1 && m.mode() & 0o7777 == 0o600
            },
        "service path ownership or mode",
    )
}

pub(super) fn inaccessible(admission: &Alloc, path: &Path) -> R<()> {
    // POSIX test applies the kernel's access decision, including POSIX ACLs.
    let result = Command::new("/usr/bin/test")
        .arg("-r")
        .arg(path)
        .args(["-o", "-w"])
        .arg(path)
        .args(["-o", "-x"])
        .arg(path)
        .status()?;
    require_in(
        admission,
        result.code() == Some(1),
        "private path accessible to service",
    )
}

pub(super) fn check_dac(
    admission: &Alloc,
    base: &Path,
    role: &Role,
    account: Account,
    forbidden: &[&str],
    mut verify_inaccessible: impl FnMut(&Alloc, &Path) -> R<()>,
) -> R<()> {
    let home = child_in(admission, base, role.name)?;
    private_entry(admission, &home, account, true)?;
    private_entry(
        admission,
        &child_in(admission, &home, "runtime-connection")?,
        account,
        false,
    )?;
    if role.name != "acme" {
        let profile = child_in(admission, &home, role.name)?;
        for path in [
            &profile,
            &child_in(admission, &profile, "runtime")?,
            &child_in(admission, &profile, "scratch")?,
        ] {
            private_entry(admission, path, account, true)?;
        }
    }
    for file in forbidden {
        verify_inaccessible(admission, Path::new(file))?;
    }
    for peer in ROLES.iter().filter(|other| other.name != role.name) {
        verify_inaccessible(
            admission,
            &child_in(
                admission,
                &child_in(admission, base, peer.name)?,
                "runtime-connection",
            )?,
        )?;
    }
    Ok(())
}

const FORBIDDEN: &[&str] = &[
    "/var/lib/td-mta/mail/owner-connection",
    "/var/lib/td-mta/mail/owner-password",
    "/var/lib/td-mta/mail/runtime-connection",
    "/var/lib/td-mta/mail/runtime-password",
    "/var/lib/td-mta/mail/postgres",
    "/var/lib/td-mta/mail/.operations/notifications",
    "/var/lib/td-mta/backup-control/service.conf",
    "/var/lib/td-mta/backups/scheduled",
    "/var/lib/td-mta-operator",
    "/data/td-mta-physical-recovery",
    "/data/td-mta/backups/scheduled",
];

pub(crate) fn dispatch(admission: &Alloc, args: &[String]) -> R<()> {
    let account = effective_account(File::open("/proc/self/status")?)?;
    require_in(
        admission,
        account.uid != 0,
        "isolation helper requires service credentials",
    )?;
    match args {
        [op] if op == "notifications" => notifications(admission, Path::new(NOTIFY), account.uid),
        [op, name] if op == "check-dac" => check_dac(
            admission,
            Path::new(BASE),
            role(name)?,
            account,
            FORBIDDEN,
            inaccessible,
        ),
        [op, name, location] if matches!(name.as_str(), "relay" | "migadu") => {
            let role = role(name)?;
            let path = match location.as_str() {
                "isolated" => role.runtime,
                "shared" => role.legacy_runtime,
                _ => return Err("invalid clock location".into()),
            };
            let root = File::open("/")?;
            let path = Path::new(path).strip_prefix("/")?;
            match op.as_str() {
                "clock-read" => {
                    if let Some(record) = read_clock(&root, path, account.uid)? {
                        std::io::stdout().lock().write_all(&record)?;
                    }
                    Ok(())
                }
                "clock-write" => {
                    let mut bytes = [0; JOURNAL_SIZE + 1];
                    let mut used = 0;
                    let mut input = std::io::stdin().lock();
                    while let Some(rest) = bytes.get_mut(used..).filter(|s| !s.is_empty()) {
                        match input.read(rest) {
                            Ok(0) => break,
                            Ok(n) => used += n,
                            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                            Err(error) => return Err(error.into()),
                        }
                    }
                    write_clock(
                        admission,
                        &root,
                        path,
                        account.uid,
                        bytes.get(..used).ok_or("invalid clock transfer size")?,
                    )
                }
                _ => Err("unknown clock operation".into()),
            }
        }
        _ => Err("unknown isolation helper operation".into()),
    }
}
