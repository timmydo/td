//! td-db-sim: run the deterministic simulation soak (DESIGN.md §19).
//!
//! ```text
//! td-db-sim --seed N [--steps N]
//! td-db-sim --soak [--runs N | --seconds S] [--from SEED] [--steps N]
//! ```
//!
//! `--seed` replays one run and prints its summary. `--soak` runs fresh
//! seeds, one after another from `--from` or from one the clock gives,
//! until `--runs` runs or `--seconds` seconds are done (or for ever
//! with neither), printing progress and a summary line; at the first
//! failure it prints the failing seed and the command that replays it.
//! Exit status: 0 every run passed, 1 a run failed, 2 a usage error.

#![deny(unsafe_code)]

use std::io::Write as _;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use td_alloc::Budget;
use td_db::simulate::{self, Config, Failure, Summary, DEFAULT_STEPS, RUN_BUDGET};

/// What a soak's runs did, summed.
#[derive(Clone, Copy, Debug, Default)]
struct Totals {
    commits: u64,
    crashes: u64,
    recovery_cuts: u64,
    power: u64,
    sync: u64,
    write: u64,
    tolerated: u64,
    damaged: u64,
    refused: u64,
}

impl Totals {
    fn add(&mut self, s: &Summary) {
        self.commits += s.commits;
        self.crashes += s.crashes;
        self.recovery_cuts += s.recovery_cuts;
        self.power += s.power_cuts;
        self.sync += s.sync_faults;
        self.write += s.write_faults;
        self.tolerated += s.tolerated_damage;
        self.damaged += u64::from(s.damaged);
        self.refused += u64::from(s.refused);
    }
}

const USAGE: &str = "usage: td-db-sim --seed N [--steps N]
       td-db-sim --soak [--runs N | --seconds S] [--from SEED] [--steps N]
";

/// Progress is printed at most this often.
const PROGRESS: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Args {
    seed: Option<u64>,
    soak: bool,
    runs: Option<u64>,
    seconds: Option<u64>,
    from: Option<u64>,
    steps: Option<u64>,
}

fn number(v: Option<std::ffi::OsString>) -> Option<u64> {
    let v = v?;
    let s = v.to_str()?;
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// The command line, or `None` for a usage error.
fn parse(mut args: impl Iterator<Item = std::ffi::OsString>) -> Option<Args> {
    let mut a = Args::default();
    while let Some(flag) = args.next() {
        let slot = match flag.to_str()? {
            "--soak" if !a.soak => {
                a.soak = true;
                continue;
            }
            "--seed" => &mut a.seed,
            "--runs" => &mut a.runs,
            "--seconds" => &mut a.seconds,
            "--from" => &mut a.from,
            "--steps" => &mut a.steps,
            _ => return None,
        };
        if slot.is_some() {
            return None;
        }
        *slot = Some(number(args.next())?);
    }
    let soak_only = a.runs.is_some() || a.seconds.is_some() || a.from.is_some();
    let valid = match (a.seed, a.soak) {
        (Some(_), false) => !soak_only,
        (None, true) => !(a.runs.is_some() && a.seconds.is_some()),
        _ => false,
    };
    (valid && a.steps != Some(0)).then_some(a)
}

fn print(line: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stdout(), "td-db-sim: {line}");
}

fn failed(f: &Failure) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "td-db-sim: FAILED {f}");
    let _ = writeln!(std::io::stderr(), "td-db-sim: failing seed: {}", f.seed);
    let _ = write!(
        std::io::stderr(),
        "td-db-sim: replay: td-db-sim --seed {}",
        f.seed
    );
    if f.steps != DEFAULT_STEPS {
        let _ = write!(std::io::stderr(), " --steps {}", f.steps);
    }
    let _ = writeln!(std::io::stderr());
    ExitCode::from(1)
}

/// A seed from the clock, for a soak not told where to start.
fn clock_seed() -> u64 {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut r =
        td_db::sim::Rng::new((t as u64) ^ ((t >> 64) as u64) ^ u64::from(std::process::id()));
    r.next_u64()
}

fn main() -> ExitCode {
    let Some(args) = parse(std::env::args_os().skip(1)) else {
        let _ = std::io::stderr().write_all(USAGE.as_bytes());
        return ExitCode::from(2);
    };
    let budget = match Budget::with_reservation_limit(RUN_BUDGET, usize::MAX) {
        Ok(b) => b,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "td-db-sim: no memory budget: {e}");
            return ExitCode::from(1);
        }
    };
    let steps = args.steps.unwrap_or(DEFAULT_STEPS);
    if let Some(seed) = args.seed {
        return match simulate::run(&Config { seed, steps }, &budget) {
            Ok(s) => {
                print(format_args!("ok {s}"));
                ExitCode::SUCCESS
            }
            Err(f) => failed(&f),
        };
    }
    let from = args.from.unwrap_or_else(clock_seed);
    let start = Instant::now();
    let deadline = args.seconds.map(Duration::from_secs);
    print(format_args!("soak from seed {from}, {steps} steps a run"));
    let mut total = Totals::default();
    let mut runs = 0u64;
    let mut last = start;
    loop {
        if args.runs.is_some_and(|n| runs >= n) || deadline.is_some_and(|d| start.elapsed() >= d) {
            break;
        }
        let seed = from.wrapping_add(runs);
        match simulate::run(&Config { seed, steps }, &budget) {
            Ok(s) => total.add(&s),
            Err(f) => {
                print(format_args!("{runs} runs passed before seed {seed}"));
                return failed(&f);
            }
        }
        runs += 1;
        if last.elapsed() >= PROGRESS {
            last = Instant::now();
            print(format_args!(
                "{runs} runs, seeds {from}..={seed}, {} s",
                start.elapsed().as_secs()
            ));
        }
    }
    print(format_args!(
        "ok {runs} runs, seeds {from}..{}, {} s: {} commits, {} crashes, {} recovery cuts, \
         {} power, {} sync and {} write faults, {} tolerated damage, {} damaged runs \
         ({} refused)",
        from.wrapping_add(runs),
        start.elapsed().as_secs(),
        total.commits,
        total.crashes,
        total.recovery_cuts,
        total.power,
        total.sync,
        total.write,
        total.tolerated,
        total.damaged,
        total.refused,
    ));
    ExitCode::SUCCESS
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn args(line: &[&str]) -> Option<Args> {
        parse(line.iter().map(std::ffi::OsString::from))
    }

    #[test]
    fn command_lines() {
        let seed = args(&["--seed", "7"]).unwrap();
        assert_eq!((seed.seed, seed.soak, seed.steps), (Some(7), false, None));
        let soak = args(&["--soak", "--runs", "3", "--from", "9", "--steps", "50"]).unwrap();
        assert_eq!(
            (soak.runs, soak.from, soak.steps, soak.soak),
            (Some(3), Some(9), Some(50), true)
        );
        assert!(args(&["--soak", "--seconds", "60"]).is_some());
        assert!(args(&["--soak"]).is_some());
        for bad in [
            &[][..],
            &["--seed"],
            &["--seed", "x"],
            &["--seed", "-1"],
            &["--seed", "1", "--soak"],
            &["--seed", "1", "--runs", "2"],
            &["--soak", "--runs", "1", "--seconds", "1"],
            &["--soak", "--soak"],
            &["--seed", "1", "--seed", "2"],
            &["--seed", "1", "--steps", "0"],
            &["--soak", "--other"],
            &["soak"],
        ] {
            assert_eq!(args(bad), None, "{bad:?}");
        }
    }
}
