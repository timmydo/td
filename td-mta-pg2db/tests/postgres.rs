//! td-mta-pg2db against a real PostgreSQL 17 server, started as
//! td-postgres's and td-mta's native fixtures start theirs: the first
//! `initdb` on PATH and the `postgres` beside it, a disposable SCRAM
//! cluster in an owned temporary directory. The store is made with
//! td-mta's own SQL: its 46 migrations, applied and recorded as
//! td-mta's `initialize` does, and its deployment's service schema;
//! then `seed.sql`'s rows. Driving the td-mta executable would make
//! this crate's test depend on td-mta's, which it must not.
//!
//! One case: convert twice (byte-identical), verify the export, import
//! it, compare the store with PostgreSQL, then a membership removed
//! (compare names the counters' difference), a body's chunk corrupted
//! (convert refuses), the service schema dropped (convert says so, and
//! its export imported compares the same), an empty service schema and
//! a table of no columns (convert refuses each), and a ledger at
//! version 45 (convert refuses).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use td_mta_pg2db::source::Login;
use td_mta_pg2db::{compare, convert, Error};
use td_postgres::{connect_unix, Client, Config, Limits, Socket};

const PASSWORD: &str = "td-mta-pg2db-fixture-0123456789abcdef";
const SEED: &str = include_str!("seed.sql");
const EPOCH: [u8; 16] = *b"pg2db-test-epoch";

/// A disposable cluster, stopped and removed on drop.
struct Server {
    bin: PathBuf,
    data: PathBuf,
    socket: PathBuf,
    child: Child,
    root: td_fs::TempDir,
}

impl Server {
    fn start() -> Self {
        let initdb = td_fs::executable_on_path("initdb").expect(
            "PostgreSQL 17's initdb must be first on PATH (TESTING.md, Native mail fixtures)",
        );
        let bin = initdb.parent().unwrap().to_path_buf();
        for companion in ["postgres", "pg_ctl"] {
            assert!(
                bin.join(companion).is_file(),
                "{companion} must sit beside {}",
                initdb.display()
            );
        }
        let version = output(tool(&bin, "postgres").arg("--version"));
        assert!(
            version.starts_with("postgres (PostgreSQL) 17."),
            "requires PostgreSQL 17, found {version}"
        );
        let root = td_fs::TempDir::new("td-mta-pg2db").unwrap();
        let data = root.path().join("data");
        let sockets = root.path().join("s");
        std::fs::create_dir(&sockets).unwrap();
        let password_file = root.path().join("password");
        std::fs::write(&password_file, PASSWORD).unwrap();
        output(
            tool(&bin, "initdb")
                .arg("-D")
                .arg(&data)
                .args([
                    "-U",
                    "td",
                    "--auth=scram-sha-256",
                    "-E",
                    "UTF8",
                    "--no-locale",
                    "--no-sync",
                ])
                .arg(format!("--pwfile={}", password_file.display())),
        );
        let socket = sockets.join(".s.PGSQL.5432");
        // sun_path holds 107 bytes and a NUL; the postmaster refuses more.
        assert!(
            socket.as_os_str().len() <= 107,
            "socket path too long for a Unix socket: {}",
            socket.display()
        );
        let log = std::fs::File::create(root.path().join("log")).unwrap();
        let child = tool(&bin, "postgres")
            .arg("-D")
            .arg(&data)
            .arg("-k")
            .arg(&sockets)
            .args(["-p", "5432", "-c", "listen_addresses=", "-c", "ssl=off"])
            .args(["-c", "fsync=off", "-c", "unix_socket_permissions=0700"])
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut server = Self {
            bin,
            data,
            socket,
            child,
            root,
        };
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            if server.socket.exists() && server.connect().is_ok() {
                break;
            }
            let exited = server.child.try_wait().ok().flatten();
            assert!(
                exited.is_none() && Instant::now() < until,
                "PostgreSQL did not start ({exited:?}):\n{}",
                server.log()
            );
            thread::sleep(Duration::from_millis(50));
        }
        server
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root.path().join("log")).unwrap_or_default()
    }

    fn connect(&self) -> Result<Client<Socket>, td_postgres::Error> {
        let config = Config {
            user: "td",
            database: "postgres",
            password: PASSWORD.as_bytes(),
            application_name: "td-mta-pg2db-test",
            parameters: &[],
        };
        connect_unix(&self.socket, &config, limits(), soon())
    }

    fn batch(&self, sql: &str) {
        let mut c = self.connect().unwrap();
        c.batch(sql, soon())
            .unwrap_or_else(|e| panic!("{e:?}:\n{}", self.log()));
        c.close(soon()).unwrap();
    }

    fn login(&self) -> Login<'_> {
        Login {
            socket: &self.socket,
            user: "td",
            database: "postgres",
            password: PASSWORD.as_bytes(),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = tool(&self.bin, "pg_ctl")
            .arg("-D")
            .arg(&self.data)
            .args(["stop", "-m", "fast", "-w", "-t", "20"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

/// A PostgreSQL tool with none of the caller's environment but PATH, in
/// the C locale.
fn tool(bin: &Path, name: &str) -> Command {
    let mut command = Command::new(bin.join(name));
    command.env_clear().env("LC_ALL", "C");
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
}

fn output(command: &mut Command) -> String {
    let result = command.output().unwrap();
    assert!(
        result.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap().trim().to_string()
}

fn limits() -> Limits {
    Limits {
        message_bytes: 4 << 20,
        request_bytes: 4 << 20,
        messages: 100_000,
        rows: 1000,
        columns: 64,
        result_bytes: 16 << 20,
        notifications: 16,
        scram_iterations: 1 << 20,
    }
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// td-mta's sources, which the pg2db-integration step names in
/// `TD_MTA_PG2DB_SOURCES` and this test reads at run time: a path to
/// them in this crate's sources would make every td-mta change select
/// this crate's checks (builder/src/affected.rs, the crate reader
/// graph).
fn sources() -> PathBuf {
    let dir = PathBuf::from(std::env::var_os("TD_MTA_PG2DB_SOURCES").expect(
        "TD_MTA_PG2DB_SOURCES must name td-mta's src directory (the pg2db-integration step sets it)",
    ));
    // A relative path is the crate's, where Cargo runs its tests.
    Path::new(env!("CARGO_MANIFEST_DIR")).join(dir)
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// td-mta's migrations as `postgres_schema.rs`'s MIGRATIONS lists them:
/// each `include_str!` entry read from beside it, each literal as is.
fn migrations(dir: &Path) -> Vec<String> {
    let list = read(dir, "postgres_schema.rs");
    let start = list.find("const MIGRATIONS: &[&str] = &[").unwrap();
    let body = &list[start..];
    let body = &body[body.find('\n').unwrap()..body.find("\n];").unwrap()];
    body.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| {
            let l = l.trim_end_matches(',');
            if let Some(name) = l
                .strip_prefix("include_str!(\"")
                .and_then(|r| r.strip_suffix("\")"))
            {
                read(dir, name)
            } else {
                let lit = l.strip_prefix('"').and_then(|r| r.strip_suffix('"'));
                let lit = lit.unwrap_or_else(|| panic!("a MIGRATIONS entry: {l}"));
                assert!(!lit.contains('\\'), "an escaped literal: {l}");
                lit.to_string()
            }
        })
        .collect()
}

/// The pins on td-mta's sources: the ledger checksums are its
/// migrations', and compare's COUNTS_SQL keeps MAILBOXES' aggregates and
/// joins verbatim, each a contiguous block in both, so that a column,
/// join or filter added inside either is caught.
fn pins(dir: &Path, migrations: &[String]) {
    assert_eq!(migrations.len(), td_mta_schema::SOURCE_VERSION as usize);
    assert_eq!(migrations.len(), td_mta_pg2db::ledger::CHECKSUMS.len());
    for (i, (sql, sum)) in migrations
        .iter()
        .zip(td_mta_pg2db::ledger::CHECKSUMS)
        .enumerate()
    {
        let got = td_db::checksum::sha256(sql.as_bytes());
        assert!(
            td_mta_pg2db::ledger::is_sum(sum, &got),
            "migration {}",
            i + 1
        );
    }
    let theirs = read(dir, "postgres_mailboxes.rs");
    let start = theirs.find("const MAILBOXES: &str").unwrap();
    let mailboxes = &theirs[start..];
    let mailboxes = &mailboxes[..mailboxes.find("\";").unwrap()];
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let (theirs, ours) = (norm(mailboxes), norm(compare::COUNTS_SQL));
    let aggregates = "count(*) AS total, \
        count(*) FILTER (WHERE s.email_id IS NULL AND d.email_id IS NULL) AS unread, \
        count(DISTINCT e.thread_id) AS threads, \
        count(DISTINCT e.thread_id) FILTER (WHERE s.email_id IS NULL AND d.email_id IS NULL) \
        AS unread_threads";
    let joins = "LEFT JOIN td_mta.emails e ON e.account=m.account AND e.id=m.email_id \
        LEFT JOIN td_mta.threads t ON t.account=e.account AND t.id=e.thread_id \
        LEFT JOIN td_mta.keywords s ON s.account=e.account AND s.email_id=e.id \
        AND s.keyword='$seen' \
        LEFT JOIN td_mta.keywords d ON d.account=e.account AND d.email_id=e.id \
        AND d.keyword='$draft'";
    // MAILBOXES: the aggregates, then only the read-time `valid`; the
    // memberships of the selected mailboxes, the joins, one account.
    for block in [
        format!("SELECT m.mailbox_id,{aggregates}, coalesce(bool_and("),
        format!(
            ",true) AS valid FROM td_mta.memberships m \
             JOIN selected selected_mailbox ON selected_mailbox.id=m.mailbox_id \
             {joins} WHERE m.account=$1 GROUP BY m.mailbox_id )"
        ),
    ] {
        let block = norm(&block);
        assert!(theirs.contains(&block), "MAILBOXES is not {block}");
    }
    // COUNTS_SQL: the same over every account's memberships.
    let block = norm(&format!(
        "SELECT m.account, m.mailbox_id, {aggregates} FROM td_mta.memberships m {joins} \
         GROUP BY m.account, m.mailbox_id ORDER BY m.account, m.mailbox_id"
    ));
    assert_eq!(ours, block, "COUNTS_SQL");
}

/// td-mta's schema at version 46, as `initialize` writes it: each
/// migration, then its ledger row of its SHA-256 and the store epoch,
/// in one transaction; then the deployment's service schema.
fn migrate(server: &Server, dir: &Path, migrations: &[String]) {
    let mut sql = String::from("BEGIN;\n");
    for (i, ddl) in migrations.iter().enumerate() {
        sql.push_str(ddl);
        sql.push_str(&format!(
            "\nINSERT INTO td_mta.schema_migrations (version, checksum, store_epoch) \
             VALUES ({}, '\\x{}', '\\x{}');\n",
            i + 1,
            hex(&td_db::checksum::sha256(ddl.as_bytes())),
            hex(&EPOCH)
        ));
    }
    sql.push_str("COMMIT;\n");
    server.batch(&sql);
    server.batch(&read(dir, "postgres_service_materials.sql"));
}

fn run_convert(server: &Server, out: &Path) -> Result<convert::Converted, (Error, Vec<String>)> {
    run_convert_lines(server, out).map(|(c, _)| c)
}

type Lines = Vec<String>;

fn run_convert_lines(
    server: &Server,
    out: &Path,
) -> Result<(convert::Converted, Lines), (Error, Lines)> {
    let mut lines = Vec::new();
    match convert::convert(&server.login(), out, 1 << 30, &mut |a| {
        lines.push(a.to_string())
    }) {
        Ok(c) => Ok((c, lines)),
        Err(e) => Err((e, lines)),
    }
}

fn import(export: &Path, store: &Path) -> td_db_server::logical::Imported {
    let (size, log) = td_db_server::logical::ImportOptions::default_size();
    td_db_server::logical::import(
        &td_db_server::logical::ImportOptions {
            input: export,
            store,
            schema: None,
            schema_path: None,
            drop: "",
            size,
            log,
        },
        &mut |_| true,
    )
    .unwrap()
}

fn run_compare(server: &Server, store: &Path) -> (Result<compare::Compared, Error>, Vec<String>) {
    let mut lines = Vec::new();
    let r = compare::compare(&server.login(), store, 1 << 30, &mut |a| {
        lines.push(a.to_string())
    });
    (r, lines)
}

#[test]
#[ignore = "needs PostgreSQL 17 on PATH; pg2db-integration runs it"]
fn real_postgres_converts_imports_and_compares() {
    let dir = sources();
    let migrations = migrations(&dir);
    pins(&dir, &migrations);
    let server = Server::start();
    migrate(&server, &dir, &migrations);
    server.batch(SEED);
    let work = td_fs::TempDir::new("td-mta-pg2db-work").unwrap();
    let (one, two) = (work.path().join("one.tdx"), work.path().join("two.tdx"));

    // Convert twice: the same snapshot state, the same bytes.
    let first = run_convert(&server, &one).unwrap_or_else(|(e, l)| panic!("{e}: {l:#?}"));
    let second = run_convert(&server, &two).unwrap_or_else(|(e, l)| panic!("{e}: {l:#?}"));
    let (a, b) = (std::fs::read(&one).unwrap(), std::fs::read(&two).unwrap());
    assert!(a == b, "two conversions of one state differ");
    assert_eq!(first.encoded.sha256, second.encoded.sha256);
    assert_eq!(first.encoded.counts.tables, 64);
    assert_eq!(first.encoded.counts.rows, 79);
    // Nine contents: a body of two chunks, the empty body (and empty
    // blob_search fields and material), one body in two accounts, ...
    assert_eq!(first.encoded.counts.blobs, 9);
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&one).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // A fenced PostgreSQL claim cannot be retried after cutover.
    // Its receipt changes no exported state.
    server.batch(
        "INSERT INTO td_mta.route_owner_receipts \
         SELECT id, id, pg_catalog.sha256(id), '\\x0000000000000001', 1, 30001 \
         FROM td_mta.accounts",
    );
    let third = run_convert(&server, &work.path().join("three.tdx"))
        .unwrap_or_else(|(e, l)| panic!("{e}: {l:#?}"));
    assert_eq!(first.encoded.sha256, third.encoded.sha256);

    // td-db's own reader: every frame, link, digest and the ledger.
    let summary = td_db_server::logical::verify_export(&one).unwrap();
    assert_eq!(summary.header.state, first.header.state);
    assert_eq!(summary.sha256, first.encoded.sha256);

    // Import: the store's state is the export's.
    let store = work.path().join("store");
    let imported = import(&one, &store);
    assert_eq!(imported.summary.header.state, first.header.state);
    assert_eq!(imported.summary.counts.rows, 79);

    // compare: every table value by value, the counters against
    // MAILBOXES' aggregate.
    let (r, lines) = run_compare(&server, &store);
    let done = r.unwrap_or_else(|e| panic!("{e}: {lines:#?}"));
    assert_eq!(done.tables, 64);
    assert_eq!(done.rows, 79);
    assert_eq!(done.counters, 3);
    assert!(lines.iter().any(|l| l == "mailbox_counts: 3 rows the same"));
    assert!(lines
        .iter()
        .any(|l| l == "mailbox_threads: 5 rows the same"));

    // A membership gone from PostgreSQL: the first table differing is
    // the counters, before memberships itself.
    server.batch(
        "DELETE FROM td_mta.memberships WHERE email_id = \
         '\\x30000000000000000000000000000004'",
    );
    let (r, lines) = run_compare(&server, &store);
    assert!(matches!(r, Err(Error::Differs)), "{r:?}: {lines:#?}");
    let first_difference = lines.iter().find(|l| !l.contains("the same")).unwrap();
    assert!(
        first_difference.starts_with("mailbox_counts: row 2: column 3:"),
        "{lines:#?}"
    );

    // A body's chunk changed in place, its length kept: the body no
    // longer hashes to blobs.digest, and convert refuses, leaving no
    // export behind.
    server.batch(
        "UPDATE td_mta.blob_chunks SET bytes = pg_catalog.convert_to('0123456788', 'UTF8') \
         WHERE blob_id = '\\xb1000000000000000000000000000001' AND ordinal = 1",
    );
    let corrupt = work.path().join("corrupt.tdx");
    let (e, _) = run_convert(&server, &corrupt).unwrap_err();
    assert!(
        matches!(e, Error::Blob("blobs", m, 1) if m.contains("corruption")),
        "{e}"
    );
    assert!(!corrupt.exists());
    server.batch(
        "UPDATE td_mta.blob_chunks SET bytes = pg_catalog.convert_to('0123456789', 'UTF8') \
         WHERE blob_id = '\\xb1000000000000000000000000000001' AND ordinal = 1",
    );
    let repaired = run_convert(&server, &corrupt).unwrap_or_else(|(e, l)| panic!("{e}: {l:#?}"));

    // Without the deployment's service schema its two tables convert
    // empty, and convert says so.
    server.batch("DROP SCHEMA td_mta_service CASCADE");
    let bare = work.path().join("bare.tdx");
    let (converted, lines) = match run_convert_lines(&server, &bare) {
        Ok(c) => c,
        Err((e, l)) => panic!("{e}: {l:#?}"),
    };
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("td_mta_service is absent")),
        "{lines:#?}"
    );
    assert!(lines.iter().any(|l| l == "material_bindings: 0 rows"));
    assert!(lines.iter().any(|l| l == "certificate_bindings: 0 rows"));
    // Two material bindings and one certificate binding fewer.
    assert_eq!(
        converted.encoded.counts.rows,
        repaired.encoded.counts.rows - 3
    );
    // compare too reads the absent schema's tables as empty.
    let bare_store = work.path().join("bare-store");
    import(&bare, &bare_store);
    let (r, lines) = run_compare(&server, &bare_store);
    let done = r.unwrap_or_else(|e| panic!("{e}: {lines:#?}"));
    assert_eq!(done.tables, 64);
    assert_eq!(done.rows, converted.encoded.counts.rows);
    assert!(lines
        .iter()
        .any(|l| l == "material_bindings: 0 rows the same"));

    // A service schema present without its tables is incomplete, not
    // absent; a table of no columns is a table the mapping must know.
    for (make, unmake) in [
        (
            "ALTER TABLE td_mta.route_owner_receipts ADD COLUMN extra bigint",
            "ALTER TABLE td_mta.route_owner_receipts DROP COLUMN extra",
        ),
        (
            "ALTER TABLE td_mta.route_owner_receipts ALTER COLUMN claimed_at TYPE numeric",
            "ALTER TABLE td_mta.route_owner_receipts ALTER COLUMN claimed_at TYPE bigint USING claimed_at::bigint",
        ),
        ("CREATE SCHEMA td_mta_service", "DROP SCHEMA td_mta_service"),
        ("CREATE TABLE td_mta.stray ()", "DROP TABLE td_mta.stray"),
    ] {
        server.batch(make);
        let refused = work.path().join("refused.tdx");
        let (e, _) = run_convert(&server, &refused).unwrap_err();
        assert!(matches!(e, Error::Schema(_)), "{make}: {e}");
        assert!(!refused.exists());
        server.batch(unmake);
    }

    // A store at another version is refused before anything is read.
    server.batch("DELETE FROM td_mta.schema_migrations WHERE version = 46");
    let older = work.path().join("older.tdx");
    let (e, _) = run_convert(&server, &older).unwrap_err();
    assert!(matches!(e, Error::Schema(_)), "{e}");
    assert!(!older.exists());
}
