//! Installed service bundles' accounts (SERVICES.md, "Accounts"). Each is a
//! `service` row of the account ledger, which gives it its uid, and, while
//! its service is installed, a row of `/var/lib/td/service-accounts.tsv`,
//! which says what boot publishes for it in passwd and group and in the
//! SSH policy. td-admin's installer records a bundle's accounts with
//! `record` and drops a removed service's rows with `drop_service`; boot
//! publishes with `project` and `ssh_entries`. Nothing here refuses a
//! boot: a row boot cannot publish costs that row.

use crate::allocation::{self, Alloc};
use crate::principal_store::{self, StateFile};
use crate::principals;
use crate::service_bundle::{self, Manifest};
use crate::ssh_policy::{Blocks, ServiceEntry, SERVICE_ROOT};
use crate::workload_accounts::{self, Ledger, O_DIRECTORY, O_NOFOLLOW, O_NONBLOCK};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// The table's name beside the ledger, its staging name and its mode:
/// every account reads it, as it reads passwd.
pub(crate) const FILE_NAME: &str = "service-accounts.tsv";
pub(crate) const STAGED: &str = ".service-accounts.next";
pub(crate) const MODE: u32 = 0o644;
pub(crate) const MAX_BYTES: usize = 32 * 1024;
const MAX_ROWS: usize = 256;
const MAGIC: &str = "td-service-accounts-v1\n";
/// An SSH entry account's password field: an unsupported hash, so td-login
/// refuses it every interactive login and `exec-service-as`, and td-sshd
/// admits it by key alone (td-login/THREAT-MODEL.md).
pub(crate) const KEY_ONLY: &str = service_bundle::KEY_ONLY_MARKER;
const SERVICE_ONLY: &str = service_bundle::SERVICE_ONLY_MARKER;
/// The live SSH policy, `ssh_render::POLICY` under `/`.
const LIVE_POLICY: &str = "/run/td-sshd.conf";
const NO_SHELL: &str = service_bundle::NO_SHELL;
/// The two columns of an account without an SSH entry.
const NO_ENTRY: &str = "-";
/// The account forms the deployment reserves: these, then digits.
const RESERVED_FORMS: &[&str] = &["tda", "tdb", "tdc", "tdi", "tdp", "tdv", "tdw"];

/// An SSH entry: the bundle program that is the account's login shell, and
/// the service's config file holding its operator keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry<'a> {
    pub(crate) program: &'a str,
    pub(crate) keys: &'a str,
}

/// One row: `ACCOUNT<TAB>UID<TAB>SERVICE<TAB>PROGRAM<TAB>KEYS`, the last two
/// `-` for an account without an SSH entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Row<'a> {
    pub(crate) account: &'a str,
    pub(crate) uid: u32,
    pub(crate) service: &'a str,
    pub(crate) entry: Option<Entry<'a>>,
}

/// A row's passwd record: gid equal to uid, the service as comment, home
/// `/home/ACCOUNT` (the image's alias of `/var/home`), and either the SSH
/// entry's marker and its bundle program reached through `current`, or the
/// service marker and no shell.
struct Passwd<'r, 'a>(&'r Row<'a>);

impl fmt::Display for Passwd<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Row {
            account,
            uid,
            service,
            entry,
        } = self.0;
        match entry {
            Some(entry) => write!(
                f,
                "{account}:{KEY_ONLY}:{uid}:{uid}:{service}:/home/{account}:\
                 {SERVICE_ROOT}/{service}/current/bin/{}",
                entry.program
            ),
            None => write!(
                f,
                "{account}:{SERVICE_ONLY}:{uid}:{uid}:{service}:/home/{account}:{NO_SHELL}"
            ),
        }
    }
}

/// A row's group record: its own group, with no member.
struct Group<'r, 'a>(&'r Row<'a>);

impl fmt::Display for Group<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:x:{}:", self.0.account, self.0.uid)
    }
}

/// Why the table, a row or a recorded account is refused. Displayed without
/// allocating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal<'a> {
    Allocation,
    Format,
    Row(usize),
    Unsorted(usize),
    SharedUid(u32),
    TooMany,
    Reserved(&'a str),
    HeldByService(&'a str, &'a str),
    HeldByImage(&'a str),
    UidTaken(&'a str, u32),
    TablesFull(&'a str),
}

impl fmt::Display for Refusal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Allocation => f.write_str("allocation refused"),
            Self::Format => write!(f, "{FILE_NAME} is not bounded canonical ASCII lines"),
            Self::Row(row) => write!(f, "{FILE_NAME} row {row} is malformed"),
            Self::Unsorted(row) => write!(f, "{FILE_NAME} row {row} is duplicate or unsorted"),
            Self::SharedUid(uid) => write!(f, "{FILE_NAME} gives uid {uid} to two accounts"),
            Self::TooMany => write!(f, "{FILE_NAME} would exceed {MAX_ROWS} rows"),
            Self::Reserved(account) => {
                write!(f, "service account {account:?} takes a reserved name")
            }
            Self::HeldByService(account, service) => {
                write!(
                    f,
                    "service account {account:?} belongs to service {service:?}"
                )
            }
            Self::HeldByImage(account) => write!(
                f,
                "service account {account:?} names an account or group, or a group member, passwd or group holds"
            ),
            Self::TablesFull(account) => write!(
                f,
                "service account {account:?} would take passwd or group past its bound"
            ),
            Self::UidTaken(account, uid) => write!(
                f,
                "service account {account:?}'s uid {uid} belongs to another account or group"
            ),
        }
    }
}

impl From<allocation::Error> for Refusal<'_> {
    fn from(_: allocation::Error) -> Self {
        Self::Allocation
    }
}

impl From<allocation::FormatError> for Refusal<'_> {
    fn from(_: allocation::FormatError) -> Self {
        Self::Allocation
    }
}

fn canonical_uid(text: &str) -> Option<u32> {
    if !workload_accounts::canonical_decimal(text) {
        return None;
    }
    text.parse().ok()
}

/// The table's rows, appended to `rows` in order: canonical lines, sorted by
/// account, one uid to an account.
pub(crate) fn parse<'a>(
    admission: &Alloc,
    text: &'a str,
    rows: &mut Vec<Row<'a>>,
) -> Result<(), Refusal<'a>> {
    if text.len() > MAX_BYTES || !text.is_ascii() || !text.ends_with('\n') {
        return Err(Refusal::Format);
    }
    let body = text.strip_prefix(MAGIC).ok_or(Refusal::Format)?;
    let start = rows.len();
    for (index, line) in body.split_terminator('\n').enumerate() {
        let number = index.saturating_add(1);
        if index >= MAX_ROWS {
            return Err(Refusal::TooMany);
        }
        let mut fields = line.split('\t');
        let (Some(account), Some(uid), Some(service), Some(program), Some(keys), None) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err(Refusal::Row(number));
        };
        let entry = match (program, keys) {
            (NO_ENTRY, NO_ENTRY) => None,
            (program, keys)
                if service_bundle::is_program_name(program)
                    && service_bundle::is_service_name(keys) =>
            {
                Some(Entry { program, keys })
            }
            _ => return Err(Refusal::Row(number)),
        };
        let uid = canonical_uid(uid).ok_or(Refusal::Row(number))?;
        if !workload_accounts::valid_service_name(account)
            || !service_bundle::is_service_name(service)
        {
            return Err(Refusal::Row(number));
        }
        let earlier = rows.get(start..).unwrap_or_default();
        if earlier.last().is_some_and(|last| last.account >= account) {
            return Err(Refusal::Unsorted(number));
        }
        if earlier.iter().any(|row| row.uid == uid) {
            return Err(Refusal::SharedUid(uid));
        }
        let row = Row {
            account,
            uid,
            service,
            entry,
        };
        allocation::push_in(admission, rows, row)?;
    }
    Ok(())
}

/// `rows`, sorted by account, as the table's text.
fn encode<'a>(admission: &Alloc, rows: &[Row<'a>]) -> Result<String, Refusal<'a>> {
    let mut text = allocation::string_in(admission, MAGIC)?;
    for row in rows {
        let (program, keys) = match row.entry {
            Some(entry) => (entry.program, entry.keys),
            None => (NO_ENTRY, NO_ENTRY),
        };
        allocation::write_fmt_in(
            admission,
            &mut text,
            format_args!(
                "{}\t{}\t{}\t{program}\t{keys}\n",
                row.account, row.uid, row.service
            ),
        )?;
    }
    Ok(text)
}

/// Whether `name` is root's or of a form the deployment reserves for its
/// sessions, notebooks and workloads.
fn reserved(name: &str) -> bool {
    name == "root"
        || RESERVED_FORMS.iter().any(|form| {
            name.strip_prefix(form).is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            })
        })
}

/// Whether any line of `text` names `name` in its first field, however
/// malformed the rest: a collision check fails closed.
fn names(text: &str, name: &str) -> bool {
    text.lines()
        .any(|line| line.split(':').next() == Some(name))
}

/// Whether `text` holds exactly one line naming `name`, and that line is
/// `record` exactly.
fn holds_exactly(text: &str, name: &str, record: &dyn fmt::Display) -> bool {
    let mut lines = text
        .lines()
        .filter(|line| line.split(':').next() == Some(name));
    let (Some(line), None) = (lines.next(), lines.next()) else {
        return false;
    };
    // A record is far shorter; a longer line cannot be it.
    let mut buffer = [0u8; 512];
    allocation::format_into(&mut buffer, format_args!("{record}")).is_ok_and(|text| text == line)
}

/// Whether `passwd` and `group` name `account` once each, exactly as boot
/// publishes it for an account of `service` at `uid`, whatever SSH entry its
/// row then had. The record names its service, so no other service's account
/// and no account the image names passes.
fn publishes(passwd: &str, group: &str, account: &str, uid: u32, service: &str) -> bool {
    let program = passwd
        .lines()
        .find(|line| line.split(':').next() == Some(account))
        .and_then(|line| line.rsplit(':').next())
        .and_then(|shell| shell.strip_prefix(SERVICE_ROOT)?.strip_prefix('/'))
        .and_then(|shell| shell.strip_prefix(service)?.strip_prefix("/current/bin/"))
        .filter(|program| service_bundle::is_program_name(program));
    let row = Row {
        account,
        uid,
        service,
        // The passwd record holds no keys file.
        entry: program.map(|program| Entry { program, keys: "" }),
    };
    holds_exactly(passwd, account, &Passwd(&row)) && holds_exactly(group, account, &Group(&row))
}

/// Whether a group of `text` lists `name` as a member: a service account
/// belongs to no supplementary group.
fn listed_member(text: &str, name: &str) -> bool {
    text.lines().any(|line| {
        line.split(':')
            .nth(3)
            .is_some_and(|members| members.split(',').any(|member| member == name))
    })
}

/// Whether passwd `passwd` or group `group` assigns `id`, as a uid, a gid or
/// a group's gid, apart from the account `own` and its group.
fn id_held(passwd: &str, group: &str, own: Option<&str>, id: u32) -> bool {
    let held = |text: &str, columns: &[usize]| {
        text.lines().any(|line| {
            let mut fields = line.split(':');
            if fields.next().is_some_and(|name| Some(name) == own) {
                return false;
            }
            let fields = [fields.next(), fields.next(), fields.next()];
            columns.iter().any(|column| {
                fields
                    .get(*column)
                    .copied()
                    .flatten()
                    .and_then(canonical_uid)
                    == Some(id)
            })
        })
    };
    // After the name: passwd's uid and gid, group's gid.
    held(passwd, &[1, 2]) || held(group, &[1])
}

/// What recording did for one of a manifest's accounts: its uid, and
/// whether passwd already publishes it at that uid, so no reboot is needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Recorded<'a> {
    pub(crate) account: &'a str,
    pub(crate) uid: u32,
    pub(crate) published: bool,
}

/// The ledger and table texts after recording `manifest`'s accounts, as an
/// install or update of its service does: every account takes or keeps its
/// ledger row, and the service's table rows become exactly its accounts.
/// The ledger text is none when it is unchanged. An account is refused
/// that takes a reserved name, that another service's row holds, that a
/// group of `group` lists as a member, or whose name or uid an account or
/// group of `passwd` or `group`, the installed tables, holds; the one
/// passwd line and one group line naming the account are the service's
/// own when boot published them for this service (`publishes`). An
/// account is published when the tables hold exactly its new records and,
/// for an SSH entry account, `policy`, this boot's SSH policy, holds its
/// block. `recorded` receives each account in manifest order.
pub(crate) fn record<'m>(
    admission: &Alloc,
    manifest: &Manifest<'_, 'm>,
    ledger: Option<&str>,
    table: Option<&str>,
    passwd: &str,
    group: &str,
    policy: &str,
    recorded: &mut Vec<Recorded<'m>>,
) -> Result<(Option<String>, String), String> {
    let refused = |refusal: Refusal<'_>| {
        allocation::format_in(admission, format_args!("{refusal}")).unwrap_or_default()
    };
    let service = manifest.service().name;
    let original = match ledger {
        Some(text) => Ledger::parse(text)?,
        None => Ledger::default(),
    };
    // A desktop's ledger stays v1, which its retained deployment reads; a
    // server's holds no workload row (SERVICES.md, "Accounts").
    if original.holds_workloads() {
        return Err("service accounts are recorded only on a server, whose account ledger holds no workload account".into());
    }
    let mut prior = Vec::new();
    if let Some(text) = table {
        parse(admission, text, &mut prior).map_err(refused)?;
    }
    let program = manifest
        .ssh_shell()
        .strip_prefix("bin/")
        .unwrap_or_default();
    let mut rows = Vec::new();
    for row in prior.iter().filter(|row| row.service != service) {
        allocation::push_in(admission, &mut rows, *row).map_err(|error| refused(error.into()))?;
    }
    let mut next: Option<Ledger> = None;
    for account in manifest.accounts() {
        let name = account.name;
        if reserved(name) {
            return Err(refused(Refusal::Reserved(name)));
        }
        if let Some(other) = prior
            .iter()
            .find(|row| row.account == name && row.service != service)
        {
            return Err(refused(Refusal::HeldByService(name, other.service)));
        }
        // The service's own account: boot published exactly its record, at
        // the uid the table or the ledger gives the name.
        let own = prior
            .iter()
            .find(|row| row.account == name)
            .map(|row| row.uid)
            .or_else(|| next.as_ref().unwrap_or(&original).service_uid(name))
            .is_some_and(|uid| publishes(passwd, group, name, uid, service));
        if listed_member(group, name) || !own && (names(passwd, name) || names(group, name)) {
            return Err(refused(Refusal::HeldByImage(name)));
        }
        // A uid another account or group holds, or another table row: a
        // lost ledger forgets rows, never what the table still records.
        let taken = |uid: u32| {
            id_held(passwd, group, own.then_some(name), uid)
                || prior
                    .iter()
                    .any(|row| row.account != name && row.uid == uid)
        };
        let current = next.as_ref().unwrap_or(&original);
        let (allocated, uid) = current.allocate_service(name, taken).map_err(|error| {
            allocation::format_in(admission, format_args!("service account {name:?}: {error}"))
                .unwrap_or_default()
        })?;
        if taken(uid) {
            return Err(refused(Refusal::UidTaken(name, uid)));
        }
        if allocated.is_some() {
            next = allocated;
        }
        let row = Row {
            account: name,
            uid,
            service,
            entry: account.ssh.map(|keys| Entry { program, keys }),
        };
        // Published means this boot's tables and SSH policy already say
        // what the row says, so no reboot is needed for it.
        let published = holds_exactly(passwd, name, &Passwd(&row))
            && holds_exactly(group, name, &Group(&row))
            && row.entry.is_none_or(|entry| {
                let mut buffer = [0u8; 512];
                let block = [ServiceEntry {
                    account: name,
                    service,
                    keys: entry.keys,
                }];
                allocation::format_into(&mut buffer, format_args!("{}", Blocks(&block)))
                    .is_ok_and(|block| policy.contains(block))
            });
        allocation::push_in(admission, &mut rows, row).map_err(|error| refused(error.into()))?;
        allocation::push_in(
            admission,
            recorded,
            Recorded {
                account: name,
                uid,
                published,
            },
        )
        .map_err(|error| refused(error.into()))?;
    }
    if rows.len() > MAX_ROWS {
        return Err(refused(Refusal::TooMany));
    }
    rows.sort_unstable_by(|a, b| a.account.cmp(b.account));
    let text = encode(admission, &rows).map_err(refused)?;
    // The table's own rules hold on what is published.
    parse(admission, &text, &mut Vec::new()).map_err(refused)?;
    Ok((next.map(|ledger| ledger.encode()), text))
}

/// The table text without `service`'s rows, as a removal leaves it, and how
/// many rows it took; the ledger keeps their rows.
pub(crate) fn drop_service(
    admission: &Alloc,
    service: &str,
    table: Option<&str>,
) -> Result<(String, usize), String> {
    let refused = |refusal: Refusal<'_>| {
        allocation::format_in(admission, format_args!("{refusal}")).unwrap_or_default()
    };
    let mut rows = Vec::new();
    if let Some(text) = table {
        parse(admission, text, &mut rows).map_err(refused)?;
    }
    let before = rows.len();
    rows.retain(|row| row.service != service);
    let text = encode(admission, &rows).map_err(refused)?;
    Ok((text, before - rows.len()))
}

const STATE_FILE: StateFile = StateFile {
    name: FILE_NAME,
    staged: STAGED,
    mode: MODE,
    limit: MAX_BYTES as u64,
};

/// `record-service-accounts MANIFEST`, the installer's operation: records
/// the accounts of the bundle manifest at `path` against the live machine's
/// passwd and group under the principal lock, then writes one
/// `TD-SERVICE-ACCOUNT<TAB>NAME<TAB>UID<TAB>published|pending` line per
/// account to `out`; a pending account is published at the next boot.
pub(crate) fn record_manifest(
    admission: &Alloc,
    path: &Path,
    out: &mut impl Write,
) -> Result<(), String> {
    let failed = |what: &str, error: &dyn fmt::Display| {
        allocation::format_in(admission, format_args!("{what}: {error}")).unwrap_or_default()
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
        .map_err(|error| failed("open the manifest", &error))?;
    if !file
        .metadata()
        .map_err(|error| failed("inspect the manifest", &error))?
        .is_file()
    {
        return Err(failed("read the manifest", &"not a regular file"));
    }
    let mut text =
        allocation::with_capacity_in(admission, service_bundle::MAX_BYTES.saturating_add(1))
            .map_err(|error| failed("read the manifest", &error))?;
    file.take(service_bundle::MAX_BYTES as u64 + 1)
        .read_to_end(&mut text)
        .map_err(|error| failed("read the manifest", &error))?;
    let mut storage = service_bundle::Storage::new();
    let manifest = service_bundle::parse(&text, &mut storage)
        .map_err(|error| failed("the manifest", &error))?;
    let (passwd, group) = principals::installed_tables()?;
    // This boot's SSH policy, which says whether an entry account's keys
    // are already in force; unreadable, every entry account is pending.
    let mut policy = String::new();
    if let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(LIVE_POLICY)
    {
        let bound = principals::MAX_BYTES;
        if !file.metadata().is_ok_and(|metadata| metadata.is_file())
            || allocation::reserve_string_in(admission, &mut policy, bound.saturating_add(1))
                .is_err()
            || file
                .take(bound as u64 + 1)
                .read_to_string(&mut policy)
                .is_err()
            || policy.len() > bound
        {
            policy.clear();
        }
    }
    let mut recorded = Vec::new();
    principal_store::change_service_accounts(&STATE_FILE, |ledger, table| {
        let (ledger, table) = record(
            admission,
            &manifest,
            ledger,
            table,
            &passwd,
            &group,
            &policy,
            &mut recorded,
        )?;
        Ok((ledger, Some(table)))
    })?;
    for account in &recorded {
        let state = if account.published {
            "published"
        } else {
            "pending"
        };
        writeln!(
            out,
            "TD-SERVICE-ACCOUNT\t{}\t{}\t{state}",
            account.account, account.uid
        )
        .map_err(|error| failed("report", &error))?;
    }
    Ok(())
}

/// `drop-service-accounts SERVICE`, a removal's operation: removes the
/// service's table rows, so the next boot publishes none of its accounts,
/// and writes `TD-SERVICE-ACCOUNTS-DROPPED<TAB>COUNT` to `out`. The ledger
/// keeps their uids for a reinstall.
pub(crate) fn drop_named(
    admission: &Alloc,
    service: &str,
    out: &mut impl Write,
) -> Result<(), String> {
    if !service_bundle::is_service_name(service) {
        return Err("invalid service name".into());
    }
    let mut count = 0;
    principal_store::change_service_accounts(&STATE_FILE, |_, table| {
        if table.is_none() {
            return Ok((None, None));
        }
        let (text, dropped) = drop_service(admission, service, table)?;
        count = dropped;
        Ok((None, (dropped > 0).then_some(text)))
    })?;
    writeln!(out, "TD-SERVICE-ACCOUNTS-DROPPED\t{count}").map_err(|error| {
        allocation::format_in(admission, format_args!("report: {error}")).unwrap_or_default()
    })
}

/// ROOT's `var/lib/td`, reached one component at a time without following
/// a link, each a directory `owner` owns that no group or other may write:
/// none when `var/lib` or `var/lib/td` is absent, as on a fresh server.
fn state_directory(
    admission: &Alloc,
    root: &Path,
    owner: (u32, u32),
) -> Result<Option<File>, String> {
    let failed = |what: &str, error: &dyn fmt::Display| {
        allocation::format_in(admission, format_args!("{what} var/lib/td: {error}"))
            .unwrap_or_default()
    };
    let trusted = |directory: File| {
        let metadata = directory
            .metadata()
            .map_err(|error| failed("inspect", &error))?;
        if !metadata.is_dir()
            || (metadata.uid(), metadata.gid()) != owner
            || metadata.mode() & 0o022 != 0
        {
            return Err(failed("trust", &"a component is not root-controlled"));
        }
        Ok(directory)
    };
    let open = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_DIRECTORY)
            .open(path)
    };
    let mut directory = trusted(open(root).map_err(|error| failed("open", &error))?)?;
    let mut path = String::new();
    for (component, optional) in [("var", false), ("lib", true), ("td", true)] {
        path.clear();
        allocation::write_fmt_in(
            admission,
            &mut path,
            format_args!("/proc/self/fd/{}/{component}", directory.as_raw_fd()),
        )
        .map_err(|error| failed("locate", &error))?;
        directory = match open(Path::new(&path)) {
            Ok(next) => trusted(next)?,
            Err(error) if optional && error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None)
            }
            Err(error) => return Err(failed("open", &error)),
        };
    }
    Ok(Some(directory))
}

/// The table in ROOT's `var/lib/td` (`state_directory`), read into `text`
/// as every reader reads it: opened without following a link, a
/// single-link regular file of mode 0644 that `owner` owns, read to its
/// bound. False when it or its directory is absent.
pub(crate) fn read(
    admission: &Alloc,
    root: &Path,
    owner: (u32, u32),
    text: &mut String,
) -> Result<bool, String> {
    match state_directory(admission, root, owner)? {
        Some(directory) => read_in(admission, &directory, owner, text),
        None => Ok(false),
    }
}

fn read_in(
    admission: &Alloc,
    directory: &File,
    owner: (u32, u32),
    text: &mut String,
) -> Result<bool, String> {
    let failed = |what: &str, error: &dyn fmt::Display| {
        allocation::format_in(admission, format_args!("{what} {FILE_NAME}: {error}"))
            .unwrap_or_default()
    };
    let mut path = String::new();
    allocation::write_fmt_in(
        admission,
        &mut path,
        format_args!("/proc/self/fd/{}/{FILE_NAME}", directory.as_raw_fd()),
    )
    .map_err(|error| failed("locate", &error))?;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(failed("open", &error)),
    };
    let metadata = file.metadata().map_err(|error| failed("inspect", &error))?;
    if !metadata.is_file()
        || (metadata.uid(), metadata.gid()) != owner
        || metadata.mode() & 0o7777 != MODE
        || metadata.nlink() != 1
        || metadata.len() > MAX_BYTES as u64
    {
        return Err(failed(
            "admit",
            &"not one bounded, single-link, root-owned regular file of mode 0644",
        ));
    }
    allocation::reserve_string_in(admission, text, MAX_BYTES.saturating_add(1))
        .map_err(|error| failed("read", &error))?;
    file.take(MAX_BYTES as u64 + 1)
        .read_to_string(text)
        .map_err(|error| failed("read", &error))?;
    Ok(true)
}

fn report(args: fmt::Arguments<'_>) {
    // A line on the console is all a refusal costs; a failed write changes
    // nothing boot does.
    let _ = writeln!(std::io::stderr().lock(), "td-firstboot: {args}");
}

/// Boot's publication (SERVICES.md, "Accounts"): appends to `passwd` and
/// `group` the records of each row of ROOT's table that the ledger holds at
/// its uid, whose name is no reserved form, that `admit` accepts as the
/// tables would then stand, and whose home `home` prepares. Each published
/// and each refused account is reported on stderr; a refusal, an absent or
/// unreadable table or ledger, costs only rows. `owner` owns ROOT's state.
/// Returns how many accounts it published.
pub(crate) fn project(
    admission: &Alloc,
    root: &Path,
    owner: (u32, u32),
    passwd: &mut String,
    group: &mut String,
    admit: impl Fn(&str, &str) -> Result<(), String>,
    mut home: impl FnMut(&str, u32) -> Result<(), String>,
) -> usize {
    let directory = match state_directory(admission, root, owner) {
        Ok(Some(directory)) => directory,
        Ok(None) => return 0,
        Err(error) => {
            report(format_args!("service accounts not published: {error}"));
            return 0;
        }
    };
    let mut text = String::new();
    match read_in(admission, &directory, owner, &mut text) {
        Ok(true) => {}
        Ok(false) => return 0,
        Err(error) => {
            report(format_args!("service accounts not published: {error}"));
            return 0;
        }
    }
    let mut rows = Vec::new();
    if let Err(refusal) = parse(admission, &text, &mut rows) {
        report(format_args!("service accounts not published: {refusal}"));
        return 0;
    }
    if rows.is_empty() {
        return 0;
    }
    // The ledger beside the table, through the same pinned directory.
    let mut pinned = String::new();
    let ledger = allocation::write_fmt_in(
        admission,
        &mut pinned,
        format_args!("/proc/self/fd/{}/.", directory.as_raw_fd()),
    )
    .map_err(|error| allocation::format_in(admission, format_args!("{error}")).unwrap_or_default())
    .and_then(|()| workload_accounts::load_from(Path::new(&pinned), owner));
    let ledger = match ledger {
        Ok(ledger) => ledger,
        Err(error) => {
            report(format_args!(
                "service accounts not published: the account ledger: {error}"
            ));
            return 0;
        }
    };
    let mut published = 0;
    for row in &rows {
        let kept = (passwd.len(), group.len());
        let result = publish_row(admission, row, &ledger, passwd, group, &admit, &mut home);
        match result {
            Ok(()) => {
                published += 1;
                report(format_args!(
                    "service account {} published uid {} for {}",
                    row.account, row.uid, row.service
                ));
            }
            Err(reason) => {
                passwd.truncate(kept.0);
                group.truncate(kept.1);
                report(format_args!(
                    "service account {} of {} not published: {reason}",
                    row.account, row.service
                ));
            }
        }
    }
    published
}

fn publish_row(
    admission: &Alloc,
    row: &Row<'_>,
    ledger: &Ledger,
    passwd: &mut String,
    group: &mut String,
    admit: &impl Fn(&str, &str) -> Result<(), String>,
    home: &mut impl FnMut(&str, u32) -> Result<(), String>,
) -> Result<(), String> {
    let refused = |refusal: Refusal<'_>| {
        allocation::format_in(admission, format_args!("{refusal}")).unwrap_or_default()
    };
    if ledger.service_uid(row.account) != Some(row.uid) {
        return Err("the account ledger does not hold it at this uid".into());
    }
    if reserved(row.account) {
        return Err(refused(Refusal::Reserved(row.account)));
    }
    if listed_member(group, row.account) {
        return Err(refused(Refusal::HeldByImage(row.account)));
    }
    allocation::write_fmt_in(admission, passwd, format_args!("{}\n", Passwd(row)))
        .and_then(|()| allocation::write_fmt_in(admission, group, format_args!("{}\n", Group(row))))
        .map_err(|error| refused(error.into()))?;
    // The published tables keep the bound every reader holds them to.
    if passwd.len() > principals::MAX_BYTES || group.len() > principals::MAX_BYTES {
        return Err(refused(Refusal::TablesFull(row.account)));
    }
    admit(passwd, group)?;
    home(row.account, row.uid)
}

/// The SSH entry accounts of ROOT's table that boot published: each whose
/// record `passwd`, the published table, holds exactly. `text` holds the
/// table, which the entries borrow. An unreadable table is reported and
/// gives none.
pub(crate) fn ssh_entries<'t>(
    admission: &Alloc,
    root: &Path,
    owner: (u32, u32),
    passwd: &str,
    text: &'t mut String,
    entries: &mut Vec<ServiceEntry<'t>>,
) {
    match read(admission, root, owner, text) {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            report(format_args!("service SSH entries not rendered: {error}"));
            return;
        }
    }
    let mut rows = Vec::new();
    if let Err(refusal) = parse(admission, text, &mut rows) {
        report(format_args!("service SSH entries not rendered: {refusal}"));
        return;
    }
    let mut line = String::new();
    for row in &rows {
        let Some(entry) = row.entry else {
            continue;
        };
        line.clear();
        if allocation::write_fmt_in(admission, &mut line, format_args!("{}", Passwd(row))).is_err()
        {
            report(format_args!(
                "service SSH entries not rendered: allocation refused"
            ));
            entries.clear();
            return;
        }
        if !passwd.lines().any(|held| held == line) {
            continue;
        }
        let entry = ServiceEntry {
            account: row.account,
            service: row.service,
            keys: entry.keys,
        };
        if allocation::push_in(admission, entries, entry).is_err() {
            report(format_args!(
                "service SSH entries not rendered: allocation refused"
            ));
            entries.clear();
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::ssh_policy::{self, Form, Provisioned};
    use std::os::unix::fs::PermissionsExt;

    /// td-svc holds a bundle unit's account to the record published here,
    /// whose markers and shells are the manifest's; the SSH policy keeps
    /// its own copy of the bundle root for crates without the manifest.
    #[test]
    fn the_ssh_policy_names_the_manifests_bundle_root() {
        assert_eq!(SERVICE_ROOT, service_bundle::SERVICE_ROOT);
    }

    /// The forge manifest's accounts and enough of the rest to parse; the
    /// engine holds the shipped manifest's accounts to the ledger's.
    const FORGE: &str = "[service]\n\
        name=forge\n\
        interface=1\n\
        state-version=5\n\
        config=operator-keys primary\n\
        \n\
        [account td-git]\n\
        ssh=operator-keys\n\
        \n\
        [account td-publish]\n\
        \n\
        [account td-review-https]\n\
        \n\
        [runtime-dir td-forge]\n\
        owner=td-git\n\
        mode=0700\n\
        \n\
        [unit forge-db]\n\
        type=daemon\n\
        account=td-git\n\
        exec=bin/td-forge appliance database\n\
        restart=always\n\
        \n\
        [unit forge-receive-primary]\n\
        type=daemon\n\
        account=td-publish\n\
        exec=bin/td-forge appliance serve-primary\n\
        restart=always\n\
        \n\
        [unit forge-review-https]\n\
        type=daemon\n\
        account=td-review-https\n\
        exec=bin/td-forge appliance review-https\n\
        restart=always\n";
    const PASSWD: &str =
        "root:!:0:0:root:/root:/bin/sh\ntester::1000:1000:Tester:/home/tester:/bin/sh\n";
    const GROUP: &str = "root:x:0:\ntester:x:1000:\n";
    const FORGE_TABLE: &str = "td-service-accounts-v1\n\
        td-git\t980\tforge\ttd-forge\toperator-keys\n\
        td-publish\t981\tforge\t-\t-\n\
        td-review-https\t979\tforge\t-\t-\n";
    const GIT: &str =
        "td-git:td-service-key-only:980:980:forge:/home/td-git:/var/opt/forge/current/bin/td-forge";
    const PUBLISH: &str = "td-publish:!td-service:981:981:forge:/home/td-publish:/bin/false";
    const REVIEW: &str =
        "td-review-https:!td-service:979:979:forge:/home/td-review-https:/bin/false";

    fn with_manifest<T>(text: &str, run: impl FnOnce(&Manifest<'_, '_>) -> T) -> T {
        let mut storage = service_bundle::Storage::new();
        let manifest = service_bundle::parse(text.as_bytes(), &mut storage).unwrap();
        run(&manifest)
    }

    /// The forge's td-git block in this boot's SSH policy.
    const FORGE_BLOCK: &str = "Match User td-git\n\tAuthorizedKeysFile /var/opt/forge/config/operator-keys .ssh/authorized_keys\n\tPermitTTY no\n\tMaxSessions 1\n";

    fn record_text(
        manifest: &str,
        ledger: Option<&str>,
        table: Option<&str>,
        passwd: &str,
        group: &str,
    ) -> Result<(Option<String>, String, Vec<(String, u32, bool)>), String> {
        record_with(manifest, ledger, table, passwd, group, FORGE_BLOCK)
    }

    fn record_with(
        manifest: &str,
        ledger: Option<&str>,
        table: Option<&str>,
        passwd: &str,
        group: &str,
        policy: &str,
    ) -> Result<(Option<String>, String, Vec<(String, u32, bool)>), String> {
        with_manifest(manifest, |manifest| {
            let mut recorded = Vec::new();
            let (ledger, table) = record(
                &Alloc::UNLIMITED,
                manifest,
                ledger,
                table,
                passwd,
                group,
                policy,
                &mut recorded,
            )?;
            let recorded = recorded
                .iter()
                .map(|row| (row.account.to_owned(), row.uid, row.published))
                .collect();
            Ok((ledger, table, recorded))
        })
    }

    /// The forge manifest as another service's, whose accounts are
    /// `SERVICE-git` (no SSH entry), `SERVICE-db` and `SERVICE-relay`.
    fn renamed(service: &str) -> String {
        FORGE
            .replace("name=forge", &format!("name={service}"))
            .replace("forge-", &format!("{service}-"))
            .replace("td-publish", &format!("{service}-db"))
            .replace("td-review-https", &format!("{service}-relay"))
            .replace(
                "[account td-git]\nssh=operator-keys",
                &format!("[account {service}-git]"),
            )
            .replace("=td-git", &format!("={service}-git"))
    }

    fn mail() -> String {
        renamed("mail")
    }

    #[test]
    fn the_table_is_canonical_sorted_and_one_uid_to_an_account() {
        let alloc = Alloc::UNLIMITED;
        let mut rows = Vec::new();
        parse(&alloc, FORGE_TABLE, &mut rows).unwrap();
        assert_eq!(
            rows.first().copied(),
            Some(Row {
                account: "td-git",
                uid: 980,
                service: "forge",
                entry: Some(Entry {
                    program: "td-forge",
                    keys: "operator-keys"
                }),
            })
        );
        assert_eq!(encode(&alloc, &rows).unwrap(), FORGE_TABLE);
        assert_eq!(
            format!("{}", Passwd(&rows[0])),
            GIT,
            "the SSH entry reaches its bundle program through current"
        );
        assert_eq!(format!("{}", Passwd(&rows[1])), PUBLISH);
        assert_eq!(format!("{}", Group(&rows[1])), "td-publish:x:981:");
        parse(&alloc, "td-service-accounts-v1\n", &mut Vec::new()).unwrap();
        for (text, refusal) in [
            ("td-service-accounts-v1", Refusal::Format),
            ("td-service-accounts-v2\n", Refusal::Format),
            (
                "td-service-accounts-v1\na\t1\ts\t-\t-\nb\t1\ts\t-\t-\n",
                Refusal::SharedUid(1),
            ),
            (
                "td-service-accounts-v1\nb\t1\ts\t-\t-\na\t2\ts\t-\t-\n",
                Refusal::Unsorted(2),
            ),
            (
                "td-service-accounts-v1\na\t1\ts\t-\t-\na\t2\ts\t-\t-\n",
                Refusal::Unsorted(2),
            ),
            ("td-service-accounts-v1\na\t01\ts\t-\t-\n", Refusal::Row(1)),
            ("td-service-accounts-v1\na\t1\ts\tp\t-\n", Refusal::Row(1)),
            ("td-service-accounts-v1\na\t1\ts\t-\tk\n", Refusal::Row(1)),
            (
                "td-service-accounts-v1\na\t1\ts\t../p\tk\n",
                Refusal::Row(1),
            ),
            ("td-service-accounts-v1\na\t1\ts\tp\tk/x\n", Refusal::Row(1)),
            ("td-service-accounts-v1\nA\t1\ts\t-\t-\n", Refusal::Row(1)),
            ("td-service-accounts-v1\na:b\t1\ts\t-\t-\n", Refusal::Row(1)),
            (
                "td-service-accounts-v1\na\t1\ts\t-\t-\tx\n",
                Refusal::Row(1),
            ),
            ("td-service-accounts-v1\na\t1\ts\t-\n", Refusal::Row(1)),
        ] {
            assert_eq!(
                parse(&alloc, text, &mut Vec::new()),
                Err(refusal),
                "{text:?}"
            );
        }
        let mut many = String::from(MAGIC);
        for index in 0..=MAX_ROWS {
            many.push_str(&format!("a{index:04}\t{index}\ts\t-\t-\n"));
        }
        assert_eq!(parse(&alloc, &many, &mut Vec::new()), Err(Refusal::TooMany));
    }

    #[test]
    fn recording_carries_the_forge_and_publishes_the_ledger_before_any_row_needs_it() {
        let (ledger, table, recorded) = record_text(FORGE, None, None, PASSWD, GROUP).unwrap();
        let ledger = ledger.unwrap();
        assert_eq!(
            ledger,
            "td-accounts-v2\nservice\ttd-git\t980\nservice\ttd-publish\t981\nservice\ttd-review-https\t979\n"
        );
        assert_eq!(table, FORGE_TABLE);
        assert_eq!(
            recorded,
            [
                ("td-git".to_owned(), 980, false),
                ("td-publish".to_owned(), 981, false),
                ("td-review-https".to_owned(), 979, false),
            ]
        );
        // Once boot publishes them, a reinstall finds every row and the
        // accounts as published: no ledger change, nothing pending.
        let passwd = format!("{PASSWD}{GIT}\n{PUBLISH}\n{REVIEW}\n");
        let group = format!("{GROUP}td-git:x:980:\ntd-publish:x:981:\ntd-review-https:x:979:\n");
        let (again, table, recorded) =
            record_text(FORGE, Some(&ledger), Some(FORGE_TABLE), &passwd, &group).unwrap();
        assert_eq!(again, None);
        assert_eq!(table, FORGE_TABLE);
        assert!(recorded.iter().all(|(_, _, published)| *published));
        // A second service takes the lowest free uids, past what passwd holds.
        let passwd_50000 = format!("{passwd}held::50000:50000::/:/bin/false\n");
        let (next, table, recorded) = record_text(
            &mail(),
            Some(&ledger),
            Some(FORGE_TABLE),
            &passwd_50000,
            &group,
        )
        .unwrap();
        let next = next.unwrap();
        assert_eq!(
            recorded,
            [
                ("mail-git".to_owned(), 50001, false),
                ("mail-db".to_owned(), 50002, false),
                ("mail-relay".to_owned(), 50003, false),
            ]
        );
        let mut rows = Vec::new();
        parse(&Alloc::UNLIMITED, &table, &mut rows).unwrap();
        assert_eq!(rows.len(), 6);
        assert!(table.contains("mail-git\t50001\tmail\t-\t-\n"));
        assert!(table.contains("td-git\t980\tforge\ttd-forge\toperator-keys\n"));
        let parsed = Ledger::parse(&next).unwrap();
        assert_eq!(parsed.service_uid("mail-relay"), Some(50003));
        assert_eq!(parsed.service_uid("td-git"), Some(980));
        // A removal drops only its own rows; the ledger keeps the uids.
        let (dropped, count) = drop_service(&Alloc::UNLIMITED, "mail", Some(&table)).unwrap();
        assert_eq!((dropped.as_str(), count), (FORGE_TABLE, 3));
        assert_eq!(
            drop_service(&Alloc::UNLIMITED, "mail", Some(&dropped)).unwrap(),
            (FORGE_TABLE.to_owned(), 0)
        );
        // Reinstalled, it takes its old uids back.
        let (unchanged, _, recorded) =
            record_text(&mail(), Some(&next), Some(&dropped), &passwd, &group).unwrap();
        assert_eq!(unchanged, None);
        assert_eq!(recorded.first().map(|row| row.1), Some(50001));
    }

    #[test]
    fn recording_refuses_collisions_with_image_human_workload_and_other_service_accounts() {
        let forge = record_text(FORGE, None, None, PASSWD, GROUP).unwrap();
        let ledger = forge.0.unwrap();
        // The forge image's own accounts are image accounts: the bundle may not
        // take them over by name, and its carried uid is no one else's.
        for (passwd, group) in [
            (format!("{PASSWD}{GIT}\n"), GROUP.to_owned()),
            (PASSWD.to_owned(), format!("{GROUP}td-publish:x:2000:\n")),
            (
                format!("{PASSWD}other::980:980::/:/bin/false\n"),
                GROUP.to_owned(),
            ),
            (PASSWD.to_owned(), format!("{GROUP}other:x:979:\n")),
            (
                PASSWD.to_owned(),
                format!("{GROUP}wheel:x:10:tester,td-git\n"),
            ),
        ] {
            let error = record_text(FORGE, None, None, &passwd, &group).unwrap_err();
            assert!(
                error.contains("passwd or group holds")
                    || error.contains("carried uid")
                    || error.contains("belongs to another"),
                "{error}"
            );
        }
        // Published as the service's own only when exactly as recorded.
        let wrong_uid =
            format!("{PASSWD}td-git:td-service-key-only:981:981:forge:/home/td-git:/bin/false\n");
        assert!(record_text(FORGE, Some(&ledger), Some(FORGE_TABLE), &wrong_uid, GROUP).is_err());
        // A row the ledger lost still holds its uid against a new account.
        let (_, table, recorded) =
            record_text(&mail(), Some(&ledger), Some(FORGE_TABLE), PASSWD, GROUP).unwrap();
        let lost = ledger.clone();
        assert_eq!(recorded.first().map(|row| row.1), Some(50000));
        let (_, _, recorded) =
            record_text(&renamed("other"), Some(&lost), Some(&table), PASSWD, GROUP).unwrap();
        assert_eq!(recorded.first().map(|row| row.1), Some(50003));
        // Another service's account is that service's.
        let thief = FORGE
            .replace("name=forge", "name=thief")
            .replace("forge-", "thief-");
        let error =
            record_text(&thief, Some(&ledger), Some(FORGE_TABLE), PASSWD, GROUP).unwrap_err();
        assert!(error.contains("belongs to service \"forge\""), "{error}");
        // The deployment's reserved forms are no service's.
        for name in ["tdc1000", "tdb1000", "tdi1000", "tdp65536", "tdv1000"] {
            let manifest = FORGE.replace("td-review-https", name);
            let error = record_text(&manifest, None, None, PASSWD, GROUP).unwrap_err();
            assert!(error.contains("reserved"), "{name}: {error}");
        }
        // A desktop's ledger, holding workload rows, is never made v2.
        let desktop = "td-accounts-v1\napplication\torg.mozilla.firefox\t65536\n";
        let error = record_text(FORGE, Some(desktop), None, PASSWD, GROUP).unwrap_err();
        assert!(error.contains("only on a server"), "{error}");
        // A malformed table is refused, never rewritten.
        assert!(record_text(FORGE, None, Some("garbage\n"), PASSWD, GROUP).is_err());
    }

    struct Root {
        temp: td_fs::TempDir,
        owner: (u32, u32),
    }

    impl Root {
        fn new() -> Self {
            let temp = td_fs::TempDir::new("td-service-accounts").unwrap();
            let state = temp.path().join("var/lib/td");
            std::fs::create_dir_all(&state).unwrap();
            for directory in ["", "var", "var/lib", "var/lib/td"] {
                std::fs::set_permissions(
                    temp.path().join(directory),
                    std::fs::Permissions::from_mode(0o755),
                )
                .unwrap();
            }
            let metadata = std::fs::metadata(temp.path()).unwrap();
            Self {
                temp,
                owner: (metadata.uid(), metadata.gid()),
            }
        }

        fn write(&self, name: &str, text: &str) {
            let path = self.temp.path().join("var/lib/td").join(name);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        fn project(
            &self,
            passwd: &mut String,
            group: &mut String,
            admit: impl Fn(&str, &str) -> Result<(), String>,
            homes: &mut Vec<(String, u32)>,
        ) -> usize {
            project(
                &Alloc::UNLIMITED,
                self.temp.path(),
                self.owner,
                passwd,
                group,
                admit,
                |account, uid| {
                    homes.push((account.to_owned(), uid));
                    Ok(())
                },
            )
        }

        fn entries(&self, passwd: &str) -> Vec<(String, String, String)> {
            let mut text = String::new();
            let mut entries = Vec::new();
            ssh_entries(
                &Alloc::UNLIMITED,
                self.temp.path(),
                self.owner,
                passwd,
                &mut text,
                &mut entries,
            );
            entries
                .iter()
                .map(|entry| {
                    (
                        entry.account.to_owned(),
                        entry.service.to_owned(),
                        entry.keys.to_owned(),
                    )
                })
                .collect()
        }
    }

    /// The installer's stand-in: record the forge bundle, publish what it
    /// returns where td-admin would, then boot's projection and SSH render.
    #[test]
    fn a_recorded_bundle_is_published_at_boot_and_its_entry_rendered() {
        let root = Root::new();
        let no_admission = |_: &str, _: &str| Ok(());
        let (mut passwd, mut group) = (PASSWD.to_owned(), GROUP.to_owned());
        let mut homes = Vec::new();
        // Nothing installed: nothing published, nothing rendered.
        assert_eq!(
            root.project(&mut passwd, &mut group, no_admission, &mut homes),
            0
        );
        assert_eq!((passwd.as_str(), group.as_str()), (PASSWD, GROUP));
        assert!(root.entries(PASSWD).is_empty());

        let (ledger, table, _) = record_text(FORGE, None, None, PASSWD, GROUP).unwrap();
        // A table row the ledger does not hold is never published.
        root.write(FILE_NAME, &table);
        assert_eq!(
            root.project(&mut passwd, &mut group, no_admission, &mut homes),
            0
        );
        root.write(
            "accounts.tsv",
            "td-accounts-v2\nservice\ttd-git\t980\nservice\ttd-publish\t50000\n",
        );
        assert_eq!(
            root.project(&mut passwd, &mut group, no_admission, &mut homes),
            1
        );
        assert_eq!(passwd, format!("{PASSWD}{GIT}\n"));
        assert_eq!(group, format!("{GROUP}td-git:x:980:\n"));
        assert_eq!(homes, [("td-git".to_owned(), 980)]);

        root.write("accounts.tsv", &ledger.unwrap());
        let (mut passwd, mut group) = (PASSWD.to_owned(), GROUP.to_owned());
        homes.clear();
        // The deployment's admission sees each row as the tables would stand,
        // and a refused row costs only that row.
        let admit = |passwd: &str, _: &str| {
            if passwd.contains("td-publish:") {
                Err("refused".to_owned())
            } else {
                Ok(())
            }
        };
        assert_eq!(root.project(&mut passwd, &mut group, admit, &mut homes), 2);
        assert_eq!(passwd, format!("{PASSWD}{GIT}\n{REVIEW}\n"));
        assert_eq!(
            group,
            format!("{GROUP}td-git:x:980:\ntd-review-https:x:979:\n")
        );
        assert_eq!(homes.len(), 2);
        // A group listing the account as a member refuses its row.
        let (mut member_passwd, mut member_group) = (
            PASSWD.to_owned(),
            format!("{GROUP}wheel:x:10:td-review-https\n"),
        );
        homes.clear();
        assert_eq!(
            root.project(
                &mut member_passwd,
                &mut member_group,
                no_admission,
                &mut homes
            ),
            2
        );
        assert!(!member_passwd.contains("td-review-https:"));
        assert!(!member_group.contains("td-review-https:x:"));
        // A home that cannot be prepared refuses its row.
        let (mut bare_passwd, mut bare_group) = (PASSWD.to_owned(), GROUP.to_owned());
        let published = project(
            &Alloc::UNLIMITED,
            root.temp.path(),
            root.owner,
            &mut bare_passwd,
            &mut bare_group,
            no_admission,
            |account, _| {
                if account == "td-git" {
                    Err("not owned".into())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(published, 2);
        assert!(!bare_passwd.contains("td-git:"));

        // No row takes passwd past the bound every reader holds it to.
        let mut full = PASSWD.to_owned();
        let filler = "f::3000:3000::/:/bin/false\n";
        while full.len() + filler.len() <= crate::principals::MAX_BYTES - 40 {
            full.push_str(filler);
        }
        // Within 40 bytes of the bound, shorter than any service record.
        let pad = crate::principals::MAX_BYTES - 40 - full.len();
        full.push_str(&format!(
            "p::3001:3001:{}:/:/bin/false\n",
            "x".repeat(pad.saturating_sub(26))
        ));
        let (mut full_passwd, mut full_group) = (full.clone(), GROUP.to_owned());
        assert_eq!(
            root.project(&mut full_passwd, &mut full_group, no_admission, &mut homes),
            0
        );
        assert_eq!((full_passwd, full_group), (full, GROUP.to_owned()));
        // Only the SSH entry account boot published exactly is rendered.
        assert_eq!(
            root.entries(&passwd),
            [(
                "td-git".to_owned(),
                "forge".to_owned(),
                "operator-keys".to_owned()
            )]
        );
        assert!(root.entries(&bare_passwd).is_empty());
        assert!(root
            .entries(&passwd.replace(":/var/opt/forge/current/bin/td-forge", ":/bin/sh"))
            .is_empty());
        let entries = [ssh_policy::ServiceEntry {
            account: "td-git",
            service: "forge",
            keys: "operator-keys",
        }];
        let block = "Match User td-git\n\tAuthorizedKeysFile /var/opt/forge/config/operator-keys .ssh/authorized_keys\n\tPermitTTY no\n\tMaxSessions 1\n";
        let enforced = ssh_policy::config("alice", Form::Enforced, Provisioned::Server, &entries);
        assert!(
            enforced.contains("AllowUsers alice td-admin td-git\n"),
            "{enforced}"
        );
        assert!(enforced.contains(block), "{enforced}");
        let ordinary = ssh_policy::config("alice", Form::Ordinary, Provisioned::Server, &entries);
        assert!(!ordinary.contains("AllowUsers"), "{ordinary}");
        assert!(ordinary.contains(block), "{ordinary}");
        // A desktop's policy names no service account, whatever it is handed.
        assert_eq!(
            ssh_policy::config("alice", Form::Enforced, Provisioned::No, &entries),
            ssh_policy::config("alice", Form::Enforced, Provisioned::No, &[])
        );

        // An unreadable table publishes nothing and fails nothing.
        let path = root.temp.path().join("var/lib/td").join(FILE_NAME);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();
        let (mut passwd, mut group) = (PASSWD.to_owned(), GROUP.to_owned());
        assert_eq!(
            root.project(&mut passwd, &mut group, no_admission, &mut homes),
            0
        );
        assert_eq!(passwd, PASSWD);
        assert!(root.entries(&format!("{PASSWD}{GIT}\n")).is_empty());
    }

    #[test]
    fn a_service_home_is_the_accounts_own_private_directory() {
        let root = Root::new();
        std::fs::create_dir(root.temp.path().join("var/home")).unwrap();
        std::fs::set_permissions(
            root.temp.path().join("var/home"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let uid = root.owner.0;
        assert_eq!(
            crate::primary_home::service_home(root.temp.path(), root.owner, "td-git", uid),
            Ok(crate::Outcome::Created)
        );
        let home = root.temp.path().join("var/home/td-git");
        let metadata = std::fs::symlink_metadata(&home).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.mode() & 0o7777, 0o700);
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            crate::primary_home::service_home(root.temp.path(), root.owner, "td-git", uid),
            Ok(crate::Outcome::Present)
        );
        assert_eq!(std::fs::metadata(&home).unwrap().mode() & 0o7777, 0o700);
        // A link where the home belongs is refused, never followed.
        std::os::unix::fs::symlink("/", root.temp.path().join("var/home/td-publish")).unwrap();
        assert!(
            crate::primary_home::service_home(root.temp.path(), root.owner, "td-publish", uid)
                .is_err()
        );
    }

    #[test]
    fn an_entry_account_is_published_only_once_its_keys_are_in_force() {
        let (ledger, _, _) = record_text(FORGE, None, None, PASSWD, GROUP).unwrap();
        let ledger = ledger.unwrap();
        let passwd = format!("{PASSWD}{GIT}\n{PUBLISH}\n{REVIEW}\n");
        let group = format!("{GROUP}td-git:x:980:\ntd-publish:x:981:\ntd-review-https:x:979:\n");
        let git = |policy: &str, manifest: &str| {
            record_with(
                manifest,
                Some(&ledger),
                Some(FORGE_TABLE),
                &passwd,
                &group,
                policy,
            )
            .unwrap()
            .2
            .into_iter()
            .find(|row| row.0 == "td-git")
            .unwrap()
            .2
        };
        assert!(git(FORGE_BLOCK, FORGE));
        // This boot's policy renders no block for it, or another keys file.
        assert!(!git("", FORGE));
        let moved = FORGE.replace("ssh=operator-keys", "ssh=primary");
        assert!(!git(FORGE_BLOCK, &moved));
        // An account without an entry needs no block.
        let publish = record_with(FORGE, Some(&ledger), Some(FORGE_TABLE), &passwd, &group, "")
            .unwrap()
            .2;
        assert!(publish.iter().any(|row| row.0 == "td-publish" && row.2));
    }

    /// An update that leaves an account out, or moves its SSH entry, and
    /// then a rollback; a removal and then a reinstall. Boot has not run
    /// between them, so passwd still holds the earlier record.
    #[test]
    fn a_service_records_its_published_account_again_before_a_reboot() {
        let (ledger, _, _) = record_text(FORGE, None, None, PASSWD, GROUP).unwrap();
        let ledger = ledger.unwrap();
        let passwd = format!("{PASSWD}{GIT}\n{PUBLISH}\n{REVIEW}\n");
        let group = format!("{GROUP}td-git:x:980:\ntd-publish:x:981:\ntd-review-https:x:979:\n");
        for table in [
            // Every row dropped, the table gone, and td-git's entry moved
            // to another program.
            Some("td-service-accounts-v1\n"),
            None,
            Some("td-service-accounts-v1\ntd-git\t980\tforge\ttd-other\toperator-keys\n"),
        ] {
            let (next, again, recorded) =
                record_text(FORGE, Some(&ledger), table, &passwd, &group).unwrap();
            assert_eq!((next, again.as_str()), (None, FORGE_TABLE), "{table:?}");
            assert!(recorded.iter().all(|(_, _, published)| *published));
        }
        // A manifest that gives the account another entry than the published
        // one, or none, is recorded and waits for the boot that publishes it.
        let other = passwd.replace("/current/bin/td-forge", "/current/bin/td-other");
        let bare = FORGE.replace("ssh=operator-keys\n", "");
        assert_ne!(bare, FORGE);
        for (manifest, passwd) in [(FORGE, &other), (bare.as_str(), &passwd)] {
            let recorded = record_text(manifest, Some(&ledger), None, passwd, &group)
                .unwrap()
                .2;
            for (account, _, published) in recorded {
                assert_eq!(published, account != "td-git", "{manifest}{account}");
            }
        }
        // The record is another service's, or the ledger does not hold it.

        let mail = passwd.replace(":981:981:forge:", ":981:981:mail:");
        for (ledger, passwd) in [(Some(ledger.as_str()), &mail), (None, &passwd)] {
            let error = record_text(FORGE, ledger, None, passwd, &group).unwrap_err();
            assert!(error.contains("passwd or group holds"), "{error}");
        }
    }

    #[test]
    fn only_the_exact_published_record_is_the_services_own() {
        let (ledger, _, _) = record_text(FORGE, None, None, PASSWD, GROUP).unwrap();
        let ledger = ledger.unwrap();
        let group = format!("{GROUP}td-git:x:980:\n");
        // The forge image's own td-git at the carried uid is an image
        // account, though the table records td-git there.
        let image =
            format!("{PASSWD}td-git:td-git-key-only:980:980:Forge:/home/td-git:/bin/td-forge\n");
        for passwd in [
            image,
            format!("{PASSWD}td-git:td-service-key-only:980:980:forge:/home/td-git:/bin/sh\n"),
            // An entry's shell below another service's bundle, or no program
            // of its own.
            format!(
                "{PASSWD}{}\n",
                GIT.replace("/var/opt/forge/", "/var/opt/mail/")
            ),
            format!("{PASSWD}{}\n", GIT.replace("/bin/td-forge", "/bin/a/b")),
            // One kind's marker with the other kind's shell.
            format!(
                "{PASSWD}{}\n",
                GIT.replace("td-service-key-only", "!td-service")
            ),
            format!("{PASSWD}td-git:td-service-key-only:980:980:forge:/home/td-git:/bin/false\n"),
            // A malformed line naming it fails closed.
            format!("{PASSWD}td-git:x:abc\n"),
            // Two lines naming it.
            format!("{PASSWD}{GIT}\n{GIT}\n"),
        ] {
            let error =
                record_text(FORGE, Some(&ledger), Some(FORGE_TABLE), &passwd, &group).unwrap_err();
            assert!(error.contains("passwd or group holds"), "{passwd}: {error}");
        }
        let passwd = format!("{PASSWD}{GIT}\n");
        let error = record_text(
            FORGE,
            Some(&ledger),
            Some(FORGE_TABLE),
            &passwd,
            &format!("{GROUP}td-git:x:abc\n"),
        )
        .unwrap_err();
        assert!(error.contains("passwd or group holds"), "{error}");
        record_text(FORGE, Some(&ledger), Some(FORGE_TABLE), &passwd, &group).unwrap();
    }

    #[test]
    fn the_state_directory_is_walked_without_links_and_may_be_absent() {
        assert_eq!(
            LIVE_POLICY.strip_prefix('/'),
            Some(crate::ssh_render::POLICY)
        );
        let root = Root::new();
        let mut text = String::new();
        let alloc = Alloc::UNLIMITED;
        assert_eq!(
            read(&alloc, root.temp.path(), root.owner, &mut text),
            Ok(false)
        );
        std::fs::remove_dir(root.temp.path().join("var/lib/td")).unwrap();
        assert_eq!(
            read(&alloc, root.temp.path(), root.owner, &mut text),
            Ok(false)
        );
        std::fs::remove_dir(root.temp.path().join("var/lib")).unwrap();
        assert_eq!(
            read(&alloc, root.temp.path(), root.owner, &mut text),
            Ok(false)
        );
        let (mut passwd, mut group) = (PASSWD.to_owned(), GROUP.to_owned());
        assert_eq!(
            root.project(&mut passwd, &mut group, |_, _| Ok(()), &mut Vec::new()),
            0
        );
        assert!(root.entries(PASSWD).is_empty());
        // A link anywhere on the way is refused, never followed.
        let elsewhere = td_fs::TempDir::new("td-service-accounts-elsewhere").unwrap();
        let target = elsewhere.path().join("td");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.temp.path().join("var/lib")).unwrap();
        assert!(read(&alloc, root.temp.path(), root.owner, &mut text).is_err());
        std::fs::remove_file(root.temp.path().join("var/lib")).unwrap();
        // A writable component is not root-controlled.
        std::fs::create_dir(root.temp.path().join("var/lib")).unwrap();
        std::fs::set_permissions(
            root.temp.path().join("var/lib"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        assert!(read(&alloc, root.temp.path(), root.owner, &mut text).is_err());
    }

    #[test]
    fn a_forge_policy_renders_entry_accounts_beside_td_git() {
        let entries = [ssh_policy::ServiceEntry {
            account: "mail-git",
            service: "mail",
            keys: "operator-keys",
        }];
        for form in [Form::Ordinary, Form::Enforced] {
            let policy = ssh_policy::config("alice", form, Provisioned::Forge, &entries);
            assert!(
                policy.contains("AllowUsers alice td-admin td-git mail-git\n"),
                "{policy}"
            );
            assert!(policy.contains("Match User td-git\n"), "{policy}");
            assert!(policy.contains(
                "Match User mail-git\n\tAuthorizedKeysFile /var/opt/mail/config/operator-keys .ssh/authorized_keys\n\tPermitTTY no\n\tMaxSessions 1\n"
            ));
        }
    }
}
