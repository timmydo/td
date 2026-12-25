//! Wall time for one check invocation. Only the dispatch thread changes
//! phases. A worker's database timings nest inside the parallel wall span.

use std::cell::Cell;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use td_engine::allocation;

mod processor;
mod storage;

pub(crate) const ID_ENV: &str = "TD_LOOP_TIMING_ID";

// PSI totals count host-wide stall time in microseconds. Sample at span
// boundaries so a short check doesn't inherit the previous ten seconds.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct IoTotals {
    some: u64,
    full: u64,
}

impl IoTotals {
    fn read() -> Option<Self> {
        let mut buf = [0; 512];
        let n = std::fs::File::open("/proc/pressure/io")
            .ok()?
            .read(&mut buf)
            .ok()?;
        Self::parse(std::str::from_utf8(buf.get(..n)?).ok()?)
    }

    fn parse(text: &str) -> Option<Self> {
        let rows = text.strip_suffix('\n')?;
        let total = |kind| {
            rows.lines()
                .find_map(|line| line.strip_prefix(kind))?
                .split_ascii_whitespace()
                .find_map(|field| field.strip_prefix("total="))?
                .parse()
                .ok()
        };
        Some(Self {
            some: total("some ")?,
            full: total("full ")?,
        })
    }

    fn since(self, start: Self) -> Option<Self> {
        Some(Self {
            some: self.some.checked_sub(start.some)?,
            full: self.full.checked_sub(start.full)?,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum IoSpan {
    #[default]
    Absent,
    Missing,
    Measured(IoTotals),
}

impl IoSpan {
    fn add(&mut self, delta: Option<IoTotals>) {
        // A partial total cannot be compared with the whole phase.
        *self = match (*self, delta) {
            (_, None) | (Self::Missing, _) => Self::Missing,
            (Self::Absent, Some(d)) => Self::Measured(d),
            (Self::Measured(a), Some(d)) => Self::Measured(IoTotals {
                some: a.some.saturating_add(d.some),
                full: a.full.saturating_add(d.full),
            }),
        };
    }

    fn finish(&mut self, start: Option<IoTotals>) {
        self.add(start.and_then(|s| IoTotals::read()?.since(s)));
    }
}

impl std::fmt::Display for IoSpan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Measured(t) => write!(
                f,
                "{{\"some_ms\":{},\"full_ms\":{}}}",
                t.some / 1000,
                t.full / 1000
            ),
            _ => f.write_str("null"),
        }
    }
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub(crate) struct Misses {
    pub forced: usize,
    pub unavailable: usize,
    pub empty: usize,
    pub blocked: usize,
    pub no_pass: usize,
    pub not_compared: usize,
    pub affected: usize,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct DbTimes {
    pub wait: Duration,
    pub run: Duration,
}

#[derive(Clone, Copy, Default)]
struct Times {
    io: IoSpan,
    cargo_workers_io: IoSpan,
    cargo_workers_cpu: Option<processor::Processor>,
    gates_io: IoSpan,
    host_key: u64,
    misses: Misses,
    forward: Duration,
    plan_wait: Duration,
    plan_grant_mib: u64,
    selection: Duration,
    preflight: Duration,
    cargo_setup: Duration,
    cargo_workers: Duration,
    db: DbTimes,
    targets: Duration,
    provision: Duration,
    stage0: (Duration, &'static str),
    evaluator: (Duration, &'static str),
    warm: Duration,
    gates: Duration,
    cargo_selected: usize,
    cargo_reused: usize,
}

thread_local! {
    static TIMES: Cell<Times> = Cell::default();
    static RUN: Cell<Option<u128>> = const { Cell::new(None) };
}

pub(crate) fn id() -> Option<u128> {
    RUN.get()
}

#[cfg(test)]
pub(crate) fn db_times() -> DbTimes {
    TIMES.get().db
}

pub(crate) enum Phase {
    Forward,
    PlanWait,
    Selection,
    Preflight,
    CargoSetup,
    CargoWorkers,
    Targets,
    Provision,
    Warm,
    Gates,
}

pub(crate) struct Span(
    Phase,
    Instant,
    Option<IoTotals>,
    Option<processor::Processor>,
);

pub(crate) fn start(phase: Phase) -> Span {
    let io = if matches!(phase, Phase::CargoWorkers | Phase::Gates) && id().is_some() {
        IoTotals::read()
    } else {
        None
    };
    let cpu = match (&phase, id()) {
        (Phase::CargoWorkers, Some(_)) => processor::Processor::read(),
        _ => None,
    };
    Span(phase, Instant::now(), io, cpu)
}

impl Drop for Span {
    fn drop(&mut self) {
        let mut times = TIMES.get();
        let slot = match self.0 {
            Phase::Forward => &mut times.forward,
            Phase::PlanWait => &mut times.plan_wait,
            Phase::Selection => &mut times.selection,
            Phase::Preflight => &mut times.preflight,
            Phase::CargoSetup => &mut times.cargo_setup,
            Phase::CargoWorkers => &mut times.cargo_workers,
            Phase::Targets => &mut times.targets,
            Phase::Provision => &mut times.provision,
            Phase::Warm => &mut times.warm,
            Phase::Gates => &mut times.gates,
        };
        *slot += self.1.elapsed();
        match self.0 {
            Phase::CargoWorkers => {
                times.cargo_workers_io.finish(self.2);
                times.cargo_workers_cpu = self
                    .3
                    .and_then(|start| processor::Processor::read()?.since(start));
            }
            Phase::Gates => times.gates_io.finish(self.2),
            _ => {}
        }
        TIMES.set(times);
    }
}

pub(crate) fn plan_grant(bytes: u64) {
    let mut times = TIMES.get();
    times.plan_grant_mib = bytes / (1024 * 1024);
    TIMES.set(times);
}

pub(crate) fn stage0(elapsed: Duration, source: &'static str) {
    let mut times = TIMES.get();
    times.stage0 = (elapsed, source);
    TIMES.set(times);
}

pub(crate) fn recipe_eval(elapsed: Duration, source: &'static str) {
    let mut times = TIMES.get();
    times.evaluator = (elapsed, source);
    TIMES.set(times);
}

pub(crate) fn cargo(
    selected: usize,
    reused: usize,
    key: Option<&str>,
    misses: Misses,
    db: DbTimes,
) {
    let mut times = TIMES.get();
    times.db = db;
    times.cargo_selected = selected;
    times.cargo_reused = reused;
    times.host_key = key
        .and_then(|k| k.get(..16))
        .and_then(|s| u64::from_str_radix(s, 16).ok())
        .unwrap_or_default();
    times.misses = misses;
    TIMES.set(times);
}

pub(crate) fn measure(verb: &str, run: impl FnOnce() -> ExitCode) -> ExitCode {
    let storage = storage::Snapshot::read();
    let io_start = IoTotals::read();
    let started = Instant::now();
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let hosted = std::env::var_os(crate::check_memory::HOST_CHILD_ENV).is_some();
    let inherited = hosted
        .then(|| std::env::var(ID_ENV).ok()?.parse::<u128>().ok())
        .flatten();
    let id = inherited.unwrap_or((at.as_nanos() << 32) | u128::from(std::process::id()));
    RUN.set(Some(id));
    TIMES.set(Times::default());
    let code = run();
    let elapsed = started.elapsed();
    RUN.set(None);
    let role = if hosted { "host" } else { "client" };
    let ok = code == ExitCode::SUCCESS;
    let mut t = TIMES.get();
    t.io.finish(io_start);
    let storage = storage.finish();
    let mut out = std::io::stderr().lock();
    let _ = write!(
        out,
        "[check-time] {id} {role} {verb} wall={}ms",
        elapsed.as_millis()
    );
    for (label, span) in [
        ("forward", t.forward),
        ("plan-wait", t.plan_wait),
        ("selection", t.selection),
        ("preflight", t.preflight),
        ("cargo-setup", t.cargo_setup),
        ("cargo-workers", t.cargo_workers),
        ("cargo-db-wait", t.db.wait),
        ("cargo-db-run", t.db.run),
        ("targets", t.targets),
        ("provision", t.provision),
        ("warm", t.warm),
        ("gates", t.gates),
    ] {
        if !span.is_zero() {
            let _ = write!(out, " {label}={}ms", span.as_millis());
        }
    }
    for (name, (elapsed, source)) in [("stage0", t.stage0), ("evaluator", t.evaluator)] {
        if !source.is_empty() {
            let _ = write!(out, " {name}={}ms({source})", elapsed.as_millis());
        }
    }
    if t.plan_grant_mib > 0 {
        let _ = write!(out, " plan-grant={}MiB", t.plan_grant_mib);
    }
    for (label, span) in [
        ("io", t.io),
        ("cargo-workers-io", t.cargo_workers_io),
        ("gates-io", t.gates_io),
    ] {
        if let IoSpan::Measured(totals) = span {
            let _ = write!(
                out,
                " {label}-some={}ms {label}-full={}ms",
                totals.some / 1000,
                totals.full / 1000
            );
        }
    }
    if let Some(cpu) = t.cargo_workers_cpu {
        let _ = write!(
            out,
            " cargo-workers-cpu={}ms cargo-workers-cpu-idle={}ms",
            cpu.total, cpu.idle
        );
    }
    if t.cargo_selected > 0 {
        let _ = write!(
            out,
            " reused={}/{} key={:016x}",
            t.cargo_reused, t.cargo_selected, t.host_key
        );
        let m = t.misses;
        for (why, count) in [
            ("forced", m.forced),
            ("unavailable", m.unavailable),
            ("empty", m.empty),
            ("blocked", m.blocked),
            ("no_pass", m.no_pass),
            ("not_compared", m.not_compared),
            ("affected", m.affected),
        ] {
            if count > 0 {
                let _ = write!(out, " {why}={count}");
            }
        }
    }
    let _ = writeln!(out);
    drop(out);
    if let Ok(home) = std::env::var("HOME") {
        let row = Row {
            id,
            at: at.as_secs(),
            verb,
            role,
            ok,
            elapsed,
            times: t,
            storage,
        };
        row.record(&home);
    }
    code
}

struct Row<'a> {
    id: u128,
    at: u64,
    verb: &'a str,
    role: &'a str,
    ok: bool,
    elapsed: Duration,
    times: Times,
    storage: storage::Storage,
}

impl Row<'_> {
    fn record(&self, home: &str) {
        if !Path::new(home).is_absolute() || !Path::new(home).is_dir() {
            return;
        }
        let mut path = [0; 4096];
        let Ok(file) =
            allocation::format_into(&mut path, format_args!("{home}/.td/check-time.jsonl"))
        else {
            return;
        };
        let path = Path::new(file);
        let Some(dir) = path.parent() else { return };
        let _ = std::fs::DirBuilder::new().mode(0o700).create(dir);
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return;
        }
        let mut buf = [0; 4096];
        let t = &self.times;
        let m = t.misses;
        let Ok(line) = allocation::format_into(
            &mut buf,
            format_args!(
                "{{\"run\":\"{}\",\"at\":{},\"command\":\"{}\",\"role\":\"{}\",\"cgroup\":\"{}\",\"ok\":{},\
                 \"wall_ms\":{},\"forward_ms\":{},\"selection_ms\":{},\"preflight_ms\":{},\
                 \"plan_wait_ms\":{},\"plan_grant_mib\":{},\
                 \"io\":{},\"cargo_workers_io\":{},\"cargo_workers_cpu\":{},\"gates_io\":{},{},\
                 \"cargo_setup_ms\":{},\"cargo_workers_ms\":{},\"cargo_selected\":{},\"cargo_reused\":{},\
                \"cargo_db_wait_ms\":{},\"cargo_db_run_ms\":{},\
                \"cargo_host\":\"{:016x}\",\"cargo_misses\":{{\"forced\":{},\"unavailable\":{},\
                \"empty\":{},\"blocked\":{},\"no_pass\":{},\"not_compared\":{},\"affected\":{}}},\
                \"stage0_ms\":{},\"stage0_source\":\"{}\",\"evaluator_ms\":{},\"evaluator_source\":\"{}\",\
                \"targets_ms\":{},\"provision_ms\":{},\"warm_ms\":{},\"gates_ms\":{}}}\n",
                self.id, self.at, self.verb, self.role, crate::check_host::placement::current(), self.ok, self.elapsed.as_millis(),
                t.forward.as_millis(), t.selection.as_millis(), t.preflight.as_millis(),
                t.plan_wait.as_millis(), t.plan_grant_mib,
                t.io, t.cargo_workers_io, processor::Json(t.cargo_workers_cpu), t.gates_io, self.storage,
                t.cargo_setup.as_millis(), t.cargo_workers.as_millis(), t.cargo_selected, t.cargo_reused,
                t.db.wait.as_millis(), t.db.run.as_millis(),
                t.host_key, m.forced, m.unavailable, m.empty, m.blocked, m.no_pass, m.not_compared, m.affected,
                t.stage0.0.as_millis(), t.stage0.1, t.evaluator.0.as_millis(), t.evaluator.1,
                t.targets.as_millis(), t.provision.as_millis(), t.warm.as_millis(), t.gates.as_millis(),
            ),
        ) else { return };
        let mut options = std::fs::OpenOptions::new();
        std::fs::OpenOptions::append(&mut options, true);
        if let Ok(mut file) = options
            .create(true)
            .mode(0o600)
            .custom_flags(crate::nar::O_NOFOLLOW | crate::sys::O_NONBLOCK as i32)
            .open(path)
        {
            if file.metadata().is_ok_and(|m| m.is_file()) {
                let _ = file.write_all(line.as_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_engine::json::{parse, Json};

    #[test]
    fn pressure_counts_only_the_sampled_interval() {
        let before = IoTotals::parse(
            "some avg10=1.45 avg60=0.90 avg300=0.83 total=9900000000\nfull avg10=0.12 total=5100000\n",
        )
        .unwrap();
        let after = IoTotals::parse("full total=5100500\nsome total=9900002800\n").unwrap();
        let delta = after.since(before);
        assert_eq!(
            delta,
            Some(IoTotals {
                some: 2800,
                full: 500
            })
        );
        assert_eq!(before.since(after), None);
        assert_eq!(after.since(after), Some(IoTotals::default()));
        for bad in [
            "",
            "some total=4\n",
            "some total=4\nfull total=2",
            "some total=x\nfull total=1\n",
            "some avg10=2.0\nfull total=1\n",
        ] {
            assert!(IoTotals::parse(bad).is_none());
        }
        let mut span = IoSpan::default();
        span.add(delta);
        span.add(delta);
        assert_eq!(span.to_string(), r#"{"some_ms":5,"full_ms":1}"#);
        span.add(None);
        span.add(delta);
        assert_eq!(span.to_string(), "null");
    }

    #[test]
    fn repeated_preflights_remain_one_wall_span_per_phase() {
        TIMES.set(Times::default());
        for _ in 0..2 {
            let now = Instant::now();
            let earlier = now.checked_sub(Duration::from_millis(10)).unwrap();
            drop(Span(Phase::Preflight, earlier, None, None));
        }
        cargo(
            7,
            5,
            Some("1122334455667788abcdef"),
            Misses {
                empty: 2,
                ..Misses::default()
            },
            DbTimes::default(),
        );
        let t = TIMES.get();
        assert!(t.preflight >= Duration::from_millis(20));
        assert!(t.gates.is_zero());
        assert_eq!(t.host_key, 0x1122334455667788);
        assert_eq!(t.misses.empty, 2);
        assert_eq!((t.cargo_selected, t.cargo_reused), (7, 5));
    }

    #[test]
    fn history_keeps_distinct_outcomes_and_nested_wall_times() {
        let home = crate::test_temp::TempDir::new("check-time").unwrap();
        let mut row = Row {
            id: u128::MAX,
            at: 123,
            verb: "ready",
            role: "host",
            ok: false,
            elapsed: Duration::from_millis(60),
            storage: storage::Storage::default(),
            times: Times {
                io: IoSpan::Measured(IoTotals {
                    some: 17123,
                    full: 9030,
                }),
                cargo_workers_io: IoSpan::Measured(IoTotals::default()),
                cargo_workers_cpu: Some(processor::Processor {
                    idle: 90,
                    total: 360,
                }),
                plan_wait: Duration::from_millis(4),
                plan_grant_mib: 20480,
                preflight: Duration::from_millis(50),
                cargo_workers: Duration::from_millis(45),
                db: DbTimes {
                    wait: Duration::from_millis(8),
                    run: Duration::from_millis(25),
                },
                cargo_selected: 12,
                stage0: (Duration::from_millis(2), "shared"),
                evaluator: (Duration::from_millis(3), "local"),
                cargo_reused: 7,
                host_key: 0xabc,
                misses: Misses {
                    blocked: 5,
                    ..Misses::default()
                },
                ..Times::default()
            },
        };
        let missing = home.join("missing");
        row.record(missing.to_str().unwrap());
        assert!(!missing.exists());
        std::fs::create_dir(home.join("redirect")).unwrap();
        std::os::unix::fs::symlink(home.join("redirect"), home.join(".td")).unwrap();
        row.record(home.to_str().unwrap());
        assert!(!home.join("redirect/check-time.jsonl").exists());
        std::fs::remove_file(home.join(".td")).unwrap();
        row.record(home.to_str().unwrap());
        row.ok = true;
        row.record(home.to_str().unwrap());
        let log = home.join(".td/check-time.jsonl");
        let text = std::fs::read_to_string(&log).unwrap();
        let rows: Vec<_> = text.lines().map(|line| parse(line).unwrap()).collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].get("io"),
            Some(&parse(r#"{"some_ms":17,"full_ms":9}"#).unwrap())
        );
        assert_eq!(
            rows[0].get("cargo_workers_io"),
            Some(&parse(r#"{"some_ms":0,"full_ms":0}"#).unwrap())
        );
        assert_eq!(
            rows[0].get("cargo_workers_cpu"),
            Some(&parse(r#"{"idle_ms":90,"total_ms":360}"#).unwrap())
        );
        assert_eq!(rows[0].get("gates_io"), Some(&Json::Null));
        assert_eq!(rows[0].get("disk"), Some(&Json::Null));
        assert_eq!(rows[0].get("btrfs_start"), Some(&Json::Null));
        assert_eq!(rows[0].get("btrfs_end"), Some(&Json::Null));
        assert_eq!(rows[0].get("ok"), Some(&Json::Bool(false)));
        assert_eq!(
            rows[0].get("cargo_host"),
            Some(&Json::Str("0000000000000abc".into()))
        );
        assert_eq!(
            rows[0].get("cargo_misses").unwrap().get("blocked"),
            Some(&Json::Num("5".into()))
        );
        assert_eq!(
            rows[0].get("stage0_source"),
            Some(&Json::Str("shared".into()))
        );
        assert_eq!(
            rows[0].get("evaluator_source"),
            Some(&Json::Str("local".into()))
        );
        assert_eq!(rows[1].get("ok"), Some(&Json::Bool(true)));
        assert_eq!(rows[0].get("run"), Some(&Json::Str(u128::MAX.to_string())));
        for (key, value) in [
            ("wall_ms", 60),
            ("plan_wait_ms", 4),
            ("plan_grant_mib", 20480),
            ("stage0_ms", 2),
            ("evaluator_ms", 3),
            ("preflight_ms", 50),
            ("cargo_workers_ms", 45),
            ("cargo_db_wait_ms", 8),
            ("cargo_db_run_ms", 25),
            ("cargo_selected", 12),
            ("cargo_reused", 7),
        ] {
            assert_eq!(rows[0].get(key), Some(&Json::Num(value.to_string())));
        }
        let target = home.join("untouched");
        std::fs::rename(&log, &target).unwrap();
        std::os::unix::fs::symlink(&target, &log).unwrap();
        row.record(home.to_str().unwrap());
        assert_eq!(std::fs::read_to_string(target).unwrap(), text);
    }
}
