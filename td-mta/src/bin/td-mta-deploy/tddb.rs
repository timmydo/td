//! td-db on this host before td-mta moves to it (td-mta/PRODUCTION.md,
//! "td-db measurements"): the tools the build account builds, what the
//! bench and the rehearsal read from their output, and the rehearsal's
//! steps over a scratch copy. Nothing here serves mail, and nothing
//! here reaches the live database but the base backup its job takes.
use crate::common::{fmt_in, owned_in, require, set_in};
use crate::R;
use td_json::Json;

/// Where each tools release lives, as `git-REVISION`, root's and never
/// in /td/store.
pub(crate) const TOOLS: &str = "/opt/td-mta/lib/td-db";
/// A tools release's name before its revision.
pub(crate) const RELEASE_PREFIX: &str = "git-";
/// What a tools release holds besides its provenance record.
pub(crate) const FILES: &[&str] = &[
    "td-db-server",
    "td-db-bench",
    "td-mta-pg2db",
    "schema.tdb",
    "BUILD-INPUTS",
];
pub(crate) const EXECUTABLES: &[&str] = &["td-db-server", "td-db-bench", "td-mta-pg2db"];
/// The configuration the bench measures memory at: a store serving
/// every role td-mta-schema declares, under the server's defaults but
/// for its connection slots, sized to td-mta's pools (32 SMTP sessions,
/// 16 HTTPS connections and 8 event streams, the relays, ACME and
/// maintenance). The cutover adopts or amends it.
pub(crate) const CONNECTIONS: u32 = 64;
/// td-db-server's bounds on a configuration's roles (its config.rs):
/// at most 16, each a schema identifier other than its own `admin`.
const ROLES_MAX: usize = 16;
const NAME_MAX: usize = 64;
const ADMIN: &str = "admin";

/// The roles a td-db schema declares, in order: each top-level `role
/// NAME;` statement. The source is split at each `;` outside brackets,
/// a string (`'..'`, `x'..'`) and a `--` comment, as td-db's lexer
/// reads it, and after each top-level `{..}` body, so a column or an
/// assignment named `role` is no role.
pub(crate) fn schema_roles<'a>(admission: &td_alloc::Alloc, text: &'a str) -> R<Vec<&'a str>> {
    let bytes = text.as_bytes();
    let mut roles = Vec::new();
    let (mut at, mut start, mut depth) = (0usize, 0usize, 0u32);
    while let Some(&b) = bytes.get(at) {
        match b {
            b'-' if bytes.get(at + 1) == Some(&b'-') => {
                while bytes.get(at).is_some_and(|&b| b != b'\n') {
                    at += 1;
                }
            }
            b'\'' => loop {
                at += 1;
                match bytes.get(at) {
                    Some(b'\'') if bytes.get(at + 1) == Some(&b'\'') => at += 1,
                    Some(b'\'') => break,
                    Some(_) => {}
                    None => return Err("an unterminated string in the td-db schema".into()),
                }
            },
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => {
                depth = depth
                    .checked_sub(1)
                    .ok_or("unbalanced brackets in the td-db schema")?;
                // A table or statement body ends its declaration.
                if depth == 0 && b == b'}' {
                    start = at + 1;
                }
            }
            b';' if depth == 0 => {
                let statement = text.get(start..at).ok_or("td-db schema statement")?;
                if let Some(name) = declared_role(statement)? {
                    require(
                        !roles.contains(&name) && roles.len() < ROLES_MAX,
                        "the td-db schema repeats a role or declares more than 16",
                    )?;
                    td_alloc::push_in(admission, &mut roles, name)?;
                }
                start = at + 1;
            }
            _ => {}
        }
        at += 1;
    }
    require(depth == 0, "unbalanced brackets in the td-db schema")?;
    require(!roles.is_empty(), "the td-db schema declares no role")?;
    Ok(roles)
}

/// The role a top-level statement declares, if it is `role NAME`.
fn declared_role(statement: &str) -> R<Option<&str>> {
    let mut words = statement.lines().flat_map(|line| {
        line.split_once("--")
            .map_or(line, |(code, _)| code)
            .split_whitespace()
    });
    if words.next() != Some("role") {
        return Ok(None);
    }
    let name = words
        .next()
        .ok_or("a role without a name in the td-db schema")?;
    let mut name_bytes = name.bytes();
    require(
        words.next().is_none()
            && name.len() <= NAME_MAX
            && name != ADMIN
            && name_bytes
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && name_bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "unexpected role declaration in the td-db schema",
    )?;
    Ok(Some(name))
}

/// The candidate configuration: every role on `gid`, which the server's
/// account, td-mta, belongs to.
pub(crate) fn config(admission: &td_alloc::Alloc, roles: &[&str], gid: u32) -> R<String> {
    let mut text = fmt_in(
        admission,
        format_args!(
            "# td-mta's candidate td-db configuration (td-mta/PRODUCTION.md, \"td-db measurements\").\n\
             connections {CONNECTIONS}\n"
        ),
    )?;
    for role in roles {
        td_alloc::write_fmt_in(
            admission,
            &mut text,
            format_args!("role {role} group {gid}\n"),
        )?;
    }
    Ok(text)
}

/// One case of td-db-bench's table, in nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Case {
    pub(crate) samples: u64,
    pub(crate) median: u64,
    pub(crate) p99: u64,
}

/// A duration as td-db-bench prints one, `8.80 ms`, in nanoseconds.
fn nanoseconds(value: &str, unit: &str) -> Option<u64> {
    let scale = match unit {
        "ns" => 1.0,
        "us" => 1e3,
        "ms" => 1e6,
        "s" => 1e9,
        _ => return None,
    };
    let value: f64 = value.parse().ok()?;
    let ns = (value * scale).round();
    (value.is_finite() && value >= 0.0 && ns < 1e18).then_some(ns as u64)
}

/// The row of `case` in td-db-bench's output: its name, padded, then the
/// samples, median, 99th and 99.9th percentiles and a note.
pub(crate) fn bench_case(output: &str, case: &str) -> Option<Case> {
    output.lines().find_map(|line| {
        let rest = line.strip_prefix(case)?;
        // Another case's name may begin with this one's.
        if !rest.starts_with("  ") {
            return None;
        }
        let mut words = rest.split_ascii_whitespace();
        let samples = words.next()?.parse().ok()?;
        let median = nanoseconds(words.next()?, words.next()?)?;
        let p99 = nanoseconds(words.next()?, words.next()?)?;
        Some(Case {
            samples,
            median,
            p99,
        })
    })
}

/// The file system td-db-bench's header says its stores were on.
pub(crate) fn bench_filesystem(output: &str) -> Option<&str> {
    output.lines().find_map(|line| {
        let (_, rest) = line
            .strip_prefix("# stores in ")?
            .split_once(": file system ")?;
        rest.split(';').next()
    })
}

/// A bench run's record: where it ran and its commit and sync cases.
pub(crate) fn bench_json(admission: &td_alloc::Alloc, mount: &str, output: &str) -> R<Json> {
    let mut row = Json::Obj(Vec::new());
    set_in(
        admission,
        &mut row,
        "mount",
        Json::Str(owned_in(admission, mount)?),
    )?;
    let filesystem = bench_filesystem(output).ok_or("td-db-bench named no file system")?;
    set_in(
        admission,
        &mut row,
        "filesystem",
        Json::Str(owned_in(admission, filesystem)?),
    )?;
    for (key, case) in [
        ("commit", "commit/group of 1"),
        ("sync", "commit/group of 1, its sync"),
        ("beside_sync", "commit/group of 1, beside its sync"),
        ("group_of_64", "commit/group of 64"),
        ("device_sync", "commit/device sync"),
    ] {
        let found = bench_case(output, case).ok_or("td-db-bench reported no commit case")?;
        let mut entry = Json::Obj(Vec::new());
        for (name, value) in [
            ("samples", found.samples),
            ("median_ns", found.median),
            ("p99_ns", found.p99),
        ] {
            set_in(admission, &mut entry, name, number(admission, value)?)?;
        }
        set_in(admission, &mut row, key, entry)?;
    }
    Ok(row)
}

pub(crate) fn number(admission: &td_alloc::Alloc, value: u64) -> R<Json> {
    Ok(Json::Num(fmt_in(admission, format_args!("{value}"))?))
}

/// The value of `key VALUE` in td-db-server's `stats`.
pub(crate) fn stat(output: &str, key: &str) -> Option<u64> {
    output.lines().find_map(|line| {
        let (name, value) = line.split_once(' ')?;
        (name == key).then(|| value.trim().parse().ok())?
    })
}

/// `VmRSS` or `VmHWM` of a /proc status file, in bytes.
pub(crate) fn status_bytes(status: &str, key: &str) -> Option<u64> {
    status.lines().find_map(|line| {
        let rest = line.strip_prefix(key)?.strip_prefix(':')?;
        let kib: u64 = rest.trim().strip_suffix(" kB")?.trim().parse().ok()?;
        kib.checked_mul(1024)
    })
}

#[path = "tddb_rehearsal.rs"]
pub(crate) mod rehearsal;

#[cfg(test)]
#[path = "tests/tddb.rs"]
mod tests;
