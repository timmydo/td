//! td-db-server: create, serve and grow a td-db store (DESIGN.md §3,
//! §16), and ask a serving one over its admin socket.
//!
//! ```text
//! td-db-server create --store FILE [--size N] [--log N] [--schema FILE]
//! td-db-server serve --store FILE --run DIR --config FILE
//! td-db-server grow --store FILE --to N
//! td-db-server grow --run DIR --to N [--wait]
//! td-db-server verify --store FILE
//! td-db-server restore --in FILE --store NEW [--size N]
//! td-db-server verify-backup --in FILE
//! td-db-server stats --run DIR
//! td-db-server stop --run DIR
//! td-db-server checkpoint --run DIR
//! td-db-server prepare --run DIR --schema FILE
//! td-db-server begin|activate|cancel --run DIR
//! td-db-server verify --run DIR
//! td-db-server backup --run DIR --out FILE
//! td-db-server export --run DIR --out FILE
//! td-db-server export --store FILE --out FILE
//! td-db-server verify-export --in FILE
//! td-db-server copy-objects --in FILE --dir DIR --out NEW
//! td-db-server verify-objects --in FILE --dir DIR
//! td-db-server import --in FILE --store NEW [--schema FILE] [--drop LIST]
//!     [--size N] [--log N]
//! td-db-server barrier --run DIR --clear|--set
//! td-db-server archive-enable --store FILE --dir DIR
//! td-db-server archive-disable --store FILE
//! td-db-server verify-archive --dir DIR
//! td-db-server prune-archive --dir DIR --before FILE
//! td-db-server recover --backup FILE --archive DIR --store NEW
//!     [--to-commit N | --to-time MS] [--size N] [--max-size N]
//! ```
//!
//! `verify` and `export` with `--store` act on a store no process
//! serves, with `--run` on the serving one through its admin socket
//! (DESIGN.md §17). `--drop` names the tables, `TABLE`, and columns,
//! `TABLE.COLUMN`, comma-separated, an import's target schema dropped.
//! `archive-enable` and `archive-disable` turn a stopped store's log
//! archive on, under the directory a server's `archive` line names, and
//! off. `verify-archive` and `prune-archive` take an epoch's archive
//! directory; `prune-archive` removes what recovery from the backup
//! `--before` and later ones does not need. `recover` restores a backup
//! into a new store and replays the archive's log to commit `N`, to wall
//! time `MS` in milliseconds, or to its end (DESIGN.md §17), growing it
//! as the replay needs room, up to `--max-size`, by default the ceiling.
//!
//! `grow --store` grows a stopped store; `grow --run` asks the serving
//! one to grow to `N` and, with `--wait`, waits until it has.
//!
//! Sizes are bytes, or with a `K`, `M`, `G` or `T` suffix. Exit status: 0
//! done (for `serve`, an orderly stop), 1 a failure of the store or
//! the request, 2 a usage or configuration error.

#![deny(unsafe_code)]

use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;
use td_db_client::schema::SOURCE_MAX;
use td_db_client::wire::{Admin, BUF};
use td_db_server::audit::Hex;
use td_db_server::config::{size, Config, ADMIN, FILE_MAX};
use td_db_server::file::{self, NewStore, DEFAULT_SIZE};
use td_db_server::logical;

use td_db_server::server::admin::{self as adm, Reply, PREPARE_CHUNK};
use td_db_server::server::{self, Exit, FixedPath, Options};

const USAGE: &str = "usage: td-db-server create --store FILE [--size N] [--log N] [--schema FILE]
       td-db-server serve --store FILE --run DIR --config FILE
       td-db-server grow --store FILE --to N
       td-db-server grow --run DIR --to N [--wait]
       td-db-server verify --store FILE
       td-db-server restore --in FILE --store NEW [--size N]
       td-db-server verify-backup --in FILE
       td-db-server stats|stop|checkpoint|begin|activate|cancel|verify --run DIR
       td-db-server prepare --run DIR --schema FILE
       td-db-server backup|export --run DIR --out FILE
       td-db-server export --store FILE --out FILE
       td-db-server verify-export --in FILE
       td-db-server copy-objects --in FILE --dir DIR --out NEW
       td-db-server verify-objects --in FILE --dir DIR
       td-db-server import --in FILE --store NEW [--schema FILE] [--drop LIST]
           [--size N] [--log N]
       td-db-server barrier --run DIR --clear|--set
       td-db-server archive-enable --store FILE --dir DIR
       td-db-server archive-disable --store FILE
       td-db-server verify-archive --dir DIR
       td-db-server prune-archive --dir DIR --before FILE
       td-db-server recover --backup FILE --archive DIR --store NEW
           [--to-commit N | --to-time MS] [--size N] [--max-size N]
";

fn fail(code: u8, args: std::fmt::Arguments<'_>) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "td-db-server: {args}");
    ExitCode::from(code)
}

fn usage() -> ExitCode {
    let _ = std::io::stderr().write_all(USAGE.as_bytes());
    ExitCode::from(2)
}

// Each flag, a bit of `Flags::given`.
const STORE: u32 = 1 << 0;
const RUN: u32 = 1 << 1;
const CONFIG: u32 = 1 << 2;
const SCHEMA: u32 = 1 << 3;
const SIZE: u32 = 1 << 4;
const LOG: u32 = 1 << 5;
const TO: u32 = 1 << 6;
const IN: u32 = 1 << 7;
const OUT: u32 = 1 << 8;
const DROP: u32 = 1 << 9;
const DIR: u32 = 1 << 10;
const BACKUP: u32 = 1 << 11;
const ARCHIVE: u32 = 1 << 12;
const TO_COMMIT: u32 = 1 << 13;
const TO_TIME: u32 = 1 << 14;
const BEFORE: u32 = 1 << 15;
const BARRIER: u32 = 1 << 16;
const WAIT: u32 = 1 << 17;
const MAX_SIZE: u32 = 1 << 18;

/// Each flag by name, its bit.
const FLAG_BITS: &[(&str, u32)] = &[
    ("--store", STORE),
    ("--run", RUN),
    ("--config", CONFIG),
    ("--schema", SCHEMA),
    ("--size", SIZE),
    ("--log", LOG),
    ("--to", TO),
    ("--in", IN),
    ("--out", OUT),
    ("--drop", DROP),
    ("--dir", DIR),
    ("--backup", BACKUP),
    ("--archive", ARCHIVE),
    ("--to-commit", TO_COMMIT),
    ("--to-time", TO_TIME),
    ("--before", BEFORE),
    ("--clear", BARRIER),
    ("--set", BARRIER),
    ("--wait", WAIT),
    ("--max-size", MAX_SIZE),
];

/// Each command's forms and the flags each takes: a command is run only
/// when one of its forms takes every flag given, so a flag another
/// command takes is a usage error, never ignored.
const COMMANDS: &[(&str, u32)] = &[
    ("create", STORE | SIZE | LOG | SCHEMA),
    ("serve", STORE | RUN | CONFIG),
    ("grow", STORE | TO),
    ("grow", RUN | TO | WAIT),
    ("verify", STORE),
    ("verify", RUN),
    ("restore", IN | STORE | SIZE),
    ("verify-backup", IN),
    ("stats", RUN),
    ("stop", RUN),
    ("checkpoint", RUN),
    ("begin", RUN),
    ("activate", RUN),
    ("cancel", RUN),
    ("prepare", RUN | SCHEMA),
    ("backup", RUN | OUT),
    ("export", RUN | OUT),
    ("export", STORE | OUT),
    ("verify-export", IN),
    ("copy-objects", IN | DIR | OUT),
    ("verify-objects", IN | DIR),
    ("import", IN | STORE | SCHEMA | DROP | SIZE | LOG),
    ("barrier", RUN | BARRIER),
    ("archive-enable", STORE | DIR),
    ("archive-disable", STORE),
    ("verify-archive", DIR),
    ("prune-archive", DIR | BEFORE),
    (
        "recover",
        BACKUP | ARCHIVE | STORE | TO_COMMIT | TO_TIME | SIZE | MAX_SIZE,
    ),
];

/// Whether a form of `cmd` takes every flag in `given`.
fn admitted(cmd: &str, given: u32) -> bool {
    COMMANDS
        .iter()
        .any(|&(c, takes)| c == cmd && given & !takes == 0)
}

/// The options after the command: each `--name value` once.
#[derive(Default)]
struct Flags {
    /// The flags given, by their bits.
    given: u32,
    store: Option<String>,
    run: Option<String>,
    config: Option<String>,
    schema: Option<String>,
    size: Option<String>,
    log: Option<String>,
    to: Option<String>,
    input: Option<String>,
    out: Option<String>,
    drop: Option<String>,
    dir: Option<String>,
    backup: Option<String>,
    archive: Option<String>,
    to_commit: Option<String>,
    to_time: Option<String>,
    before: Option<String>,
    max_size: Option<String>,
    /// `--clear` or `--set`: the barrier's.
    barrier: Option<bool>,
    /// `--wait`: `grow --run`'s.
    wait: bool,
}

impl Flags {
    fn store(&self) -> Option<&str> {
        self.store.as_deref()
    }
    fn run(&self) -> Option<&str> {
        self.run.as_deref()
    }
}

fn flags(mut it: impl Iterator<Item = std::ffi::OsString>) -> Option<Flags> {
    let mut f = Flags::default();
    while let Some(k) = it.next() {
        let bit = FLAG_BITS
            .iter()
            .find(|&&(n, _)| Some(n) == k.to_str())
            .map(|&(_, b)| b)?;
        if bit == WAIT {
            if f.wait {
                return None;
            }
            f.wait = true;
            f.given |= bit;
            continue;
        }
        f.given |= bit;
        let flag = match k.to_str()? {
            "--clear" => Some(false),
            "--set" => Some(true),
            _ => None,
        };
        if let Some(set) = flag {
            if f.barrier.is_some() {
                return None;
            }
            f.barrier = Some(set);
            continue;
        }
        let v = it.next()?.into_string().ok()?;
        let slot = match k.to_str()? {
            "--store" => &mut f.store,
            "--run" => &mut f.run,
            "--config" => &mut f.config,
            "--schema" => &mut f.schema,
            "--size" => &mut f.size,
            "--log" => &mut f.log,
            "--to" => &mut f.to,
            "--in" => &mut f.input,
            "--out" => &mut f.out,
            "--drop" => &mut f.drop,
            "--dir" => &mut f.dir,
            "--backup" => &mut f.backup,
            "--archive" => &mut f.archive,
            "--to-commit" => &mut f.to_commit,
            "--to-time" => &mut f.to_time,
            "--before" => &mut f.before,
            "--max-size" => &mut f.max_size,
            _ => return None,
        };
        if slot.is_some() {
            return None;
        }
        *slot = Some(v);
    }
    Some(f)
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(cmd) = args.next() else {
        return usage();
    };
    let Some(f) = flags(args) else {
        return usage();
    };
    if !cmd.to_str().is_some_and(|c| admitted(c, f.given)) {
        return usage();
    }
    match cmd.to_str() {
        Some("create") => create(&f),
        Some("serve") => serve(&f),
        Some("grow") if f.store.is_some() => grow(&f),
        Some("verify") if f.store.is_some() => verify(&f),
        Some("restore") => restore(&f),
        Some("verify-backup") => verify_backup(&f),
        Some("export") if f.store.is_some() => export_store(&f),
        Some("verify-export") => verify_export(&f),
        Some("copy-objects") if f.out.is_some() => objects(&f),
        Some("verify-objects") => objects(&f),
        Some("import") => import(&f),
        Some("archive-enable") => archive_enable(&f),
        Some("archive-disable") => archive_disable(&f),
        Some("verify-archive") => verify_archive(&f),
        Some("prune-archive") => prune_archive(&f),
        Some("recover") => recover(&f),
        Some(
            c @ ("stats" | "stop" | "checkpoint" | "prepare" | "begin" | "activate" | "cancel"
            | "verify" | "backup" | "export" | "barrier" | "grow"),
        ) => {
            let admission = td_alloc::Alloc::UNLIMITED;
            admin(&admission, c, &f)
        }
        _ => usage(),
    }
}

fn create(f: &Flags) -> ExitCode {
    let Some(store) = f.store() else {
        return usage();
    };
    let Some(sz) = f.size.as_deref().map_or(Some(DEFAULT_SIZE), size) else {
        return usage();
    };
    let Some(log) = f.log.as_deref().map_or(Some(file::default_log(sz)), size) else {
        return usage();
    };
    let source = match f.schema.as_deref() {
        Some(p) => match td_fs::read_bounded(Path::new(p), SOURCE_MAX as u64) {
            Ok(s) => Some(s),
            Err(e) => return fail(2, format_args!("{p}: {e}")),
        },
        None => None,
    };
    let new = NewStore {
        size: sz,
        log_bytes: log,
        schema: source.as_deref(),
    };
    match file::create(Path::new(store), &new) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(1, format_args!("{store}: {e}")),
    }
}

fn grow(f: &Flags) -> ExitCode {
    let (Some(store), Some(to)) = (f.store(), f.to.as_deref().and_then(size)) else {
        return usage();
    };
    match file::grow(Path::new(store), to) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(1, format_args!("{store}: {e}")),
    }
}

/// A report line to standard output; false once it cannot be written.
fn print(a: std::fmt::Arguments<'_>) -> bool {
    writeln!(std::io::stdout(), "{a}").is_ok()
}

fn verify(f: &Flags) -> ExitCode {
    let Some(store) = f.store() else {
        return usage();
    };
    match file::verify(Path::new(store), &mut print) {
        Ok(v) if v.findings == 0 => ExitCode::SUCCESS,
        Ok(v) => fail(1, format_args!("{store}: {} things wrong", v.findings)),
        Err(e) => fail(1, format_args!("{store}: {e}")),
    }
}

fn restore(f: &Flags) -> ExitCode {
    let (Some(input), Some(store)) = (f.input.as_deref(), f.store()) else {
        return usage();
    };
    let Some(sz) = f.size.as_deref().map_or(Some(None), |s| size(s).map(Some)) else {
        return usage();
    };
    match file::restore(Path::new(input), Path::new(store), sz, &mut print) {
        Ok((s, _)) => {
            print(format_args!(
                "restored commit {} of store {}: {} blocks; the barrier is set",
                s.header.commit_seq,
                td_db_server::audit::Hex(&s.header.store_id),
                s.blocks
            ));
            ExitCode::SUCCESS
        }
        Err(e) => fail(1, format_args!("{store}: {e}")),
    }
}

fn archive_enable(f: &Flags) -> ExitCode {
    let (Some(store), Some(dir)) = (f.store(), f.dir.as_deref()) else {
        return usage();
    };
    match td_db_server::archive::enable(Path::new(store), Path::new(dir)) {
        Ok(e) => {
            if !print(format_args!(
                "archived from LSN {}, commit {}, into {}",
                e.start.pos.lsn,
                e.start.pos.seq,
                e.dir.path().display()
            )) {
                return fail(
                    1,
                    format_args!(
                        "{store}: its log is archived now, into {}, but standard output \
                         failed",
                        e.dir.path().display()
                    ),
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(1, format_args!("{store}: {e}")),
    }
}

fn archive_disable(f: &Flags) -> ExitCode {
    let Some(store) = f.store() else {
        return usage();
    };
    match td_db_server::archive::disable(Path::new(store)) {
        Ok(was) => {
            let said = if was {
                "the log is no longer archived"
            } else {
                "the log was not archived"
            };
            if !print(format_args!("{said}")) {
                return fail(
                    1,
                    format_args!("{store}: {said}, but standard output failed"),
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(1, format_args!("{store}: {e}")),
    }
}

fn prune_archive(f: &Flags) -> ExitCode {
    let (Some(dir), Some(before)) = (f.dir.as_deref(), f.before.as_deref()) else {
        return usage();
    };
    match td_db_server::archive::prune_archive(Path::new(dir), Path::new(before), &mut print) {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => fail(1, format_args!("{dir}: {e}")),
    }
}

fn verify_archive(f: &Flags) -> ExitCode {
    let Some(dir) = f.dir.as_deref() else {
        return usage();
    };
    match td_db_server::archive::verify_archive(Path::new(dir), &mut print) {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => fail(1, format_args!("{dir}: {e}")),
    }
}

fn number(v: &str) -> Option<u64> {
    if v.is_empty() || v.len() > 20 || !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    v.parse().ok()
}

/// A decimal number, `-` before it for one below zero: a clock.
fn signed(v: &str) -> Option<i64> {
    match v.strip_prefix('-') {
        Some(m) => number(m).and_then(|m| 0i64.checked_sub_unsigned(m)),
        None => number(v).and_then(|m| i64::try_from(m).ok()),
    }
}

fn recover(f: &Flags) -> ExitCode {
    use td_db_server::recover::{self as pitr, RecoverOptions, Target};
    let (Some(backup), Some(archive), Some(store)) =
        (f.backup.as_deref(), f.archive.as_deref(), f.store())
    else {
        return usage();
    };
    let target = match (f.to_commit.as_deref(), f.to_time.as_deref()) {
        (None, None) => Target::End,
        (Some(n), None) => match number(n) {
            Some(n) => Target::Commit(n),
            None => return usage(),
        },
        (None, Some(ms)) => match signed(ms) {
            Some(ms) => Target::Time(ms),
            None => return usage(),
        },
        _ => return usage(),
    };
    let Some(sz) = f.size.as_deref().map_or(Some(None), |s| size(s).map(Some)) else {
        return usage();
    };
    let Some(max_size) = f
        .max_size
        .as_deref()
        .map_or(Some(None), |s| size(s).map(Some))
    else {
        return usage();
    };
    let ceiling = pitr::max_size_ceiling();
    if let Some(m) = max_size.filter(|&m| !m.is_multiple_of(td_db::layout::BLOCK64) || m > ceiling)
    {
        return fail(
            2,
            format_args!("--max-size {m}: in whole 8 KiB blocks, at most {ceiling} bytes"),
        );
    }
    if let (Some(s), Some(m)) = (sz, max_size) {
        if s > m {
            return fail(2, format_args!("--size {s} is past --max-size {m}"));
        }
    }
    let o = RecoverOptions {
        backup: Path::new(backup),
        archive: Path::new(archive),
        store: Path::new(store),
        target,
        size: sz,
        max_size,
    };
    match pitr::recover(&o, &mut print) {
        Ok(r) => {
            // Where the archive ended as listed: a server beside the
            // recovery may have added segments since, not read.
            let listed = match r.listed_end {
                Some(e) => print(format_args!(
                    "the archive as listed ends at LSN {}, commit {}",
                    e.pos.lsn, e.pos.seq
                )),
                None => print(format_args!(
                    "the archive as listed ends in a segment not read as the archive's to its end"
                )),
            };
            if !listed
                || !print(format_args!(
                    "recovered from commit {} to commit {} ({} entries, clock {}) under epoch {}; \
                     the barrier is set",
                    r.base_commit,
                    r.commit_seq,
                    r.entries,
                    r.now_ms,
                    Hex(&r.store_epoch),
                ))
            {
                return fail(
                    1,
                    format_args!(
                        "{store}: recovered to commit {} and published, but standard \
                         output failed",
                        r.commit_seq
                    ),
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(1, format_args!("{store}: {e}")),
    }
}

fn verify_backup(f: &Flags) -> ExitCode {
    let Some(input) = f.input.as_deref() else {
        return usage();
    };
    match file::verify_backup(Path::new(input)) {
        Ok(s) => {
            print(format_args!(
                "backup of store {} at commit {}: {} frames, {} runs, {} blocks, chain {}",
                td_db_server::audit::Hex(&s.header.store_id),
                s.header.commit_seq,
                s.frames,
                s.runs,
                s.blocks,
                td_db_server::audit::Hex(&s.chain)
            ));
            ExitCode::SUCCESS
        }
        Err(e) => fail(1, format_args!("{input}: {e}")),
    }
}

fn export_store(f: &Flags) -> ExitCode {
    let (Some(store), Some(out)) = (f.store(), f.out.as_deref()) else {
        return usage();
    };
    match logical::export_store(Path::new(store), Path::new(out), &mut print) {
        Ok(x) => {
            print(format_args!(
                "export of commit {}: {} frames, {} bytes, state {}, sha256 {}",
                x.header.commit_seq,
                x.frames,
                x.bytes,
                Hex(&x.header.state),
                Hex(&x.sha256)
            ));
            ExitCode::SUCCESS
        }
        Err(e) => fail(1, format_args!("{store}: {e}")),
    }
}

fn objects(f: &Flags) -> ExitCode {
    let (Some(input), Some(dir)) = (f.input.as_deref(), f.dir.as_deref()) else {
        return usage();
    };
    let action = if f.out.is_some() {
        "copied and verified"
    } else {
        "verified"
    };
    match logical::objects(
        Path::new(input),
        Path::new(dir),
        f.out.as_deref().map(Path::new),
        &mut print,
    ) {
        Ok(n) if print(format_args!("{n} external objects {action}")) => ExitCode::SUCCESS,
        Ok(_) => fail(1, format_args!("objects {action} but report failed")),
        Err(e) => match f.out.as_deref() {
            Some(out) => fail(1, format_args!("{input}, {dir} to {out}: {e}")),
            None => fail(1, format_args!("{input}, {dir}: {e}")),
        },
    }
}

fn verify_export(f: &Flags) -> ExitCode {
    let Some(input) = f.input.as_deref() else {
        return usage();
    };
    match logical::verify_export(Path::new(input)) {
        Ok(s) => {
            print(format_args!(
                "export of store {} at commit {} version {}: {} frames, {} tables, \
                 {} rows, {} blobs, state {}, sha256 {}",
                Hex(&s.header.store_id),
                s.header.commit_seq,
                s.header.version,
                s.frames,
                s.counts.tables,
                s.counts.rows,
                s.counts.blobs,
                Hex(&s.header.state),
                Hex(&s.sha256)
            ));
            ExitCode::SUCCESS
        }
        Err(e) => fail(1, format_args!("{input}: {e}")),
    }
}

fn import(f: &Flags) -> ExitCode {
    let (Some(input), Some(store)) = (f.input.as_deref(), f.store()) else {
        return usage();
    };
    let Some(sz) = f.size.as_deref().map_or(Some(DEFAULT_SIZE), size) else {
        return usage();
    };
    let Some(log) = f.log.as_deref().map_or(Some(file::default_log(sz)), size) else {
        return usage();
    };
    let source = match f.schema.as_deref() {
        Some(p) => match td_fs::read_bounded(Path::new(p), SOURCE_MAX as u64) {
            Ok(s) => Some(s),
            Err(e) => return fail(2, format_args!("{p}: {e}")),
        },
        None => None,
    };
    let o = logical::ImportOptions {
        input: Path::new(input),
        store: Path::new(store),
        schema: source.as_deref(),
        schema_path: f.schema.as_deref().map(Path::new),
        drop: f.drop.as_deref().unwrap_or(""),
        size: sz,
        log,
    };
    match logical::import(&o, &mut print) {
        Ok(i) => {
            print(format_args!(
                "imported commit {} of store {}: {} tables, {} rows, {} left out, \
                 {} uploads; epoch {}, state {}; the barrier is set",
                i.summary.header.commit_seq,
                Hex(&i.summary.header.store_id),
                i.loaded.tables,
                i.loaded.rows,
                i.loaded.dropped,
                i.loaded.uploads,
                Hex(&i.store_epoch),
                Hex(&i.verified.state)
            ));
            ExitCode::SUCCESS
        }
        Err(e) => fail(1, format_args!("{store}: {e}")),
    }
}

fn serve(f: &Flags) -> ExitCode {
    let (Some(store), Some(run), Some(config)) = (f.store(), f.run(), f.config.as_deref()) else {
        return usage();
    };
    let text = match td_fs::read_bounded(Path::new(config), FILE_MAX) {
        Ok(t) => t,
        Err(e) => return fail(2, format_args!("{config}: {e}")),
    };
    let Ok(text) = std::str::from_utf8(&text) else {
        return fail(2, format_args!("{config}: not UTF-8"));
    };
    let cfg = match Config::parse(text) {
        Ok(c) => c,
        Err(e) => return fail(2, format_args!("{config}: {e}")),
    };
    let opts = Options {
        store: Path::new(store),
        run: Path::new(run),
        config: cfg,
    };
    match server::serve(&opts) {
        Ok(Exit::Stopped) => ExitCode::SUCCESS,
        Ok(Exit::Failed) => ExitCode::from(1),
        Err(e) => match e.path(opts.run, &opts.config) {
            Some(p) => fail(1, format_args!("{}: {e}", p.as_path().display())),
            None => fail(1, format_args!("{store}: {e}")),
        },
    }
}

/// An admin request over `run`'s admin socket.
fn admin(admission: &td_alloc::Alloc, cmd: &str, f: &Flags) -> ExitCode {
    let Some(run) = f.run() else {
        return usage();
    };
    let Some(path) = FixedPath::of(&[run.as_bytes(), ADMIN.as_bytes(), b"socket"]) else {
        return usage();
    };
    let path = path.as_path();
    if let Err(e) = td_fs::check_private_socket(path) {
        return fail(1, format_args!("{}: {e}", path.display()));
    }
    let Ok(mut buf) = td_alloc::filled_vec(admission, BUF, 0u8) else {
        return fail(1, format_args!("memory"));
    };
    let source = if cmd == "prepare" {
        let Some(schema) = f.schema.as_deref() else {
            return usage();
        };
        match read_schema(admission, Path::new(schema), &mut buf) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::OutOfMemory => {
                return fail(1, format_args!("memory"))
            }
            Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => {
                return fail(2, format_args!("{schema} exceeds {SOURCE_MAX} bytes"))
            }
            Err(e) => return fail(2, format_args!("{schema}: {e}")),
        }
    } else {
        Vec::new()
    };
    let mut s = match UnixStream::connect(path) {
        Ok(s) => s,
        Err(e) => return fail(1, format_args!("{}: {e}", path.display())),
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(600)));
    let mut out = |b: &[u8]| {
        let _ = std::io::stdout().write_all(b);
    };
    let mut op_id = [0u8; 17];
    if td_primitives::random::fill(op_id.get_mut(1..).unwrap_or_default()).is_err() {
        return fail(1, format_args!("no random source"));
    }
    let r = match cmd {
        "stats" => adm::call(&mut s, Admin::Stats, &[], &mut buf, &mut out),
        "verify" => adm::call(&mut s, Admin::Verify, &[], &mut buf, &mut out),
        "barrier" => {
            let Some(set) = f.barrier else {
                return usage();
            };
            adm::call(
                &mut s,
                Admin::SetBarrier,
                &[u8::from(set)],
                &mut buf,
                &mut out,
            )
        }
        "backup" | "export" => {
            let Some(o) = f.out.as_deref() else {
                return usage();
            };
            let kind = if cmd == "backup" {
                Admin::Backup
            } else {
                Admin::Export
            };
            return stream_to(&mut s, kind, Path::new(o), &mut buf);
        }
        "stop" => adm::call(&mut s, Admin::Checkpoint, &[adm::STOP], &mut buf, &mut out),
        "checkpoint" => adm::call(&mut s, Admin::Checkpoint, &[0], &mut buf, &mut out),
        "begin" | "activate" | "cancel" => {
            if let Some(b) = op_id.first_mut() {
                *b = match cmd {
                    "begin" => adm::BEGIN,
                    "cancel" => adm::CANCEL,
                    _ => adm::ACTIVATE,
                };
            }
            adm::call(&mut s, Admin::Activate, &op_id, &mut buf, &mut out)
        }
        "prepare" => prepare(&mut s, &source, &mut buf, &mut out),
        "grow" => {
            let Some(to) = f.to.as_deref().and_then(size) else {
                return usage();
            };
            adm::call(&mut s, Admin::Grow, &to.to_le_bytes(), &mut buf, &mut out)
        }
        _ => return usage(),
    };
    match r {
        Ok(Reply::Status(n)) => match adm::status(buf.get(..n).unwrap_or_default()) {
            Ok(fields) => {
                let at = adm::u64_at(fields, 0).unwrap_or(0);
                if cmd == "stop" && !closed(&mut s, STOP_WAIT, &mut [0u8; 64]) {
                    return fail(
                        1,
                        format_args!(
                            "the server answered the stop at commit {at} but had not exited \
                             after {} s",
                            STOP_WAIT.as_secs()
                        ),
                    );
                }
                let mut line = [0u8; LINE];
                if cmd == "grow" {
                    let to = f.to.as_deref().and_then(size).unwrap_or(0);
                    let (k, under_way) = grow_line(to, fields, &mut line);
                    out(line.get(..k).unwrap_or_default());
                    if f.wait && under_way {
                        return wait_grown(&mut s, to, &mut buf);
                    }
                    return ExitCode::SUCCESS;
                }
                let k = describe(cmd, fields, &mut line);
                out(line.get(..k).unwrap_or_default());
                match adm::u64_at(fields, 0) {
                    Some(n) if cmd == "verify" && n > 0 => ExitCode::from(1),
                    _ => ExitCode::SUCCESS,
                }
            }
            Err(m) => fail(1, format_args!("refused: {m}")),
        },
        Ok(Reply::Other(kind, n)) => {
            let m = std::str::from_utf8(buf.get(..n).unwrap_or_default()).unwrap_or("");
            fail(1, format_args!("{kind:?}: {m}"))
        }
        Err(e) => fail(1, format_args!("{e}")),
    }
}

/// What `grow --wait` reads of each `Stats`.
#[derive(Default)]
struct Growing {
    size: u64,
    filled: u64,
    /// `grow_state`'s value, at most its longest.
    state: [u8; 8],
    seen: u8,
}

impl Growing {
    /// Take the `Stats` lines `grow --wait` needs from `text`.
    fn read(&mut self, text: &[u8]) {
        for line in text.split(|&b| b == b'\n') {
            let mut words = line.splitn(2, |&b| b == b' ');
            let (Some(k), Some(v)) = (words.next(), words.next()) else {
                continue;
            };
            let n = || std::str::from_utf8(v).ok().and_then(|v| v.parse().ok());
            match k {
                b"size_bytes" => {
                    self.size = n().unwrap_or(0);
                    self.seen |= 1;
                }
                b"grow_filled_bytes" => {
                    self.filled = n().unwrap_or(0);
                    self.seen |= 2;
                }
                b"grow_state" => {
                    self.state = [0; 8];
                    let k = v.len().min(8);
                    if let (Some(d), Some(s)) = (self.state.get_mut(..k), v.get(..k)) {
                        d.copy_from_slice(s);
                    }
                    self.seen |= 4;
                }
                _ => {}
            }
        }
    }

    fn state(&self) -> &[u8] {
        let n = self.state.iter().position(|&b| b == 0).unwrap_or(8);
        self.state.get(..n).unwrap_or_default()
    }
}

/// What `grow --wait` makes of a reading of `Stats`.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// The size reached the one asked for.
    Grown,
    Wait,
    /// The growth will not take the store there: why.
    Short(&'static str),
}

/// What `grow --wait` remembers across readings.
#[derive(Default)]
struct Polls {
    /// Readings in a row idle with nothing filled.
    idle_short: u32,
    /// Readings in a row idle with the size and the filled bytes as
    /// the last.
    still: u32,
    last: Option<(u64, u64)>,
}

/// Readings, a second apart, after which an idle growth whose filled
/// bytes no checkpoint publishes is given up: under the least growth,
/// they wait for a later growth. Idle with the least growth or more
/// filled, a checkpoint is due and the size moves. A waiting growth
/// holding filled bytes, up to twice the least growth short of its
/// target, is judged by its state.
const STILL_POLLS: u32 = 30;

/// The verdict on reading `g` when `to` was asked for: grown; short
/// once the growth is waiting on the filesystem, off or at its
/// maximum; short once two readings in a row find it idle with nothing
/// filled, or [`STILL_POLLS`] find it idle and unchanged; else wait.
fn verdict(g: &Growing, to: u64, p: &mut Polls) -> Verdict {
    if g.size >= to {
        return Verdict::Grown;
    }
    let now = (g.size, g.filled);
    let moved = p.last != Some(now);
    p.last = Some(now);
    let idle = g.state() == b"idle";
    p.idle_short = if idle && g.filled == 0 {
        p.idle_short + 1
    } else {
        0
    };
    p.still = if idle && !moved { p.still + 1 } else { 0 };
    match g.state() {
        b"waiting" => Verdict::Short("the growth waits: no space on the filesystem"),
        b"off" => Verdict::Short("growth is off: max-size 0"),
        b"at-max" => Verdict::Short("the store is at its maximum"),
        _ if p.idle_short >= 2 => Verdict::Short("the growth ended"),
        _ if p.still >= STILL_POLLS => {
            Verdict::Short("the growth ended, what it filled not published")
        }
        _ => Verdict::Wait,
    }
}

/// `grow --wait`: `Stats` each second until [`verdict`] says.
fn wait_grown(s: &mut UnixStream, to: u64, buf: &mut [u8]) -> ExitCode {
    let mut polls = Polls::default();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let mut g = Growing::default();
        match adm::call(s, Admin::Stats, &[], buf, &mut |t| g.read(t)) {
            Ok(Reply::Status(_)) if g.seen == 7 => {}
            Ok(Reply::Status(_)) => return fail(1, format_args!("stats without the growth")),
            Ok(Reply::Other(kind, n)) => {
                let m = std::str::from_utf8(buf.get(..n).unwrap_or_default()).unwrap_or("");
                return fail(1, format_args!("{kind:?}: {m}"));
            }
            Err(e) => return fail(1, format_args!("{e}")),
        }
        match verdict(&g, to, &mut polls) {
            Verdict::Grown => {
                print(format_args!("grew to {} bytes", g.size));
                return ExitCode::SUCCESS;
            }
            Verdict::Wait => {}
            Verdict::Short(why) => {
                return fail(
                    1,
                    format_args!("{why}, at {} bytes of the {to} asked for", g.size),
                )
            }
        }
    }
}

/// `grow --run`'s line for its answer, `size target max ended`, when
/// `to` was asked for, and whether a growth is under way for `--wait`
/// to wait on.
fn grow_line(to: u64, fields: &[u8], out: &mut [u8]) -> (usize, bool) {
    use std::fmt::Write as _;
    let (size, target, max) = (
        adm::u64_at(fields, 0).unwrap_or(0),
        adm::u64_at(fields, 8).unwrap_or(0),
        adm::u64_at(fields, 16).unwrap_or(0),
    );
    let ended = fields.get(24) == Some(&1);
    let mut w = Out(out, 0);
    let under_way = if target > 0 {
        let _ = writeln!(w, "growing from {size} to {target} bytes, at most {max}");
        true
    } else if ended {
        let _ = writeln!(
            w,
            "the growth under way ended at what it filled, {to} bytes or more; the store \
             is {size} bytes until a checkpoint publishes it, at most {max}; automatic \
             growth starts again while a trigger holds (grow-step 0 stops it)"
        );
        size < to
    } else if size >= to {
        let _ = writeln!(w, "already {size} bytes, at most {max}");
        false
    } else {
        // Filled past `to`, not yet published.
        let _ = writeln!(
            w,
            "filled to {to} bytes or more; the store is {size} bytes until a checkpoint \
             publishes it, once the least growth is filled, at most {max}"
        );
        true
    };
    (w.1, under_way)
}

/// A fixed buffer `write!` fills.
struct Out<'b>(&'b mut [u8], usize);

impl std::fmt::Write for Out<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.1 + s.len();
        self.0
            .get_mut(self.1..end)
            .ok_or(std::fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.1 = end;
        Ok(())
    }
}

/// How long `stop` waits for the server to exit once it answered.
const STOP_WAIT: Duration = Duration::from_secs(60);

/// Read `s` until the server closes it, which it does for the
/// connection that asked the stop once it has let the store and the
/// archive go; false if `wait` passes first or the read fails.
fn closed(s: &mut UnixStream, wait: Duration, buf: &mut [u8]) -> bool {
    use std::io::{ErrorKind, Read};
    let until = std::time::Instant::now() + wait;
    loop {
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || s.set_read_timeout(Some(left)).is_err() {
            return false;
        }
        match s.read(buf) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::ConnectionReset => return true,
            Err(_) => return false,
        }
    }
}

/// `Backup` or `Export` into a new file at `out`, removed unless the
/// stream ends in an ok `Status`.
fn stream_to(s: &mut UnixStream, kind: Admin, out: &Path, buf: &mut [u8]) -> ExitCode {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(out);
    let mut file = match file {
        Ok(f) => f,
        Err(e) => return fail(1, format_args!("{}: {e}", out.display())),
    };
    let mut failed: Option<std::io::Error> = None;
    let mut sink = |b: &[u8]| {
        if failed.is_none() {
            if let Err(e) = file.write_all(b) {
                failed = Some(e);
            }
        }
    };
    let r = adm::call(s, kind, &[], buf, &mut sink);
    // Anything but an ok `Status` and a synced file removes it.
    let refused = |args: std::fmt::Arguments<'_>| {
        let _ = std::fs::remove_file(out);
        fail(1, args)
    };
    match (r, failed) {
        (_, Some(e)) => refused(format_args!("{}: {e}", out.display())),
        (Ok(Reply::Status(n)), None) => match adm::status(buf.get(..n).unwrap_or_default()) {
            // The file's bytes, then its entry in the directory.
            Ok(fields) => match (file.sync_all(), file::sync_parent(out)) {
                (Err(e), _) => refused(format_args!("{}: {e}", out.display())),
                (Ok(()), Err(e)) => refused(format_args!("{}: {e}", out.display())),
                (Ok(()), Ok(())) => {
                    let _ = if kind == Admin::Export {
                        writeln!(
                            std::io::stdout(),
                            "export of commit {}: {} frames, {} bytes, state {}, sha256 {}",
                            adm::u64_at(fields, 0).unwrap_or(0),
                            adm::u64_at(fields, 8).unwrap_or(0),
                            adm::u64_at(fields, 16).unwrap_or(0),
                            Hex(fields.get(24..56).unwrap_or_default()),
                            Hex(fields.get(56..88).unwrap_or_default())
                        )
                    } else {
                        writeln!(
                            std::io::stdout(),
                            "backup of commit {}: {} frames, {} blocks",
                            adm::u64_at(fields, 0).unwrap_or(0),
                            adm::u64_at(fields, 8).unwrap_or(0),
                            adm::u64_at(fields, 16).unwrap_or(0)
                        )
                    };
                    ExitCode::SUCCESS
                }
            },
            Err(m) => refused(format_args!("refused: {m}")),
        },
        (Ok(Reply::Other(kind, n)), None) => {
            let m = std::str::from_utf8(buf.get(..n).unwrap_or_default()).unwrap_or("");
            refused(format_args!("{kind:?}: {m}"))
        }
        (Err(e), None) => refused(format_args!("{e}")),
    }
}

/// Validate the complete schema before contacting the server. The frame
/// doubles as read scratch, including the byte probing the size limit.
fn read_schema(
    admission: &td_alloc::Alloc,
    path: &Path,
    scratch: &mut [u8],
) -> std::io::Result<Vec<u8>> {
    use std::io::{ErrorKind, Read};
    if scratch.is_empty() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut file = std::fs::File::open(path)?.take(SOURCE_MAX as u64 + 1);
    let mut bytes = Vec::new();
    loop {
        let n = match file.read(scratch) {
            Ok(0) => return Ok(bytes),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n > SOURCE_MAX - bytes.len() {
            return Err(ErrorKind::FileTooLarge.into());
        }
        td_alloc::extend_from_slice_in(
            admission,
            &mut bytes,
            scratch.get(..n).ok_or(ErrorKind::InvalidData)?,
        )
        .map_err(|_| ErrorKind::OutOfMemory)?;
    }
}

/// Send `src` as `Prepare` frames; the last one's answer.
fn prepare(
    s: &mut (impl std::io::Read + std::io::Write),
    src: &[u8],
    buf: &mut [u8],
    out: &mut dyn FnMut(&[u8]),
) -> Result<Reply, adm::CallError> {
    let mut chunks = src.chunks(PREPARE_CHUNK).peekable();
    if chunks.peek().is_none() {
        return adm::call(s, Admin::Prepare, &[1], buf, out);
    }
    while let Some(c) = chunks.next() {
        let last = chunks.peek().is_none();
        let r = adm::call_parts(s, Admin::Prepare, &[&[u8::from(last)], c], buf, out)?;
        if last {
            return Ok(r);
        }
        match r {
            Reply::Status(n) if adm::status(buf.get(..n).unwrap_or_default()).is_ok() => {}
            r => return Ok(r),
        }
    }
    Err(adm::CallError::Wire)
}

/// The longest line `describe` writes, every change count at its most.
const LINE: usize = 1024;

/// A line saying what an ok status reports.
fn describe(cmd: &str, fields: &[u8], out: &mut [u8]) -> usize {
    use std::fmt::Write as _;
    struct W<'b>(&'b mut [u8], usize);
    impl std::fmt::Write for W<'_> {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            let end = self.1 + s.len();
            self.0
                .get_mut(self.1..end)
                .ok_or(std::fmt::Error)?
                .copy_from_slice(s.as_bytes());
            self.1 = end;
            Ok(())
        }
    }
    let mut w = W(out, 0);
    let _ = match cmd {
        "stats" => Ok(()),
        "verify" => {
            let state = fields.get(16..48).unwrap_or_default();
            let receipts = fields.get(48..80).unwrap_or_default();
            writeln!(
                w,
                "verify: commit {} findings {} state {} receipts {}",
                adm::u64_at(fields, 8).unwrap_or(0),
                adm::u64_at(fields, 0).unwrap_or(0),
                td_db_server::audit::Hex(state),
                td_db_server::audit::Hex(receipts)
            )
        }
        "barrier" => writeln!(
            w,
            "barrier set or cleared at commit {}",
            adm::u64_at(fields, 0).unwrap_or(0)
        ),
        "stop" => writeln!(
            w,
            "the store is free at commit {}",
            adm::u64_at(fields, 0).unwrap_or(0)
        ),
        "checkpoint" => writeln!(
            w,
            "checkpointed at commit {}",
            adm::u64_at(fields, 0).unwrap_or(0)
        ),
        "prepare" => {
            let begun = fields.first().copied().unwrap_or(0);
            let _ = write!(
                w,
                "prepared version {}{}; changes:",
                adm::u64_at(fields, 1).unwrap_or(0),
                if begun == 1 { ", to begin" } else { "" }
            );
            // The counts that are not zero, each by what it counts.
            let mut sep = " ";
            for (i, name) in adm::CHANGE_NAMES.iter().enumerate() {
                let n = adm::u32_at(fields, 9 + 4 * i).unwrap_or(0);
                if n > 0 {
                    let _ = write!(w, "{sep}{name} {n}");
                    sep = ", ";
                }
            }
            if sep == " " {
                let _ = write!(w, " none");
            }
            writeln!(w)
        }
        _ => writeln!(
            w,
            "{cmd}: commit {} version {}",
            adm::u64_at(fields, 0).unwrap_or(0),
            adm::u64_at(fields, 8).unwrap_or(0)
        ),
    };
    w.1
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::{admitted, COMMANDS, FLAG_BITS, USAGE};

    fn reading(size: u64, filled: u64, state: &str) -> super::Growing {
        let mut g = super::Growing::default();
        g.read(
            format!(
                "barrier 0\nsize_bytes {size}\ngrow_state {state}\ngrow_filled_bytes {filled}\n"
            )
            .as_bytes(),
        );
        assert_eq!(g.seen, 7);
        g
    }

    /// `grow --wait`'s verdicts: grown at the size; short at once when
    /// waiting, off or at its maximum; short after two idle readings in
    /// a row with nothing filled, not one, which a reading between the
    /// answer and the writer's next pass could give; and after
    /// `STILL_POLLS` idle readings with filled bytes that do not move.
    #[test]
    fn grow_wait_says_grown_short_or_wait() {
        use super::{verdict, Polls, Verdict, STILL_POLLS};
        let to = 100;
        let mut p = Polls::default();
        assert_eq!(
            verdict(&reading(100, 0, "idle"), to, &mut p),
            Verdict::Grown
        );
        assert_eq!(
            verdict(&reading(120, 0, "at-max"), to, &mut p),
            Verdict::Grown
        );
        for (state, why) in [
            ("waiting", "the growth waits: no space on the filesystem"),
            ("off", "growth is off: max-size 0"),
            ("at-max", "the store is at its maximum"),
        ] {
            let mut p = Polls::default();
            assert_eq!(
                verdict(&reading(50, 0, state), to, &mut p),
                Verdict::Short(why)
            );
        }
        let mut p = Polls::default();
        assert_eq!(verdict(&reading(50, 0, "idle"), to, &mut p), Verdict::Wait);
        assert_eq!(
            verdict(&reading(50, 8, "filling"), to, &mut p),
            Verdict::Wait
        );
        assert_eq!(verdict(&reading(50, 0, "idle"), to, &mut p), Verdict::Wait);
        assert_eq!(
            verdict(&reading(50, 0, "idle"), to, &mut p),
            Verdict::Short("the growth ended")
        );
        // Filled and idle, as before a checkpoint publishes it: waits
        // while it moves, gives up once it stays still.
        let mut p = Polls::default();
        for filled in [8, 16, 24] {
            assert_eq!(
                verdict(&reading(50, filled, "idle"), to, &mut p),
                Verdict::Wait
            );
        }
        for _ in 1..STILL_POLLS {
            assert_eq!(verdict(&reading(50, 24, "idle"), to, &mut p), Verdict::Wait);
        }
        assert_eq!(
            verdict(&reading(50, 24, "idle"), to, &mut p),
            Verdict::Short("the growth ended, what it filled not published")
        );
    }

    /// The line for each answer of `Grow`, and whether `--wait` waits.
    #[test]
    fn grow_says_growing_ended_or_already() {
        use super::{grow_line, LINE};
        let answer = |size: u64, target: u64, max: u64, ended: u8| {
            let mut f = Vec::new();
            for v in [size, target, max] {
                f.extend_from_slice(&v.to_le_bytes());
            }
            f.push(ended);
            f
        };
        let mut line = [0u8; LINE];
        let (k, wait) = grow_line(48, &answer(16, 48, 64, 0), &mut line);
        assert_eq!(&line[..k], b"growing from 16 to 48 bytes, at most 64\n");
        assert!(wait);
        let (k, wait) = grow_line(16, &answer(32, 0, 64, 0), &mut line);
        assert_eq!(&line[..k], b"already 32 bytes, at most 64\n");
        assert!(!wait);
        let (k, wait) = grow_line(24, &answer(16, 0, 64, 0), &mut line);
        let said = std::str::from_utf8(&line[..k]).unwrap();
        assert!(said.starts_with("filled to 24 bytes or more; the store is 16 bytes"));
        assert!(wait);
        let (k, wait) = grow_line(24, &answer(16, 0, 64, 1), &mut line);
        let said = std::str::from_utf8(&line[..k]).unwrap();
        assert!(said.starts_with("the growth under way ended"), "{said}");
        assert!(said.contains("grow-step 0 stops it"), "{said}");
        assert!(wait);
    }

    #[test]
    fn prepare_says_none_or_each_count_in_full() {
        use super::{adm, describe, LINE};
        let mut line = [0u8; LINE];
        let mut fields = [0u8; 9 + 4 * 16];
        fields[1] = 2;
        let k = describe("prepare", &fields, &mut line);
        assert_eq!(&line[..k], b"prepared version 2; changes: none\n");
        // The worst case: begun, the largest version, every count at its
        // most, whole and ended.
        fields.fill(0xff);
        fields[0] = 1;
        let k = describe("prepare", &fields, &mut line);
        let s = std::str::from_utf8(&line[..k]).unwrap();
        assert!(s.ends_with("migration commands 4294967295\n"), "{s}");
        for name in adm::CHANGE_NAMES {
            assert!(s.contains(&format!("{name} 4294967295")), "{s}");
        }
    }

    #[test]
    fn admin_reserves_the_frame_before_opening_the_socket() {
        use super::{admin, Flags, ADMIN};
        use std::io::{Read, Write};
        use std::os::unix::{
            fs::{DirBuilderExt, PermissionsExt},
            net::UnixListener,
        };
        use std::process::ExitCode;
        use td_db_client::wire::{self, Answer};

        let root = td_fs::TempDir::new("dbadm").unwrap();
        let dir = root.join(ADMIN);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path = dir.join("socket");
        let listener = UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        td_fs::check_private_socket(&path).unwrap();
        let schema = root.join("schema");
        std::fs::write(&schema, b"table").unwrap();
        let flags = Flags {
            run: Some(root.to_str().unwrap().to_owned()),
            schema: Some(schema.to_str().unwrap().to_owned()),
            ..Default::default()
        };
        listener.set_nonblocking(true).unwrap();
        for attempts in 0..=2 {
            std::thread::scope(|scope| {
                let client =
                    scope.spawn(|| admin(&td_alloc::Alloc::new(attempts), "prepare", &flags));
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                let connected = loop {
                    match listener.accept() {
                        Ok((mut peer, _)) => {
                            let mut head = [0; wire::HEAD];
                            peer.read_exact(&mut head).unwrap();
                            let head = wire::Head::parse(&head).unwrap();
                            assert_eq!(head.kind, wire::Kind::Prepare);
                            assert_eq!(head.body, 6);
                            let mut body = [0; 6];
                            peer.read_exact(&mut body).unwrap();
                            assert_eq!(&body, b"\x01table");
                            let mut reply = [0; 32];
                            let n = Answer::Status(&[super::adm::OK])
                                .encode(&mut reply)
                                .unwrap();
                            peer.write_all(&reply[..n]).unwrap();
                            break true;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if client.is_finished() {
                                break false;
                            }
                            assert!(std::time::Instant::now() < deadline);
                            std::thread::yield_now();
                        }
                        other => {
                            other.unwrap();
                        }
                    }
                };
                assert_eq!(connected, attempts == 2);
                assert_eq!(
                    client.join().unwrap(),
                    if connected {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::from(1)
                    }
                );
                if !connected {
                    assert_eq!(
                        listener.accept().unwrap_err().kind(),
                        std::io::ErrorKind::WouldBlock
                    );
                }
            });
        }
        std::fs::write(&schema, vec![0; super::SOURCE_MAX + 1]).unwrap();
        let admission = td_alloc::Alloc::UNLIMITED;
        assert_eq!(admin(&admission, "prepare", &flags), ExitCode::from(2));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn prepare_encodes_in_the_reply_buffer_and_stops_on_refusal() {
        use super::{adm, prepare, Reply, BUF, PREPARE_CHUNK};
        use std::io::{self, Cursor, Read, Write};
        use td_db_client::wire::{self, Answer, Kind};

        struct Peer {
            replies: Cursor<Vec<u8>>,
            wire: Vec<u8>,
        }
        impl Read for Peer {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                self.replies.read(out)
            }
        }
        impl Write for Peer {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.wire.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        for (size, refuse) in [
            (0, false),
            (PREPARE_CHUNK, false),
            (PREPARE_CHUNK + 1, false),
            (PREPARE_CHUNK + 1, true),
        ] {
            let source: Vec<_> = (0..size).map(|i| i as u8).collect();
            let mut buf = vec![0; BUF];
            let mut replies = Vec::new();
            let status = if refuse {
                &[adm::REFUSED, 1, b'x'][..]
            } else {
                &[adm::OK][..]
            };
            let n = Answer::Status(status).encode(&mut buf).unwrap();
            let sent = if refuse || size <= PREPARE_CHUNK {
                1
            } else {
                2
            };
            for _ in 0..sent {
                replies.extend_from_slice(&buf[..n]);
            }
            let mut peer = Peer {
                replies: Cursor::new(replies),
                wire: Vec::new(),
            };
            let reply = prepare(&mut peer, &source, &mut buf, &mut |_| {}).unwrap();
            assert_eq!(reply, Reply::Status(status.len()));
            assert_eq!(&buf[..status.len()], status);
            let mut wire = peer.wire.as_slice();
            for part in 0..sent {
                let head = wire::Head::parse(&wire[..wire::HEAD]).unwrap();
                assert_eq!(head.kind, Kind::Prepare);
                let (body, rest) = wire[wire::HEAD..].split_at(head.body);
                let offset = part * PREPARE_CHUNK;
                let end = (offset + PREPARE_CHUNK).min(size);
                assert_eq!(body[0], u8::from(end == size));
                assert_eq!(&body[1..], &source[offset..end]);
                wire = rest;
            }
            assert!(wire.is_empty());
        }
    }

    /// The bits of the flags a usage token names, `--clear|--set` and
    /// bracketed ones included.
    fn bits(token: &str) -> u32 {
        token
            .trim_matches(|c| c == '[' || c == ']')
            .split('|')
            .filter(|t| t.starts_with("--"))
            .map(|t| {
                let bit = FLAG_BITS.iter().find(|&&(n, _)| n == t);
                assert!(bit.is_some(), "{t} is no flag");
                bit.unwrap().1
            })
            .fold(0, |a, b| a | b)
    }

    /// Every form the usage text gives: its commands and its flags.
    fn forms(mut each: impl FnMut(&str, u32)) {
        let mut text = USAGE.strip_prefix("usage: ").unwrap();
        while !text.is_empty() {
            // A form and its continuation lines.
            let end = text
                .match_indices("\n       td-db-server ")
                .next()
                .map_or(text.len(), |(i, _)| i);
            let form = &text[..end];
            text = text[end..].trim_start();
            let mut tokens = form.split_whitespace();
            assert_eq!(tokens.next(), Some("td-db-server"));
            let cmds = tokens.next().unwrap();
            let given = tokens.fold(0, |a, t| a | bits(t));
            for c in cmds.split('|') {
                each(c, given);
            }
        }
    }

    /// The rule for every command: each form the usage text gives is
    /// admitted with all its flags, and a flag no form of the command
    /// takes is refused, so it is a usage error and never ignored. The
    /// table and the usage text name the same commands.
    #[test]
    fn a_command_takes_only_its_own_flags() {
        let mut seen = 0;
        forms(|cmd, given| {
            seen += 1;
            assert!(admitted(cmd, given), "{cmd} {given:#x}");
            assert!(COMMANDS.iter().any(|&(c, _)| c == cmd), "{cmd}");
        });
        assert!(seen >= COMMANDS.len());
        for &(cmd, _) in COMMANDS {
            let mut takes = 0;
            forms(|c, given| {
                if c == cmd {
                    takes |= given;
                }
            });
            assert_ne!(takes, 0, "{cmd} is not in the usage text");
            for &(name, bit) in FLAG_BITS {
                assert_eq!(admitted(cmd, bit), takes & bit != 0, "{cmd} {name}");
            }
        }
        // The reviewer's cases, two forms' flags mixed, and no command.
        assert!(!admitted("recover", bits("--to")));
        assert!(!admitted("recover", bits("--before")));
        assert!(!admitted("prune-archive", bits("--to-commit")));
        assert!(!admitted("archive-disable", bits("--dir")));
        assert!(!admitted("verify", bits("--store") | bits("--run")));
        assert!(!admitted("export", bits("--store") | bits("--run")));
        assert!(!admitted("nothing", 0));
    }
}
