//! The bundle table (SERVICES.md, "Boot"; DESIGN.md §3, "The bundle table").
//!
//! Installed service bundles reach td-svc through one more file beside its
//! own table, rendered by the installer from each installed service's
//! manifest (`service_bundle::Manifest::render`): a `[bundle NAME]` stanza
//! per service, then that service's units as ordinary stanzas. It is
//! admitted whole or not at all. A table that cannot be read, names an
//! interface this td-svc does not implement, or breaks a bundle rule is
//! reported once and the base table runs alone, so a bad bundle table
//! never costs the base boot.
//!
//! The bundle rules hold each unit to the shape the renderer writes: its
//! programs are its own bundle's, reached by their versioned path through
//! td-login as an account that the live passwd publishes as that
//! service's; it depends only on its own units, `services-prepare` and the
//! base units a manifest may name; it takes no console, session, pair or
//! raw path condition, stops its leaf and logs to its own file; and it
//! listens on no port the base or another unit holds. No base unit may
//! depend on a bundle unit.

use std::fmt;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

use td_alloc::push_in;

use crate::logs::{said, ADMISSION};
use crate::service_bundle as bundle;
use crate::table::{Cgroup, Condition, Stop, Unit};

/// What a refused bundle table leaves on the console, once.
pub const REFUSED_MARKER: &str = "TD-SVC-BUNDLES-REFUSED";
/// The largest bundle table read: sections of at most 64 KiB manifests.
pub const MAX_BYTES: usize = 1024 * 1024;
/// The account database each unit's account is checked against, and the
/// most of it read: the 64 KiB bound boot's projection keeps.
pub const PASSWD: &str = "/etc/passwd";
const MAX_PASSWD: usize = 64 * 1024;
/// Where `services-prepare` creates the runtime directories.
pub const RUN: &str = "/run";
/// The most runtime directories one service declares (the manifest's own
/// bound on its directories).
const MAX_RUNTIME_DIRS: usize = bundle::MAX_DIRECTORIES;

/// An admitted service: its name and the runtime directories
/// `services-prepare` creates for it.
#[derive(Debug, PartialEq, Eq)]
pub struct Bundle {
    pub service: String,
    pub dirs: Vec<RuntimeDir>,
}

/// `/run/NAME`, owned by one of its service's accounts, with that or
/// another of its accounts as group.
#[derive(Debug, PartialEq, Eq)]
pub struct RuntimeDir {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

/// What loading the bundle table came to.
#[derive(Debug)]
pub enum Outcome {
    /// No table: nothing installed.
    Absent,
    /// Admitted: its units are appended to the base table's.
    Admitted(Vec<Bundle>),
    /// Refused, with why: the base table runs alone.
    Refused(String),
}

/// Read the bundle table at `path` and admit it beside `units`, the base
/// table's, for `run`, `reload` and `services-prepare`. The file must be
/// a root-owned regular file that no one else can write, reached through
/// root-owned directories no one else can write, without a link (the
/// checks `condition-path=` makes). `base_clean` is whether the base table
/// parsed and resolved without a complaint: bundles run only beside a base
/// table that did.
pub fn load(units: &mut Vec<Unit>, base_clean: bool, path: &str) -> Outcome {
    let text = match crate::supervise::configured(path, "/", 0) {
        Ok(false) => return Outcome::Absent,
        Ok(true) => match read_bounded(path, MAX_BYTES, Some(0)) {
            Ok(text) => text,
            Err(why) => return Outcome::Refused(why),
        },
        Err(error) => {
            return Outcome::Refused(said(format_args!(
                "not a root-owned file in root-owned directories no one else can write, \
                 reached without a link ({error})"
            )))
        }
    };
    if !base_clean {
        return Outcome::Refused(unclean());
    }
    // The account database is held to the same trust as the table.
    let passwd = match crate::supervise::configured(PASSWD, "/", 0) {
        Ok(true) => read_bounded(PASSWD, MAX_PASSWD, Some(0)),
        Ok(false) => Err(said(format_args!("absent"))),
        Err(error) => Err(said(format_args!("{error}"))),
    };
    let passwd = match passwd {
        Ok(passwd) => passwd,
        Err(why) => return Outcome::Refused(said(format_args!("{PASSWD}: {why}"))),
    };
    match admit(units, &text, &passwd) {
        Ok(bundles) => Outcome::Admitted(bundles),
        Err(why) => Outcome::Refused(why),
    }
}

/// Why a bundle table beside a base table with problems is refused.
fn unclean() -> String {
    said(format_args!(
        "the base table has problems, and bundles run only beside a clean one"
    ))
}

/// `check`'s read: the same admission over files a build names, without
/// the ownership `load` requires of the booted machine's.
pub fn check(
    units: &mut Vec<Unit>,
    base_clean: bool,
    path: &str,
    passwd: &str,
) -> Result<Vec<Bundle>, String> {
    if !base_clean {
        return Err(unclean());
    }
    let text = read_bounded(path, MAX_BYTES, None)?;
    let passwd = read_bounded(passwd, MAX_PASSWD, None)
        .map_err(|why| said(format_args!("{passwd}: {why}")))?;
    admit(units, &text, &passwd)
}

/// A regular file of at most `limit` bytes of UTF-8, opened without
/// following a link, owned by `owner` and writable by no one else when
/// one is given. Its refusal names what is wrong, not the file.
fn read_bounded(path: &str, limit: usize, owner: Option<u32>) -> Result<String, String> {
    let refuse = |error: &dyn fmt::Display| said(format_args!("{error}"));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(crate::logs::O_NOFOLLOW)
        .open(path)
        .map_err(|e| refuse(&e))?;
    let meta = file.metadata().map_err(|e| refuse(&e))?;
    if !meta.is_file() {
        return Err(refuse(&"not a regular file"));
    }
    if let Some(owner) = owner {
        if meta.uid() != owner || meta.mode() & 0o022 != 0 || meta.nlink() != 1 {
            return Err(refuse(
                &"not a single-link file only its owner, root, can write",
            ));
        }
    }
    let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    let mut bytes = td_alloc::with_capacity_in(&ADMISSION, size.min(limit).saturating_add(1))
        .map_err(|e| refuse(&e))?;
    let bound = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    file.take(bound)
        .read_to_end(&mut bytes)
        .map_err(|e| refuse(&e))?;
    if bytes.len() > limit {
        return Err(refuse(&format_args!("larger than {limit} bytes")));
    }
    String::from_utf8(bytes).map_err(|_| refuse(&"not UTF-8"))
}

/// One service's section, as split from the table.
struct Section<'t> {
    service: &'t str,
    line: usize,
    interface: Option<u32>,
    digest: Option<&'t str>,
    dirs: Vec<(usize, &'t str)>,
    /// The byte range of its unit stanzas, and how many lines precede it.
    units: Option<(usize, usize, usize)>,
}

/// Admit the bundle table `text` beside `units`, the base table's, with
/// `passwd` as the account database. On success its units are appended
/// to `units`; on refusal `units` is left as it was.
pub fn admit(units: &mut Vec<Unit>, text: &str, passwd: &str) -> Result<Vec<Bundle>, String> {
    if !crate::order::plan(units).skipped.is_empty() {
        return Err(said(format_args!(
            "the base table does not resolve, and bundles run only beside one that does"
        )));
    }
    let sections = split(text)?;
    for (index, section) in sections.iter().enumerate() {
        let earlier = sections.get(..index).unwrap_or(&[]);
        if earlier.iter().any(|other| other.service == section.service) {
            return Err(said(format_args!(
                "line {}: service '{}' has a section already",
                section.line, section.service
            )));
        }
    }
    let base = units.len();
    let mut bundles: Vec<Bundle> = Vec::new();
    let mut result = Ok(());
    for section in &sections {
        result = section_units(section, text, passwd, units, base).and_then(|dirs| {
            push_in(
                &ADMISSION,
                &mut bundles,
                Bundle {
                    service: td_alloc::string_in(&ADMISSION, section.service)
                        .map_err(|e| said(format_args!("{e}")))?,
                    dirs,
                },
            )
            .map_err(|e| said(format_args!("{e}")))
        });
        if result.is_err() {
            break;
        }
    }
    let result = result
        .and_then(|()| cross_checks(units, base, &bundles))
        .and_then(|()| {
            let plan = crate::order::plan(units);
            match plan.skipped.first() {
                None => Ok(()),
                Some((name, _)) => Err(said(format_args!(
                    "{name}: does not resolve beside the base table"
                ))),
            }
        });
    match result {
        Ok(()) => Ok(bundles),
        Err(why) => {
            units.truncate(base);
            Err(why)
        }
    }
}

/// Split the table into its services' sections.
fn split(text: &str) -> Result<Vec<Section<'_>>, String> {
    let mut sections: Vec<Section<'_>> = Vec::new();
    let mut in_header = false;
    let mut offset = 0usize;
    for (index, raw) in text.split_inclusive('\n').enumerate() {
        let start = offset;
        offset = offset.saturating_add(raw.len());
        let number = index.saturating_add(1);
        let line = raw.trim();
        if let Some(service) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .and_then(|rest| rest.strip_prefix(bundle::TABLE_HEADER))
            .and_then(|rest| rest.strip_prefix(' '))
        {
            if let Some(open) = sections.last_mut() {
                close(open, start);
            }
            let section = Section {
                service,
                line: number,
                interface: None,
                digest: None,
                dirs: Vec::new(),
                units: None,
            };
            push_in(&ADMISSION, &mut sections, section).map_err(|e| said(format_args!("{e}")))?;
            in_header = true;
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(section) = sections.last_mut() else {
            return Err(said(format_args!(
                "line {number}: the table begins with [{} NAME]",
                bundle::TABLE_HEADER
            )));
        };
        if !in_header {
            continue;
        }
        if line.starts_with('[') {
            in_header = false;
            section.units = Some((start, text.len(), index));
            continue;
        }
        header_key(section, number, line)?;
    }
    if let Some(open) = sections.last_mut() {
        close(open, text.len());
    }
    if sections.is_empty() {
        return Err(said(format_args!("the table names no service")));
    }
    Ok(sections)
}

fn close(section: &mut Section<'_>, end: usize) {
    if let Some((_, stop, _)) = section.units.as_mut() {
        *stop = end;
    }
}

fn header_key<'t>(section: &mut Section<'t>, number: usize, line: &'t str) -> Result<(), String> {
    let refuse = |what: &dyn fmt::Display| Err(said(format_args!("line {number}: {what}")));
    let Some((key, value)) = line.split_once('=') else {
        return refuse(&"expected key=value");
    };
    let (key, value) = (key.trim(), value.trim());
    match key {
        "interface" if section.interface.is_none() => {
            let canonical = !value.is_empty()
                && value.bytes().all(|b| b.is_ascii_digit())
                && !value.starts_with('0');
            match value.parse::<u32>() {
                Ok(interface) if canonical => section.interface = Some(interface),
                _ => return refuse(&"interface= takes a version number"),
            }
        }
        "digest" if section.digest.is_none() => section.digest = Some(value),
        "runtime-dir" => {
            if section.dirs.len() >= MAX_RUNTIME_DIRS {
                return refuse(&"too many runtime directories");
            }
            push_in(&ADMISSION, &mut section.dirs, (number, value))
                .map_err(|e| said(format_args!("{e}")))?;
        }
        "interface" | "digest" => return refuse(&format_args!("repeated {key}=")),
        other => return refuse(&format_args!("unknown key '{other}'")),
    }
    Ok(())
}

/// Parse and hold one section's units to the bundle rules, appending them
/// to `units`, and return its runtime directories.
fn section_units(
    section: &Section<'_>,
    text: &str,
    passwd: &str,
    units: &mut Vec<Unit>,
    base: usize,
) -> Result<Vec<RuntimeDir>, String> {
    let service = section.service;
    let refuse = |what: &dyn fmt::Display| {
        said(format_args!(
            "[{} {service}] (line {}): {what}",
            bundle::TABLE_HEADER,
            section.line
        ))
    };
    if !bundle::is_service_name(service) {
        return Err(refuse(&"not a service name"));
    }
    match section.interface {
        None => return Err(refuse(&"no interface=")),
        Some(interface) if interface == 0 || interface > bundle::INTERFACE => {
            return Err(refuse(&format_args!(
                "interface {interface}, and this td-svc implements up to {}",
                bundle::INTERFACE
            )))
        }
        Some(_) => {}
    }
    let digest = section
        .digest
        .filter(|digest| bundle::is_digest(digest))
        .ok_or_else(|| refuse(&"no digest= of 64 lowercase hex digits"))?;
    let Some((start, end, before)) = section.units else {
        return Err(refuse(&"declares no units"));
    };
    let (parsed, problems) = crate::table::parse_at(text.get(start..end).unwrap_or(""), before);
    if let Some(problem) = problems.first() {
        return Err(refuse(problem));
    }
    if parsed.is_empty() {
        return Err(refuse(&"declares no units"));
    }
    for unit in &parsed {
        rule(unit, &parsed, service, digest, passwd)
            .map_err(|why| refuse(&format_args!("{}: {why}", unit.name)))?;
    }
    let mut dirs: Vec<RuntimeDir> = Vec::new();
    for &(number, value) in &section.dirs {
        let dir = runtime_dir(value, service, passwd)
            .map_err(|why| refuse(&format_args!("line {number}: {why}")))?;
        push_in(&ADMISSION, &mut dirs, dir).map_err(|e| refuse(&e))?;
    }
    for unit in parsed {
        if units
            .get(..base)
            .unwrap_or(&[])
            .iter()
            .any(|held| held.name == unit.name)
        {
            return Err(refuse(&format_args!(
                "{}: the base table holds that unit",
                unit.name
            )));
        }
        push_in(&ADMISSION, units, unit).map_err(|e| refuse(&e))?;
    }
    Ok(dirs)
}

/// The bundle rules for one unit of `service`'s bundle `digest`.
fn rule(
    unit: &Unit,
    own: &[Unit],
    service: &str,
    digest: &str,
    passwd: &str,
) -> Result<(), String> {
    let refuse = |what: &str| Err(said(format_args!("{what}")));
    let suffixed = unit
        .name
        .strip_prefix(service)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|rest| !rest.is_empty());
    if !suffixed {
        return refuse("a bundle unit's name is its service's name, '-', then more");
    }
    if unit.tty.is_some()
        || unit.console
        || unit.activate_primary
        || unit.pair_argv.is_some()
        || unit.cgroup != Cgroup::Service
    {
        return refuse(
            "tty=, console=, activate=, pair-exec= and cgroup=session belong to the image",
        );
    }
    if unit.stop != Stop::Leaf {
        return refuse("a bundle unit stops its leaf (stop=leaf)");
    }
    if !unit
        .log
        .as_deref()
        .and_then(|log| log.strip_prefix(bundle::LOG_DIR))
        .and_then(|log| log.strip_prefix('/'))
        .and_then(|log| log.strip_suffix(".log"))
        .is_some_and(|name| name == unit.name)
    {
        return refuse("a bundle unit logs to /var/log/svc/UNIT.log");
    }
    match &unit.condition {
        None => {}
        Some(Condition::Configuration(path))
            if path
                .strip_prefix(bundle::SERVICE_ROOT)
                .and_then(|rest| rest.strip_prefix('/'))
                .and_then(|rest| rest.strip_prefix(service))
                .and_then(|rest| rest.strip_prefix("/config/"))
                .is_some_and(bundle::is_service_name) => {}
        Some(_) => return refuse("a bundle unit's only condition is its own config file"),
    }
    let (verb, account) = launched(&unit.argv, service, digest)?;
    if !unit.ready.is_empty() && launched(&unit.ready, service, digest)? != (verb, account) {
        return refuse("ready= runs as exec= does");
    }
    let record = record(passwd, account, service)?;
    if record.verb != verb {
        return refuse(if record.verb == bundle::EXEC_AS {
            "an SSH entry account is reached with exec-as"
        } else {
            "a service-only account is reached with exec-service-as"
        });
    }
    let allowed = |name: &String| {
        own.iter().any(|unit| &unit.name == name)
            || bundle::BASE_DEPENDENCIES.contains(&name.as_str())
            || name == bundle::SERVICES_PREPARE
    };
    if let Some(name) = unit
        .after
        .iter()
        .chain(&unit.requires)
        .find(|name| !allowed(name))
    {
        return Err(said(format_args!(
            "may not depend on '{name}': only its own units, {} and {}",
            bundle::SERVICES_PREPARE,
            BaseUnits
        )));
    }
    let prepared = |names: &[String]| names.iter().any(|name| name == bundle::SERVICES_PREPARE);
    if !prepared(&unit.after) || !prepared(&unit.requires) {
        return refuse("a bundle unit is ordered after and requires services-prepare");
    }
    if let Some(port) = unit.ports().find(|port| bundle::BASE_PORTS.contains(port)) {
        return Err(said(format_args!("port {port} is the base image's")));
    }
    Ok(())
}

/// The base units a bundle unit may name, for a diagnostic.
struct BaseUnits;

impl fmt::Display for BaseUnits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, name) in bundle::BASE_DEPENDENCIES.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            f.write_str(name)?;
        }
        Ok(())
    }
}

/// `/bin/td-login VERB ACCOUNT -- /var/opt/SERVICE/bundles/DIGEST/bin/NAME
/// [ARG...]`: the verb and account.
fn launched<'u>(
    argv: &'u [String],
    service: &str,
    digest: &str,
) -> Result<(&'u str, &'u str), String> {
    let [login, verb, account, separator, program, ..] = argv else {
        return Err(said(format_args!(
            "runs {} VERB ACCOUNT -- one of its bundle's programs",
            bundle::LOGIN
        )));
    };
    let own = program
        .strip_prefix(bundle::SERVICE_ROOT)
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|rest| rest.strip_prefix(service))
        .and_then(|rest| rest.strip_prefix("/bundles/"))
        .and_then(|rest| rest.strip_prefix(digest))
        .and_then(|rest| rest.strip_prefix("/bin/"))
        .is_some_and(bundle::is_program_name);
    if login != bundle::LOGIN
        || !(verb == bundle::EXEC_AS || verb == bundle::EXEC_SERVICE_AS)
        || separator != "--"
        || !own
    {
        return Err(said(format_args!(
            "runs {} {}|{} ACCOUNT -- {}/{service}/bundles/{digest}/bin/NAME",
            bundle::LOGIN,
            bundle::EXEC_SERVICE_AS,
            bundle::EXEC_AS,
            bundle::SERVICE_ROOT
        )));
    }
    Ok((verb, account))
}

/// A service account as the live passwd publishes it.
struct Record {
    uid: u32,
    gid: u32,
    /// The td-login verb that reaches it.
    verb: &'static str,
}

/// `account`'s passwd record, which must be exactly what boot publishes
/// for an account of `service` (SERVICES.md, "Accounts"): the one line
/// naming it, `ACCOUNT:MARKER:UID:UID:SERVICE:/home/ACCOUNT:SHELL`, with
/// the service-only marker and no shell, or the SSH entry marker and a
/// program of the service's `current` bundle, and a uid no other line
/// holds. Root, the human and every image account fail it.
fn record(passwd: &str, account: &str, service: &str) -> Result<Record, String> {
    let refuse = |what: &str| Err(said(format_args!("account '{account}': {what}")));
    let mut found = None;
    for line in passwd.lines() {
        let mut fields = line.split(':');
        if fields.next() != Some(account) {
            continue;
        }
        if found.is_some() {
            return refuse("named twice in passwd");
        }
        found = Some(line);
    }
    let Some(line) = found else {
        return refuse("not in passwd");
    };
    let fields: [&str; 7] = {
        let mut out = [""; 7];
        let mut parts = line.split(':');
        for slot in out.iter_mut() {
            *slot = parts.next().unwrap_or("");
        }
        if parts.next().is_some() {
            return refuse("not a passwd record");
        }
        out
    };
    let [_, marker, uid, gid, comment, home, shell] = fields;
    // The record's own ids are canonical decimal; any spelling the kernel
    // would read as a number counts when looking for a uid's other holders.
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let number = |text: &str| {
        (digits(text) && (!text.starts_with('0') || text == "0"))
            .then(|| text.parse::<u32>().ok())
            .flatten()
    };
    let (Some(uid), Some(gid)) = (number(uid), number(gid)) else {
        return refuse("not a passwd record");
    };
    let home_ok = home
        .strip_prefix("/home/")
        .is_some_and(|name| name == account);
    let verb = if marker == bundle::SERVICE_ONLY_MARKER && shell == bundle::NO_SHELL {
        bundle::EXEC_SERVICE_AS
    } else if marker == bundle::KEY_ONLY_MARKER
        && shell
            .strip_prefix(bundle::SERVICE_ROOT)
            .and_then(|rest| rest.strip_prefix('/'))
            .and_then(|rest| rest.strip_prefix(service))
            .and_then(|rest| rest.strip_prefix("/current/bin/"))
            .is_some_and(bundle::is_program_name)
    {
        bundle::EXEC_AS
    } else {
        return refuse("not published as a service account");
    };
    if uid == 0 || gid != uid || comment != service || !home_ok {
        return refuse(&said(format_args!(
            "not published as an account of service '{service}'"
        )));
    }
    // Every line must carry a numeric uid, or the scan could miss a holder.
    let mut shared = 0usize;
    for line in passwd.lines().filter(|line| !line.is_empty()) {
        let other = line.split(':').nth(2).unwrap_or("");
        let Some(other) = digits(other).then(|| other.parse::<u32>().ok()).flatten() else {
            return refuse("passwd holds a line without a numeric uid");
        };
        if other == uid {
            shared = shared.saturating_add(1);
        }
    }
    if shared != 1 {
        return refuse("shares its uid");
    }
    Ok(Record { uid, gid, verb })
}

/// `runtime-dir=NAME OWNER GROUP MODE`, `GROUP` `-` for the owner's own.
fn runtime_dir(value: &str, service: &str, passwd: &str) -> Result<RuntimeDir, String> {
    let mut words = value.split_ascii_whitespace();
    let (Some(name), Some(owner), Some(group), Some(mode), None) = (
        words.next(),
        words.next(),
        words.next(),
        words.next(),
        words.next(),
    ) else {
        return Err(said(format_args!(
            "runtime-dir= takes NAME OWNER GROUP MODE"
        )));
    };
    if !bundle::is_service_name(name) {
        return Err(said(format_args!("runtime directory '{name}': not a name")));
    }
    let mode = bundle::directory_mode(mode).ok_or_else(|| {
        said(format_args!(
            "runtime directory '{name}': mode {mode} is not four octal digits without \
             setuid, sticky, or group or other write"
        ))
    })?;
    let owner = record(passwd, owner, service)?;
    let gid = if group == "-" {
        owner.gid
    } else {
        record(passwd, group, service)?.gid
    };
    Ok(RuntimeDir {
        name: td_alloc::string_in(&ADMISSION, name).map_err(|e| said(format_args!("{e}")))?,
        uid: owner.uid,
        gid,
        mode: u32::from(mode),
    })
}

/// What spans the sections and the base table: no base unit depends on a
/// bundle unit, and no two units share a name, a log or a port, nor two
/// services a runtime directory.
fn cross_checks(units: &[Unit], base: usize, bundles: &[Bundle]) -> Result<(), String> {
    let (held, added) = units.split_at(base.min(units.len()));
    if let Some((unit, name)) = held.iter().find_map(|unit| {
        unit.after
            .iter()
            .chain(&unit.requires)
            .find(|name| added.iter().any(|bundled| &bundled.name == *name))
            .map(|name| (unit, name))
    }) {
        return Err(said(format_args!(
            "base unit {} depends on bundle unit {name}",
            unit.name
        )));
    }
    for (at, unit) in added.iter().enumerate() {
        let earlier = held.iter().chain(added.get(..at).unwrap_or(&[]));
        for other in earlier {
            if other.name == unit.name {
                return Err(said(format_args!("{}: declared twice", unit.name)));
            }
            if other.log.is_some() && other.log == unit.log {
                return Err(said(format_args!(
                    "{}: its log is {}'s",
                    unit.name, other.name
                )));
            }
            if let Some(port) = unit.ports().find(|port| other.ports().any(|p| p == *port)) {
                return Err(said(format_args!(
                    "{}: port {port} is {}'s",
                    unit.name, other.name
                )));
            }
        }
    }
    let dirs = || bundles.iter().flat_map(|bundle| &bundle.dirs);
    for (seen, dir) in dirs().enumerate() {
        if dirs().take(seen).any(|earlier| earlier.name == dir.name) {
            return Err(said(format_args!(
                "runtime directory {} is declared twice",
                dir.name
            )));
        }
    }
    Ok(())
}

/// `services-prepare`: create each admitted service's runtime directories
/// under `run`, returning what could not be. A directory that already
/// exists is left alone, and refused unless it is exactly what would be
/// made (a respawned supervisor runs this again): this never adopts or
/// changes what something else made.
pub fn prepare(bundles: &[Bundle], run: &str) -> Vec<String> {
    let mut problems: Vec<String> = Vec::new();
    for dir in bundles.iter().flat_map(|bundle| &bundle.dirs) {
        if let Err(why) = make(run, dir) {
            let _ = push_in(&ADMISSION, &mut problems, why);
        }
    }
    problems
}

fn make(run: &str, dir: &RuntimeDir) -> Result<(), String> {
    let path = said(format_args!("{run}/{}", dir.name));
    let refuse = |what: &dyn fmt::Display| said(format_args!("{path}: {what}"));
    let made = |meta: &std::fs::Metadata| {
        meta.is_dir()
            && meta.uid() == dir.uid
            && meta.gid() == dir.gid
            && meta.mode() & 0o7777 == dir.mode
    };
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if made(&meta) => return Ok(()),
        Ok(_) => return Err(refuse(&"exists, and is not this service's")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(refuse(&error)),
    }
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .map_err(|e| refuse(&e))?;
    // What this call made and could not finish is removed again, so a
    // retry finds nothing rather than a directory it may not adopt.
    let settle = || {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(crate::control::O_DIRECTORY_NOFOLLOW)
            .open(&path)
            .map_err(|e| refuse(&e))?;
        std::os::unix::fs::fchown(&file, Some(dir.uid), Some(dir.gid)).map_err(|e| refuse(&e))?;
        file.set_permissions(std::fs::Permissions::from_mode(dir.mode))
            .map_err(|e| refuse(&e))?;
        let meta = file.metadata().map_err(|e| refuse(&e))?;
        if !made(&meta) {
            return Err(refuse(&"did not take its owner, group and mode"));
        }
        Ok(())
    };
    settle().inspect_err(|_| {
        let _ = std::fs::remove_dir(&path);
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use std::os::unix::fs::MetadataExt;

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    /// The engine's forge fixture, which this test binary compiles too.
    use crate::service_bundle::tests::FORGE;
    const BASE: &str = "\
[hostname]\ntype=oneshot\nexec=/bin/true\n\
[td-firstboot]\ntype=oneshot\nexec=/bin/true\n\
[rootcheck]\ntype=oneshot\nexec=/bin/true\n\
[netup]\ntype=oneshot\nexec=/bin/true\n\
[network]\ntype=daemon\nexec=/bin/true\n\
[sshd]\ntype=daemon\nexec=/bin/sshd\nstop=leaf\nlog=/var/log/svc/sshd.log\n\
[services-prepare]\ntype=oneshot\nexec=/bin/td-svc services-prepare\nafter=td-firstboot\n";
    const PASSWD: &str = "\
root:!:0:0:root:/root:/bin/sh\n\
tda:x:1000:1000:forge:/home/tda:/bin/sh\n\
td-git:td-service-key-only:980:980:forge:/home/td-git:/var/opt/forge/current/bin/td-forge\n\
td-publish:!td-service:981:981:forge:/home/td-publish:/bin/false\n\
td-review-https:!td-service:979:979:forge:/home/td-review-https:/bin/false\n";

    /// The forge's section, as the installer renders it.
    fn forge() -> String {
        let mut storage = bundle::Storage::new();
        let manifest = bundle::parse(FORGE.as_bytes(), &mut storage).unwrap();
        let mut text = String::new();
        manifest.render(DIGEST, &mut text).unwrap();
        text
    }

    fn base() -> Vec<Unit> {
        let (units, problems) = crate::table::parse(BASE);
        assert!(problems.is_empty(), "{problems:?}");
        units
    }

    fn edit(text: &str, old: &str, new: &str) -> String {
        assert!(text.contains(old), "{old}");
        text.replacen(old, new, 1)
    }

    /// Refused, naming `why`, and the base table untouched.
    fn refused(text: &str, passwd: &str, why: &str) {
        let mut units = base();
        let held = units.len();
        let Err(error) = admit(&mut units, text, passwd) else {
            panic!("admitted: {why}");
        };
        assert!(error.contains(why), "{why}: {error}");
        assert_eq!(units.len(), held, "a refused table left units behind");
    }

    /// The forge as rendered is admitted: its units follow the base's and
    /// start after services-prepare, and its runtime directories carry the
    /// uids and gids the live passwd gives its accounts.
    #[test]
    fn the_rendered_forge_is_admitted_beside_the_base() {
        let mut units = base();
        let held = units.len();
        let bundles = admit(&mut units, &forge(), PASSWD).unwrap();
        assert_eq!(units.len(), held + 8);
        let plan = crate::order::plan(&units);
        assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);
        let at = |name: &str| plan.order.iter().position(|n| n == name).unwrap();
        assert!(at("services-prepare") < at("forge-db"));
        let gateway = units
            .iter()
            .find(|unit| unit.name == "forge-review-https")
            .unwrap();
        assert_eq!(gateway.ports().collect::<Vec<_>>(), [80, 443]);
        assert_eq!(
            bundles,
            [Bundle {
                service: "forge".into(),
                dirs: vec![
                    RuntimeDir {
                        name: "td-forge".into(),
                        uid: 980,
                        gid: 980,
                        mode: 0o700
                    },
                    RuntimeDir {
                        name: "td-publish".into(),
                        uid: 981,
                        gid: 980,
                        mode: 0o2750
                    },
                    RuntimeDir {
                        name: "td-review-web".into(),
                        uid: 980,
                        gid: 979,
                        mode: 0o2710
                    },
                ],
            }]
        );
    }

    /// A unit cannot name, depend on or take the port of a base service,
    /// run anything but its own bundle's programs, or run as anything but
    /// an account the live passwd publishes as its service's.
    #[test]
    fn each_bundle_rule_refuses_the_whole_table() {
        let text = forge();
        let root = format!("/var/opt/forge/bundles/{DIGEST}/bin/td-forge");
        let other = "f".repeat(64);
        for (old, new, why) in [
            ("[forge-db]", "[netup]", "netup"),
            ("[forge-db]", "[mail-db]", "its service's name"),
            ("[forge-db]", "[forge-]", "its service's name"),
            (
                "listen=0.0.0.0:80 0.0.0.0:443",
                "listen=0.0.0.0:22",
                "port 22 is the base image's",
            ),
            (
                "after=services-prepare,netup,forge-db\n",
                "after=services-prepare,sshd,forge-db\n",
                "may not depend on 'sshd'",
            ),
            (
                "after=services-prepare,netup,td-firstboot",
                "after=netup,td-firstboot",
                "ordered after and requires services-prepare",
            ),
            (&root, "/bin/sh", "bundles/"),
            (&root, "/var/opt/mail/bundles/x/bin/td-forge", "bundles/"),
            (
                "exec-service-as td-review-https",
                "exec-service-as root",
                "root",
            ),
            (
                "exec-service-as td-review-https",
                "exec-service-as tda",
                "tda",
            ),
            (
                "exec-service-as td-review-https",
                "exec-service-as ghost",
                "not in passwd",
            ),
            (
                "exec-service-as td-review-https",
                "exec-as td-review-https",
                "exec-service-as",
            ),
            (
                "exec=/bin/td-login",
                "exec=/bin/td-loginx",
                "runs /bin/td-login",
            ),
            ("interface=1", "interface=2", "interface 2"),
            ("interface=1", "interface=01", "version number"),
            (
                &format!("digest={DIGEST}"),
                &format!("digest={other}"),
                "bundles/",
            ),
            (&format!("digest={DIGEST}"), "digest=", "digest="),
            (
                "condition-path=/var/opt/forge/config/review",
                "condition-path=/etc/passwd",
                "own config file",
            ),
            (
                "log=/var/log/svc/forge-db.log",
                "log=/var/log/svc/forge-other.log",
                "UNIT.log",
            ),
            (
                "[forge-db]\n",
                "[forge-db]\ncgroup=session\n",
                "cgroup=service",
            ),
            (
                "[forge-db]\n",
                "[forge-db]\nconsole=yes\n",
                "belong to the image",
            ),
            (
                "requires=services-prepare,td-firstboot",
                "requires=td-firstboot",
                "requires services-prepare",
            ),
            (
                "ready=/bin/td-login exec-as td-git",
                "ready=/bin/td-login exec-service-as td-publish",
                "ready= runs as exec= does",
            ),
            (
                "[forge-db]\n",
                "[forge-db]\nunless-exists=/x\n",
                "own config file",
            ),
            (
                "runtime-dir=td-forge td-git - 0700",
                "runtime-dir=td-forge root - 0700",
                "root",
            ),
            (
                "runtime-dir=td-forge td-git - 0700",
                "runtime-dir=td-forge td-git - 4700",
                "mode",
            ),
            (
                "runtime-dir=td-forge td-git - 0700",
                "runtime-dir=../x td-git - 0700",
                "not a name",
            ),
            ("interface=1\n", "interface=1\nowner=root\n", "unknown key"),
        ] {
            refused(&edit(&text, old, new), PASSWD, why);
        }
        // A forge unit without its leaf stop: the leaf is what is killed.
        let unleafed = text.replacen("stop=leaf\n", "", 1);
        refused(&unleafed, PASSWD, "stop=leaf");
        // Text before the first section, and no section at all.
        refused(&format!("[x]\n{text}"), PASSWD, "begins with");
        refused("", PASSWD, "names no service");
        // A service has one section, even if a second shared nothing.
        refused(&format!("{text}{text}"), PASSWD, "has a section already");
        refused(
            &format!("{text}[bundle forge]\ninterface=1\ndigest={DIGEST}\n"),
            PASSWD,
            "has a section already",
        );
    }

    /// The account must be exactly the record boot publishes for one of
    /// the service's accounts, its uid held by no other line.
    #[test]
    fn an_account_is_its_services_exactly_as_boot_publishes_it() {
        let text = forge();
        for (old, new, why) in [
            (
                "td-review-https:!td-service:979:979:forge:",
                "td-review-https:!td-service:979:979:mail:",
                "service 'forge'",
            ),
            (":979:979:", ":979:978:", "service 'forge'"),
            (":979:979:", ":0:0:", "service 'forge'"),
            ("/home/td-review-https:", "/root:", "service 'forge'"),
            (
                "/home/td-review-https:/bin/false",
                "/home/td-review-https:/bin/sh",
                "not published as a service account",
            ),
            (
                "/var/opt/forge/current/bin/td-forge",
                "/var/opt/mail/current/bin/td-forge",
                "not published as a service account",
            ),
            (
                "td-review-https:!td-service:979:979",
                "td-review-https:td-service-key-only:979:979",
                "not published as a service account",
            ),
        ] {
            refused(&text, &edit(PASSWD, old, new), why);
        }
        refused(
            &text,
            &format!("{PASSWD}other:x:979:979::/:/bin/sh\n"),
            "shares its uid",
        );
        refused(
            &text,
            &format!("{PASSWD}td-review-https:x:1:1::/:/bin/sh\n"),
            "named twice",
        );
        // A uid the kernel reads as 979, spelled otherwise, is still 979's.
        refused(
            &text,
            &format!("{PASSWD}other:x:0979:979::/:/bin/sh\n"),
            "shares its uid",
        );
        refused(
            &text,
            &format!("{PASSWD}other:x:+1:1::/:/bin/sh\n"),
            "without a numeric uid",
        );
        refused(
            &text,
            &format!("{PASSWD}other:x:4294967296:1::/:/bin/sh\n"),
            "without a numeric uid",
        );
        refused(
            &text,
            &edit(PASSWD, ":979:979:", ":+979:979:"),
            "without a numeric uid",
        );
    }

    /// No base unit may wait on a bundle, and bundles run only beside a
    /// base table that resolves on its own.
    #[test]
    fn the_base_never_depends_on_a_bundle() {
        let (mut units, _) = crate::table::parse(&format!(
            "{BASE}[watch]\ntype=daemon\nexec=/bin/w\nafter=forge-db\n"
        ));
        let held = units.len();
        let error = admit(&mut units, &forge(), PASSWD).unwrap_err();
        assert!(error.contains("does not resolve"), "{error}");
        assert_eq!(units.len(), held);
    }

    /// `load` refuses a table this test, not root, owns, and leaves the base
    /// table as it was; `check` reads the files a build names.
    #[test]
    fn loading_trusts_only_a_root_owned_table() {
        let dir = td_fs::TempDir::new("td-svc-bundles").unwrap();
        let mut units = base();
        let table = dir.path().join("bundles.conf");
        std::fs::write(&table, forge()).unwrap();
        assert!(matches!(
            load(&mut units, true, table.to_str().unwrap()),
            Outcome::Refused(_)
        ));
        assert_eq!(units.len(), base().len());
        let passwd = dir.path().join("passwd");
        std::fs::write(&passwd, PASSWD).unwrap();
        let bundles = check(
            &mut units,
            true,
            table.to_str().unwrap(),
            passwd.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(bundles.len(), 1);
        std::fs::write(&table, vec![b'#'; MAX_BYTES + 1]).unwrap();
        let mut units = base();
        let error = check(
            &mut units,
            true,
            table.to_str().unwrap(),
            passwd.to_str().unwrap(),
        )
        .unwrap_err();
        assert!(error.contains("larger than"), "{error}");
    }

    /// `services-prepare` makes each directory with its owner, group and
    /// mode, accepts one already exactly so, and never adopts, follows or
    /// changes anything else.
    #[test]
    fn prepare_makes_each_directory_and_adopts_nothing() {
        let dir = td_fs::TempDir::new("td-svc-prepare").unwrap();
        let run = dir.path().to_str().unwrap();
        let meta = std::fs::metadata(run).unwrap();
        let own = |name: &str, mode: u32| RuntimeDir {
            name: name.into(),
            uid: meta.uid(),
            gid: meta.gid(),
            mode,
        };
        let bundles = [Bundle {
            service: "forge".into(),
            dirs: vec![own("made", 0o2750), own("taken", 0o700), own("link", 0o700)],
        }];
        std::fs::DirBuilder::new()
            .mode(0o755)
            .create(dir.path().join("taken"))
            .unwrap();
        std::os::unix::fs::symlink(run, dir.path().join("link")).unwrap();
        let problems = prepare(&bundles, run);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems.iter().all(|p| p.contains("is not this service's")));
        let made = std::fs::symlink_metadata(dir.path().join("made")).unwrap();
        assert!(made.is_dir());
        assert_eq!(made.mode() & 0o7777, 0o2750);
        let taken = std::fs::symlink_metadata(dir.path().join("taken")).unwrap();
        assert_eq!(taken.mode() & 0o7777, 0o755, "changed what it did not make");
        assert!(std::fs::symlink_metadata(dir.path().join("link"))
            .unwrap()
            .file_type()
            .is_symlink());
        // Again, as a respawned supervisor's oneshot would: what it made is
        // accepted as it stands.
        let again = prepare(&bundles[..], run);
        assert_eq!(again.len(), 2, "{again:?}");
        // One this caller may not give away: made, refused, removed again.
        if meta.uid() != 0 {
            let foreign = [Bundle {
                service: "forge".into(),
                dirs: vec![RuntimeDir {
                    uid: 0,
                    ..own("foreign", 0o700)
                }],
            }];
            assert_eq!(prepare(&foreign, run).len(), 1);
            assert!(!dir.path().join("foreign").exists(), "left half made");
        }
    }
}
