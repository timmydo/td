//! The rehearsal's steps over a scratch copy of the mail database:
//! dump, convert, verify the export, import, verify the store and
//! compare, each timed, with the sizes and free space they leave.
use super::number;
use crate::common::{child_in, fmt_in, owned_in, require, set_in};
use crate::physical::GIB;
use crate::space::{gib, RESERVE};
use crate::R;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use td_json::Json;

/// The scratch copy's own login, made there by its superuser; it reads
/// everything and exists nowhere else.
pub(crate) const LOGIN: &str = "td_mta_rehearsal";
/// The scratch copy's HBA: root as its superuser through the peer rule
/// its ident map holds, and the rehearsal login by SCRAM.
pub(crate) const HBA: &str = "local all setup_admin peer map=trial\n\
                              local td_mta td_mta_rehearsal scram-sha-256\n";
/// The scratch PostgreSQL's data directory in the copy, beside its base
/// and apart from the tools' directory (`physical::JOB_SCRATCH`).
pub(crate) const SCRATCH_PGDATA: &str = "scratch";
/// The rehearsal login's password file in the copy's runtime.
pub(crate) const PASSWORD_FILE: &str = "rehearsal-password";

/// Where a rehearsal's parts are, from the copy's work and runtime
/// directories: the tools' directory as this process and as the tools
/// see it, the copy's socket directory and file, and the rehearsal
/// login's password file. The scratch PostgreSQL's data is
/// `SCRATCH_PGDATA` beside them.
pub(crate) struct Paths {
    pub(crate) scratch: PathBuf,
    pub(crate) target: PathBuf,
    pub(crate) socket_dir: PathBuf,
    pub(crate) socket: PathBuf,
    pub(crate) password: PathBuf,
}

pub(crate) fn paths(admission: &td_alloc::Alloc, work: &Path, runtime: &Path) -> R<Paths> {
    let socket_dir = child_in(admission, runtime, "socket")?;
    Ok(Paths {
        scratch: child_in(admission, work, crate::physical::JOB_SCRATCH)?,
        target: child_in(admission, runtime, crate::physical::JOB_SCRATCH)?,
        socket: child_in(admission, &socket_dir, ".s.PGSQL.35432")?,
        socket_dir,
        password: child_in(admission, runtime, PASSWORD_FILE)?,
    })
}

/// td-db's block, which `verify` counts the blocks it reached in.
const BLOCK: u64 = 8192;
/// The least a step that writes may have beyond the reserve.
const LEAST: u64 = 64 << 20;

/// The SQL that makes the rehearsal login on the scratch copy, with a
/// password of lowercase hex the caller drew.
pub(crate) fn login_sql(admission: &td_alloc::Alloc, password: &str) -> R<String> {
    require(
        !password.is_empty()
            && password
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "rehearsal password",
    )?;
    fmt_in(
        admission,
        format_args!(
            "SET password_encryption = 'scram-sha-256';\n\
             CREATE ROLE {LOGIN} LOGIN PASSWORD '{password}';\n\
             GRANT CONNECT ON DATABASE td_mta TO {LOGIN};\n\
             GRANT pg_read_all_data TO {LOGIN};\n"
        ),
    )
}

fn word_after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let (_, rest) = text.split_once(marker)?;
    rest.split([' ', ',', ';']).next()
}

fn digest(value: Option<&str>) -> Option<&str> {
    value.filter(|v| {
        v.len() == 64
            && v.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// What `td-mta-pg2db convert` reports last: the export's counts, its
/// state digest and SHA-256.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Converted<'a> {
    pub(crate) tables: u64,
    pub(crate) rows: u64,
    pub(crate) blobs: u64,
    pub(crate) state: &'a str,
    pub(crate) sha256: &'a str,
}

pub(crate) fn converted(output: &str) -> Option<Converted<'_>> {
    let line = output
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("converted: "))?;
    let mut words = line.split_ascii_whitespace();
    let tables = words.next()?.parse().ok()?;
    words.next().filter(|w| *w == "tables,")?;
    let rows = words.next()?.parse().ok()?;
    words.next().filter(|w| *w == "rows,")?;
    let blobs = words.next()?.parse().ok()?;
    Some(Converted {
        tables,
        rows,
        blobs,
        state: digest(word_after(line, "; state "))?,
        sha256: digest(word_after(line, "; sha256 "))?,
    })
}

/// The state digest and SHA-256 `verify-export` reports.
pub(crate) fn verified_export(output: &str) -> Option<(&str, &str)> {
    let line = output
        .lines()
        .rev()
        .find(|l| l.starts_with("export of store "))?;
    Some((
        digest(word_after(line, ", state "))?,
        digest(word_after(line, ", sha256 "))?,
    ))
}

/// The state digest `import` reports for the store it built.
pub(crate) fn imported(output: &str) -> Option<&str> {
    let line = output
        .lines()
        .rev()
        .find(|l| l.starts_with("imported commit "))?;
    digest(word_after(line, ", state "))
}

/// What `verify --store` reports: the blocks it reached and the state.
/// Any finding fails it, physical or in its closing `findings N`, which
/// adds the superblock's, the log's and the schema audit's.
pub(crate) fn verified_store(output: &str) -> Option<(u64, &str)> {
    let total = output.lines().rev().find(|l| !l.trim().is_empty())?;
    if total.trim() != "findings 0" {
        return None;
    }
    let physical = output.lines().rev().find(|l| l.starts_with("physical: "))?;
    let (head, findings) = physical.rsplit_once(" blocks reached, ")?;
    if findings.trim() != "0 findings" {
        return None;
    }
    let blocks = head.rsplit_once(", ")?.1.parse().ok()?;
    let state = output
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("state "))?;
    Some((blocks, digest(Some(state.trim()))?))
}

/// Whether `compare` found the store the same as PostgreSQL.
pub(crate) fn same(output: &str) -> bool {
    output
        .lines()
        .rev()
        .any(|l| l.starts_with("same: ") && l.ends_with(" mailbox counters compared"))
}

/// The store the import builds for an export of `export` bytes: three
/// times it and a GiB more, in whole GiB. Its blocks in use, which
/// `verify` reports, are what the rehearsal measures.
pub(crate) fn store_size(export: u64) -> Option<u64> {
    export
        .checked_mul(3)?
        .checked_add(GIB)?
        .div_ceil(GIB)
        .checked_mul(GIB)
}

/// How the rehearsal reaches its tools and the scratch copy.
pub(crate) trait Runner {
    /// The tool `program` run with `args` as td-mta, each file it writes
    /// held to `limit` bytes: its standard output and error.
    fn tool(
        &mut self,
        step: &str,
        program: &str,
        args: &[&OsStr],
        limit: u64,
        timeout: Duration,
    ) -> R<String>;
    /// A custom-format pg_dump of the copy's mail database to `out`,
    /// held to `limit` bytes.
    fn dump(&mut self, out: &Path, limit: u64) -> R<()>;
    /// The free bytes of the filesystem the rehearsal writes.
    fn free(&mut self) -> R<u64>;
}

/// Where the rehearsal's files are: `scratch` as this process sees the
/// directory, `tools` as the tools do, and the copy's socket file and
/// the rehearsal login's password file as the tools see them.
pub(crate) struct Layout<'a> {
    pub(crate) scratch: &'a Path,
    pub(crate) tools: &'a Path,
    pub(crate) socket: &'a Path,
    pub(crate) password: &'a Path,
}

/// One step's time and the free bytes after it.
#[derive(Debug)]
pub(crate) struct Step {
    pub(crate) name: &'static str,
    pub(crate) millis: u64,
    pub(crate) free: u64,
}

/// What the rehearsal measured, in bytes and milliseconds.
#[derive(Debug, Default)]
pub(crate) struct Rehearsal {
    pub(crate) steps: Vec<Step>,
    /// The live data directory's allocated size and its pg_wal's.
    pub(crate) postgres_data: u64,
    pub(crate) postgres_wal: u64,
    pub(crate) base_backup: u64,
    pub(crate) dump: u64,
    pub(crate) export: u64,
    pub(crate) store: u64,
    pub(crate) store_used: u64,
    pub(crate) least_free: u64,
    pub(crate) tables: u64,
    pub(crate) rows: u64,
    pub(crate) blobs: u64,
    pub(crate) state: String,
}

impl Rehearsal {
    pub(crate) fn step(
        &mut self,
        admission: &td_alloc::Alloc,
        name: &'static str,
        start: Instant,
        free: u64,
    ) -> R<()> {
        let millis = u64::try_from(start.elapsed().as_millis())?;
        self.least_free = if self.steps.is_empty() {
            free
        } else {
            self.least_free.min(free)
        };
        td_alloc::push_in(admission, &mut self.steps, Step { name, millis, free })?;
        Ok(())
    }

    /// The receipt's `tddb_steps` and `tddb_sizes`.
    pub(crate) fn json(&self, admission: &td_alloc::Alloc) -> R<(Json, Json)> {
        let mut steps = Vec::new();
        for step in &self.steps {
            let mut row = Json::Obj(Vec::new());
            set_in(
                admission,
                &mut row,
                "step",
                Json::Str(owned_in(admission, step.name)?),
            )?;
            set_in(admission, &mut row, "ms", number(admission, step.millis)?)?;
            set_in(
                admission,
                &mut row,
                "free_after",
                number(admission, step.free)?,
            )?;
            td_alloc::push_in(admission, &mut steps, row)?;
        }
        let mut sizes = Json::Obj(Vec::new());
        for (key, value) in [
            ("postgres_data", self.postgres_data),
            ("postgres_wal", self.postgres_wal),
            ("base_backup", self.base_backup),
            ("dump", self.dump),
            ("export", self.export),
            ("store_file", self.store),
            ("store_used", self.store_used),
            ("tables", self.tables),
            ("rows", self.rows),
            ("blobs", self.blobs),
        ] {
            set_in(admission, &mut sizes, key, number(admission, value)?)?;
        }
        if !self.state.is_empty() {
            set_in(
                admission,
                &mut sizes,
                "state",
                Json::Str(owned_in(admission, &self.state)?),
            )?;
        }
        Ok((Json::Arr(steps), sizes))
    }
}

/// What a step that writes `need` bytes may write once the reserve is
/// kept: the per-file limit its tool runs under.
fn room(admission: &td_alloc::Alloc, free: u64, need: u64, what: &str) -> R<u64> {
    let limit = free.saturating_sub(RESERVE);
    if limit <= need.max(LEAST) {
        return Err(fmt_in(
            admission,
            format_args!(
                "too little free space for the td-db rehearsal's {what}: it needs {} beyond the {} kept free and {} is available; nothing more was written",
                gib(need.max(LEAST), true),
                gib(RESERVE, true),
                gib(free, false)
            ),
        )?
        .into());
    }
    Ok(limit)
}

fn size_of(path: &Path) -> R<u64> {
    Ok(fs::symlink_metadata(path)?.len())
}

/// Dump, convert, verify the export, import, verify the store and
/// compare it with the copy, in that order, each step timed and the
/// free space read after it; `report` holds what was measured, and
/// `progress` sees it after each step. Every file written goes under
/// the scratch directory, which the caller removes.
pub(crate) fn rehearse(
    admission: &td_alloc::Alloc,
    run: &mut impl Runner,
    at: &Layout<'_>,
    report: &mut Rehearsal,
    progress: &mut dyn FnMut(&Rehearsal) -> R<()>,
) -> R<()> {
    let socket = at.socket.as_os_str();
    let password = at.password.as_os_str();
    let login = [
        OsStr::new("--socket"),
        socket,
        OsStr::new("--user"),
        OsStr::new(LOGIN),
        OsStr::new("--database"),
        OsStr::new("td_mta"),
        OsStr::new("--password-file"),
        password,
    ];
    let dump = child_in(admission, at.scratch, "td_mta.dump")?;
    let limit = room(admission, run.free()?, 0, "dump")?;
    let start = Instant::now();
    run.dump(&dump, limit)?;
    report.dump = size_of(&dump)?;
    report.step(admission, "dump", start, run.free()?)?;
    // Only its size matters; the export needs the room.
    fs::remove_file(&dump)?;
    progress(report)?;

    let export = child_in(admission, at.tools, "export")?;
    let limit = room(admission, run.free()?, 0, "export")?;
    let start = Instant::now();
    let mut args = Vec::new();
    td_alloc::push_in(admission, &mut args, OsStr::new("convert"))?;
    td_alloc::extend_from_slice_in(admission, &mut args, &login)?;
    td_alloc::extend_from_slice_in(
        admission,
        &mut args,
        &[OsStr::new("--out"), export.as_os_str()],
    )?;
    let out = run.tool(
        "convert",
        "td-mta-pg2db",
        &args,
        limit,
        Duration::from_secs(14400),
    )?;
    let made = converted(&out).ok_or("td-mta-pg2db convert reported no export")?;
    report.export = size_of(&child_in(admission, at.scratch, "export")?)?;
    (report.tables, report.rows, report.blobs) = (made.tables, made.rows, made.blobs);
    report.state = owned_in(admission, made.state)?;
    let sha256 = owned_in(admission, made.sha256)?;
    report.step(admission, "convert", start, run.free()?)?;
    progress(report)?;

    let start = Instant::now();
    let out = run.tool(
        "verify-export",
        "td-db-server",
        &[
            OsStr::new("verify-export"),
            OsStr::new("--in"),
            export.as_os_str(),
        ],
        LEAST,
        Duration::from_secs(7200),
    )?;
    require(
        verified_export(&out) == Some((report.state.as_str(), sha256.as_str())),
        "verify-export read another export than convert wrote",
    )?;
    report.step(admission, "verify-export", start, run.free()?)?;
    progress(report)?;

    let size = store_size(report.export).ok_or("store size")?;
    // compare writes an export of the store beside it, which its own
    // check holds to at least LEAST.
    let need = size
        .checked_add(report.export.max(LEAST))
        .ok_or("store size")?;
    room(admission, run.free()?, need, "store")?;
    let store = child_in(admission, at.tools, "mail.store")?;
    let size_arg = fmt_in(admission, format_args!("{size}"))?;
    let start = Instant::now();
    let out = run.tool(
        "import",
        "td-db-server",
        &[
            OsStr::new("import"),
            OsStr::new("--in"),
            export.as_os_str(),
            OsStr::new("--store"),
            store.as_os_str(),
            OsStr::new("--size"),
            OsStr::new(&size_arg),
        ],
        size,
        Duration::from_secs(14400),
    )?;
    require(
        imported(&out) == Some(report.state.as_str()),
        "the imported store's state is not the export's",
    )?;
    report.store = size_of(&child_in(admission, at.scratch, "mail.store")?)?;
    report.step(admission, "import", start, run.free()?)?;
    progress(report)?;

    let start = Instant::now();
    let out = run.tool(
        "verify",
        "td-db-server",
        &[
            OsStr::new("verify"),
            OsStr::new("--store"),
            store.as_os_str(),
        ],
        // A log to replay is recovered inside the store, writing past
        // any lower limit; nothing past the store.
        size,
        Duration::from_secs(7200),
    )?;
    let (blocks, state) =
        verified_store(&out).ok_or("td-db-server verify found the store wrong")?;
    require(
        state == report.state,
        "the verified store's state is not the export's",
    )?;
    report.store_used = blocks.checked_mul(BLOCK).ok_or("store blocks")?;
    report.step(admission, "verify", start, run.free()?)?;
    progress(report)?;

    // Its export of the store goes beside it, held to the reserve. The
    // store verify left needs no recovery, so compare only reads it.
    let limit = room(admission, run.free()?, report.export, "comparison")?;
    let start = Instant::now();
    let mut args = Vec::new();
    td_alloc::push_in(admission, &mut args, OsStr::new("compare"))?;
    td_alloc::extend_from_slice_in(admission, &mut args, &login)?;
    td_alloc::extend_from_slice_in(
        admission,
        &mut args,
        &[OsStr::new("--store"), store.as_os_str()],
    )?;
    let out = run.tool(
        "compare",
        "td-mta-pg2db",
        &args,
        limit,
        Duration::from_secs(14400),
    )?;
    require(same(&out), "td-mta-pg2db compare found a difference")?;
    report.step(admission, "compare", start, run.free()?)?;
    progress(report)
}

#[cfg(test)]
#[path = "tests/tddb_rehearsal.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/tddb_rehearsal_pg.rs"]
mod postgres_test;
