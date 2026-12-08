//! Fenced switch of the production server to td's source-built one, on the
//! same data directory, from the extracted Debian PostgreSQL or from
//! another td closure; and the explicit return to the Debian server. The
//! launcher built the closure (the PostgreSQL output and td glibc) and sent
//! each store path as a NAR; it enters /td/store only verified. Nothing in
//! production changes before the td server passes a trial on a fresh copy.
//! The server switched from stays for rollback; the Debian tree until
//! `--retire-rollback` removes it after its window.
use super::*;
use crate::common::{child_in, fmt_in, owned_in, set_in};
use crate::{
    common::{banner_minor, postgres_minor, store_basename, DEBIAN_LIBRARIES, DEBIAN_TOOLS},
    isolation::files::{self, Held, Setting},
    physical::SOCKET_DIR,
    postgres_minors::{self, Check, Note, GIN_BYTES, GIN_INDEXES, REINDEX_GIN},
};
use database::OWNER_SERVICE;
use fence::{open_socket, LiveSocket, SocketFence};
use transport::{check_socket, read_file, role_name, CONF_LIMIT, FILE_LIMIT};

#[path = "activation_loader.rs"]
mod loader;
#[path = "activation_store.rs"]
mod store;

pub(crate) use store::discard_nars;

pub(crate) const BINARIES_DROPIN: &str =
    "/etc/systemd/system/td-mta-postgres.service.d/91-td-mta-binaries.conf";
/// The scheduled backup's tools follow the server's.
pub(crate) const BACKUP_DROPIN: &str =
    "/etc/systemd/system/td-mta-maint-backup.service.d/91-td-mta-binaries.conf";
const BACKUP: &str = "td-mta-maint-backup.service";
const STORE: &str = "/td/store";
const PG_BUS: &str = "/org/freedesktop/systemd1/unit/td_2dmta_2dpostgres_2eservice";
const DROPIN_HEAD: &str = "[Service]\nExecStart=\nExecStart=:";
// td's loader must resolve the server's libraries through its RUNPATH alone.
const UNSET: &str = "UnsetEnvironment=LD_LIBRARY_PATH LD_PRELOAD LD_AUDIT\n";
const UNSET_NAMES: &[&str] = &["LD_LIBRARY_PATH", "LD_PRELOAD", "LD_AUDIT"];
/// What the controller, the server and the scheduled backup run from the
/// selected tree.
const PROGRAMS: &[&str] = &[
    "postgres",
    "psql",
    "pg_dump",
    "pg_restore",
    "pg_basebackup",
    "pg_verifybackup",
    "pg_receivewal",
    "pg_isready",
    "pg_controldata",
];
const TRIAL_ADMIN: &str = "local all setup_admin peer map=trial\n";

/// Gates 1 to 3 for the whole cluster, and the server's release.
pub(super) const CLUSTER_GATES: &str = "SELECT \
     (SELECT count(*) FROM pg_database WHERE datlocprovider = 'i'), \
     current_setting('default_toast_compression'), current_setting('wal_compression'), \
     current_setting('server_version_num')";
/// For one database: columns and indexes on ICU collations, other objects
/// that depend on one (views, defaults, constraints, partition keys),
/// columns set to lz4, unlogged tables with a variable-length column (a base
/// backup copies them empty, so the trial's scan cannot read their values),
/// used libc collations whose recorded version differs from what the running
/// server's C library reports, and installed extensions the running server
/// cannot load.
pub(super) const DATABASE_GATES: &str = "SELECT \
     (SELECT count(*) FROM pg_attribute a JOIN pg_collation c ON c.oid = a.attcollation \
      WHERE NOT a.attisdropped AND c.collprovider = 'i') \
     + (SELECT count(*) FROM pg_index i JOIN pg_collation c ON c.oid = ANY (i.indcollation::oid[]) \
      WHERE c.collprovider = 'i'), \
     (SELECT count(*) FROM pg_depend d JOIN pg_collation c ON c.oid = d.refobjid \
      WHERE d.refclassid = 'pg_collation'::regclass AND c.collprovider = 'i'), \
     (SELECT count(*) FROM pg_attribute WHERE NOT attisdropped AND attcompression = 'l'), \
     (SELECT count(*) FROM pg_class c WHERE c.relpersistence = 'u' AND c.relkind IN ('r', 'm') \
      AND EXISTS (SELECT FROM pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0 \
       AND NOT a.attisdropped AND a.attlen = -1)), \
     (SELECT count(*) FROM pg_collation c WHERE c.collprovider = 'c' \
      AND c.collversion IS DISTINCT FROM pg_collation_actual_version(c.oid) \
      AND (EXISTS (SELECT FROM pg_attribute a WHERE a.attcollation = c.oid AND NOT a.attisdropped) \
       OR EXISTS (SELECT FROM pg_index i WHERE c.oid = ANY (i.indcollation::oid[])))), \
     (SELECT count(*) FROM pg_extension e WHERE NOT EXISTS (SELECT FROM pg_available_extension_versions v \
      WHERE v.name = e.extname AND v.version = e.extversion))";
/// As the trial's superuser: that role, every database's default collation
/// version under td glibc, and the trial's release.
pub(super) const TRIAL_CLUSTER: &str = "SELECT \
     (SELECT rolsuper FROM pg_roles WHERE rolname = current_user), \
     (SELECT count(*) FROM pg_database \
      WHERE datcollversion IS DISTINCT FROM pg_database_collation_actual_version(oid)), \
     current_setting('server_version_num')";
pub(super) const DATABASES: &str =
    "SELECT datname FROM pg_database WHERE datallowconn ORDER BY datname";
/// Gate 2 in full: every stored value of every table and populated
/// materialized view, as `rel.column` per lz4-compressed column, or
/// `scanned` when there is none.
pub(super) const LZ4_SCAN: &str = "SET statement_timeout = 0;
DO $$
DECLARE r record; found bigint; offenders text[] := '{}';
BEGIN
  FOR r IN SELECT c.oid::regclass AS rel, a.attname FROM pg_class c
           JOIN pg_attribute a ON a.attrelid = c.oid
           WHERE c.relkind IN ('r', 'm') AND c.relispopulated
             AND a.attnum > 0 AND NOT a.attisdropped AND a.attlen = -1 LOOP
    EXECUTE format('SELECT count(*) FROM %s WHERE pg_column_compression(%I) = %L',
                   r.rel, r.attname, 'lz4') INTO found;
    IF found <> 0 THEN
      offenders := offenders || format('%s.%I', r.rel, r.attname);
    END IF;
  END LOOP;
  PERFORM set_config('td_mta.lz4_values', array_to_string(offenders, E'\\n'), false);
END
$$;
SELECT coalesce(nullif(current_setting('td_mta.lz4_values'), ''), 'scanned');
";
/// pg_trgm loads and serves td-mta's search index. With sequential and plain
/// index scans off, the only plan for the pattern is the trigram index.
pub(super) const TRIGRAM: &str = "SET statement_timeout = '20s';
SET enable_seqscan = off;
SET enable_indexscan = off;
SET enable_indexonlyscan = off;
SELECT extversion FROM pg_extension WHERE extname = 'pg_trgm';
SELECT td_mta_trgm.similarity('postgresql', 'postgres') > 0.5;
EXPLAIN (COSTS OFF) SELECT count(*) FROM td_mta.blob_search
  WHERE candidate_text LIKE '%td-mta binary probe%';
SELECT count(*) FROM td_mta.blob_search WHERE candidate_text LIKE '%td-mta binary probe%';
";

pub(super) struct Entry {
    pub(super) basename: String,
    pub(super) nar_sha256: String,
}

/// The job's closure, PostgreSQL first, and the live release it replaces.
pub(super) struct Closure {
    pub(super) postgres: Entry,
    pub(super) glibc: Entry,
    /// N of the td-built 17.N.
    pub(super) minor: u32,
    /// The live Debian minor the launcher read, which the minor-release
    /// table covers up to 17.N.
    pub(super) live: u32,
}

fn entry(admission: &td_alloc::Alloc, json: &Json) -> R<Entry> {
    let basename = field(json, "basename")?;
    let hash = field(json, "nar_sha256")?;
    require(lower_hex(hash, 64), "invalid NAR digest")?;
    Ok(Entry {
        basename: owned_in(admission, basename)?,
        nar_sha256: owned_in(admission, hash)?,
    })
}

/// The server a switch moves from: the retained Debian one, or the td
/// closure the drop-in selects.
pub(super) enum Source {
    Debian,
    Td {
        bin: PathBuf,
        basenames: [String; 2],
    },
}

/// What the launcher and the job call the Debian server.
pub(crate) const DEBIAN_SOURCE: &str = "debian";

impl Source {
    /// The selected tools of `host`.
    fn of(host: &Host) -> R<Self> {
        if host.debian_tools() {
            return Ok(Self::Debian);
        }
        let postgres = host.tool("postgres")?;
        let admission = host.admission();
        let bin = PathBuf::from(td_alloc::string_in(
            admission,
            parent(&postgres)?.to_str().ok_or("store path")?,
        )?);
        let [server, glibc] = selected_store(host)?;
        let basename = |path: &Path| -> R<String> {
            Ok(td_alloc::string_in(
                admission,
                path.file_name()
                    .and_then(|n| n.to_str())
                    .ok_or("store path")?,
            )?)
        };
        Ok(Self::Td {
            bin,
            basenames: [basename(&server)?, basename(&glibc)?],
        })
    }

    /// The source a switch job recorded (`postgres_source`).
    pub(super) fn named(admission: &td_alloc::Alloc, name: &str) -> R<Self> {
        if name == DEBIAN_SOURCE {
            return Ok(Self::Debian);
        }
        store_basename(name, "postgresql-x86-64")?;
        let bin = PathBuf::from(td_alloc::format_in(
            admission,
            format_args!("{STORE}/{name}/bin"),
        )?);
        let interpreter = loader::interpreter(admission, &child_in(admission, &bin, "postgres")?)?
            .ok_or("the td-built server names no loader")?;
        let glibc = loader::store_name(&interpreter, "glibc-x86-64")?;
        Ok(Self::Td {
            bin,
            basenames: [
                td_alloc::string_in(admission, name)?,
                td_alloc::string_in(admission, glibc)?,
            ],
        })
    }

    pub(super) fn postgres(&self, admission: &td_alloc::Alloc) -> R<PathBuf> {
        match self {
            Self::Debian => child_in(admission, Path::new(DEBIAN_TOOLS), "postgres"),
            Self::Td { bin, .. } => child_in(admission, bin, "postgres"),
        }
    }

    /// The tools the controller runs while this server serves.
    fn tools(&self, admission: &td_alloc::Alloc) -> R<Option<PathBuf>> {
        match self {
            Self::Debian => Ok(None),
            Self::Td { bin, .. } => Ok(Some(PathBuf::from(owned_in(
                admission,
                bin.to_str().ok_or("store path")?,
            )?))),
        }
    }

    /// `debian`, or the PostgreSQL output's store basename.
    pub(super) fn name(&self) -> &str {
        match self {
            Self::Debian => DEBIAN_SOURCE,
            Self::Td {
                basenames: [server, _],
                ..
            } => server,
        }
    }

    /// The drop-ins that select this server, which a switch away removes
    /// and its rollback puts back; none for the Debian server.
    fn settings(&self, admission: &td_alloc::Alloc, args: &[&str]) -> R<Vec<Setting>> {
        let mut settings = Vec::new();
        if let Self::Td { bin, .. } = self {
            let postgres = child_in(admission, bin, "postgres")?;
            td_alloc::push_in(
                admission,
                &mut settings,
                Setting {
                    path: PathBuf::from(owned_in(admission, BINARIES_DROPIN)?),
                    text: dropin_text(admission, postgres.to_str().ok_or("store path")?, args)?,
                    mode: 0o644,
                },
            )?;
            td_alloc::push_in(
                admission,
                &mut settings,
                Setting {
                    path: PathBuf::from(owned_in(admission, BACKUP_DROPIN)?),
                    text: backup_dropin_text(admission, bin.to_str().ok_or("store path")?)?,
                    mode: 0o644,
                },
            )?;
        }
        Ok(settings)
    }
}

/// The source the job's launcher read: `debian` or a PostgreSQL output.
pub(super) fn launcher_source(job: &Json) -> R<&str> {
    let source = field(job, "postgres_launcher_source")?;
    if source != DEBIAN_SOURCE {
        store_basename(source, "postgresql-x86-64")?;
    }
    Ok(source)
}

/// A `postgres-to-debian` job: the Debian release the launcher read, which
/// the table must list, and the live server and release.
pub(super) fn to_debian_job(job: &Json) -> R<(u32, u32, &str)> {
    let target = postgres_minor(field(job, "postgres_target_minor")?)?;
    postgres_minors::covered(target)?;
    let live = postgres_minor(field(job, "postgres_launcher_minor")?)?;
    Ok((target, live, launcher_source(job)?))
}

/// The collation versions the running server's C library reports for every
/// database's default.
pub(super) const COLLATION_VERSIONS: &str = "SELECT count(*) FROM pg_database \
     WHERE datcollversion IS DISTINCT FROM pg_database_collation_actual_version(oid)";

impl Closure {
    pub(super) fn from_job(admission: &td_alloc::Alloc, job: &Json) -> R<Self> {
        let Some([postgres, glibc]) = job.get("closure").and_then(Json::as_arr) else {
            return Err("the job must name the PostgreSQL output and td glibc".into());
        };
        let (postgres, glibc) = (entry(admission, postgres)?, entry(admission, glibc)?);
        let minor = postgres_minor(store_basename(&postgres.basename, "postgresql-x86-64")?)?;
        store_basename(&glibc.basename, "glibc-x86-64")?;
        let live = postgres_minor(field(job, "postgres_launcher_minor")?)?;
        postgres_minors::movable(live, minor)?;
        launcher_source(job)?;
        Ok(Self {
            postgres,
            glibc,
            minor,
            live,
        })
    }

    /// The minor-release notes from the live release up to td's.
    fn notes(&self) -> R<impl Iterator<Item = (u32, &'static Note)>> {
        postgres_minors::span(self.live, self.minor)
    }

    fn rebuilds_gin(&self) -> R<bool> {
        Ok(self
            .notes()?
            .any(|(_, note)| matches!(note.check, Check::ReindexGin)))
    }

    fn basenames(&self) -> [&str; 2] {
        [&self.postgres.basename, &self.glibc.basename]
    }

    fn bin(&self, admission: &td_alloc::Alloc) -> R<PathBuf> {
        Ok(PathBuf::from(td_alloc::format_in(
            admission,
            format_args!("{STORE}/{}/bin", self.postgres.basename),
        )?))
    }

    fn postgres(&self, admission: &td_alloc::Alloc) -> R<PathBuf> {
        Ok(PathBuf::from(td_alloc::format_in(
            admission,
            format_args!("{STORE}/{}/bin/postgres", self.postgres.basename),
        )?))
    }
}

/// N of a 17.N server's `server_version_num`.
pub(super) fn number_minor(number: &str) -> R<u32> {
    let number = number.parse::<u32>()?;
    require(
        (170_000..180_000).contains(&number),
        "not a PostgreSQL 17 server",
    )?;
    Ok(number - 170_000)
}

// An argument systemd passes through unchanged: no specifier, variable,
// quote, escape or separator.
fn plain(arg: &str) -> bool {
    !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_.=,:+@-".contains(&b))
}

/// The arguments after argv[0] of the one command systemd runs for
/// PostgreSQL, which must be `program` itself.
pub(super) fn server_arguments<'a>(
    admission: &td_alloc::Alloc,
    property: &'a Json,
    program: &str,
) -> R<Vec<&'a str>> {
    let Some([row]) = property.get("data").and_then(Json::as_arr) else {
        return Err("PostgreSQL must run exactly one command".into());
    };
    let Some([path, argv, flags, ..]) = row.as_arr() else {
        return Err("unexpected ExecStartEx row".into());
    };
    let flags = flags.as_arr().ok_or("unexpected ExecStartEx flags")?;
    require(
        flags.len() <= 1
            && flags
                .iter()
                .all(|flag| flag.as_str() == Some("no-env-expand")),
        "unexpected PostgreSQL command flags",
    )?;
    let Some((first, rest)) = argv.as_arr().and_then(|argv| argv.split_first()) else {
        return Err("unexpected ExecStartEx arguments".into());
    };
    require(
        path.as_str() == Some(program) && first.as_str() == Some(program),
        "td-mta-postgres.service runs another program",
    )?;
    let mut args = Vec::new();
    for arg in rest {
        let arg = arg.as_str().ok_or("unexpected ExecStartEx argument")?;
        require(plain(arg), "unexpected PostgreSQL argument")?;
        td_alloc::push_in(admission, &mut args, arg)?;
    }
    Ok(args)
}

/// The drop-in that runs `program` with `args` in place of the unit's own
/// command, without the loader variables.
pub(crate) fn dropin_text(admission: &td_alloc::Alloc, program: &str, args: &[&str]) -> R<String> {
    let mut text = owned_in(admission, DROPIN_HEAD)?;
    td_alloc::push_str_in(admission, &mut text, program)?;
    for arg in args {
        require(plain(arg), "unexpected PostgreSQL argument")?;
        td_alloc::push_str_in(admission, &mut text, " ")?;
        td_alloc::push_str_in(admission, &mut text, arg)?;
    }
    td_alloc::push_str_in(admission, &mut text, "\n")?;
    td_alloc::push_str_in(admission, &mut text, UNSET)?;
    Ok(text)
}

/// The backup job's drop-in: td's tools first and alone on `PATH`, and no
/// library path of the Debian tree overriding their run path.
pub(super) fn backup_dropin_text(admission: &td_alloc::Alloc, bin: &str) -> R<String> {
    require(plain(bin), "unexpected PostgreSQL tools directory")?;
    let mut text = owned_in(admission, "[Service]\nEnvironment=PATH=")?;
    td_alloc::push_str_in(admission, &mut text, bin)?;
    td_alloc::push_str_in(admission, &mut text, "\n")?;
    td_alloc::push_str_in(admission, &mut text, UNSET)?;
    Ok(text)
}

/// systemd's `Environment` and `UnsetEnvironment` of the backup job run
/// td's tools from `bin` alone.
pub(super) fn backup_environment(environment: &str, unset: &str, bin: &str) -> R<()> {
    let mut path = None;
    for assignment in environment.split_ascii_whitespace() {
        if let Some(value) = assignment.strip_prefix("PATH=") {
            require(path.is_none(), "repeated backup PATH")?;
            path = Some(value);
        }
    }
    require(
        path == Some(bin),
        "systemd does not run the scheduled backup with td's PostgreSQL tools",
    )?;
    require(
        UNSET_NAMES
            .iter()
            .all(|name| unset.split_ascii_whitespace().any(|v| v == *name)),
        "systemd keeps a loader variable for the scheduled backup",
    )
}

/// The td-built server a drop-in `dropin_text` wrote runs.
pub(crate) fn dropin_program(text: &str) -> R<&str> {
    let (command, tail) = text
        .strip_prefix(DROPIN_HEAD)
        .and_then(|rest| rest.split_once('\n'))
        .ok_or("unexpected PostgreSQL binaries drop-in")?;
    let mut words = command.split(' ');
    let program = words
        .next()
        .ok_or("unexpected PostgreSQL binaries drop-in")?;
    if tail != UNSET || !words.all(plain) {
        return Err("unexpected PostgreSQL binaries drop-in".into());
    }
    let basename = program
        .strip_prefix("/td/store/")
        .and_then(|rest| rest.strip_suffix("/bin/postgres"))
        .ok_or("the PostgreSQL binaries drop-in names no td-built server")?;
    store_basename(basename, "postgresql-x86-64")?;
    Ok(program)
}

/// The td-built tools' directory if the drop-in selects them.
pub(super) fn selected(admission: &td_alloc::Alloc) -> R<Option<PathBuf>> {
    let path = Path::new(BINARIES_DROPIN);
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(_) => (),
    }
    files::safe_parents(path)?;
    let (bytes, meta) = read_file(admission, path, FILE_LIMIT)?;
    if meta.uid() != 0 || meta.gid() != 0 || meta.mode() & 0o7777 != 0o644 {
        return Err("PostgreSQL binaries drop-in ownership or mode".into());
    }
    let program = Path::new(dropin_program(std::str::from_utf8(&bytes)?)?);
    files::trusted_binary(admission, program)?;
    let bin = parent(program)?.to_str().ok_or("store path")?;
    Ok(Some(PathBuf::from(td_alloc::string_in(admission, bin)?)))
}

fn columns<const N: usize>(row: &str) -> R<[&str; N]> {
    let mut out = [""; N];
    let mut parts = row.split('|');
    for slot in &mut out {
        *slot = parts.next().ok_or("short gate result")?;
    }
    require(parts.next().is_none(), "long gate result")?;
    Ok(out)
}

/// Gates 1 to 3 from `CLUSTER_GATES`; the live release's minor.
pub(super) fn cluster_gates(row: &str) -> R<u32> {
    let [icu, toast, wal, version] = columns(row)?;
    require(
        icu == "0",
        "gate 1: a database uses the ICU locale provider",
    )?;
    require(
        toast == "pglz",
        "gate 2: default_toast_compression is not pglz",
    )?;
    require(
        matches!(wal, "off" | "on" | "pglz"),
        "gate 3: wal_compression names a method td's server lacks",
    )?;
    number_minor(version)
}

/// One database's `DATABASE_GATES`. The collation versions count only on
/// the td-built trial: the Debian server compares against its own library.
pub(super) fn database_gates(row: &str, trial: bool) -> R<()> {
    let [icu, depends, lz4, unlogged, versions, extensions] = columns(row)?;
    require(
        icu == "0",
        "gate 1: a column or index uses an ICU collation",
    )?;
    require(
        depends == "0",
        "gate 1: an object depends on an ICU collation",
    )?;
    require(lz4 == "0", "gate 2: a column is set to lz4 compression")?;
    require(
        unlogged == "0",
        "gate 2: an unlogged table's values are outside the trial's lz4 scan",
    )?;
    require(
        extensions == "0",
        "an installed extension is unavailable to the td-built server",
    )?;
    require(
        !trial || versions == "0",
        "a used collation's version differs under td glibc",
    )
}

/// The lz4-compressed columns `LZ4_SCAN` names; none if it printed
/// `scanned`.
pub(super) fn lz4_values<'a>(admission: &td_alloc::Alloc, output: &'a str) -> R<Vec<&'a str>> {
    let mut found = Vec::new();
    if output != "scanned" {
        for line in output.lines() {
            require(line.contains('.'), "gate 2: unexpected lz4 scan output")?;
            td_alloc::push_in(admission, &mut found, line)?;
        }
        require(!found.is_empty(), "gate 2: unexpected lz4 scan output")?;
    }
    Ok(found)
}

/// `TRIAL_CLUSTER`; the trial's minor.
pub(super) fn trial_cluster(row: &str) -> R<u32> {
    let [superuser, versions, version] = columns(row)?;
    require(
        superuser == "t",
        "the trial's setup_admin is not a superuser",
    )?;
    require(
        versions == "0",
        "a database's collation version differs under td glibc",
    )?;
    number_minor(version)
}

/// `TRIGRAM`'s output: the extension, its function, a plan on the trigram
/// index and a count.
pub(super) fn trigram(output: &str) -> R<()> {
    let mut lines = output.lines();
    require(
        lines.next().is_some_and(|v| !v.is_empty()) && lines.next() == Some("t"),
        "pg_trgm is not usable",
    )?;
    let mut plan = false;
    let mut last = None;
    for line in lines {
        if let Some(previous) = last {
            plan |= line_uses_index(previous);
        }
        last = Some(line);
    }
    require(
        plan && last.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
        "the trigram index does not serve td-mta's search",
    )
}

const LIVE_CHANGED: &str = "the live PostgreSQL is not the server and release the launcher read: run td-mta/deploy --postgres-binaries again";
const LIVE_CHANGED_BACK: &str = "the live PostgreSQL is not the server and release the launcher read: run td-mta/deploy --postgres-binaries --to-debian again";

/// A minor-release note's count, which must be zero.
pub(super) fn concerned(
    admission: &td_alloc::Alloc,
    release: u32,
    note: &Note,
    count: &str,
) -> R<()> {
    if count == "0" {
        return Ok(());
    }
    count
        .parse::<u64>()
        .map_err(|_| "unexpected minor-release check result")?;
    Err(fmt_in(admission, format_args!(
        "PostgreSQL 17.{release} note {}: the cluster holds what it concerns, which the switch does not repair; stay on the live server",
        note.id
    ))?
    .into())
}

/// The count a script prints last.
pub(super) fn last_count(output: &str) -> R<u64> {
    Ok(output
        .lines()
        .last()
        .ok_or("missing count")?
        .trim()
        .parse()?)
}

/// What the receipt records of each minor-release note: `verified`,
/// `exempt` with its reason, or the GIN rebuild.
fn note_record(admission: &td_alloc::Alloc, release: u32, note: &Note) -> R<Json> {
    let mut row = Json::Obj(Vec::new());
    set_in(
        admission,
        &mut row,
        "release",
        Json::Str(fmt_in(admission, format_args!("17.{release}"))?),
    )?;
    set_in(
        admission,
        &mut row,
        "id",
        Json::Str(owned_in(admission, note.id)?),
    )?;
    let result = match note.check {
        Check::Database(_) | Check::Cluster(_) => owned_in(admission, "verified")?,
        // Production's rebuild is the event "rebuilt GIN indexes".
        Check::ReindexGin => owned_in(admission, "GIN rebuild rehearsed")?,
        Check::Exempt(reason) => fmt_in(admission, format_args!("exempt: {reason}"))?,
    };
    set_in(admission, &mut row, "result", Json::Str(result))?;
    Ok(row)
}

/// The rebuild's own limit, on the copy and in production.
const GIN_LIMIT: u64 = 600;

/// The window a switch needs for a GIN rebuild that took `trial` seconds
/// on the copy, twice that and half a minute for the rest, and the window
/// a refusal names: a quarter more, in whole minutes, so a rerun's
/// slightly slower trial still fits.
pub(super) fn gin_window(trial: f64) -> (u64, u64) {
    // Bounded by the rebuild's limit.
    let needed = (trial.clamp(0.0, GIN_LIMIT as f64) * 2.0 + 30.0).ceil() as u64;
    (needed, (needed + needed / 4).div_ceil(60) * 60)
}

fn line_uses_index(line: &str) -> bool {
    line.trim_start()
        .trim_start_matches("->")
        .trim_start()
        .starts_with("Bitmap Index Scan on blob_search_candidates")
}

/// Whether `path` names a file inside one of `basenames`'s store paths.
pub(super) fn in_store(path: &str, basenames: &[&str]) -> bool {
    path.strip_prefix("/td/store/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(name, rest)| {
            basenames.contains(&name)
                && rest.split('/').all(|part| !matches!(part, "" | "." | ".."))
        })
}

/// The first executable mapping in `/proc/PID/maps` that is not inside one
/// of `basenames`'s store paths.
pub(super) fn foreign_code<'a>(maps: &'a str, basenames: &[&str]) -> Option<&'a str> {
    for line in maps.lines() {
        let mut fields = line.splitn(6, ' ');
        let perms = fields.nth(1).unwrap_or("");
        let path = fields.nth(3).unwrap_or("").trim_start();
        if !perms.contains('x') || !path.starts_with('/') {
            continue;
        }
        if !in_store(path, basenames) {
            return Some(path);
        }
    }
    None
}

/// The store paths of the selected td-built tools, the PostgreSQL output
/// and the td glibc its server loads, for the bootstrap archive.
pub(crate) fn selected_store(host: &Host) -> R<[PathBuf; 2]> {
    let admission = host.admission();
    let postgres = host.tool("postgres")?;
    let output = parent(parent(&postgres)?)?;
    let server = loader::store_root(
        admission,
        output.to_str().ok_or("store path")?,
        "postgresql-x86-64",
    )?;
    if server != output {
        return Err("the selected server is not a store path's".into());
    }
    let interpreter =
        loader::interpreter(admission, &postgres)?.ok_or("the td-built server names no loader")?;
    let glibc = loader::store_root(admission, &interpreter, "glibc-x86-64")?;
    Ok([server, glibc])
}

/// What `unit_state` reads of td-mta-postgres.service.
const UNIT_PROPERTIES: &[&str] = &[
    "Type",
    "ExecCondition",
    "ExecStartPre",
    "ExecStartPost",
    "ExecReload",
    "ExecStop",
    "ExecStopPost",
    "Environment",
];

/// `systemctl show` of `UNIT_PROPERTIES`: a service type td's server, built
/// without systemd notification, supports, and no other command or
/// environment setting that names the Debian tree.
pub(super) fn unit_state(state: &str) -> R<()> {
    let mut kind = None;
    for line in state.lines() {
        let (name, value) = line
            .split_once('=')
            .ok_or("unexpected systemctl show output")?;
        if name == "Type" {
            kind = Some(value);
        } else if name == "Environment" {
            // The drop-in unsets the loader variables and the running server
            // is checked without them; any other variable must not name the
            // Debian tree.
            for assignment in value.split_ascii_whitespace() {
                let assignment = assignment.trim_matches('"');
                let variable = assignment.split_once('=').map_or(assignment, |(v, _)| v);
                require(
                    UNSET_NAMES.contains(&variable)
                        || !assignment.contains(crate::common::DEBIAN_POSTGRES),
                    "a td-mta-postgres.service environment variable names the Debian tree",
                )?;
            }
        } else {
            require(
                !value.contains(crate::common::DEBIAN_POSTGRES),
                "another td-mta-postgres.service setting names the Debian tree",
            )?;
        }
    }
    require(
        matches!(kind, Some("exec" | "simple")),
        "td-mta-postgres.service must be Type=exec or Type=simple",
    )
}

pub(super) struct Switch {
    source: Source,
    /// The drop-ins selecting the source: what the restore puts back.
    previous: Vec<Setting>,
    stopped: bool,
    dropin: Option<Setting>,
    backup: Option<Setting>,
    /// The Debian tree's window the source's verified switch recorded.
    window: Option<u64>,
}

impl Switch {
    fn from(source: Source, previous: Vec<Setting>) -> Self {
        Self {
            source,
            previous,
            stopped: false,
            dropin: None,
            backup: None,
            window: None,
        }
    }

    /// The source's setting at `path`, if it had one.
    fn previous_at(&self, path: &Path) -> Option<&Setting> {
        self.previous.iter().find(|s| s.path == path)
    }
}

/// What the restore does at one drop-in's path, from what it holds of the
/// switch's setting and of the source's (none: the source had none there).
#[derive(PartialEq, Debug)]
pub(super) enum Restore {
    Keep,
    Remove,
    Replace,
    PutBack,
}

pub(super) fn restore_step(new: Held, previous: Option<Held>) -> R<Restore> {
    Ok(match (new, previous) {
        (_, Some(Held::This)) | (Held::Absent, None) => Restore::Keep,
        (Held::This, None) => Restore::Remove,
        (Held::This, Some(_)) => Restore::Replace,
        (Held::Absent, Some(Held::Absent)) => Restore::PutBack,
        _ => return Err(
            "a PostgreSQL drop-in holds neither the source's setting nor the switch's: inspect it against the receipt"
                .into(),
        ),
    })
}

/// The two drop-ins' paths.
const DROPINS: &[&str] = &[BINARIES_DROPIN, BACKUP_DROPIN];

impl Deployment<'_> {
    pub(super) fn postgres_binaries(&mut self) -> R<()> {
        let admission = self.host.admission();
        require(
            !Path::new(FENCE).try_exists()?,
            "unfinished deployment fence: run td-mta/deploy --recover",
        )?;
        require(
            self.previous == self.candidate && fs::canonicalize(ACTIVE)? == self.previous,
            "the PostgreSQL binary switch keeps the live release",
        )?;
        let closure = Closure::from_job(admission, &self.record)?;
        self.check_source()?;
        self.socket_preflight()?;
        self.host_settings()?;
        if !self.host.debian_tools()
            && self.host.tool("postgres")? == closure.postgres(admission)?
        {
            loader::check_loading(self.host, &closure)?;
            self.td_process(self.pid(PG)?, &closure)?;
            // A switch before the backup followed the server converges here.
            let backup = self.backup_dropin(&closure, true)?;
            let placed = files::present(&backup)?;
            files::install(self.host, std::slice::from_ref(&backup))?;
            // Also after a run that placed the file and died before reloading.
            self.host
                .run(self.host.cmd("systemctl").arg("daemon-reload"))?;
            self.check_backup(&closure)?;
            if !placed {
                self.event("scheduled backup moved to td's PostgreSQL tools")?;
            }
            self.journal_identity()?;
            self.config(&self.previous, &[], self.isolated)?;
            self.healthy(&self.previous)?;
            self.probes.probe(self.host.admission(), "smtp")?;
            self.probes.probe(self.host.admission(), "jmap")?;
            // A host switched before the time was recorded starts its
            // Debian tree's window now.
            super::retire::start_window(
                admission,
                Path::new(super::retire::SWITCHED),
                Path::new(crate::common::DEBIAN_POSTGRES),
                super::retire::now_secs()?,
                false,
            )?;
            self.event("already on the td-built PostgreSQL")?;
            return Ok(());
        }
        let source = Source::of(self.host)?;
        let minor = self.live_server(&source)?;
        require(
            minor == closure.live && source.name() == launcher_source(&self.record)?,
            LIVE_CHANGED,
        )?;
        let previous = self.source_settings(&source)?;
        self.journal_identity()?;
        self.config(&self.previous, &[], self.isolated)?;
        self.healthy(&self.previous)?;
        // Before the closure enters the store: room for it, the rehearsal
        // and the GIN rebuild, which writes each new index beside the old
        // one, and its WAL.
        let gin = if closure.rebuilds_gin()? {
            self.sql("owner", GIN_BYTES, &[], false)?.parse()?
        } else {
            0
        };
        let unpack = store::unpacked(admission, &self.work, &closure)?;
        self.free_space(
            space::Job::Switch,
            space::Sizes {
                gin,
                unpack,
                ..space::Sizes::default()
            },
        )?;
        let mut switch = Switch::from(source, previous);
        self.note_switch(&switch)?;
        self.guarded(
            &mut switch,
            |d, switch| d.binaries_cutover(&closure, switch),
            Self::restore_source,
        )
    }

    // Gate 6: the live server is the one selected, and its release.
    fn live_server(&mut self, source: &Source) -> R<u32> {
        let admission = self.host.admission();
        let program = source.postgres(admission)?;
        let exe = fs::canonicalize(fmt_in(
            admission,
            format_args!("/proc/{}/exe", self.pid(PG)?),
        )?)?;
        require(
            program.try_exists()? && exe == fs::canonicalize(&program)?,
            "the live server is not the selected PostgreSQL",
        )?;
        if let Source::Td { basenames, .. } = source {
            let [server, glibc] = basenames;
            self.td_code(self.pid(PG)?, &[server, glibc])?;
        }
        let minor = banner_minor(&self.host.out(self.host.cmd(&program).arg("--version"))?)?;
        self.retain([
            (
                "postgres_source",
                Json::Str(owned_in(admission, source.name())?),
            ),
            ("postgres_source_minor", integer(admission, minor)?),
        ])?;
        Ok(minor)
    }

    /// The drop-ins selecting `source`, which must be in place as this
    /// controller wrote them.
    /// A switch made before the backup followed the server has none for
    /// the backup job.
    fn source_settings(&self, source: &Source) -> R<Vec<Setting>> {
        let admission = self.host.admission();
        let property = crate::readiness::exec_start(self.host, PG_BUS)?;
        let program = source.postgres(admission)?;
        let args = server_arguments(admission, &property, program.to_str().ok_or("server path")?)?;
        let mut settings = Vec::new();
        for setting in source.settings(admission, &args)? {
            match files::held(&setting)? {
                Held::This => td_alloc::push_in(admission, &mut settings, setting)?,
                Held::Absent if setting.path == Path::new(BACKUP_DROPIN) => (),
                _ => {
                    return Err(fmt_in(admission, format_args!(
                        "{} is not what this controller writes for the live td-built server: inspect it",
                        setting.path.display()
                    ))?
                    .into())
                }
            }
        }
        Ok(settings)
    }

    fn binaries_cutover(&mut self, closure: &Closure, switch: &mut Switch) -> R<()> {
        let admission = self.host.admission();
        let setting = self.binaries_dropin(closure, &switch.source)?;
        let backup = self.backup_dropin(
            closure,
            switch.previous_at(Path::new(BACKUP_DROPIN)).is_none(),
        )?;
        self.event("installing the td-built PostgreSQL closure")?;
        let placed = store::install(self.host, &self.work, closure)?;
        set_in(admission, &mut self.record, "postgres_store", placed)?;
        let bin = closure.bin(admission)?;
        for program in PROGRAMS {
            files::trusted_binary(admission, &child_in(admission, &bin, program)?)?;
        }
        loader::check_loading(self.host, closure)?;
        // From here the controller's own PostgreSQL clients are td's.
        self.host.select_tools(Some(bin));
        let banner = self
            .host
            .out(self.host.cmd(closure.postgres(admission)?).arg("--version"))?;
        require(
            banner_minor(&banner)? == closure.minor,
            "the td-built server reports another release",
        )?;
        self.event("checking PostgreSQL data gates")?;
        self.live_gates(closure)?;
        self.event("rehearsing the td-built PostgreSQL")?;
        self.rehearse_binaries(closure)?;
        self.event("td-built PostgreSQL rehearsal verified")?;

        // Each path holds the source's setting, or none and at most this
        // switch's from an interrupted run.
        for new in [&setting, &backup] {
            match switch.previous_at(&new.path) {
                Some(previous) => require(
                    files::held(previous)? == Held::This,
                    "the drop-ins selecting the live td-built server changed",
                )?,
                None if new.path == Path::new(BINARIES_DROPIN) => require(
                    !new.path.try_exists()?,
                    "unexpected PostgreSQL binaries drop-in",
                )?,
                None => self.backup_adoptable(new)?,
            }
        }
        let uid = fs::metadata(PGDATA)?.uid();
        let gid = isolation::db_group(self.host)?;
        self.prepare_fence(true, false)?;
        self.fence(false, false)?;
        // The included file fences a restart from here on.
        self.socket_fence = true;
        LiveSocket(self.host).write_file()?;
        // Recorded first: a rollback removes what of them is in place,
        // a leftover backup drop-in this run adopted included.
        switch.dropin = Some(setting);
        switch.backup = Some(backup);
        // An unverified server never inherits a window: only the verified
        // end of this switch records one. A rollback to a td source puts
        // back the time its own verified switch recorded.
        switch.window = super::retire::take_switch(Path::new(super::retire::SWITCHED))?;
        switch.stopped = true;
        self.host
            .run(self.host.cmd("systemctl").args(["stop", PG]))?;
        // Gate 4: td's pg_controldata reads the source's clean shutdown.
        require(
            self.control_state(Path::new(PGDATA))? == "shut down",
            "clean PostgreSQL shutdown",
        )?;
        // Each path holds the source's setting or the new one, never none.
        for new in switch.dropin.iter().chain(&switch.backup) {
            match switch.previous_at(&new.path) {
                Some(previous) => files::replace(admission, previous, new)?,
                None => files::install(self.host, std::slice::from_ref(new))?,
            }
        }
        let setting = switch.dropin.as_ref().ok_or("missing binaries drop-in")?;
        self.host
            .run(self.host.cmd("systemctl").arg("daemon-reload"))?;
        self.check_unit(closure, &setting.text)?;
        self.check_backup(closure)?;
        self.event("scheduled backup moved to td's PostgreSQL tools")?;
        self.host
            .run(self.host.cmd("systemctl").args(["start", PG]))?;
        self.wait(25, "td-built PostgreSQL startup", || self.ready_db(&[]))?;
        check_socket(admission, Path::new(SOCKET_DIR), uid, gid, 0)?;
        self.check_source()?;
        self.td_process(self.pid(PG)?, closure)?;
        require(
            number_minor(&self.sql(
                "owner",
                "SELECT current_setting('server_version_num')",
                &[],
                false,
            )?)? == closure.minor,
            "the switched server reports another release",
        )?;
        if closure.rebuilds_gin()? {
            let count = self.reindex_gin(&[])?;
            require(
                self.record
                    .get("postgres_gin_indexes")
                    .and_then(Json::as_u64)
                    == Some(count),
                "production's GIN indexes differ from the trial's",
            )?;
            self.event("rebuilt GIN indexes")?;
        }
        trigram(&self.sql("owner", TRIGRAM, &[], true)?)?;
        self.event("td-built PostgreSQL started")?;
        self.admit()?;
        self.wait(240, "ACME lease recovery", || self.acme_online())?;
        self.config(&self.previous, &[], self.isolated)?;
        self.healthy(&self.previous)?;
        require(self.active_timers()? == self.timers, "timer set changed")?;
        // This verified closure starts the Debian tree's window.
        super::retire::start_window(
            admission,
            Path::new(super::retire::SWITCHED),
            Path::new(crate::common::DEBIAN_POSTGRES),
            super::retire::now_secs()?,
            true,
        )?;
        self.event("verified td-built PostgreSQL")?;
        Ok(())
    }

    /// The explicit return from a td closure to the retained Debian server,
    /// fenced like the switch. Minor releases of 17 share the data format,
    /// so the Debian release may be older; the table must list it.
    pub(super) fn postgres_to_debian(&mut self) -> R<()> {
        let admission = self.host.admission();
        require(
            !Path::new(FENCE).try_exists()?,
            "unfinished deployment fence: run td-mta/deploy --recover",
        )?;
        require(
            self.previous == self.candidate && fs::canonicalize(ACTIVE)? == self.previous,
            "the return to the Debian PostgreSQL keeps the live release",
        )?;
        let debian = child_in(admission, Path::new(DEBIAN_TOOLS), "postgres")?;
        require(
            debian.try_exists()?,
            "the retained Debian PostgreSQL tree is gone: the server can only move between td closures",
        )?;
        let (target, live, launcher) = to_debian_job(&self.record)?;
        let launcher = owned_in(admission, launcher)?;
        // What the scheduled backup and the controller run from the tree.
        for program in PROGRAMS {
            files::trusted_binary(
                admission,
                &child_in(admission, Path::new(DEBIAN_TOOLS), program)?,
            )?;
        }
        let banner = self.host.out(
            self.host
                .cmd(&debian)
                .env("LD_LIBRARY_PATH", DEBIAN_LIBRARIES)
                .arg("--version"),
        )?;
        require(
            banner_minor(&banner)? == target,
            "the retained Debian PostgreSQL is not the release the launcher read: run td-mta/deploy --postgres-binaries --to-debian again",
        )?;
        self.check_source()?;
        self.socket_preflight()?;
        self.host_settings()?;
        let source = Source::of(self.host)?;
        if matches!(source, Source::Debian) {
            require(launcher.as_str() == DEBIAN_SOURCE, LIVE_CHANGED_BACK)?;
            self.live_server(&source)?;
            require(
                !Path::new(BACKUP_DROPIN).try_exists()?
                    && !self.show_backup("Environment")?.contains(STORE),
                "the scheduled backup still names td's PostgreSQL tools: inspect td-mta-maint-backup.service.d",
            )?;
            self.journal_identity()?;
            self.config(&self.previous, &[], self.isolated)?;
            self.healthy(&self.previous)?;
            super::retire::clear_switch(Path::new(super::retire::SWITCHED))?;
            self.event("already on the Debian PostgreSQL")?;
            return Ok(());
        }
        let minor = self.live_server(&source)?;
        require(
            minor == live && source.name() == launcher.as_str(),
            LIVE_CHANGED_BACK,
        )?;
        let previous = self.source_settings(&source)?;
        self.journal_identity()?;
        self.config(&self.previous, &[], self.isolated)?;
        self.healthy(&self.previous)?;
        self.free_space(space::Job::ToDebian, space::Sizes::default())?;
        let mut switch = Switch::from(source, previous);
        self.note_switch(&switch)?;
        self.guarded(
            &mut switch,
            |d, switch| d.debian_cutover(target, switch),
            Self::restore_source,
        )
    }

    fn debian_cutover(&mut self, target: u32, switch: &mut Switch) -> R<()> {
        let admission = self.host.admission();
        let uid = fs::metadata(PGDATA)?.uid();
        let gid = isolation::db_group(self.host)?;
        self.prepare_fence(true, false)?;
        self.fence(false, false)?;
        self.socket_fence = true;
        LiveSocket(self.host).write_file()?;
        switch.stopped = true;
        self.host
            .run(self.host.cmd("systemctl").args(["stop", PG]))?;
        require(
            self.control_state(Path::new(PGDATA))? == "shut down",
            "clean PostgreSQL shutdown",
        )?;
        files::rollback(admission, &switch.previous)?;
        require(
            !Path::new(BINARIES_DROPIN).try_exists()? && !Path::new(BACKUP_DROPIN).try_exists()?,
            "PostgreSQL binaries drop-in remains",
        )?;
        // Only a later verified switch starts the tree's window again; a
        // rollback to td puts this one back.
        switch.window = super::retire::take_switch(Path::new(super::retire::SWITCHED))?;
        self.host.select_tools(None);
        self.host
            .run(self.host.cmd("systemctl").arg("daemon-reload"))?;
        // The unit's own command and the backup job's own tools again.
        let debian = child_in(admission, Path::new(DEBIAN_TOOLS), "postgres")?;
        let property = crate::readiness::exec_start(self.host, PG_BUS)?;
        server_arguments(admission, &property, debian.to_str().ok_or("Debian path")?)?;
        require(
            !self.show_backup("Environment")?.contains(STORE),
            "the scheduled backup still names td's PostgreSQL tools",
        )?;
        self.event("scheduled backup moved to the Debian PostgreSQL tools")?;
        self.host
            .run(self.host.cmd("systemctl").args(["start", PG]))?;
        self.wait(25, "Debian PostgreSQL startup", || self.ready_db(&[]))?;
        check_socket(admission, Path::new(SOCKET_DIR), uid, gid, 0)?;
        self.check_source()?;
        require(
            fs::canonicalize(fmt_in(
                admission,
                format_args!("/proc/{}/exe", self.pid(PG)?),
            )?)? == fs::canonicalize(&debian)?,
            "PostgreSQL does not run the Debian server",
        )?;
        require(
            number_minor(&self.sql(
                "owner",
                "SELECT current_setting('server_version_num')",
                &[],
                false,
            )?)? == target,
            "the Debian server reports another release",
        )?;
        // The collation versions the indexes were built under must be what
        // the Debian C library reports, as the switch to td requires.
        require(
            self.sql("owner", COLLATION_VERSIONS, &[], false)? == "0",
            "a database's collation version differs under the Debian C library",
        )?;
        for role in ["owner", "marker"] {
            database_gates(&self.sql(role, DATABASE_GATES, &[], false)?, true).map_err(|e| {
                fmt_in(
                    admission,
                    format_args!("on the returned Debian server: {e}"),
                )
                .map_or(e, Into::into)
            })?;
        }
        trigram(&self.sql("owner", TRIGRAM, &[], true)?)?;
        self.event("Debian PostgreSQL started")?;
        self.admit()?;
        self.wait(240, "ACME lease recovery", || self.acme_online())?;
        self.config(&self.previous, &[], self.isolated)?;
        self.healthy(&self.previous)?;
        require(self.active_timers()? == self.timers, "timer set changed")?;
        self.event("verified Debian PostgreSQL")?;
        Ok(())
    }

    // Gates 1 to 3 on the live server, through the owner (td_mta) and the
    // marker (postgres) logins.
    fn live_gates(&self, closure: &Closure) -> R<()> {
        let minor = cluster_gates(&self.sql("owner", CLUSTER_GATES, &[], false)?)?;
        require(minor == closure.live, LIVE_CHANGED)?;
        for role in ["owner", "marker"] {
            database_gates(&self.sql(role, DATABASE_GATES, &[], false)?, false)?;
        }
        // The minor-release notes about the cluster as a whole.
        for (release, note) in closure.notes()? {
            if let Check::Cluster(count) = note.check {
                concerned(
                    self.host.admission(),
                    release,
                    note,
                    &self.sql("owner", count, &[], false)?,
                )?;
            }
        }
        Ok(())
    }

    // As the owner: on the trial copy, then on production before writer
    // admission.
    fn reindex_gin(&self, ns: &[String]) -> R<u64> {
        let mut cmd = self.in_namespace(ns, self.host.tool("psql")?);
        cmd.args(["-XwqAt", "-v", "ON_ERROR_STOP=1", "service=td-mta-backup"])
            .env("PGSERVICEFILE", OWNER_SERVICE);
        let out = self
            .host
            .exec(
                &mut cmd,
                REINDEX_GIN.as_bytes(),
                Duration::from_secs(GIN_LIMIT),
                true,
            )
            .map_err(|e| {
                fmt_in(self.host.admission(), format_args!(
                    "the GIN rebuild failed (its limit: {GIN_LIMIT} seconds or the writer window): {e}"
                ))
                .map_or_else(|_| e, Into::into)
            })?;
        last_count(std::str::from_utf8(&out.stdout)?)
    }

    /// Gate 5: the td server's first start is on a fresh copy, with the
    /// production configuration and every login of the live release. Its
    /// superuser repeats the data gates on every database and scans every
    /// stored value for lz4.
    fn rehearse_binaries(&mut self, closure: &Closure) -> R<()> {
        let admission = self.host.admission();
        let (conf, _) = read_file(
            admission,
            &child_in(admission, Path::new(MAIL), "postgresql.conf")?,
            CONF_LIMIT,
        )?;
        let (hba, _) = read_file(admission, &self.hba_file()?, CONF_LIMIT)?;
        let mut trial_hba = owned_in(admission, TRIAL_ADMIN)?;
        td_alloc::push_str_in(admission, &mut trial_hba, std::str::from_utf8(&hba)?)?;
        let postgres = closure.postgres(admission)?;
        self.rehearsal(|d, copy| {
            require(
                d.control_field(&child_in(admission, &copy.work, "base")?, "Database system identifier")?
                    == SYSTEM,
                "td's pg_controldata on the copy",
            )?;
            copy.start_staged(
                d,
                "binaries",
                &postgres,
                &conf,
                trial_hba.as_bytes(),
                b"trial root setup_admin\n",
            )?;
            let ns = copy.hold(d, "binaries", &[])?;
            d.qualify_trial(&ns)?;
            d.td_process(copy.trial_pid(d.host)?, closure)?;
            let short = Duration::from_secs(40);
            let host = d.host;
            require(
                trial_cluster(&copy.superuser(host, "td_mta", TRIAL_CLUSTER, short)?)?
                    == closure.minor,
                "the trial reports another release",
            )?;
            let gin = closure.rebuilds_gin()?;
            let mut rebuilt = None;
            for name in copy.superuser(host, "td_mta", DATABASES, short)?.lines() {
                require(role_name(name), "unexpected database name")?;
                database_gates(&copy.superuser(host, name, DATABASE_GATES, short)?, true)?;
                for (release, note) in closure.notes()? {
                    if let Check::Database(count) = note.check {
                        concerned(admission, release, note, &copy.superuser(host, name, count, short)?)?;
                    }
                }
                if gin && name == "td_mta" {
                    // As production will: the owner, through its own login.
                    let start = Instant::now();
                    let count = d.reindex_gin(&ns)?;
                    rebuilt = Some((count, start.elapsed().as_secs_f64()));
                } else if gin {
                    require(
                        copy.superuser(host, name, GIN_INDEXES, short)? == "0",
                        "a GIN index outside the mail database, which the switch does not rebuild; stay on the live server",
                    )?;
                }
                let scan = copy.superuser(host, name, LZ4_SCAN, Duration::from_secs(3600))?;
                let found = lz4_values(admission, &scan)?;
                if !found.is_empty() {
                    let mut values = Vec::new();
                    let mut message =
                        fmt_in(admission, format_args!("gate 2: lz4-compressed values in {name}:"))?;
                    for column in &found {
                        td_alloc::push_in(admission, &mut values, Json::Str(owned_in(admission, column)?))?;
                        td_alloc::push_str_in(admission, &mut message, " ")?;
                        td_alloc::push_str_in(admission, &mut message, column)?;
                    }
                    let mut row = Json::Obj(Vec::new());
                    set_in(admission, &mut row, "database", Json::Str(owned_in(admission, name)?))?;
                    set_in(admission, &mut row, "columns", Json::Arr(values))?;
                    set_in(admission, &mut d.record, "postgres_lz4_values", row)?;
                    return Err(message.into());
                }
            }
            let mut notes = Vec::new();
            for (release, note) in closure.notes()? {
                td_alloc::push_in(admission, &mut notes, note_record(admission, release, note)?)?;
            }
            let notes = ("postgres_minor_notes", Json::Arr(notes));
            if let Some((count, seconds)) = rebuilt {
                d.retain([notes, ("postgres_gin_indexes", integer(admission,count)?), ("postgres_gin_rebuild_trial_ms",timestamp(admission,(seconds * 1000.0).round())?)])?;
                // The production rebuild runs inside the writer window.
                let (needed, suggested) = gin_window(seconds);
                if d.budget.as_secs() < needed {
                    return Err(fmt_in(admission, format_args!(
                        "the GIN rebuild needs a longer writer window: run td-mta/deploy --postgres-binaries --window-seconds {suggested}"
                    ))?
                    .into());
                }
            } else {
                require(!gin, "the mail database was not rehearsed")?;
                d.retain([notes])?;
            }
            trigram(&d.sql("owner", TRIGRAM, &ns, true)?)?;
            d.dump_schema(&ns)
        })
    }

    // td's pg_dump through the holder, as the scheduled backup's login.
    fn dump_schema(&self, ns: &[String]) -> R<()> {
        let mut cmd = self.in_namespace(ns, self.host.tool("pg_dump")?);
        cmd.args(["-w", "--schema-only", "-d", "service=td-mta-backup"])
            .env("PGSERVICEFILE", OWNER_SERVICE);
        let out = self
            .host
            .exec(&mut cmd, &[], Duration::from_secs(120), true)?;
        let complete = b"PostgreSQL database dump complete";
        require(
            out.stdout
                .windows(complete.len())
                .any(|window| window == complete),
            "td's pg_dump did not complete",
        )
    }

    /// The PostgreSQL server `pid` is td's, maps code only from the closure
    /// and runs without loader variables.
    fn td_process(&self, pid: u32, closure: &Closure) -> R<()> {
        let admission = self.host.admission();
        require(
            fs::canonicalize(fmt_in(admission, format_args!("/proc/{pid}/exe"))?)?
                == fs::canonicalize(closure.postgres(admission)?)?,
            "PostgreSQL does not run the td-built server",
        )?;
        self.td_code(pid, &closure.basenames())
    }

    /// The process `pid` maps code only from `basenames` and runs without
    /// loader variables.
    fn td_code(&self, pid: u32, basenames: &[&str]) -> R<()> {
        let admission = self.host.admission();
        let maps = read_bytes(
            admission,
            File::open(fmt_in(admission, format_args!("/proc/{pid}/maps"))?)?,
            1 << 22,
        )?;
        if let Some(path) = foreign_code(std::str::from_utf8(&maps)?, basenames) {
            return Err(fmt_in(
                admission,
                format_args!("td-built PostgreSQL maps code from {path}"),
            )?
            .into());
        }
        let environ = read_bytes(
            admission,
            File::open(fmt_in(admission, format_args!("/proc/{pid}/environ"))?)?,
            1 << 20,
        )?;
        require(
            !environ
                .split(|b| *b == 0)
                .any(|variable| variable.starts_with(b"LD_")),
            "td-built PostgreSQL runs with a loader variable",
        )
    }

    /// The drop-in that runs the td-built server with the arguments the unit
    /// gives the source.
    fn binaries_dropin(&self, closure: &Closure, source: &Source) -> R<Setting> {
        let admission = self.host.admission();
        let mut show = self.host.cmd("systemctl");
        show.args(["show", PG]);
        for property in UNIT_PROPERTIES {
            show.args(["-p", property]);
        }
        unit_state(&self.host.out(&mut show)?)?;
        let property = crate::readiness::exec_start(self.host, PG_BUS)?;
        let source = source.postgres(admission)?;
        let args = server_arguments(admission, &property, source.to_str().ok_or("server path")?)?;
        let program = closure.postgres(admission)?;
        Ok(Setting {
            path: PathBuf::from(owned_in(admission, BINARIES_DROPIN)?),
            text: dropin_text(admission, program.to_str().ok_or("store path")?, &args)?,
            mode: 0o644,
        })
    }

    /// The backup job's drop-in; the job must exist. Where the source has
    /// none, one an interrupted run left is adopted when it says the same.
    fn backup_dropin(&self, closure: &Closure, adopt: bool) -> R<Setting> {
        let admission = self.host.admission();
        let state = self.host.out(self.host.cmd("systemctl").args([
            "show",
            BACKUP,
            "-p",
            "LoadState",
            "--value",
        ]))?;
        require(
            state.trim() == "loaded",
            "the scheduled backup job td-mta-maint-backup.service is not installed",
        )?;
        self.no_environment_file()?;
        let bin = closure.bin(admission)?;
        let setting = Setting {
            path: PathBuf::from(owned_in(admission, BACKUP_DROPIN)?),
            text: backup_dropin_text(admission, bin.to_str().ok_or("store path")?)?,
            mode: 0o644,
        };
        if adopt {
            self.backup_adoptable(&setting)?;
        }
        Ok(setting)
    }

    /// Absent, or exactly what this switch writes.
    fn backup_adoptable(&self, setting: &Setting) -> R<()> {
        match files::present(setting) {
            Ok(_) => Ok(()),
            Err(e) => Err(fmt_in(self.host.admission(), format_args!(
                "td-mta-maint-backup.service.d/91-td-mta-binaries.conf is not what this switch writes: {e}"
            ))?
            .into()),
        }
    }

    fn show_backup(&self, property: &str) -> R<String> {
        self.host.out(
            self.host
                .cmd("systemctl")
                .args(["show", BACKUP, "-p", property, "--value"]),
        )
    }

    // An environment file would override what the drop-in sets.
    fn no_environment_file(&self) -> R<()> {
        require(
            self.show_backup("EnvironmentFiles")?.trim().is_empty(),
            "the scheduled backup job reads an environment file",
        )
    }

    /// The live server is the selected td one, mapping only its closure,
    /// and the scheduled backup runs its tools.
    pub(super) fn td_in_use(&mut self) -> R<()> {
        let source = Source::of(self.host)?;
        require(
            !matches!(source, Source::Debian),
            "the Debian server is selected",
        )?;
        self.live_server(&source)?;
        self.check_backup_tools()
    }

    /// The scheduled backup runs the selected td tools.
    pub(super) fn check_backup_tools(&self) -> R<()> {
        let postgres = self.host.tool("postgres")?;
        self.no_environment_file()?;
        backup_environment(
            &self.show_backup("Environment")?,
            &self.show_backup("UnsetEnvironment")?,
            parent(&postgres)?.to_str().ok_or("store path")?,
        )
    }

    fn check_backup(&self, closure: &Closure) -> R<()> {
        let show = |property| self.show_backup(property);
        self.no_environment_file()?;
        let bin = closure.bin(self.host.admission())?;
        backup_environment(
            &show("Environment")?,
            &show("UnsetEnvironment")?,
            bin.to_str().ok_or("store path")?,
        )
    }

    // systemd's reloaded unit runs exactly what the drop-in says.
    fn check_unit(&self, closure: &Closure, text: &str) -> R<()> {
        let admission = self.host.admission();
        let property = crate::readiness::exec_start(self.host, PG_BUS)?;
        let program = closure.postgres(admission)?;
        let program = program.to_str().ok_or("store path")?;
        require(
            dropin_text(
                admission,
                program,
                &server_arguments(admission, &property, program)?,
            )? == text,
            "systemd does not run the td-built server as installed",
        )?;
        let unset = self.host.out(self.host.cmd("systemctl").args([
            "show",
            PG,
            "-p",
            "UnsetEnvironment",
            "--value",
        ]))?;
        require(
            UNSET_NAMES
                .iter()
                .all(|name| unset.split_ascii_whitespace().any(|v| v == *name)),
            "systemd keeps a loader variable for PostgreSQL",
        )
    }

    /// What `--recover` needs of a switch before it fences: the source's
    /// drop-in paths and the Debian tree's window it recorded.
    fn note_switch(&mut self, switch: &Switch) -> R<()> {
        let admission = self.host.admission();
        let mut paths = Vec::new();
        for setting in &switch.previous {
            let path = setting.path.to_str().ok_or("drop-in path")?;
            td_alloc::push_in(admission, &mut paths, Json::Str(owned_in(admission, path)?))?;
        }
        let window = super::retire::switched_at(Path::new(super::retire::SWITCHED));
        self.retain([
            ("postgres_source_dropins", Json::Arr(paths)),
            (
                "postgres_window",
                window
                    .map(|n| integer(admission, n))
                    .transpose()?
                    .unwrap_or(Json::Null),
            ),
        ])
    }

    /// `--recover` of a switch whose controller stopped inside its fence
    /// before writer admission, from its receipt: the source server back,
    /// path by path from what each drop-in holds, as its rollback does.
    pub(super) fn recover_switch(&mut self, receipt: &Json) -> R<()> {
        let admission = self.host.admission();
        let source = Source::named(admission, field(receipt, "postgres_source")?)?;
        // The unit's arguments, whichever server systemd has loaded.
        let property = crate::readiness::exec_start(self.host, PG_BUS)?;
        let mut args = None;
        let mut programs = Vec::new();
        td_alloc::push_in(admission, &mut programs, source.postgres(admission)?)?;
        td_alloc::push_in(
            admission,
            &mut programs,
            child_in(admission, Path::new(DEBIAN_TOOLS), "postgres")?,
        )?;
        let closure = match field(receipt, "mode")? {
            "postgres-binaries" => {
                let closure = Closure::from_job(admission, receipt)?;
                td_alloc::push_in(admission, &mut programs, closure.postgres(admission)?)?;
                Some(closure)
            }
            "postgres-to-debian" => None,
            _ => return Err("not a PostgreSQL switch job".into()),
        };
        for program in &programs {
            if let Some(found) = crate::common::optional(server_arguments(
                admission,
                &property,
                program.to_str().ok_or("server path")?,
            ))? {
                args = Some(found);
                break;
            }
        }
        let args = args.ok_or("td-mta-postgres.service runs none of the switch's servers")?;
        let held = receipt
            .get("postgres_source_dropins")
            .and_then(Json::as_arr)
            .ok_or("the switch recorded no source drop-ins")?;
        let mut previous = Vec::new();
        for setting in source.settings(admission, &args)? {
            let path = setting.path.to_str().ok_or("drop-in path")?;
            if held.iter().any(|p| p.as_str() == Some(path)) {
                td_alloc::push_in(admission, &mut previous, setting)?;
            }
        }
        let mut switch = Switch::from(source, previous);
        switch.window = receipt.get("postgres_window").and_then(Json::as_u64);
        if let Some(closure) = closure {
            let program = closure.postgres(admission)?;
            let bin = closure.bin(admission)?;
            switch.dropin = Some(Setting {
                path: PathBuf::from(owned_in(admission, BINARIES_DROPIN)?),
                text: dropin_text(admission, program.to_str().ok_or("store path")?, &args)?,
                mode: 0o644,
            });
            switch.backup = Some(Setting {
                path: PathBuf::from(owned_in(admission, BACKUP_DROPIN)?),
                text: backup_dropin_text(admission, bin.to_str().ok_or("store path")?)?,
                mode: 0o644,
            });
        }
        switch.stopped = true;
        self.restore_source(&mut switch)
    }

    // Before writer admission: the source server on the same data directory.
    // The verified store paths stay; nothing runs them.
    fn restore_source(&mut self, switch: &mut Switch) -> R<()> {
        let admission = self.host.admission();
        if !self.fence_owned || self.admitting {
            self.host.select_tools(switch.source.tools(admission)?);
            return Ok(());
        }
        self.event("restoring the source PostgreSQL before writer admission")?;
        if switch.stopped {
            self.host.exec(
                self.host.cmd("systemctl").args(["stop", PG]),
                &[],
                Duration::from_secs(120),
                true,
            )?;
            // What the stopped server, if it ran, left for the source, as
            // td's pg_controldata read it.
            let state = match self.control_state(Path::new(PGDATA)) {
                Ok(state) => state,
                Err(e) => fmt_in(admission, format_args!("unreadable: {e}"))?,
            };
            set_in(
                admission,
                &mut self.record,
                "postgres_td_control_state",
                Json::Str(state),
            )?;
            // Path by path from what each holds, wherever the run stopped.
            for path in DROPINS {
                let path = Path::new(path);
                let new = switch
                    .dropin
                    .iter()
                    .chain(&switch.backup)
                    .find(|s| s.path == path);
                let previous = switch.previous_at(path);
                let held = match new {
                    Some(new) => files::held(new)?,
                    None => Held::Absent,
                };
                let before = match previous {
                    Some(previous) => Some(files::held(previous)?),
                    None => None,
                };
                match (restore_step(held, before)?, new, previous) {
                    (Restore::Remove, Some(new), _) => files::rollback(admission, [new])?,
                    (Restore::Replace, Some(new), Some(previous)) => {
                        files::replace(admission, new, previous)?
                    }
                    (Restore::PutBack, _, Some(previous)) => {
                        files::install(self.host, std::slice::from_ref(previous))?
                    }
                    _ => (),
                }
                // Exactly the source's drop-ins: none for the Debian server.
                require(
                    path.try_exists()? == previous.is_some(),
                    "the source's PostgreSQL drop-ins are not back in place",
                )?;
            }
            require(
                files::installed(&switch.previous)?,
                "the source's PostgreSQL drop-ins are not back in place",
            )?;
            self.host.select_tools(switch.source.tools(admission)?);
            self.host
                .run(self.host.cmd("systemctl").arg("daemon-reload"))?;
            self.host
                .run(self.host.cmd("systemctl").args(["start", PG]))?;
            self.wait(25, "source PostgreSQL restart", || self.ready_db(&[]))?;
            self.check_source()?;
            require(
                fs::canonicalize(fmt_in(
                    admission,
                    format_args!("/proc/{}/exe", self.pid(PG)?),
                )?)? == fs::canonicalize(switch.source.postgres(admission)?)?,
                "the restored server is not the source PostgreSQL",
            )?;
        }
        self.host.select_tools(switch.source.tools(admission)?);
        if self.socket_fence {
            open_socket(&mut LiveSocket(self.host))?;
            self.socket_fence = false;
        }
        // A recovery starts without the switch's journal identity, which
        // needs the socket open.
        if self.epoch.is_empty() {
            self.journal_identity()?;
        }
        self.config(&self.previous, &[], self.isolated)?;
        self.admit()?;
        self.wait(240, "restored ACME lease", || self.acme_online())?;
        self.healthy(&self.previous)?;
        self.retain([(
            "rollback",
            Json::Str(fmt_in(
                admission,
                format_args!("source PostgreSQL restored: {}", switch.source.name()),
            )?),
        )])?;
        // The restored td closure was verified when its switch recorded
        // this. Absence is the safe state, which a verified rerun rewrites.
        let note = match super::retire::put_back(
            admission,
            Path::new(super::retire::SWITCHED),
            Path::new(crate::common::DEBIAN_POSTGRES),
            matches!(switch.source, Source::Td { .. }),
            switch.window,
        ) {
            Ok(true) => owned_in(admission, "Debian tree window restored")?,
            Ok(false) => owned_in(admission, "no Debian tree window to restore")?,
            Err(e) => fmt_in(
                admission,
                format_args!("Debian tree window not restored: {e}"),
            )?,
        };
        self.event(&note)?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/binaries.rs"]
mod tests;
