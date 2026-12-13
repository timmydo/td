#![forbid(unsafe_code)]
//! td-mta-pg2db: convert td-mta's PostgreSQL store into a td-db
//! logical export, and compare an imported store with PostgreSQL
//! (DESIGN.md).

use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::ExitCode;
use td_mta_pg2db::source::Login;
use td_mta_pg2db::{compare, convert, Error};

const USAGE: &str = "usage:
  td-mta-pg2db convert --socket FILE --user NAME --database NAME --password-file FILE
                       --out FILE [--memory MIB]
  td-mta-pg2db compare --socket FILE --user NAME --database NAME --password-file FILE
                       --store FILE [--memory MIB]

convert reads one snapshot of td-mta's PostgreSQL store, which must be at
exactly the schema version td-mta-schema maps, and writes a td-db logical
export to a new file (td-db-server import builds a store from it).
compare reads the store, which no server serves, back through td-db's
exporter and compares every table with PostgreSQL value by value, and
the mailbox counters with PostgreSQL's own aggregate. --socket names the
PostgreSQL socket file itself (.s.PGSQL.5432); the login is SCRAM.";

/// A password file's bytes at most.
const PASSWORD_MAX: usize = 4096;

struct Args {
    command: OsString,
    socket: Option<OsString>,
    user: Option<OsString>,
    database: Option<OsString>,
    password_file: Option<OsString>,
    out: Option<OsString>,
    store: Option<OsString>,
    memory: Option<usize>,
}

fn parse() -> Result<Args, &'static str> {
    let mut it = std::env::args_os().skip(1);
    let command = it.next().ok_or("a command")?;
    let mut a = Args {
        command,
        socket: None,
        user: None,
        database: None,
        password_file: None,
        out: None,
        store: None,
        memory: None,
    };
    while let Some(flag) = it.next() {
        let value = it.next().ok_or("a flag without its value")?;
        let slot = match flag.to_str() {
            Some("--socket") => &mut a.socket,
            Some("--user") => &mut a.user,
            Some("--database") => &mut a.database,
            Some("--password-file") => &mut a.password_file,
            Some("--out") => &mut a.out,
            Some("--store") => &mut a.store,
            Some("--memory") => {
                if a.memory.is_some() {
                    return Err("a flag given twice");
                }
                let mib: usize = value
                    .to_str()
                    .and_then(|v| v.parse().ok())
                    .ok_or("--memory takes a count of MiB")?;
                a.memory = Some(mib.checked_mul(1 << 20).ok_or("--memory too large")?);
                continue;
            }
            _ => return Err("an unknown flag"),
        };
        if slot.is_some() {
            return Err("a flag given twice");
        }
        *slot = Some(value);
    }
    Ok(a)
}

fn text<'a>(v: &'a Option<OsString>, what: &'static str) -> Result<&'a str, &'static str> {
    v.as_deref()
        .ok_or(what)?
        .to_str()
        .ok_or("a value that is not UTF-8")
}

fn main() -> ExitCode {
    let args = match parse() {
        Ok(a) => a,
        Err(m) => {
            eprintln!("td-mta-pg2db: {m}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Fail::Usage(m)) => {
            eprintln!("td-mta-pg2db: {m}\n{USAGE}");
            ExitCode::from(2)
        }
        Err(Fail::Run(e)) => {
            eprintln!("td-mta-pg2db: {e}");
            ExitCode::FAILURE
        }
    }
}

enum Fail {
    Usage(&'static str),
    Run(Error),
}

impl From<&'static str> for Fail {
    fn from(m: &'static str) -> Self {
        Fail::Usage(m)
    }
}

impl From<Error> for Fail {
    fn from(e: Error) -> Self {
        match e {
            Error::Argument(m) => Fail::Usage(m),
            e => Fail::Run(e),
        }
    }
}

/// A command and the file it names.
enum Command<'a> {
    Convert(&'a Path),
    Compare(&'a Path),
}

/// The command and its own flags, checked before any file is read.
fn command(a: &Args) -> Result<Command<'_>, Fail> {
    match a.command.to_str() {
        Some("convert") => {
            if a.store.is_some() {
                return Err(Fail::Usage("convert takes no --store"));
            }
            Ok(Command::Convert(Path::new(
                a.out.as_deref().ok_or("--out")?,
            )))
        }
        Some("compare") => {
            if a.out.is_some() {
                return Err(Fail::Usage("compare takes no --out"));
            }
            Ok(Command::Compare(Path::new(
                a.store.as_deref().ok_or("--store")?,
            )))
        }
        _ => Err(Fail::Usage("an unknown command")),
    }
}

fn run(a: &Args) -> Result<(), Fail> {
    let cmd = command(a)?;
    let socket = Path::new(a.socket.as_deref().ok_or("--socket")?);
    let user = text(&a.user, "--user")?;
    let database = text(&a.database, "--database")?;
    let pw_path = Path::new(a.password_file.as_deref().ok_or("--password-file")?);
    // One byte past the bound, so a file of exactly the bound reads whole.
    let mut pw = [0u8; PASSWORD_MAX + 1];
    let pw = read_password(pw_path, &mut pw)?;
    let login = Login {
        socket,
        user,
        database,
        password: pw,
    };
    let memory = a.memory.unwrap_or(convert::DEFAULT_MEMORY);
    let mut line = |args: std::fmt::Arguments<'_>| println!("{args}");
    match cmd {
        Command::Convert(out) => {
            let c = convert::convert(&login, out, memory, &mut line)?;
            let mut hex = [0u8; 64];
            td_db::digest::hex(&c.header.state, &mut hex);
            let state = core::str::from_utf8(&hex).unwrap_or("");
            let mut hex2 = [0u8; 64];
            td_db::digest::hex(&c.encoded.sha256, &mut hex2);
            let sha = core::str::from_utf8(&hex2).unwrap_or("");
            println!(
                "converted: {} tables, {} rows, {} blobs, {} bytes; state {state}; sha256 {sha}",
                c.encoded.counts.tables,
                c.encoded.counts.rows,
                c.encoded.counts.blobs,
                c.encoded.bytes
            );
            Ok(())
        }
        Command::Compare(store) => {
            let c = compare::compare(&login, store, memory, &mut line)?;
            println!(
                "same: {} tables, {} rows, {} mailbox counters compared",
                c.tables, c.rows, c.counters
            );
            Ok(())
        }
    }
}

/// The password file's contents, one trailing newline (`\n` or
/// `\r\n`) dropped, at most [`PASSWORD_MAX`] bytes; `buf` holds one
/// more, to tell a file of the bound from a longer one.
fn read_password<'b>(path: &Path, buf: &'b mut [u8]) -> Result<&'b [u8], Fail> {
    let io = |e: std::io::Error| Fail::Run(Error::Io("read the password file", e.kind()));
    let mut f = std::fs::File::open(path).map_err(io)?;
    let mut n = 0usize;
    while let Some(rest) = buf.get_mut(n..).filter(|r| !r.is_empty()) {
        match f.read(rest) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(io(e)),
        }
    }
    password(buf.get(..n).unwrap_or_default())
}

/// A password file's bytes as the password.
fn password(file: &[u8]) -> Result<&[u8], Fail> {
    if file.len() > PASSWORD_MAX {
        return Err(Fail::Usage("a password file past 4 KiB"));
    }
    Ok(match file.strip_suffix(b"\n") {
        Some(rest) => rest.strip_suffix(b"\r").unwrap_or(rest),
        None => file,
    })
}

#[cfg(test)]
mod tests {
    use super::{password, run, Args, Fail, PASSWORD_MAX};

    /// A command missing its own file is a usage error before the
    /// password file is read: no I/O error for a file never needed.
    #[test]
    fn a_command_is_checked_before_the_password_file_is_read() {
        let some = |s: &str| Some(std::ffi::OsString::from(s));
        let mut a = Args {
            command: "convert".into(),
            socket: some("/nonexistent/.s.PGSQL.5432"),
            user: some("u"),
            database: some("d"),
            password_file: some("/nonexistent/password"),
            out: None,
            store: None,
            memory: None,
        };
        assert!(matches!(run(&a), Err(Fail::Usage("--out"))));
        a.command = "compare".into();
        assert!(matches!(run(&a), Err(Fail::Usage("--store"))));
        a.command = "help".into();
        assert!(matches!(run(&a), Err(Fail::Usage("an unknown command"))));
    }

    #[test]
    fn a_password_file_drops_one_newline_and_holds_its_bound() {
        let ok = |f: &[u8]| password(f).ok().map(<[u8]>::to_vec);
        assert_eq!(ok(b"pw\n"), Some(b"pw".to_vec()));
        assert_eq!(ok(b"pw\r\n"), Some(b"pw".to_vec()));
        assert_eq!(ok(b"pw\n\n"), Some(b"pw\n".to_vec()));
        assert_eq!(ok(b"pw"), Some(b"pw".to_vec()));
        let at = [b'x'; PASSWORD_MAX];
        assert_eq!(ok(&at).map(|p| p.len()), Some(PASSWORD_MAX));
        let past = [b'x'; PASSWORD_MAX + 1];
        assert!(password(&past).is_err());
    }
}
