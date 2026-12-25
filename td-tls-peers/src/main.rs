//! td-tls against stock OpenSSL (td-tls/DESIGN.md, "Other peers"), each as
//! client and as server, over a Unix socket: a recipe's sandbox has no network,
//! nor needs one here. Every row is a connection of its own.

mod link;
mod material;
#[path = "../../td-x509/tests/mint/mod.rs"]
#[allow(dead_code, clippy::unwrap_used)]
mod mint;
mod process;
mod rows;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// A row that is no longer there would not fail, so their number is held.
const ROWS: usize = 222;

fn run(openssl: &Path, dir: &Path) -> Result<usize, String> {
    let rows = rows::all(openssl, dir)?;
    let mut failed = 0;
    for (name, row) in &rows {
        match row() {
            Ok(note) => println!("ok   {name}{note}"),
            Err(why) => {
                failed += 1;
                eprintln!("FAIL {name}: {why}");
            }
        }
    }
    match failed {
        0 if rows.len() != ROWS => Err(format!("{} rows, not {ROWS}", rows.len())),
        0 => Ok(ROWS),
        _ => Err(format!("{failed} of {} rows failed", rows.len())),
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1).map(PathBuf::from);
    let (Some(openssl), Some(dir), None) = (args.next(), args.next(), args.next()) else {
        eprintln!("usage: td-tls-peers /ABSOLUTE/OPENSSL EMPTY-DIR");
        return ExitCode::from(2);
    };
    match run(&openssl, &dir) {
        Ok(count) => {
            println!("td-tls-peers: {count} rows as they should be");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("td-tls-peers: {why}");
            ExitCode::FAILURE
        }
    }
}
