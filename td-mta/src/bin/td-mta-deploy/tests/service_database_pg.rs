//! Exercise the production provisioning commands, HBA overlay and scoped SQL on PostgreSQL 17.
use super::{add_hba, create_logins, grant_sql, hba_rules, private_hba, Passwords, ROLES};
use crate::{
    common::{random_hex_in, Host},
    postgres_fixture::{checked, run, wait, PgTools},
    R,
};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
};

const PLAN: &str = r#"{
    "frontend":{"mail":"SELECT, UPDATE (label)"},
    "receive":{"mail":"INSERT"},
    "relay":{"mail":"SELECT (id,label)"},
    "migadu":{"mail":"SELECT (id)"},
    "acme":{"certificates":"SELECT, INSERT, UPDATE (der)"}
}"#;

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
#[test]
fn a_partial_grant_transaction_never_escapes_a_refused_reservation() -> R<()> {
    let plan = td_json::parse(PLAN)?;
    let expected = grant_sql(&UNLIMITED, &plan)?;
    for attempts in 0..64 {
        match grant_sql(&td_alloc::Alloc::new(attempts), &plan) {
            Ok(sql) => {
                assert!(attempts > 0 && sql.starts_with("BEGIN;") && sql.ends_with("COMMIT;\n"));
                assert_eq!(sql, expected);
                return Ok(());
            }
            Err(error) => assert!(crate::common::allocation_error(&*error)),
        }
    }
    Err("grant transaction never fit".into())
}

const PORT: &str = "35432";

struct Fixture {
    tools: PgTools,
    socket: PathBuf,
    admin: String,
}

impl Fixture {
    fn query(&self, database: &str, role: &str, password: &str, sql: &str) -> Command {
        let mut cmd = self.tools.cmd("psql");
        cmd.env("PGHOST", &self.socket)
            .env("PGPASSWORD", password)
            .args([
                "-XwqAt",
                "-p",
                PORT,
                "-d",
                database,
                "-U",
                role,
                "-v",
                "ON_ERROR_STOP=1",
                "-c",
                sql,
            ]);
        cmd
    }

    fn owner(&self, sql: &str) -> Command {
        self.query("td_mta", "fixture_owner", &self.admin, sql)
    }

    fn service(&self, values: &Passwords, role: &str, sql: &str) -> R<Command> {
        Ok(self.query(
            "td_mta",
            &format!("td_mta_{role}"),
            values.get(role).ok_or("role")?,
            sql,
        ))
    }
}

fn denied(output: Output, expected: &str) {
    assert!(!output.status.success(), "query unexpectedly succeeded");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(expected),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn candidate_hba_preserves_metadata_and_other_rules_on_reapplication() -> R<()> {
    let root = td_fs::TempDir::new("mta-hba")?;
    let path = root.path().join("pg_hba.conf");
    let original = "local all fixture_owner scram-sha-256\nhost all all 127.0.0.1/32 reject\n";
    fs::write(&path, original)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
    let before = fs::metadata(&path)?;
    let mut published = false;
    for attempts in 0..64 {
        match add_hba(&td_alloc::Alloc::new(attempts), &path) {
            Err(error) => {
                assert!(crate::common::allocation_error(&*error), "{error}");
                assert_eq!(fs::read_to_string(&path)?, original);
                assert_eq!(fs::metadata(&path)?.ino(), before.ino());
                assert_eq!(fs::read_dir(root.path())?.count(), 1);
            }
            Ok(()) => {
                assert!(attempts > 1);
                published = true;
                break;
            }
        }
    }
    assert!(published);
    let installed = fs::metadata(&path)?;
    assert_eq!(
        (installed.mode(), installed.uid(), installed.gid()),
        (before.mode(), before.uid(), before.gid())
    );
    let expected = format!("{}{original}", hba_rules(&UNLIMITED)?);
    assert_eq!(fs::read_to_string(&path)?, expected);
    add_hba(&UNLIMITED, &path)?;
    assert_eq!(fs::metadata(&path)?.ino(), installed.ino());
    assert_eq!(fs::read_to_string(&path)?, expected);
    Ok(())
}

fn conninfo_path(path: &Path) -> R<String> {
    let path = path.to_str().ok_or("non-UTF-8 fixture path")?;
    Ok(format!(
        "'{}'",
        path.replace('\\', "\\\\").replace('\'', "\\'")
    ))
}

#[test]
#[ignore = "requires PostgreSQL 17 tools as a non-root process"]
fn real_postgres_provisions_five_scram_roles_and_atomically_replaces_grants() -> R<()> {
    if fs::File::open("/dev/tty").is_ok() {
        // Production refuses a terminal; the integration leg starts each
        // case in its own session.
        return Err("run detached: td-builder gate-crates crypto-cargo \
                    postgres-integration --manifest-path td-mta/Cargo.toml"
            .into());
    }
    let tools = PgTools::new()?;
    let psql = tools.bin.join("psql");
    // Keep the socket address below Linux's sockaddr_un limit.
    let temp = td_fs::TempDir::new_in(Path::new("/tmp"), "mta-scram")?;
    let root = temp.path();
    let data = root.join("pgdata");
    let passfile = root.join("pgpass");
    let initpass = root.join("initpass");
    let fixture = Fixture {
        tools,
        socket: root.join("s"),
        admin: random_hex_in(&crate::tests::UNLIMITED, 32)?,
    };
    fs::create_dir(&fixture.socket)?;
    fs::set_permissions(&fixture.socket, fs::Permissions::from_mode(0o750))?;
    fs::write(&initpass, &fixture.admin)?;
    fs::set_permissions(&initpass, fs::Permissions::from_mode(0o600))?;
    checked(
        fixture
            .tools
            .cmd("initdb")
            .args(["--no-sync", "--no-locale", "-E", "UTF8", "-D"])
            .arg(&data)
            .args(["-U", "fixture_owner", "--auth=scram-sha-256", "--pwfile"])
            .arg(&initpass),
    )?;
    fs::remove_file(initpass)?;
    let persistent = data.join("pg_hba.conf");
    fs::write(
        &persistent,
        "local all fixture_owner scram-sha-256\nhost all all 127.0.0.1/32 reject\n",
    )?;
    add_hba(&UNLIMITED, &persistent)?;
    let overlay = root.join("candidate-hba");
    fs::write(&overlay, private_hba(&UNLIMITED, &persistent)?)?;
    let _server = run(
        fixture.tools.cmd("postgres").arg("-D").arg(&data).args([
            "-p",
            PORT,
            "-c",
            "listen_addresses=",
            "-c",
            &format!("unix_socket_directories={}", fixture.socket.display()),
            "-c",
            "unix_socket_permissions=0660",
            "-c",
            "ssl=off",
            "-c",
            "log_statement=all",
            "-c",
            &format!("hba_file={}", overlay.display()),
        ]),
        &root.join("server.log"),
    )?;
    wait("socket startup", || {
        checked(&mut fixture.query("postgres", "fixture_owner", &fixture.admin, "SELECT 1")).is_ok()
    })?;
    checked(&mut fixture.query(
        "postgres",
        "fixture_owner",
        &fixture.admin,
        "CREATE DATABASE td_mta",
    ))?;
    checked(&mut fixture.owner(
        "REVOKE ALL ON DATABASE td_mta FROM PUBLIC;
        CREATE SCHEMA td_mta;
        CREATE TABLE td_mta.mail(id integer,label text,body text);
        CREATE TABLE td_mta.certificates(id integer,der bytea);
        CREATE SCHEMA td_mta_service;
        CREATE VIEW td_mta_service.materials AS SELECT 1 AS value;
        CREATE VIEW td_mta_service.material_chunks AS SELECT 1 AS value;
        CREATE VIEW td_mta_service.active_certificates AS SELECT 1 AS value;",
    ))?;
    fs::write(
        &passfile,
        format!(
            "{}:{PORT}:*:fixture_owner:{}\n",
            fixture.socket.display(),
            fixture.admin
        ),
    )?;
    fs::set_permissions(&passfile, fs::Permissions::from_mode(0o600))?;
    let conn = format!(
        "dbname=td_mta host={} port={PORT} passfile={}",
        conninfo_path(&fixture.socket)?,
        conninfo_path(&passfile)?
    );
    let values = Passwords::new(&UNLIMITED)?;
    let args = [
        "-Xwq",
        "-v",
        "ON_ERROR_STOP=1",
        "-U",
        "fixture_owner",
        "-d",
        &conn,
    ];
    // Verify the exact administrative connection before testing a DDL failure.
    checked(
        Host::default()
            .cmd(&psql)
            .args(args)
            .args(["-c", "SELECT 1"]),
    )?;
    checked(&mut fixture.owner("CREATE ROLE td_mta_acme"))?;
    assert!(create_logins(&Host::default(), &psql, &args, &values).is_err());
    assert_eq!(
        checked(&mut fixture.owner("SELECT rolname FROM pg_roles WHERE rolname LIKE 'td_mta_%'"))?,
        "td_mta_acme"
    );
    checked(&mut fixture.owner("DROP ROLE td_mta_acme"))?;
    // All ten password prompts use the same detached psql child and private stdin.
    create_logins(&Host::default(), &psql, &args, &values)?;
    let log = fs::read_to_string(root.join("server.log"))?;
    assert!(log.contains("CREATE ROLE td_mta_relay"));
    for &role in ROLES {
        assert!(
            !log.contains(values.get(role).ok_or("role password")?),
            "plaintext password in SQL log"
        );
    }
    assert_eq!(checked(&mut fixture.owner("SELECT count(*) FROM pg_authid WHERE rolname LIKE 'td_mta_%'
        AND rolcanlogin AND NOT (rolsuper OR rolcreatedb OR rolcreaterole OR rolinherit OR rolreplication OR rolbypassrls)
        AND rolpassword LIKE 'SCRAM-SHA-256$%'"))?, "5");
    let plan = td_json::parse(PLAN)?;
    checked(&mut fixture.owner(&grant_sql(&UNLIMITED, &plan)?))?;
    for (role, neighbor) in ROLES.iter().zip(ROLES.iter().cycle().skip(1)) {
        let login = format!("td_mta_{role}");
        assert_eq!(
            checked(&mut fixture.service(&values, role, "SELECT current_user")?)?,
            login
        );
        denied(
            fixture
                .query(
                    "td_mta",
                    &login,
                    values.get(neighbor).ok_or("neighbor password")?,
                    "SELECT 1",
                )
                .output()?,
            "password authentication failed",
        );
        let query = fixture
            .service(&values, role, "SELECT value FROM td_mta_service.materials")?
            .output()?;
        if *role == "acme" {
            denied(query, "permission denied");
        } else {
            assert!(query.status.success());
        }
    }
    // Each login reaches only its own database through the socket.
    denied(
        fixture
            .query(
                "postgres",
                "td_mta_receive",
                values.get("receive").ok_or("role")?,
                "SELECT 1",
            )
            .output()?,
        "no pg_hba.conf entry",
    );
    checked(&mut fixture.service(
        &values,
        "receive",
        "INSERT INTO td_mta.mail VALUES(1,'a','immutable')",
    )?)?;
    denied(
        fixture
            .service(&values, "receive", "SELECT body FROM td_mta.mail")?
            .output()?,
        "permission denied",
    );
    checked(&mut fixture.service(&values, "frontend", "UPDATE td_mta.mail SET label='b'")?)?;
    assert_eq!(
        checked(&mut fixture.service(&values, "relay", "SELECT id,label FROM td_mta.mail")?)?,
        "1|b"
    );
    denied(
        fixture
            .service(&values, "migadu", "SELECT label FROM td_mta.mail")?
            .output()?,
        "permission denied",
    );
    checked(&mut fixture.service(
        &values,
        "acme",
        "INSERT INTO td_mta.certificates VALUES(1,NULL); UPDATE td_mta.certificates SET der='test'",
    )?)?;

    let bad = td_json::parse(
        &PLAN
            .replace("SELECT, UPDATE (label)", "DELETE")
            .replace("certificates", "missing_table"),
    )?;
    denied(
        fixture.owner(&grant_sql(&UNLIMITED, &bad)?).output()?,
        "does not exist",
    );
    checked(&mut fixture.service(&values, "frontend", "UPDATE td_mta.mail SET label='c'")?)?;
    denied(
        fixture
            .service(&values, "frontend", "DELETE FROM td_mta.mail")?
            .output()?,
        "permission denied",
    );
    checked(&mut fixture.owner("GRANT UPDATE (body) ON td_mta.mail TO td_mta_frontend"))?;
    checked(&mut fixture.owner(&grant_sql(&UNLIMITED, &plan)?))?;
    denied(
        fixture
            .service(
                &values,
                "frontend",
                "UPDATE td_mta.mail SET body='forbidden'",
            )?
            .output()?,
        "permission denied",
    );
    assert_eq!(
        checked(&mut fixture.service(&values, "frontend", "SELECT body FROM td_mta.mail")?)?,
        "immutable"
    );
    Ok(())
}
