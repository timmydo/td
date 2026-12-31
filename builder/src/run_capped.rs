//! `run-capped` — the cargo `runner` that bounds td's test binaries.
//!
//! A test that allocates without bound used to take the machine down: on
//! 2026-08-23 a `td-sh` test binary reached 47.7 GiB three times in 49 minutes
//! and was killed by earlyoom. td already had the primitive to stop that
//! (`sys::set_rlimit`, applied by `sandbox::cap_child_data_rlimit`) but wired
//! it to GATE BODIES only, so a bare `cargo test` in a worktree — which is how
//! both runaways ran — had no ceiling at all.
//!
//! `.cargo/config.toml` points cargo's `target.<triple>.runner` here, which
//! reaches invocations td does not launch. We set `RLIMIT_DATA` on ourselves
//! and start the test binary under it: rlimits are inherited, so the ceiling
//! binds the binary and everything it forks. We stay to say which limit a
//! failed binary ran under; its signal death becomes a 128+signal exit code.
//! Opted-in trusted-root tests run the same way beneath a namespace
//! supervisor (TESTING.md, "Trusted filesystem roots for permission tests").
//! Any other target is `exec`'d.
//!
//! What this bounds is narrower than "memory", deliberately. `RLIMIT_DATA`
//! makes covered `brk`/`mmap` requests fail with `ENOMEM`; the kernel does not
//! signal the process. Ordinary infallible Rust heap growth then reaches
//! `handle_alloc_error`, which currently aborts — toolchain behaviour, not a
//! guarantee, and `try_reserve` returns `Err` instead. It is also not an RSS
//! ceiling: private writable file mappings count toward it and shared mappings
//! escape it. It bounds the failure that actually happened — unbounded
//! infallible heap growth — and is a defence, not a total guarantee.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitCode, ExitStatus};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::thread::{Builder, JoinHandle};
use std::time::Duration;

use crate::sys;

const MIB: u64 = 1024 * 1024;

/// The ceiling is `BASE_MIB` and `PER_TEST_MIB` for each test the binary may
/// run at once: libtest takes that number from the host's cores, and every
/// running test holds its own fixtures and a heap arena (TESTING.md, "Test
/// binaries run under a memory ceiling").
const BASE_MIB: u64 = 768;
const PER_TEST_MIB: u64 = 160;

/// The control plane does NAR and store work over real trees and gets no less
/// than this. Kept as a three-name exception rather than a full per-crate
/// roster: a crate added later takes the tighter rule, not an exemption, and
/// the list stays auditable at a glance.
const CONTROL_PLANE_MIB: u64 = 2048;
const CONTROL_PLANE: &[&str] = &["td-builder", "td-recipe", "td-engine"];

/// What the rule gives at most: half of the machine's memory, which leaves
/// the rest of the machine the other half however many tests are asked for.
/// None where the kernel does not say, and the rule then gives its least.
fn most_mib() -> Option<u64> {
    Some(meminfo_value_bytes("MemTotal:")? / 2 / MIB)
}

/// A row of `/proc/meminfo`. Here because a limit rests on it, and with that
/// a verdict (`engine_set::SCHEDULES`).
pub(crate) fn meminfo_value_bytes(prefix: &str) -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let value = text
        .lines()
        .find_map(|line| line.strip_prefix(prefix))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse::<u64>()
        .ok()?;
    value.checked_mul(1024)
}

/// Raise or lower the ceiling for a deliberate one-off. It may not REMOVE one:
/// a safety that can be switched off is one that eventually is.
const OVERRIDE_ENV: &str = "TD_RUN_CAPPED_MIB";

/// The target stem when `path` names a cargo TEST artifact.
///
/// Cargo gives every test and bench binary a `-C metadata` suffix (`-` plus 16
/// lowercase hex) and gives a directly-run binary none:
///
/// ```text
/// cargo test              <target>/debug/deps/td_sh-6c723055c1a2b3d4   capped
///   since 1.101           <target>/debug/build/td-sh/6c723055c1a2b3d4/out/td_sh-6c723055c1a2b3d4
/// cargo test --example x  <target>/debug/examples/x-7de23f2819f45846   capped
/// cargo run               <target>/debug/td-sh                         not
/// cargo run --example x   <target>/debug/examples/x                    not
/// ```
///
/// That distinction is load-bearing, not cosmetic. td's single full check is
/// `cargo run --release --manifest-path builder/Cargo.toml -- check`, and
/// `cap_child_data_rlimit` clamps each gate's request to the ambient hard
/// limit — so capping `cargo run` would silently reduce every 4 GiB compiler
/// gate body to this ceiling. Reading the file NAME rather than the directory
/// also survives `--target-dir`, `CARGO_TARGET_DIR` and profiles named `deps`.
///
/// The suffix is a convention cargo follows, not a namespace it reserves: a
/// target named `tool-0123456789abcdef` would match. No target in the tree
/// does, and `no_runnable_target_name_looks_like_a_test_artifact` keeps that
/// true for every crate at the top level (it does not descend into nested
/// fixture crates).
fn test_artifact_stem(path: &str) -> Option<&str> {
    let name = Path::new(path).file_name()?.to_str()?;
    let (stem, hash) = name.rsplit_once('-')?;
    (!stem.is_empty()
        && hash.len() == 16
        && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    .then_some(stem)
}

fn is_test_artifact(path: &str) -> bool {
    test_artifact_stem(path).is_some()
}

/// How many tests libtest runs at once at most, read as it reads it: the
/// argument, else `RUST_TEST_THREADS`, else the CPUs. A value it refuses
/// counts as the CPUs; the binary then fails by itself. A binary without
/// libtest gets the same room.
fn tests_at_once<'a>(
    args: impl Iterator<Item = &'a OsStr>,
    variable: Option<&str>,
    cpus: usize,
) -> usize {
    let mut own = args.map_while(|arg| arg.to_str().filter(|arg| *arg != "--"));
    let mut asked = None;
    while let Some(arg) = own.next() {
        if arg == "--test-threads" {
            asked = own.next();
        } else if let Some(value) = arg.strip_prefix("--test-threads=") {
            asked = Some(value);
        }
    }
    asked
        .or(variable)
        .and_then(|value| value.parse().ok())
        .filter(|count| *count > 0)
        .unwrap_or(cpus)
}

fn cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// `tests_at_once` of a binary started from here.
fn tests_at_once_here(command: &Command) -> usize {
    let variable = std::env::var("RUST_TEST_THREADS").ok();
    tests_at_once(command.get_args(), variable.as_deref(), cpus())
}

/// The ceiling this invocation should apply, in MiB, for a binary that runs
/// `tests` at once.
///
/// Selection is by `CARGO_PKG_NAME`, which cargo sets on the runner process,
/// because when crates share a
/// `CARGO_TARGET_DIR` the path holds no crate directory at all. An unset name
/// takes the rule alone: a missing name caps rather than skips. The rule gives
/// no more than `most` and no less than one test gets.
pub fn ceiling_mib(
    package: Option<&str>,
    override_value: Option<&str>,
    tests: usize,
    most: Option<u64>,
) -> Result<u64, String> {
    // An EMPTY value reads as unset, not as an error: a caller writing
    // `TD_RUN_CAPPED_MIB="${SOMETHING:-}"` would otherwise brick every test
    // binary in the tree with a parse failure.
    if let Some(raw) = override_value.filter(|v| !v.trim().is_empty()) {
        let text = raw.trim();
        let mib: u64 = text
            .parse()
            .map_err(|_| format!("{OVERRIDE_ENV}={text:?} is not a number of MiB"))?;
        if mib == 0 {
            return Err(format!(
                "{OVERRIDE_ENV}=0 would remove the ceiling, which is not allowed; \
                 set a positive MiB value to raise or lower it"
            ));
        }
        if mib.checked_mul(MIB).is_none() {
            return Err(format!("{OVERRIDE_ENV}={text} overflows a byte count"));
        }
        return Ok(mib);
    }
    let tests = u64::try_from(tests).unwrap_or(u64::MAX);
    let mib = BASE_MIB.saturating_add(PER_TEST_MIB.saturating_mul(tests));
    let least = match package {
        Some(name) if CONTROL_PLANE.contains(&name) => CONTROL_PLANE_MIB,
        _ => BASE_MIB + PER_TEST_MIB,
    };
    Ok(mib.min(most.unwrap_or(0)).max(least))
}

/// The (soft, hard) pair to set, given what we want and what we inherited.
///
/// Setting `(want, want)` blindly is wrong in both directions: it is `EPERM`
/// when the inherited hard limit is lower, and it RAISES an inherited soft
/// limit that was deliberately tighter. Taking minima never loosens either.
pub fn effective_limits(want_bytes: u64, ambient: (u64, u64)) -> (u64, u64) {
    let (soft0, hard0) = ambient;
    let hard = want_bytes.min(hard0);
    let soft = want_bytes.min(soft0).min(hard);
    (soft, hard)
}

fn shell_corpus_generator(program: &Path, package: Option<&str>) -> bool {
    package == Some("td-sh") && program.ends_with("examples/gen_expectations")
}

fn test_command(program: &str, args: &[String]) -> Command {
    let package = std::env::var("CARGO_PKG_NAME").ok();
    test_command_for(program, args, package.as_deref(), || {
        (cpus(), std::env::var_os("RUST_TEST_THREADS").is_some())
    })
}

/// How often a running binary's data is looked at.
const DATA_POLL: Duration = Duration::from_millis(20);

/// `VmData` of `/proc/PID/status`, which is what `RLIMIT_DATA` bounds.
fn data_bytes(pid: u32) -> Option<u64> {
    let mut path = [0; 32];
    let path =
        td_engine::allocation::format_into(&mut path, format_args!("/proc/{pid}/status")).ok()?;
    let status = std::fs::read_to_string(path).ok()?;
    let row = status.lines().find_map(|l| l.strip_prefix("VmData:"))?;
    let kib: u64 = row.split_whitespace().next()?.parse().ok()?;
    kib.checked_mul(1024)
}

/// A thread that sees how much data a process holds.
struct DataWatch {
    stop: Sender<()>,
    watch: JoinHandle<Option<u64>>,
}

impl DataWatch {
    /// None when no thread could start.
    fn start(pid: u32) -> Option<Self> {
        let (stop, stopped) = channel::<()>();
        let watch = Builder::new().spawn(move || {
            let mut most = None;
            loop {
                most = most.max(data_bytes(pid));
                match stopped.recv_timeout(DATA_POLL) {
                    Err(RecvTimeoutError::Timeout) => {}
                    _ => return most,
                }
            }
        });
        Some(Self {
            stop,
            watch: watch.ok()?,
        })
    }

    /// The most it saw, None when the kernel never said.
    fn finish(self) -> Option<u64> {
        drop(self.stop);
        JoinHandle::join(self.watch).ok().flatten()
    }
}

/// Run a binary under the limit this process already has, if any, and say
/// afterwards when that limit may have ended it.
pub(crate) fn run_test(program: &str, args: &[String]) -> io::Result<ExitStatus> {
    let mut command = test_command(program, args);
    crate::sandbox::die_with_parent(&mut command);
    let (limit, _) = sys::get_rlimit(sys::RLIMIT_DATA)?;
    if limit == u64::MAX {
        return command.status();
    }
    let tests = tests_at_once_here(&command);
    let mut child = command.spawn()?;
    let watch = DataWatch::start(child.id());
    // Unreaped until the watch has ended: its pid names nothing else before.
    let ended = sys::wait_exited_no_reap(child.id());
    let most = watch.and_then(DataWatch::finish);
    let status = child.wait()?;
    ended?;
    if let Some(note) = limit_note(program, status, limit, most, tests) {
        eprintln!("{note}");
    }
    Ok(status)
}

/// What to say of a binary that may have met its limit: one that aborted, as
/// a refused allocation makes it, or failed after using an eighth less than
/// the limit or more, as when a thread is refused its stack.
struct LimitNote<'a> {
    name: &'a str,
    status: ExitStatus,
    limit: u64,
    most: Option<u64>,
    tests: usize,
}

impl fmt::Display for LimitNote<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let limit = self.limit / MIB;
        let Self {
            name,
            status,
            tests,
            ..
        } = self;
        write!(
            f,
            "td-builder run-capped: {name} failed ({status}) under a memory limit of \
             {limit} MiB, with {tests} tests at once; "
        )?;
        match self.most {
            Some(most) => write!(f, "the most data seen was {} MiB. ", most / MIB)?,
            None => f.write_str("it ended before its data was looked at. ")?,
        }
        f.write_str(
            "If it was refused memory or a thread above, this limit did it: \
             TESTING.md, \"Test binaries run under a memory ceiling\", gives the rule.",
        )
    }
}

fn limit_note(
    program: &str,
    status: ExitStatus,
    limit: u64,
    most: Option<u64>,
    tests: usize,
) -> Option<LimitNote<'_>> {
    const SIGABRT: i32 = 6;
    let near = most.is_some_and(|most| most >= limit.saturating_sub(limit / 8));
    if status.success() || !(near || status.signal() == Some(SIGABRT)) {
        return None;
    }
    Some(LimitNote {
        name: test_artifact_stem(program).unwrap_or(program),
        status,
        limit,
        most,
        tests,
    })
}

fn test_command_for(
    program: &str,
    args: &[String],
    package: Option<&str>,
    host: impl FnOnce() -> (usize, bool),
) -> Command {
    let mut command = Command::new(program);
    // Parallel catalog tests can exhaust the evaluator's data ceiling on large hosts.
    if package == Some("td-recipe") && test_artifact_stem(program) == Some("td_recipe_eval") {
        let (cpus, threads_set) = host();
        let explicit = args
            .iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == "--test-threads" || arg.starts_with("--test-threads="));
        if cpus > 16 && !threads_set && !explicit {
            command.arg("--test-threads=16");
        }
    }
    command.args(args);
    crate::rustc_cache::detach(&mut command);
    command
}

pub fn main(args: &[String]) -> ExitCode {
    let Some((program, rest)) = args.split_first() else {
        eprintln!("td-builder run-capped: usage: run-capped <binary> [args...]");
        return ExitCode::FAILURE;
    };

    let test = is_test_artifact(program);
    if test {
        let package = std::env::var("CARGO_PKG_NAME").ok();
        let override_value = std::env::var(OVERRIDE_ENV).ok();
        let tests = tests_at_once_here(&test_command(program, rest));
        let ceiling = ceiling_mib(
            package.as_deref(),
            override_value.as_deref(),
            tests,
            most_mib(),
        );
        let mib = match ceiling {
            Ok(mib) => mib,
            Err(e) => {
                eprintln!("td-builder run-capped: {e}");
                return ExitCode::FAILURE;
            }
        };
        // Fail closed: a ceiling we cannot read or set is not a reason to run
        // the test uncapped, which is the state this whole mechanism exists to
        // leave behind.
        let ambient = match sys::get_rlimit(sys::RLIMIT_DATA) {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("td-builder run-capped: read RLIMIT_DATA: {e}");
                return ExitCode::FAILURE;
            }
        };
        let (soft, hard) = effective_limits(mib.saturating_mul(MIB), ambient);
        // Both numbers: the kernel rejects the PAIR, so an EPERM is only
        // legible next to the hard limit that refused it.
        if let Err(e) = sys::set_rlimit(sys::RLIMIT_DATA, soft, hard) {
            eprintln!("td-builder run-capped: set RLIMIT_DATA to ({soft}, {hard}) bytes: {e}");
            return ExitCode::FAILURE;
        }
        // An exported environment variable is not visible in the command line
        // that used it, so an override says so where the reader is looking.
        if override_value.is_some() {
            eprintln!("td-builder run-capped: {OVERRIDE_ENV} in effect — ceiling {mib} MiB");
        }
    }
    let mode = std::env::var_os(crate::test_root::ENV);
    // The corpus generator is a Cargo example and needs the same login environment.
    let generator = mode.as_deref() == Some("shell".as_ref())
        && shell_corpus_generator(
            Path::new(program),
            std::env::var("CARGO_PKG_NAME").ok().as_deref(),
        );
    if test || generator {
        let trusted = crate::test_root::enabled(mode.as_deref());
        match trusted {
            Ok(false) => {}
            Ok(true) => {
                return match crate::test_root::run(program, rest) {
                    Ok(status) => crate::test_root::exit_code(status),
                    Err(error) => {
                        eprintln!("td-builder run-capped: trusted test root: {error}");
                        ExitCode::FAILURE
                    }
                };
            }
            Err(error) => {
                eprintln!("td-builder run-capped: {error}");
                return ExitCode::FAILURE;
            }
        }
    }

    if test {
        return match run_test(program, rest) {
            Ok(status) => crate::test_root::exit_code(status),
            Err(error) => {
                eprintln!("td-builder run-capped: run {program}: {error}");
                ExitCode::FAILURE
            }
        };
    }
    // exec, not spawn: no wrapper left in the process tree, and the exit status
    // is the program's own rather than something we forward and get wrong.
    let e = test_command(program, rest).exec();
    eprintln!("td-builder run-capped: exec {program}: {e}");
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVAL: &str = "target/debug/deps/td_recipe_eval-0123456789abcdef";

    fn argv(command: Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn tests_at_once_are_counted_as_libtest_counts_them() {
        let count =
            |args: &[&str], variable| tests_at_once(args.iter().map(OsStr::new), variable, 32);
        assert_eq!(count(&[], None), 32);
        assert_eq!(count(&[], Some("3")), 3);
        assert_eq!(count(&["--test-threads=8", "name"], Some("3")), 8);
        assert_eq!(count(&["--test-threads", "8"], None), 8);
        // Past `--` everything is a test name.
        assert_eq!(count(&["--", "--test-threads=8"], None), 32);
        for refused in ["0", "many", "-1", ""] {
            assert_eq!(count(&["--test-threads", refused], None), 32);
            assert_eq!(count(&[], Some(refused)), 32);
        }
        assert_eq!(count(&["--test-threads"], None), 32);
    }

    #[test]
    fn only_a_failure_the_limit_can_explain_names_it() {
        let limit = 2048 * MIB;
        let note = |raw, most: Option<u64>| {
            let most = most.map(|mib| mib * MIB);
            let note = limit_note(EVAL, ExitStatus::from_raw(raw), limit, most, 8);
            note.map(|note| note.to_string())
        };
        let (aborted, failed) = (6, 101 << 8);
        for (raw, most) in [(aborted, 40), (failed, 1792), (failed, 2048)] {
            let text = note(raw, Some(most)).unwrap_or_default();
            for part in [
                "td_recipe_eval failed",
                "limit of 2048 MiB",
                "8 tests at once",
                &format!("most data seen was {most} MiB"),
                "TESTING.md, \"Test binaries run under a memory ceiling\"",
            ] {
                assert!(text.contains(part), "{part:?} is missing from {text:?}");
            }
        }
        let unseen = note(aborted, None).unwrap();
        assert!(unseen.contains("ended before its data was looked at"));
        assert!(!unseen.contains("0 MiB"), "{unseen}");
        assert_eq!(note(failed, Some(1791)), None);
        assert_eq!(note(failed, None), None);
        assert_eq!(note(0, Some(2048)), None);
    }

    #[test]
    #[ignore = "allocates without end; a_test_that_allocates_without_end_is_stopped starts it"]
    fn allocates_without_end() {
        // Untouched, so that a missing limit costs address space, not memory.
        let mut held = Vec::new();
        loop {
            held.push(std::hint::black_box(Vec::<u8>::with_capacity(16 << 20)));
        }
    }

    const ENDLESS: &[&str] = &[
        "--exact",
        "run_capped::tests::allocates_without_end",
        "--ignored",
        "--test-threads=2",
    ];

    #[test]
    #[ignore = "is a runner; a_test_that_allocates_without_end_is_stopped starts it"]
    fn runs_what_allocates_without_end() {
        let mut args = vec![std::env::current_exe().unwrap().display().to_string()];
        args.extend(ENDLESS.iter().map(|arg| arg.to_string()));
        println!("ended with {:?}", main(&args));
    }

    /// The fault the ceiling exists for. The runner is this very code, since
    /// a forge check puts main's td-builder in the checkout.
    #[test]
    fn a_test_that_allocates_without_end_is_stopped() {
        let exe = std::env::current_exe().unwrap();
        let own = "run_capped::tests::runs_what_allocates_without_end";
        let output = Command::new(&exe)
            .args(["--exact", own, "--ignored", "--nocapture"])
            .env("CARGO_PKG_NAME", "td-any")
            .env_remove(OVERRIDE_ENV)
            .env_remove(crate::test_root::ENV)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        let ended = format!("ended with {:?}\n", ExitCode::from(134));
        assert!(output.status.success() && said.contains(&ended), "{said}");
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(text.contains("memory allocation of 16777216 bytes failed"));
        // The run may itself be under less than the rule gives.
        let hard = own_hard_data_ceiling().unwrap_or(u64::MAX);
        let rule = ceiling_mib(Some("td-any"), None, 2, most_mib()).unwrap();
        let limit = (rule * MIB).min(hard);
        let named = format!("limit of {} MiB, with 2 tests at once", limit / MIB);
        assert!(text.contains(&named), "{text}");

        // In a trusted root the runner starts itself, so it is the built one.
        let runner = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/release/td-builder");
        let output = Command::new(runner)
            .arg("run-capped")
            .arg(&exe)
            .args(ENDLESS)
            .env("CARGO_PKG_NAME", "td-any")
            .env_remove(OVERRIDE_ENV)
            .env(crate::test_root::ENV, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(134), "{text}");
        assert!(text.contains("memory allocation of 16777216 bytes failed"));
    }

    #[test]
    fn only_the_evaluator_test_artifact_gets_a_thread_default() {
        let args = ["--".into(), "--test-threads=8".into()];
        let launch =
            |program, package| argv(test_command_for(program, &args, package, || (32, false)));
        let package = Some("td-recipe");
        assert_eq!(
            launch(EVAL, package),
            ["--test-threads=16", "--", "--test-threads=8"]
        );
        assert_eq!(launch(EVAL, Some("td-builder")), args);
        assert_eq!(launch(EVAL, None), args);
        for other in [
            "target/release/td-recipe-eval",
            "td_recipe_eval",
            "td_recipe_eval-xyz",
            "td_recipe-0123456789abcdef",
            "td_recipe_eval_extra-0123456789abcdef",
        ] {
            assert_eq!(launch(other, package), args);
        }
    }

    #[test]
    fn evaluator_threads_respect_smaller_hosts_and_explicit_settings() {
        let launch = |args: &[String], cpus, threads_set| {
            argv(test_command_for(EVAL, args, Some("td-recipe"), || {
                (cpus, threads_set)
            }))
        };
        assert_eq!(launch(&[], 32, false), ["--test-threads=16"]);
        assert!(launch(&[], 16, false).is_empty());
        assert!(launch(&[], 4, false).is_empty());
        assert!(launch(&[], 32, true).is_empty());
        for args in [
            vec!["--test-threads=8".into()],
            vec!["--test-threads".into(), "24".into()],
            vec!["--test-threads=invalid".into()],
        ] {
            assert_eq!(launch(&args, 32, false), args);
        }
    }

    #[test]
    fn test_artifacts_are_capped_and_run_binaries_are_not() {
        // Capped: a `-C metadata` suffix, wherever cargo put it.
        for path in [
            "td-sh/target/debug/deps/td_sh-6c723055c1a2b3d4",
            "target/debug/deps/td_builder-0123456789abcdef",
            "td-sh/target/debug/build/td-sh/6c723055c1a2b3d4/out/td_sh-6c723055c1a2b3d4",
            ".cargo-test-scratch/target/debug/deps/td_busd-fedcba9876543210",
            "/abs/target/debug/examples/demo-7de23f2819f45846",
        ] {
            assert!(is_test_artifact(path), "{path} is a test artifact");
        }
        // Not capped: no suffix. The `cargo run` shapes — including the
        // canonical full check, whose gates need their own larger allowance.
        for path in [
            "target/release/td-builder",
            "td-sh/target/debug/td-sh",
            "target/debug/examples/demo",
            "target/debug/build/td-sh/6c723055c1a2b3d4/out/td_sh",
            "target/deps/tool",
        ] {
            assert!(!is_test_artifact(path), "{path} is not a test artifact");
        }
    }

    #[test]
    fn only_the_shell_corpus_generator_gets_the_login_fixture() {
        let path = Path::new("target/release/examples/gen_expectations");
        assert!(shell_corpus_generator(path, Some("td-sh")));
        assert!(!shell_corpus_generator(path, Some("td-demo")));
        assert!(!shell_corpus_generator(
            Path::new("target/debug/examples/demo"),
            Some("td-sh")
        ));
    }

    #[test]
    fn a_hash_shaped_name_needs_the_exact_shape() {
        // Too short, too long, uppercase, non-hex, and a bare suffix.
        for name in [
            "x-0123456789abcde",
            "x-0123456789abcdef0",
            "x-0123456789ABCDEF",
            "x-0123456789abcdeg",
            "-0123456789abcdef",
        ] {
            assert!(!is_test_artifact(name), "{name} must not look like a test");
        }
    }

    /// The fingerprint skips what only schedules, and a limit decides.
    #[test]
    fn the_limit_rests_on_no_file_that_only_schedules() {
        let source = include_str!("run_capped.rs");
        for file in crate::engine_set::SCHEDULES {
            let module = file.strip_suffix(".rs").unwrap();
            assert!(!source.contains(&format!("{module}::")), "{module}");
        }
    }

    /// Half of a machine of 40 GiB.
    const ROOM: Option<u64> = Some(20 << 10);

    #[test]
    fn the_ceiling_follows_the_tests_at_once_and_the_control_plane_gets_no_less() {
        for name in CONTROL_PLANE {
            assert_eq!(
                ceiling_mib(Some(name), None, 1, ROOM),
                Ok(CONTROL_PLANE_MIB)
            );
            assert_eq!(ceiling_mib(Some(name), None, 16, ROOM), Ok(3328));
        }
        // A crate nobody has written yet, and a missing name: both CAP.
        for name in [Some("td-sh"), Some("td-not-yet"), None] {
            assert_eq!(ceiling_mib(name, None, 1, ROOM), Ok(928));
            assert_eq!(ceiling_mib(name, None, 4, ROOM), Ok(1408));
            assert_eq!(ceiling_mib(name, None, 16, ROOM), Ok(3328));
        }
    }

    /// libtest runs no more than there are, so a wild number is no error.
    #[test]
    fn no_number_of_tests_lifts_the_ceiling() {
        for tests in [1000, 109_951_162_778, usize::MAX] {
            assert_eq!(ceiling_mib(None, None, tests, ROOM), Ok(20 << 10));
            // Where the machine's memory is not known the least is left.
            assert_eq!(ceiling_mib(None, None, tests, None), Ok(928));
        }
        // Nor does a small machine take the least away.
        assert_eq!(ceiling_mib(None, None, 16, Some(512)), Ok(928));
        assert_eq!(ceiling_mib(Some("td-builder"), None, 16, None), Ok(2048));
        let total = most_mib().unwrap_or(0);
        assert!(total > 0 && total < u64::MAX / MIB);
    }

    #[test]
    fn the_override_may_move_the_ceiling_but_not_remove_it() {
        assert_eq!(ceiling_mib(Some("td-sh"), Some("4096"), 4, ROOM), Ok(4096));
        assert_eq!(ceiling_mib(Some("td-sh"), Some(" 64 "), 4, ROOM), Ok(64));
        // Zero is the one value that would leave a binary uncapped.
        assert!(
            matches!(ceiling_mib(Some("td-sh"), Some("0"), 4, ROOM), Err(e) if e.contains("remove the ceiling")),
            "0 must be refused for removing the ceiling"
        );
        for bad in ["lots", "-1", "12MiB"] {
            assert!(
                ceiling_mib(Some("td-sh"), Some(bad), 4, ROOM).is_err(),
                "{bad:?} must not parse"
            );
        }
        // An EMPTY value reads as unset, so `TD_RUN_CAPPED_MIB="${X:-}"` takes
        // the crate's ceiling rather than bricking every test binary.
        for empty in ["", "   "] {
            assert_eq!(
                ceiling_mib(Some("td-sh"), Some(empty), 4, ROOM),
                Ok(1408),
                "{empty:?} must read as unset"
            );
        }
        assert!(
            matches!(
                ceiling_mib(Some("td-sh"), Some("18446744073709551615"), 4, ROOM),
                Err(e) if e.contains("overflows")
            ),
            "a MiB value that overflows a byte count must be refused"
        );
    }

    /// This process's HARD `RLIMIT_DATA`, from `/proc/self/limits` — a FILE
    /// read, so it needs no syscall and no `unsafe`, and the same helper would
    /// compile in the crates that `#![forbid(unsafe_code)]` if this is ever
    /// rolled out per-crate.
    ///
    /// The HARD limit specifically, not the soft one. `RLIMIT_DATA` is
    /// per-PROCESS and the harness runs every `#[test]` in one process, so
    /// `sys::tests::set_rlimit_data_round_trips` transiently moves the SOFT
    /// limit out from under a concurrent reader. It never moves the hard limit
    /// — an unprivileged process cannot raise one — so reading hard is the
    /// race-free way to ask what ceiling this process is actually under.
    fn own_hard_data_ceiling() -> Option<u64> {
        let text = std::fs::read_to_string("/proc/self/limits").ok()?;
        let row = text.lines().find(|l| l.starts_with("Max data size"))?;
        // "Max data size   <soft>   <hard>   bytes"
        let hard = row
            .get("Max data size".len()..)?
            .split_whitespace()
            .nth(1)?;
        if hard == "unlimited" {
            return None;
        }
        hard.parse().ok()
    }

    /// Everything else here proves the runner WORKS. This proves it was USED —
    /// a ceiling nobody can confirm is applied is one that quietly stops
    /// existing, which is the state that let a test binary reach 47.7 GiB.
    ///
    /// It asserts the ceiling is finite AND no larger than what this crate
    /// should have been given. Finite alone is not enough: a binary run
    /// directly under some inherited 64 GiB limit is finite and would still
    /// recreate the incident, and `affected.rs` routes `.cargo/config.toml`
    /// edits here, so a loosened runner must not pass.
    ///
    /// One attestation, here, rather than one per crate: this reds whenever the
    /// mechanism is broken globally — `.cargo/config.toml` missing or shadowed,
    /// the runner replaced through `CARGO_TARGET_*_RUNNER`, or a `--target`
    /// triple with no runner entry — which is the realistic failure. A bypass
    /// confined to one other crate is not covered; see the design note.
    #[test]
    fn this_test_binary_runs_under_a_ceiling() {
        // Absent means unlimited, which fails the same assertion — u64::MAX is
        // above any ceiling — so one check covers "no runner ran at all" and
        // "a runner ran but left us too much room".
        let hard = own_hard_data_ceiling();
        let seen = hard.map_or_else(|| "unlimited".to_string(), |b| format!("{b} bytes"));
        // What THIS crate should have been handed, honouring an override so a
        // deliberately raised ceiling does not red the run that asked for it.
        let want = ceiling_mib(
            Some(env!("CARGO_PKG_NAME")),
            std::env::var(OVERRIDE_ENV).ok().as_deref(),
            tests_at_once_here(Command::new("").args(std::env::args_os().skip(1))),
            most_mib(),
        )
        .unwrap_or(CONTROL_PLANE_MIB)
        .saturating_mul(MIB);
        assert!(
            hard.unwrap_or(u64::MAX) <= want,
            "this test binary's RLIMIT_DATA hard limit is {seen}, above the {want} \
             bytes it should have been capped to. If it is unlimited the cargo \
             runner did not apply at all: check that .cargo/config.toml is present \
             and not shadowed, that target/release/td-builder is built, and that \
             CARGO_TARGET_*_RUNNER is unset \
             (cargo build --release --manifest-path builder/Cargo.toml)."
        );
    }

    /// The classifier reads a cargo CONVENTION, not a namespace cargo reserves:
    /// a target legitimately named `tool-0123456789abcdef` would match, and
    /// `cargo run`ning it would hand it the TEST ceiling — silently shrinking
    /// the full check's gate allowances, the exact failure the classifier
    /// exists to prevent. Nothing in the tree collides; this keeps it that way.
    #[test]
    fn no_runnable_target_name_looks_like_a_test_artifact() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        // Two counters, not one. Manifest `name =` lines outnumber target-dir
        // stems roughly seven to one, so a single total stays comfortably above
        // any threshold while the stem half — the one covering the
        // `cargo test --example` shape — silently stops finding anything.
        let mut manifest_names = 0usize;
        let mut target_stems = 0usize;
        let entries = std::fs::read_dir(&root);
        assert!(
            entries.is_ok(),
            "cannot walk {} to sweep target names",
            root.display()
        );
        let Ok(entries) = entries else { return };
        for crate_dir in entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
            // Explicit [[bin]]/[[example]] names, and the auto-discovered
            // targets cargo takes from these two directories.
            if let Ok(manifest) = std::fs::read_to_string(crate_dir.join("Cargo.toml")) {
                for name in manifest.lines().filter_map(|l| {
                    l.trim()
                        .strip_prefix("name")?
                        .trim_start()
                        .strip_prefix('=')?
                        .trim()
                        .trim_matches('"')
                        .into()
                }) {
                    manifest_names = manifest_names.saturating_add(1);
                    assert!(
                        !is_test_artifact(name),
                        "{}: target {name:?} ends in a cargo metadata hash, so \
                         `cargo run` would cap it like a test binary",
                        crate_dir.display()
                    );
                }
            }
            for sub in ["src/bin", "examples"] {
                let Ok(files) = std::fs::read_dir(crate_dir.join(sub)) else {
                    continue;
                };
                for stem in files
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "rs"))
                    .filter_map(|p| p.file_stem().and_then(|s| s.to_str()).map(String::from))
                {
                    target_stems = target_stems.saturating_add(1);
                    assert!(
                        !is_test_artifact(&stem),
                        "{}/{sub}/{stem}.rs ends in a cargo metadata hash, so \
                         `cargo run --example`/`--bin` would cap it like a test",
                        crate_dir.display()
                    );
                }
            }
        }
        // The sweep is the point; a walk that silently found nothing would pass
        // while guarding nothing. Each half is asserted separately.
        assert!(
            manifest_names > 20,
            "only {manifest_names} manifest target names swept — the walk broke"
        );
        assert!(
            target_stems > 0,
            "no src/bin or examples stems swept — the half that covers \
             `cargo test --example` guarded nothing"
        );
    }

    #[test]
    fn the_effective_limit_never_loosens_what_it_inherited() {
        const G: u64 = 1024 * MIB;
        // The ordinary case: nothing inherited, we get what we asked for.
        assert_eq!(effective_limits(G, (u64::MAX, u64::MAX)), (G, G));
        // A lower inherited HARD limit clamps us — raising it would be EPERM.
        assert_eq!(effective_limits(G, (u64::MAX, G / 2)), (G / 2, G / 2));
        // A lower inherited SOFT limit is someone's deliberate tightening and
        // survives; we must not raise it just because the hard limit allows.
        assert_eq!(effective_limits(G, (G / 4, u64::MAX)), (G / 4, G));
        // Asking for less than either keeps our own tighter number.
        assert_eq!(effective_limits(G / 8, (G, G)), (G / 8, G / 8));
    }
}
