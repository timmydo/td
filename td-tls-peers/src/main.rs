//! td-tls against TLS that is not td's (td-tls/DESIGN.md, "Proof"). Against
//! stock OpenSSL each is client and server, over a Unix socket: a recipe's
//! sandbox has no network, nor needs one here. Every row is a connection of its
//! own. BoringSSL's test suite speaks to its shim, which this program is too,
//! over the loopback.

mod features;
mod link;
mod material;
#[path = "../../td-x509/tests/mint/mod.rs"]
#[allow(dead_code, clippy::unwrap_used)]
mod mint;
mod process;
mod rows;
mod shim;
mod suite;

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
    // The suite's runner is told to say this with what it asks of a shim.
    if std::env::args_os().any(|arg| arg == "-shim") {
        let args: Vec<String> = std::env::args_os()
            .skip(1)
            .map(|arg| arg.to_string_lossy().into_owned())
            .filter(|arg| arg != "-shim")
            .collect();
        return shim::run(&args);
    }
    let mut args = std::env::args_os().skip(1).map(PathBuf::from);
    let (Some(what), Some(peer), Some(dir), None) =
        (args.next(), args.next(), args.next(), args.next())
    else {
        eprintln!("usage: td-tls-peers openssl|suite /ABSOLUTE/PEER EMPTY-DIR");
        return ExitCode::from(2);
    };
    let result = match what.to_str() {
        Some("openssl") => {
            run(&peer, &dir).map(|count| println!("td-tls-peers: {count} rows as they should be"))
        }
        Some("suite") => suite::run(&peer, &dir),
        _ => Err("neither `openssl' nor `suite'".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("td-tls-peers: {why}");
            ExitCode::FAILURE
        }
    }
}
