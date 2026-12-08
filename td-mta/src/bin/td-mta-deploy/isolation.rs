//! Production service accounts, private roots and systemd identity cutover.
use crate::common::{child_in, require, Host};
use crate::service_database::Passwords;
use crate::R;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{chown, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;
use td_alloc::{format_into, Alloc};

#[path = "isolation_files.rs"]
pub(crate) mod files;
#[path = "isolation_helper.rs"]
mod scoped;
#[cfg(test)]
#[path = "tests/isolation.rs"]
mod tests;

pub(crate) const NOTIFY: &str = "/var/lib/td-mta/mail/.operations/notifications";
const BASE: &str = "/var/lib/td-mta-services";
const MAIL: &str = "/var/lib/td-mta/mail";
const BIN: &str = "/opt/td-mta/bin/td-mta";
const LEGACY: &str = "td-mta";

struct Role {
    name: &'static str,
    user: &'static str,
    unit: &'static str,
    home: &'static str,
    database_user: &'static str,
    maintenance: &'static str,
    connection: &'static str,
    runtime: &'static str,
    legacy_runtime: &'static str,
    low_port: bool,
}

macro_rules! role {
    ($name:literal, $unit:literal, $low_port:literal) => {
        Role {
            name: $name,
            user: concat!("td-mta-", $name),
            unit: concat!("td-mta-", $unit, ".service"),
            home: concat!("/var/lib/td-mta-services/", $name),
            database_user: concat!("td_mta_", $name),
            maintenance: concat!("td-mta-maint-mail-", $name, ".service"),
            connection: concat!("/var/lib/td-mta-services/", $name, "/runtime-connection"),
            runtime: concat!("/var/lib/td-mta-services/", $name, "/", $name, "/runtime"),
            legacy_runtime: concat!("/var/lib/td-mta/mail/", $name, "/runtime"),
            low_port: $low_port,
        }
    };
}
const ROLES: &[Role] = &[
    role!("frontend", "frontend", true),
    role!("receive", "receive", true),
    role!("relay", "relay", false),
    role!("migadu", "migadu", false),
    role!("acme", "acme-production", true),
];

fn role(name: &str) -> R<&'static Role> {
    ROLES
        .iter()
        .find(|r| r.name == name)
        .ok_or_else(|| "unknown service role".into())
}

pub(crate) fn role_user(name: &str) -> R<&'static str> {
    Ok(role(name)?.user)
}

pub(crate) fn connection(name: &str) -> R<&'static str> {
    Ok(role(name)?.connection)
}

pub(crate) fn runtime(name: &str) -> R<&'static str> {
    Ok(role(name)?.runtime)
}

pub(crate) fn backup_files(admission: &td_alloc::Alloc) -> R<impl Iterator<Item = PathBuf>> {
    Ok(files::production(admission)?
        .into_iter()
        .map(|setting| setting.path))
}

pub(crate) fn installed(admission: &td_alloc::Alloc) -> R<bool> {
    files::installed(&files::production(admission)?)
}

/// Whether some but not all identity settings are in place.
pub(crate) fn partial(admission: &td_alloc::Alloc) -> R<bool> {
    files::partial(&files::production(admission)?)
}

pub(crate) fn install(host: &Host) -> R<()> {
    files::install(host, &files::production(host.admission())?)?;
    host.run(host.cmd("systemctl").arg("daemon-reload"))
}

pub(crate) fn rollback(host: &Host) -> R<()> {
    files::rollback(host.admission(), &files::production(host.admission())?)?;
    host.run(host.cmd("systemctl").arg("daemon-reload"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Account {
    uid: u32,
    gid: u32,
}

fn passwd_ids(row: &str) -> R<(&str, Account, &str, &str)> {
    let mut fields = row.split(':');
    let name = fields.next().ok_or("missing login")?;
    let uid = fields.nth(1).ok_or("missing uid")?.parse()?;
    let gid = fields.next().ok_or("missing gid")?.parse()?;
    let home = fields.nth(1).ok_or("missing home")?;
    let shell = fields.next().ok_or("missing shell")?;
    require(fields.next().is_none(), "unexpected passwd record")?;
    Ok((name, Account { uid, gid }, home, shell))
}

fn accounts(host: &Host, create: bool) -> R<Vec<(&'static Role, Account)>> {
    let legacy = host.out(host.cmd("getent").args(["passwd", LEGACY]))?;
    let (name, trusted, _, _) = passwd_ids(&legacy)?;
    require(name == LEGACY, "missing maintenance identity")?;
    let mut accounts = td_alloc::with_capacity_in(host.admission(), ROLES.len())?;
    for role in ROLES {
        let result = host.exec(
            host.cmd("getent").args(["passwd", role.user]),
            &[],
            Duration::from_secs(10),
            false,
        )?;
        let record = match result.status.code() {
            Some(0) => String::from_utf8(result.stdout)?,
            Some(2) if create => {
                host.run(host.cmd("useradd").args([
                    "--system",
                    "--user-group",
                    "--no-create-home",
                    "--home-dir",
                    "/nonexistent",
                    "--shell",
                    "/usr/sbin/nologin",
                    role.user,
                ]))?;
                host.out(host.cmd("getent").args(["passwd", role.user]))?
            }
            _ => return Err("service account lookup failed".into()),
        };
        let (name, account, home, shell) = passwd_ids(record.trim_end())?;
        require(
            name == role.user
                && home == "/nonexistent"
                && shell == "/usr/sbin/nologin"
                && account.uid != 0
                && account.gid != 0
                && account.uid != trusted.uid
                && account.gid != trusted.gid
                && accounts.iter().all(|(_, old): &(&Role, Account)| {
                    old.uid != account.uid && old.gid != account.gid
                }),
            "invalid service identity",
        )?;
        let mut group_id = [0; 10];
        let group = host.out(host.cmd("getent").args([
            "group",
            format_into(&mut group_id, format_args!("{}", account.gid))?,
        ]))?;
        let mut fields = group.split(':');
        require(
            fields.next() == Some(name)
                && fields.nth(1).and_then(|n| n.parse::<u32>().ok()) == Some(account.gid)
                && fields
                    .next()
                    .is_some_and(|members| members.split(',').all(|m| m.is_empty() || m == name))
                && fields.next().is_none(),
            "invalid service group",
        )?;
        let all = host.out(host.cmd("getent").arg("passwd"))?;
        let mut matches = 0;
        for entry in all.lines() {
            let (other, ids, _, _) = passwd_ids(entry)?;
            if ids.uid == account.uid || ids.gid == account.gid {
                require(other == name, "shared service uid or primary group")?;
                matches += 1;
            }
        }
        require(matches == 1, "missing or duplicate passwd entry")?;
        let groups = host.out(host.cmd("id").args(["-G", name]))?;
        require(
            !groups.is_empty()
                && groups
                    .split_whitespace()
                    .all(|g| g.parse::<u32>() == Ok(account.gid)),
            "service supplementary groups",
        )?;
        let status = host.out(host.cmd("passwd").args(["-S", name]))?;
        let mut fields = status.split_whitespace();
        require(
            fields.next() == Some(name) && fields.next() == Some("L"),
            "service login is unlocked",
        )?;
        td_alloc::push_in(host.admission(), &mut accounts, (role, account))?;
    }
    Ok(accounts)
}

fn as_user(host: &Host, user: &str, program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = host.cmd("runuser");
    command.args(["-u", user, "--"]).arg(program);
    command
}

fn run_helper(host: &Host, user: &str, args: &[&str], input: &[u8]) -> R<Output> {
    let executable = std::env::current_exe()?;
    files::trusted_binary(host.admission(), &executable)?;
    host.exec(
        as_user(host, user, executable)
            .arg("__isolation")
            .args(args),
        input,
        Duration::from_secs(40),
        true,
    )
}

pub(crate) use scoped::dispatch as helper;

pub(crate) fn prepare_notifications(host: &Host) -> R<()> {
    run_helper(host, LEGACY, &["notifications"], &[])?;
    Ok(())
}

pub(crate) fn transfer_clocks(host: &Host, to_isolated: bool) -> R<()> {
    for name in ["relay", "migadu"] {
        let role = role(name)?;
        let shared = (LEGACY, "shared");
        let isolated = (role.user, "isolated");
        let (source, destination) = if to_isolated {
            (shared, isolated)
        } else {
            (isolated, shared)
        };
        let record = run_helper(host, source.0, &["clock-read", name, source.1], &[])?.stdout;
        require(
            matches!(record.len(), 0 | 96),
            "invalid relay clock transfer",
        )?;
        run_helper(
            host,
            destination.0,
            &["clock-write", name, destination.1],
            &record,
        )?;
    }
    Ok(())
}

fn legacy_connection(host: &Host) -> R<Vec<u8>> {
    const LIMIT: usize = 16384;
    let mut count = [0; 20];
    let maximum = format_into(&mut count, format_args!("{}", LIMIT + 1))?;
    let out = host.exec(
        as_user(host, LEGACY, "head").args([
            "-c",
            maximum,
            "/var/lib/td-mta/mail/runtime-connection",
        ]),
        &[],
        Duration::from_secs(10),
        true,
    )?;
    require(out.stdout.len() <= LIMIT, "oversized deployment input")?;
    Ok(out.stdout)
}

pub(crate) const DB_GROUP: &str = "td-mta-db";
const URI_BYTES: usize = 256;
const SOCKET_QUERY: &str = "@:35432/td_mta?host=%2Fvar%2Flib%2Ftd-mta-postgres";

// A password the URI carries verbatim: RFC 3986 unreserved characters only,
// which every provisioned hex password is.
fn uri_password(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
}

/// The one private-socket connection URI the controller writes for `user`.
pub(crate) fn socket_uri<'a>(storage: &'a mut [u8], user: &str, password: &str) -> R<&'a str> {
    require(uri_password(password), "invalid database password")?;
    Ok(format_into(
        storage,
        format_args!("postgresql://{user}:{password}{SOCKET_QUERY}"),
    )?)
}

/// The password of an exact private-socket connection URI for `user`.
pub(crate) fn socket_password<'a>(uri: &'a str, user: &str) -> R<&'a str> {
    let password = uri
        .strip_prefix("postgresql://")
        .and_then(|s| s.strip_prefix(user))
        .and_then(|s| s.strip_prefix(':'))
        .and_then(|s| s.strip_suffix(SOCKET_QUERY))
        .ok_or("unexpected private socket connection")?;
    require(
        uri_password(password),
        "unexpected database password syntax",
    )?;
    Ok(password)
}

/// The memberless system group whose members may reach the shared socket.
pub(crate) fn db_group(host: &Host) -> R<u32> {
    let found = host.exec(
        host.cmd("getent").args(["group", DB_GROUP]),
        &[],
        Duration::from_secs(10),
        false,
    )?;
    require(found.status.success(), "missing PostgreSQL socket group")?;
    let row = std::str::from_utf8(&found.stdout)?.trim_end();
    let mut fields = row.split(':');
    require(fields.next() == Some(DB_GROUP), "invalid socket group")?;
    let gid: u32 = fields.nth(1).ok_or("missing socket group id")?.parse()?;
    require(
        gid != 0 && fields.next() == Some("") && fields.next().is_none(),
        "socket group must be a memberless nonzero group",
    )?;
    let groups = host.out(host.cmd("getent").arg("group"))?;
    require(
        groups
            .lines()
            .filter(|l| l.split(':').nth(2).and_then(|g| g.parse::<u32>().ok()) == Some(gid))
            .count()
            == 1,
        "shared socket group id",
    )?;
    let all = host.out(host.cmd("getent").arg("passwd"))?;
    for entry in all.lines() {
        let (_, ids, _, _) = passwd_ids(entry)?;
        require(ids.gid != gid, "socket group is an account's primary group")?;
    }
    Ok(gid)
}

fn make_directory(path: &Path, mode: u32) -> R<()> {
    DirBuilder::new().mode(mode).create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn private_file(path: &Path, contents: &[u8], account: Account) -> R<()> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    chown(path, Some(account.uid), Some(account.gid))?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}

// Construct and chown the new tree behind an unopened root-only directory.
// Once published, only the service user descends into it.
fn prepare(admission: &Alloc, base: &Path, role: &Role, account: Account, uri: &[u8]) -> R<()> {
    let home = child_in(admission, base, role.name)?;
    if matches!(fs::symlink_metadata(&home), Err(e) if e.kind() == ErrorKind::NotFound) {
        let private = td_fs::TempDir::new_in(base, ".identity")?;
        let stage = child_in(admission, private.path(), role.name)?;
        let children = if role.name == "acme" {
            None
        } else {
            let profile = child_in(admission, &stage, role.name)?;
            let runtime = child_in(admission, &profile, "runtime")?;
            let scratch = child_in(admission, &profile, "scratch")?;
            Some([profile, runtime, scratch])
        };
        make_directory(&stage, 0o700)?;
        for dir in children.iter().flatten() {
            make_directory(dir, 0o700)?;
        }
        private_file(
            &child_in(admission, &stage, "runtime-connection")?,
            uri,
            account,
        )?;
        for dir in children
            .iter()
            .flatten()
            .rev()
            .chain(std::iter::once(&stage))
        {
            chown(dir, Some(account.uid), Some(account.gid))?;
            File::open(dir)?.sync_all()?;
        }
        fs::rename(stage, &home)?;
        File::open(base)?.sync_all()?;
    }
    let meta = fs::symlink_metadata(home)?;
    require(
        meta.is_dir()
            && meta.mode() & 0o7777 == 0o700
            && meta.uid() == account.uid
            && meta.gid() == account.gid,
        "service root ownership or mode changed",
    )
}

pub(crate) fn provision(host: &Host, passwords: &Passwords) -> R<()> {
    for binary in [BIN, "/opt/td-mta/bin/td-mta-operator"] {
        files::trusted_binary(host.admission(), Path::new(binary))?;
    }
    let base = Path::new(BASE);
    files::safe_parents(base)?;
    match DirBuilder::new().mode(0o700).create(base) {
        Ok(()) => {
            fs::set_permissions(base, fs::Permissions::from_mode(0o711))?;
            File::open("/var/lib")?.sync_all()?;
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    let meta = fs::symlink_metadata(base)?;
    require(
        meta.is_dir() && meta.uid() == 0 && meta.gid() == 0 && meta.mode() & 0o7777 == 0o711,
        "invalid shared service root",
    )?;
    let accounts = accounts(host, true)?;
    let legacy = legacy_connection(host)?;
    let legacy = std::str::from_utf8(&legacy)?;
    socket_password(
        legacy.strip_suffix('\n').unwrap_or(legacy),
        "td_mta_runtime",
    )?;
    prepare_notifications(host)?;
    let mut storage = [0; URI_BYTES];
    for (role, account) in accounts {
        let pass = passwords
            .get(role.name)
            .ok_or("missing isolated password")?;
        let uri = socket_uri(&mut storage, role.database_user, pass)?;
        prepare(host.admission(), base, role, account, uri.as_bytes())?;
        host.exec(
            as_user(host, role.user, "cmp").args(["-s", role.connection, "-"]),
            uri.as_bytes(),
            Duration::from_secs(10),
            true,
        )?;
    }
    Ok(())
}

fn verify_unit(host: &Host, unit: &str, user: &str) -> R<()> {
    let props = host.out(host.cmd("systemctl").args([
        "show",
        unit,
        "-p",
        "LoadState",
        "-p",
        "User",
        "-p",
        "Group",
    ]))?;
    require(
        props.lines().count() == 3
            && props.lines().any(|l| l == "LoadState=loaded")
            && props.lines().any(|l| l.strip_prefix("User=") == Some(user))
            && props
                .lines()
                .any(|l| l.strip_prefix("Group=") == Some(user)),
        "unexpected effective systemd identity",
    )
}

fn status_field<'a>(status: &'a str, field: &str) -> R<&'a str> {
    status
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(name, value)| (name == field).then(|| value.trim()))
        .ok_or_else(|| "missing process credential field".into())
}

// Room for Linux's 65536 supplementary groups even at ten decimal digits each.
const STATUS_BYTES: usize = 1024 * 1024;

fn process_status<'a>(
    admission: &Alloc,
    bytes: &'a mut Vec<u8>,
    mut input: impl Read,
) -> R<&'a str> {
    bytes.clear();
    let mut chunk = [0; 4096];
    loop {
        let count = match input.read(&mut chunk) {
            Ok(0) => return Ok(std::str::from_utf8(bytes)?),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        require(
            count <= STATUS_BYTES - bytes.len(),
            "oversized process status",
        )?;
        td_alloc::extend_from_slice_in(
            admission,
            bytes,
            chunk.get(..count).ok_or("invalid process status read")?,
        )?;
    }
}

// `db` is the id of the group through which the services reach
// PostgreSQL's shared socket.
fn verify_live(host: &Host, role: &Role, account: Account, db: u32, bytes: &mut Vec<u8>) -> R<()> {
    let pid: u32 = host
        .out(
            host.cmd("systemctl")
                .args(["show", role.unit, "-p", "MainPID", "--value"]),
        )?
        .parse()?;
    require(pid > 1, "missing running service")?;
    let mut path = [0; 64];
    let status = process_status(
        host.admission(),
        bytes,
        File::open(format_into(&mut path, format_args!("/proc/{pid}/status"))?)?,
    )?;
    for (field, id) in [("Uid", account.uid), ("Gid", account.gid)] {
        let fields = status_field(status, field)?;
        require(
            fields.split_whitespace().count() == 4
                && fields
                    .split_whitespace()
                    .all(|v| v.parse::<u32>() == Ok(id)),
            "unexpected live uid or gid",
        )?;
    }
    require(
        live_groups(status_field(status, "Groups")?, account.gid, db)?,
        "unexpected live supplementary groups",
    )?;
    require(
        status_field(status, "NoNewPrivs")? == "1",
        "live service allows new privileges",
    )?;
    let allowed = if role.low_port { 1 << 10 } else { 0 };
    for key in ["CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"] {
        require(
            u64::from_str_radix(status_field(status, key)?, 16)? & !allowed == 0,
            "unexpected live capabilities",
        )?;
    }
    let mounted = fs::metadata(format_into(
        &mut path,
        format_args!("/proc/{pid}/root{MAIL}"),
    )?)?;
    let source = fs::metadata(role.home)?;
    require(
        mounted.ino() == source.ino() && mounted.dev() == source.dev(),
        "private service mount mismatch",
    )
}

// A live service's groups are exactly its own and the socket group.
fn live_groups(groups: &str, own: u32, db: u32) -> R<bool> {
    let (mut seen_own, mut seen_db) = (false, false);
    for value in groups.split_whitespace() {
        let id = value.parse::<u32>()?;
        if id == own {
            seen_own = true;
        } else if id == db {
            seen_db = true;
        } else {
            return Ok(false);
        }
    }
    Ok(seen_own && seen_db)
}

pub(crate) fn verify(host: &Host, live: bool) -> R<()> {
    require(
        installed(host.admission())?,
        "isolated unit settings missing",
    )?;
    let db = db_group(host)?;
    let mut status = Vec::new();
    for (role, account) in accounts(host, false)? {
        verify_unit(host, role.unit, role.user)?;
        if role.name != "acme" {
            verify_unit(host, role.maintenance, role.user)?;
            for performance in [false, true] {
                let mut check = as_user(host, LEGACY, "/usr/bin/sudo");
                check.args(["-n", "-l", "-u", role.user, "--", BIN]);
                check
                    .args(files::status_args(performance))
                    .args(["--runtime", role.runtime]);
                host.run(&mut check)?;
            }
        }
        run_helper(host, role.user, &["check-dac", role.name], &[])?;
        if live {
            verify_live(host, role, account, db, &mut status)?;
        }
    }
    Ok(())
}
