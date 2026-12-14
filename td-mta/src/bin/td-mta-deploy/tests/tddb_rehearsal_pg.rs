//! The rehearsal's steps against a disposable PostgreSQL 17 cluster made
//! by td-mta's own `initialize`, with the td-db tools the
//! postgres-integration step builds and names in
//! `TD_MTA_TEST_TDDB_SERVER` and `TD_MTA_TEST_PG2DB`: the scratch copy's
//! HBA and ident map, the rehearsal login, and each tool's real report
//! read as the job reads it.
#![allow(clippy::unwrap_used)]
use super::*;
use crate::postgres_fixture::{checked, run, wait, PgTools};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::Command;

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
const PASSWORD: &str = "td-mta-rehearsal-fixture-0123456789";

/// The tools run as this user, with no sandbox; the job's own sandbox
/// and file limits are systemd's, which no unit test reaches.
struct Direct<'a> {
    pg: &'a PgTools,
    tools: &'a [(&'static str, PathBuf)],
    socket_dir: &'a Path,
    ran: Vec<String>,
}

impl Runner for Direct<'_> {
    fn tool(
        &mut self,
        step: &str,
        program: &str,
        args: &[&OsStr],
        _limit: u64,
        _timeout: Duration,
    ) -> R<String> {
        self.ran.push(step.into());
        let (_, path) = self
            .tools
            .iter()
            .find(|(name, _)| *name == program)
            .ok_or("an unknown tool")?;
        let output = Command::new(path).args(args).output()?;
        let mut text = String::from_utf8(output.stdout)?;
        text.push_str(std::str::from_utf8(&output.stderr)?);
        if !output.status.success() {
            return Err(format!("{step}: {}\n{text}", output.status).into());
        }
        Ok(text)
    }

    fn dump(&mut self, out: &Path, _limit: u64) -> R<()> {
        self.ran.push("dump".into());
        checked(
            self.pg
                .cmd("pg_dump")
                .args(["--format=custom", "-w", "-h"])
                .arg(self.socket_dir)
                .args(["-p", "35432", "-U", "setup_admin", "-d", "td_mta", "-f"])
                .arg(out),
        )
        .map(|_| ())
    }

    /// Room enough: the space rules are unit-tested; this case proves
    /// the tools and their reports.
    fn free(&mut self) -> R<u64> {
        Ok(64 * GIB)
    }
}

/// Two accounts and their blobs, from td-mta-pg2db's own seed: a body
/// of two chunks, an empty body and one content in both accounts.
const SEED: &str = r#"INSERT INTO td_mta.accounts VALUES
    ('\x0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a', '\x0000000000000009', '\x0000000000000001'),
    ('\x0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b', '\x0000000000000002', '\x0000000000000000');
INSERT INTO td_mta.account_usage VALUES
    ('\x0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a', 65561, 3, 0, 0, 0),
    ('\x0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b', 15, 1, 15, 0, 0);
INSERT INTO td_mta.blob_ids VALUES
    ('\x0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a', '\xb1000000000000000000000000000001'),
    ('\x0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a', '\xb2000000000000000000000000000002'),
    ('\x0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a', '\xb3000000000000000000000000000003'),
    ('\x0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b', '\xb4000000000000000000000000000004');
INSERT INTO td_mta.blob_chunks VALUES
    ('\x0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a', '\xb1000000000000000000000000000001', 0,
     pg_catalog.convert_to(pg_catalog.repeat('a', 65536), 'UTF8')),
    ('\x0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a', '\xb1000000000000000000000000000001', 1,
     pg_catalog.convert_to('0123456789', 'UTF8')),
    ('\x0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a', '\xb3000000000000000000000000000003', 0,
     pg_catalog.convert_to('Subject: same\r\n', 'UTF8')),
    ('\x0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b', '\xb4000000000000000000000000000004', 0,
     pg_catalog.convert_to('Subject: same\r\n', 'UTF8'));
INSERT INTO td_mta.blobs (account, id, length, digest, created_at, changed, chunk_count)
SELECT b.account, b.id, pg_catalog.octet_length(b.body), pg_catalog.sha256(b.body), 1700000000000,
    '\x0000000000000001', (pg_catalog.octet_length(b.body) + 65535) / 65536
FROM (SELECT i.account, i.id,
        coalesce((SELECT pg_catalog.string_agg(c.bytes, ''::bytea ORDER BY c.ordinal)
            FROM td_mta.blob_chunks c WHERE c.account = i.account AND c.blob_id = i.id), ''::bytea)
            AS body
    FROM td_mta.blob_ids i) b;
"#;

fn psql(pg: &PgTools, socket: &Path, sql: &str) -> R<String> {
    checked(
        pg.cmd("psql")
            .args(["-XwqAt", "-v", "ON_ERROR_STOP=1", "-h"])
            .arg(socket)
            .args([
                "-p",
                "35432",
                "-U",
                "setup_admin",
                "-d",
                "td_mta",
                "-c",
                sql,
            ]),
    )
}

#[test]
#[ignore = "requires PostgreSQL 17 and the td-db tools the postgres-integration step builds"]
fn real_postgres_rehearsal_converts_imports_verifies_and_compares() -> R<()> {
    let mut tools = Vec::new();
    for (program, key) in [
        ("td-db-server", "TD_MTA_TEST_TDDB_SERVER"),
        ("td-mta-pg2db", "TD_MTA_TEST_PG2DB"),
    ] {
        let path = std::env::var_os(key).ok_or_else(|| format!("{key} must name {program}"))?;
        tools.push((program, PathBuf::from(path)));
    }
    let pg = PgTools::new()?;
    // Socket addresses stay below sockaddr_un's limit in /tmp; the
    // stores go in the test's own temporary directory.
    let sockets = td_fs::TempDir::new_in(Path::new("/tmp"), "tdreh")?;
    let socket = sockets.path().join("s");
    // td-mta's own connection admits only a private socket directory.
    fs::DirBuilder::new().mode(0o700).create(&socket)?;
    let work = td_fs::TempDir::new("tddb-rehearsal-pg")?;
    let data = work.path().join("data");
    let scratch = work.path().join("scratch");
    // The tools' directory is the job's 0700 scratch.
    fs::DirBuilder::new().mode(0o700).create(&scratch)?;
    let password_file = work.path().join("password");
    fs::write(&password_file, PASSWORD)?;
    checked(
        pg.cmd("initdb")
            .arg("-D")
            .arg(&data)
            .args([
                "--no-sync",
                "--no-locale",
                "-E",
                "UTF8",
                "-U",
                "setup_admin",
            ])
            .args(["--auth-local=scram-sha-256", "--auth-host=reject"])
            .arg(format!("--pwfile={}", password_file.display())),
    )?;
    let _server = run(
        pg.cmd("postgres")
            .arg("-D")
            .arg(&data)
            .args(["-p", "35432", "-c", "listen_addresses="])
            .args(["-c", "unix_socket_permissions=0600", "-k"])
            .arg(&socket),
        &work.path().join("postgres.log"),
    )?;
    let with_password = |sql: &str| {
        checked(
            pg.cmd("psql")
                .env("PGPASSWORD", PASSWORD)
                .args(["-XqAt", "-v", "ON_ERROR_STOP=1", "-h"])
                .arg(&socket)
                .args([
                    "-p",
                    "35432",
                    "-U",
                    "setup_admin",
                    "-d",
                    "postgres",
                    "-c",
                    sql,
                ]),
        )
    };
    wait("PostgreSQL startup", || with_password("SELECT 1").is_ok())?;
    // As production setup makes it: no CONNECT for PUBLIC.
    with_password("CREATE DATABASE td_mta")?;
    with_password("REVOKE ALL ON DATABASE td_mta FROM PUBLIC")?;
    let socket_file = socket.join(".s.PGSQL.35432");
    td_mta::storage::schema::initialize(
        &td_mta::storage::probe::Request {
            socket: td_fs::SocketPath::new(&socket_file)?,
            mode: td_mta::storage::probe::Mode::Preparation,
            user: "setup_admin",
            database: "td_mta",
            password: PASSWORD.as_bytes(),
        },
        Instant::now() + Duration::from_secs(10),
    )
    .map_err(|e| format!("initialize: {e:?}"))?;

    // The scratch copy's own rules: this user is its peer superuser.
    let user = checked(Command::new("id").arg("-un"))?;
    fs::write(data.join("pg_hba.conf"), HBA)?;
    fs::write(
        data.join("pg_ident.conf"),
        format!("trial {user} setup_admin\n"),
    )?;
    with_password("SELECT pg_reload_conf()")?;
    wait("the scratch HBA", || psql(&pg, &socket, "SELECT 1").is_ok())?;
    // Rows and blobs for the conversion to carry.
    psql(&pg, &socket, SEED)?;
    let hex = "00112233445566778899aabbccddeeff";
    psql(&pg, &socket, &login_sql(&UNLIMITED, hex)?)?;
    // The login reaches the mail database alone, by its password.
    let login = |database: &str, password: &str| {
        checked(
            pg.cmd("psql")
                .env("PGPASSWORD", password)
                .args(["-XqAt", "-h"])
                .arg(&socket)
                .args(["-p", "35432", "-U", LOGIN, "-d", database, "-c", "SELECT 1"]),
        )
    };
    assert_eq!(login("td_mta", hex)?, "1");
    let other = login("postgres", hex).unwrap_err().to_string();
    assert!(other.contains("no pg_hba.conf entry"), "{other}");
    let wrong = login("td_mta", PASSWORD).unwrap_err().to_string();
    assert!(wrong.contains("password authentication failed"), "{wrong}");
    let login_password = work.path().join("rehearsal-password");
    fs::write(&login_password, hex)?;

    let mut runner = Direct {
        pg: &pg,
        tools: &tools,
        socket_dir: &socket,
        ran: Vec::new(),
    };
    let layout = Layout {
        scratch: &scratch,
        tools: &scratch,
        socket: &socket_file,
        password: &login_password,
    };
    let mut report = Rehearsal::default();
    let mut seen = Vec::new();
    rehearse(&UNLIMITED, &mut runner, &layout, &mut report, &mut |r| {
        seen.push(r.steps.len());
        Ok(())
    })?;
    assert_eq!(
        runner.ran,
        [
            "dump",
            "convert",
            "verify-export",
            "import",
            "verify",
            "compare"
        ]
    );
    assert_eq!(seen, [1, 2, 3, 4, 5, 6]);
    assert!(report.dump > 0 && report.export > 0, "{report:?}");
    assert!(
        report.store >= store_size(report.export).unwrap(),
        "{report:?}"
    );
    assert!(
        report.store_used > 0 && report.store_used <= report.store,
        "{report:?}"
    );
    assert!(report.tables > 0, "{report:?}");
    assert!(report.rows > 0 && report.blobs > 0, "{report:?}");
    assert_eq!(report.state.len(), 64);
    assert!(!scratch.join("td_mta.dump").exists());
    let (steps, sizes) = report.json(&UNLIMITED)?;
    assert_eq!(steps.as_array().map(|s| s.len()), Some(6));
    assert_eq!(
        sizes.get("state").and_then(Json::as_str),
        Some(report.state.as_str())
    );

    // A difference stops the rehearsal at compare: the copy changed
    // after its export.
    fs::remove_file(scratch.join("export"))?;
    fs::remove_file(scratch.join("mail.store"))?;
    let mut report = Rehearsal::default();
    let mut changed = Direct {
        pg: &pg,
        tools: &tools,
        socket_dir: &socket,
        ran: Vec::new(),
    };
    let mut after_verify = |r: &Rehearsal| -> R<()> {
        if r.steps.len() == 5 {
            psql(
                &pg,
                &socket,
                "INSERT INTO td_mta.accounts VALUES (decode('00112233445566778899aabbccddeeff', 'hex'), \
                 decode('0000000000000001', 'hex'), decode('0000000000000000', 'hex'))",
            )
            .map(|_| ())
        } else {
            Ok(())
        }
    };
    let error = rehearse(
        &UNLIMITED,
        &mut changed,
        &layout,
        &mut report,
        &mut after_verify,
    )
    .unwrap_err()
    .to_string();
    // td-mta-pg2db exits non-zero on a difference, which the job's
    // sandbox reports as the step's failure.
    assert!(error.starts_with("compare: "), "{error}");
    assert!(
        error.contains("the store differs from PostgreSQL"),
        "{error}"
    );
    // accounts itself differs: compare names its first difference there.
    assert!(
        error
            .lines()
            .any(|l| l.starts_with("accounts: ") && !l.ends_with(" rows the same")),
        "{error}"
    );
    assert_eq!(changed.ran.last().map(String::as_str), Some("compare"));
    assert_eq!(report.steps.len(), 5);
    Ok(())
}
