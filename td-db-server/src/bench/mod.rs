//! td-db-bench: td-db's benchmark harness (DESIGN.md §20).
//!
//! ```text
//! td-db-bench [--quick] [--dir DIR] [--server PATH] GROUP...
//! ```
//!
//! Groups, run in this order whichever way they are named: `node`
//! (node search and key comparison), `checksum` (H128 of a block, by
//! SHA-NI where the CPU has it, and a software CRC32C reference),
//! `trigram` (text
//! trigram extraction and posting intersection), `commit` (engine
//! commit latency and throughput against group size, sealing, device
//! sync, the cache's hit path for a program and a snapshot, writer
//! stall from cache misses, checkpoint throughput),
//! `recovery` (recovery time against log volume), `grow` (a growth's
//! fill against its slice, commits beside a fill, and the publishing
//! checkpoint), `scale` (the free set of a 1 TiB store on a sparse
//! file, the release queue under a hold, and an engine's open for large
//! maxima) and `mta` (td-mta's
//! shapes driven through a `td-db-server` process over its sockets with
//! td-db-client, its backup and export throughput and its resident
//! memory); `all` is every group. `--quick` runs each case a few times
//! at small sizes, to show that every case runs and reports; its
//! figures mean nothing. Stores live in a fresh directory under `DIR`
//! (default the current directory), removed at the end; `--server`
//! names the `td-db-server` binary, by default the one beside this.
//!
//! Each case prints a line: its name, the samples taken, the median,
//! 99th and 99.9th percentiles (the last only from 1,000 samples) and a
//! note. A case with a §20 target says whether it met it; a missed
//! target is reported, not an error. Exit status: 0 a completed run,
//! 1 a run that could not complete (a store, server or client failure,
//! or a result that does not check), 2 a usage error.

mod micro;
mod mta;
mod scale;
mod store;

use crate::file::{self, FileError};
use crate::server::FixedPath;
use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use td_alloc::{Budget, BudgetError, BudgetVec};

const USAGE: &str = "usage: td-db-bench [--quick] [--dir DIR] [--server PATH] GROUP...
groups: node checksum trigram commit recovery grow scale mta all
  --quick   every case a few times at small sizes: a smoke run
  --dir     where the stores go, in a fresh directory removed at the
            end (default .); a full run needs about 600 MiB free there
  --server  the td-db-server binary (default the one beside this)
A full run takes about 15 minutes, most of it the `mta` load of
33,000 trigram-indexed rows. Its server serves 260 connections in
about 630 MiB of data segment, inside run-capped's 1 GiB.
";

/// The groups, in the order a run takes them.
const GROUPS: &[&str] = &[
    "node", "checksum", "trigram", "commit", "recovery", "grow", "scale", "mta",
];

/// The memory the harness's own storage may take.
const BUDGET: usize = 1536 << 20;

/// The command line.
struct Args {
    /// A bit per entry of [`GROUPS`].
    groups: u32,
    quick: bool,
    dir: Option<PathBuf>,
    server: Option<PathBuf>,
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Option<Args> {
    let mut a = Args {
        groups: 0,
        quick: false,
        dir: None,
        server: None,
    };
    while let Some(arg) = args.next() {
        match arg.to_str()? {
            "--quick" if !a.quick => a.quick = true,
            "--dir" if a.dir.is_none() => a.dir = Some(args.next()?.into()),
            "--server" if a.server.is_none() => a.server = Some(args.next()?.into()),
            "all" => a.groups |= (1 << GROUPS.len()) - 1,
            name => {
                let i = GROUPS.iter().position(|g| *g == name)?;
                a.groups |= 1 << i;
            }
        }
    }
    (a.groups != 0).then_some(a)
}

/// Why a run could not complete.
#[derive(Debug)]
pub(crate) enum Fail {
    Msg(&'static str),
    Io(&'static str, io::Error),
    Store(&'static str, td_db::error::Error),
    File(&'static str, FileError),
    Client(&'static str, td_db_client::client::Error),
    Memory(&'static str),
    /// A result that does not check: a bug to report, not a figure.
    Wrong(&'static str),
}

impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fail::Msg(m) => f.write_str(m),
            Fail::Io(w, e) => write!(f, "{w}: {e}"),
            Fail::Store(w, e) => write!(f, "{w}: {e}"),
            Fail::File(w, e) => write!(f, "{w}: {e}"),
            Fail::Client(w, e) => write!(f, "{w}: {e}"),
            Fail::Memory(w) => write!(f, "{w}: out of the harness's memory"),
            Fail::Wrong(w) => write!(f, "WRONG RESULT: {w}"),
        }
    }
}

impl From<BudgetError> for Fail {
    fn from(_: BudgetError) -> Self {
        Fail::Memory("samples")
    }
}

/// What every group gets.
pub(crate) struct Bench<'a> {
    pub(crate) quick: bool,
    /// The run's own directory.
    pub(crate) dir: &'a Path,
    pub(crate) server: &'a Path,
    pub(crate) budget: &'a Budget,
    pub(crate) report: Report,
}

impl Bench<'_> {
    /// `full` normally, `quick` under `--quick`.
    pub(crate) fn pick<T>(&self, full: T, quick: T) -> T {
        if self.quick {
            quick
        } else {
            full
        }
    }
}

pub fn main() -> ExitCode {
    let Some(args) = parse(std::env::args_os().skip(1)) else {
        let _ = io::stderr().write_all(USAGE.as_bytes());
        return ExitCode::from(2);
    };
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr(), "td-db-bench: {e}");
            ExitCode::from(1)
        }
    }
}

fn run(args: &Args) -> Result<(), Fail> {
    let dir = args.dir.as_deref().unwrap_or(Path::new("."));
    let dir = std::fs::canonicalize(dir).map_err(|e| Fail::Io("--dir", e))?;
    let server = match &args.server {
        Some(s) => std::fs::canonicalize(s).map_err(|e| Fail::Io("--server", e))?,
        None => std::env::current_exe()
            .map_err(|e| Fail::Io("this executable", e))?
            .with_file_name("td-db-server"),
    };
    let budget = Budget::new(BUDGET).map_err(|_| Fail::Memory("the harness"))?;
    // A short tag: the server's socket paths lie under it and hold at
    // most 107 bytes.
    let tmp = td_fs::TempDir::new_in(&dir, "tdb").map_err(|e| Fail::Io("--dir", e))?;
    let mut b = Bench {
        quick: args.quick,
        dir: tmp.path(),
        server: &server,
        budget: &budget,
        report: Report::default(),
    };
    header(&mut b)?;
    let start = Instant::now();
    for (i, name) in GROUPS.iter().enumerate() {
        if args.groups & (1 << i) == 0 {
            continue;
        }
        b.report.section(name)?;
        let t = Instant::now();
        match *name {
            "node" => micro::node(&mut b)?,
            "checksum" => micro::checksum(&mut b)?,
            "trigram" => micro::trigram(&mut b)?,
            "commit" => store::commit(&mut b)?,
            "recovery" => store::recovery(&mut b)?,
            "grow" => store::grow(&mut b)?,
            "scale" => scale::run(&mut b)?,
            _ => mta::run(&mut b)?,
        }
        b.report
            .say(format_args!("{name}: {:.1} s", t.elapsed().as_secs_f64()))?;
    }
    let r = &b.report;
    b.report.say(format_args!(
        "{} cases in {:.1} s; targets: {} met, {} missed",
        r.cases,
        start.elapsed().as_secs_f64(),
        r.met,
        r.missed
    ))?;
    drop(tmp);
    Ok(())
}

/// `dir/name`, in a fixed buffer.
pub(crate) fn at(dir: &Path, name: &str) -> Result<FixedPath, Fail> {
    use std::os::unix::ffi::OsStrExt;
    FixedPath::of(&[dir.as_os_str().as_bytes(), name.as_bytes()])
        .ok_or(Fail::Msg("a path past 256 bytes: give a shorter --dir"))
}

/// The machine and the store's file system, which decide what a sync
/// costs.
fn header(b: &mut Bench<'_>) -> Result<(), Fail> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mode = if b.quick { "quick" } else { "full" };
    b.report.say(format_args!(
        "td-db-bench {mode} run at unix time {now}, {} hardware threads",
        std::thread::available_parallelism().map_or(0, |n| n.get())
    ))?;
    let mut cpu = [0u8; 4096];
    let cpu = first_line_with(Path::new("/proc/cpuinfo"), b"model name", &mut cpu);
    let mut gov = [0u8; 64];
    let gov = first_line_with(
        Path::new("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
        b"",
        &mut gov,
    );
    b.report.say(format_args!(
        "cpu: {}; governor {}; sha-ni {}",
        field(cpu).unwrap_or("unknown"),
        gov.unwrap_or("unknown"),
        if sha_ni() { "yes" } else { "no" }
    ))?;
    // The engine reads the monotonic clock on every call of a group's
    // first transaction, so a clock source without a fast user-space
    // read (hpet, acpi_pm) slows every program step.
    let mut src = [0u8; 64];
    let src = first_line_with(
        Path::new("/sys/devices/system/clocksource/clocksource0/current_clocksource"),
        b"",
        &mut src,
    );
    let reads = 100_000u32;
    let t = Instant::now();
    let mut last = t;
    for _ in 0..reads {
        last = std::hint::black_box(Instant::now());
    }
    let read = ps(last.duration_since(t)) / u64::from(reads);
    b.report.say(format_args!(
        "clock source {}; a monotonic clock read takes {}",
        src.unwrap_or("unknown"),
        Ps(read)
    ))?;
    let mut fs = [0u8; 64];
    let fs = filesystem(b.dir, &mut fs).unwrap_or("unknown");
    let probe = at(b.dir, "probe")?;
    let probe = probe.as_path();
    let nocow = {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(probe)
            .map_err(|e| Fail::Io("a probe file", e))?;
        // As a store is made: `prepare_new` refuses a btrfs file the
        // flag did not stick to, so a run never measures copy-on-write
        // stores, and `check_open` reads the flag back as each open does.
        let r = file::prepare_new(&f)
            .and_then(|()| file::check_open(&f))
            .and_then(|()| file::on_btrfs(&f));
        drop(f);
        let _ = std::fs::remove_file(probe);
        r.map_err(|e| Fail::File("a probe store file", e))?
    };
    let nocow = if nocow {
        "yes"
    } else {
        "not btrfs: overwritten in place"
    };
    b.report.say(format_args!(
        "stores in {}: file system {fs}; store files no-copy-on-write: {nocow}",
        b.dir.display()
    ))?;
    for t in TARGETS {
        b.report
            .say(format_args!("target: {}: under {}", t.what, t.shown))?;
    }
    b.report.table()
}

fn sha_ni() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("sha")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// The first line of the file at `path` starting with `prefix`, read
/// into `buf` (a file's head only).
pub(crate) fn first_line_with<'a>(
    path: &Path,
    prefix: &[u8],
    buf: &'a mut [u8],
) -> Option<&'a str> {
    use std::io::Read as _;
    let mut f = std::fs::File::open(path).ok()?;
    let mut n = 0;
    while n < buf.len() {
        match f.read(buf.get_mut(n..)?) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => return None,
        }
    }
    let text = buf.get(..n)?;
    let line = text
        .split(|&c| c == b'\n')
        .find(|l| l.starts_with(prefix))?;
    std::str::from_utf8(line).ok().map(str::trim)
}

/// A `key : value` line's value.
pub(crate) fn field(line: Option<&str>) -> Option<&str> {
    line?.split_once(':').map(|(_, v)| v.trim())
}

/// The file system type of the mount holding `dir`, from
/// `/proc/self/mountinfo`: the longest mount point above it.
fn filesystem<'a>(dir: &Path, out: &'a mut [u8]) -> Option<&'a str> {
    use std::os::unix::ffi::OsStrExt;
    let info = td_fs::read_bounded(Path::new("/proc/self/mountinfo"), 4 << 20).ok()?;
    let dir = dir.as_os_str().as_bytes();
    let mut best: Option<(usize, &[u8])> = None;
    for line in info.split(|&c| c == b'\n') {
        let mut fields = line.split(|&c| c == b' ');
        let Some(point) = fields.nth(4) else {
            continue;
        };
        let Some(ty) = fields.skip_while(|f| *f != b"-").nth(1) else {
            continue;
        };
        // A mount point's spaces are octal escapes; td-db's own are not.
        let under = dir.starts_with(point)
            && (point == b"/" || dir.len() == point.len() || dir.get(point.len()) == Some(&b'/'));
        // The last of equal mount points is the one stacked on top.
        if under && best.is_none_or(|(len, _)| point.len() >= len) {
            best = Some((point.len(), ty));
        }
    }
    let ty = best?.1;
    let d = out.get_mut(..ty.len())?;
    d.copy_from_slice(ty);
    std::str::from_utf8(d).ok()
}

/// A text line built without allocating, cut at its capacity.
pub(crate) struct Line {
    buf: [u8; 256],
    len: usize,
}

impl Line {
    pub(crate) const fn new() -> Self {
        Self {
            buf: [0; 256],
            len: 0,
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        let b = self.buf.get(..self.len).unwrap_or_default();
        std::str::from_utf8(b).unwrap_or("")
    }
}

impl fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = self.buf.len().saturating_sub(self.len);
        let mut n = s.len().min(room);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        let src = s.as_bytes().get(..n).unwrap_or_default();
        if let Some(d) = self.buf.get_mut(self.len..self.len + n) {
            d.copy_from_slice(src);
            self.len += n;
        }
        Ok(())
    }
}

/// A size in bytes, in the largest of TiB, GiB and MiB it is a whole
/// number of, so that case names read as the docs name them.
#[derive(Clone, Copy)]
pub(crate) struct Capacity(pub(crate) u64);

impl fmt::Display for Capacity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.0;
        match b {
            _ if b >= 1 << 40 && b.is_multiple_of(1 << 40) => write!(f, "{} TiB", b >> 40),
            _ if b >= 1 << 30 && b.is_multiple_of(1 << 30) => write!(f, "{} GiB", b >> 30),
            _ => write!(f, "{} MiB", b >> 20),
        }
    }
}

/// A duration in picoseconds, shown to three figures.
#[derive(Clone, Copy)]
pub(crate) struct Ps(pub(crate) u64);

impl fmt::Display for Ps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut l = Line::new();
        let ps = self.0 as f64;
        let (v, unit) = if ps < 1e6 {
            (ps / 1e3, "ns")
        } else if ps < 1e9 {
            (ps / 1e6, "us")
        } else if ps < 1e12 {
            (ps / 1e9, "ms")
        } else {
            (ps / 1e12, "s")
        };
        let _ = if v < 10.0 {
            write!(l, "{v:.2} {unit}")
        } else if v < 100.0 {
            write!(l, "{v:.1} {unit}")
        } else {
            write!(l, "{v:.0} {unit}")
        };
        f.pad(l.as_str())
    }
}

/// Picoseconds in `d`.
pub(crate) fn ps(d: Duration) -> u64 {
    u64::try_from(d.as_nanos())
        .unwrap_or(u64::MAX / 1000)
        .saturating_mul(1000)
}

/// A case's samples, each a duration per operation in picoseconds.
pub(crate) struct Samples(BudgetVec<u64>);

/// What a case's samples come to.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Summary {
    pub(crate) n: usize,
    pub(crate) median: u64,
    pub(crate) p99: u64,
    /// Only from 1,000 samples.
    pub(crate) p999: Option<u64>,
}

impl Samples {
    pub(crate) fn new(budget: &Budget, capacity: usize) -> Result<Self, Fail> {
        Ok(Self(td_alloc::BudgetVec::with_capacity(budget, capacity)?))
    }

    /// One sample: `d` over `ops` operations.
    pub(crate) fn time(&mut self, d: Duration, ops: u64) -> Result<(), Fail> {
        self.ps(ps(d) / ops.max(1))
    }

    pub(crate) fn ps(&mut self, ps: u64) -> Result<(), Fail> {
        Ok(self.0.try_push(ps)?)
    }

    pub(crate) fn absorb(&mut self, other: &Samples) -> Result<(), Fail> {
        Ok(self.0.try_extend_from_slice(other.0.as_slice())?)
    }

    /// Sort the samples and read their ranks.
    pub(crate) fn summary(&mut self) -> Summary {
        let v = &mut *self.0;
        v.sort_unstable();
        let n = v.len();
        // The nearest-rank percentile.
        let rank = |q: f64| {
            let r = (q * n as f64).ceil() as usize;
            v.get(r.clamp(1, n.max(1)) - 1).copied().unwrap_or(0)
        };
        Summary {
            n,
            median: rank(0.5),
            p99: rank(0.99),
            p999: (n >= 1000).then(|| rank(0.999)),
        }
    }
}

/// The results table on stdout.
#[derive(Default)]
pub(crate) struct Report {
    cases: u32,
    met: u32,
    missed: u32,
}

/// Case names are padded to this.
const NAME: usize = 44;

impl Report {
    fn out(&self, args: fmt::Arguments<'_>) -> Result<(), Fail> {
        let mut o = io::stdout().lock();
        o.write_fmt(args)
            .and_then(|()| o.flush())
            .map_err(|e| Fail::Io("stdout", e))
    }

    /// A line of context, `# ` before it.
    pub(crate) fn say(&self, args: fmt::Arguments<'_>) -> Result<(), Fail> {
        self.out(format_args!("# {args}\n"))
    }

    fn table(&self) -> Result<(), Fail> {
        self.out(format_args!(
            "{:<NAME$} {:>7} {:>9} {:>9} {:>9}  note\n",
            "case", "samples", "median", "p99", "p99.9"
        ))
    }

    fn section(&self, name: &str) -> Result<(), Fail> {
        self.out(format_args!("[{name}]\n"))
    }

    /// One case's line.
    pub(crate) fn row(
        &mut self,
        case: fmt::Arguments<'_>,
        s: &Summary,
        note: fmt::Arguments<'_>,
    ) -> Result<(), Fail> {
        self.cases += 1;
        let mut name = Line::new();
        let _ = name.write_fmt(case);
        let mut p999 = Line::new();
        let _ = match s.p999 {
            Some(v) => write!(p999, "{}", Ps(v)),
            None => write!(p999, "-"),
        };
        self.out(format_args!(
            "{:<NAME$} {:>7} {:>9} {:>9} {:>9}  {note}\n",
            name.as_str(),
            s.n,
            Ps(s.median),
            Ps(s.p99),
            p999.as_str()
        ))
    }

    /// `value` (a median, picoseconds) against `t`, counted: the words
    /// for a case's note.
    pub(crate) fn target(&mut self, t: &Target, value: u64) -> Verdict {
        let met = value < t.under;
        if met {
            self.met += 1;
        } else {
            self.missed += 1;
        }
        Verdict { t: t.shown, met }
    }
}

/// A §20 target: a case's median under `under` picoseconds.
pub(crate) struct Target {
    /// The cases it holds for.
    pub(crate) what: &'static str,
    pub(crate) under: u64,
    /// `under`, as the report and DESIGN.md §20 write it.
    pub(crate) shown: &'static str,
}

const MS: u64 = 1_000_000_000;

/// The commit's time beside its sync, a one-transaction group.
pub(crate) const COMMIT: Target = Target {
    what: "a commit, beside its one device sync",
    under: MS,
    shown: "1 ms",
};
pub(crate) const POINT: Target = Target {
    what: "a cached point query, over the socket",
    under: MS / 20,
    shown: "50 us",
};
pub(crate) const SEARCH_PAGE: Target = Target {
    what: "a search answered in one page",
    under: 20 * MS,
    shown: "20 ms",
};
pub(crate) const SEARCH_PAGES: Target = Target {
    what: "a search of 3,300 hits, five pages",
    under: 25 * MS,
    shown: "25 ms",
};
pub(crate) const RECOVERY: Target = Target {
    what: "recovery of a full default ring",
    under: 10_000 * MS,
    shown: "10 s",
};

/// Every target: the table DESIGN.md §20 states, printed in each run's
/// header.
const TARGETS: &[&Target] = &[&COMMIT, &POINT, &SEARCH_PAGE, &SEARCH_PAGES, &RECOVERY];

/// A target's verdict, as a note writes it.
pub(crate) struct Verdict {
    t: &'static str,
    met: bool,
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let v = if self.met { "met" } else { "MISSED" };
        write!(f, "target under {}: {v}", self.t)
    }
}

/// A byte count as a log volume is written: KiB below a MiB.
pub(crate) struct Size(pub(crate) u64);

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 < 1 << 20 {
            write!(f, "{} KiB", self.0 >> 10)
        } else {
            write!(f, "{:.1} MiB", self.0 as f64 / f64::from(1u32 << 20))
        }
    }
}

/// A small deterministic generator (splitmix64).
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) const fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform below `n`, for `n` far below 2^64.
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    pub(crate) fn fill(&mut self, out: &mut [u8]) {
        for c in out.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            let n = c.len();
            c.copy_from_slice(v.get(..n).unwrap_or_default());
        }
    }
}

/// Mail-like text: words over a vocabulary that holds none of the
/// letters g, q, x and z, so that a term holding one is found exactly
/// where it was planted.
pub(crate) struct Words {
    bytes: BudgetVec<u8>,
    ends: BudgetVec<u32>,
}

const LETTERS: &[u8] = b"abcdefhijklmnoprstuvwy";
const VOCABULARY: u64 = 2048;

impl Words {
    pub(crate) fn new(budget: &Budget) -> Result<Self, Fail> {
        let mut rng = Rng::new(0x7764_6230);
        let mut bytes = td_alloc::BudgetVec::with_capacity(budget, 12 * VOCABULARY as usize)?;
        let mut ends = td_alloc::BudgetVec::with_capacity(budget, VOCABULARY as usize)?;
        for _ in 0..VOCABULARY {
            let len = 2 + rng.below(8);
            for _ in 0..len {
                let c = LETTERS
                    .get(rng.below(LETTERS.len() as u64) as usize)
                    .copied()
                    .unwrap_or(b'a');
                bytes.try_push(c)?;
            }
            ends.try_push(bytes.len() as u32)?;
        }
        Ok(Self { bytes, ends })
    }

    /// A word, skewed toward the vocabulary's front as text is.
    pub(crate) fn word(&self, rng: &mut Rng) -> &[u8] {
        let i = (rng.below(VOCABULARY) * rng.below(VOCABULARY) / VOCABULARY) as usize;
        let start = match i.checked_sub(1) {
            Some(p) => self.ends.get(p).copied().unwrap_or(0) as usize,
            None => 0,
        };
        let end = self.ends.get(i).copied().unwrap_or(0) as usize;
        self.bytes.get(start..end).unwrap_or_default()
    }

    /// About `words` words into `out`, space separated, with `term`
    /// among them if given; the bytes written, all ASCII.
    pub(crate) fn text(
        &self,
        rng: &mut Rng,
        words: usize,
        term: Option<&[u8]>,
        out: &mut [u8],
    ) -> usize {
        let at = rng.below(words.max(1) as u64) as usize;
        let mut n = 0;
        for i in 0..words {
            let w = match term {
                Some(t) if i == at => t,
                _ => self.word(rng),
            };
            let sep = usize::from(n > 0);
            let Some(d) = out.get_mut(n..n + sep + w.len()) else {
                break;
            };
            let (s, rest) = d.split_at_mut(sep);
            s.fill(b' ');
            rest.copy_from_slice(w);
            n += sep + w.len();
        }
        n
    }
}

/// Whether `hay` holds `needle`.
pub(crate) fn contains(hay: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

/// A rate per second of `amount` over `ps` picoseconds.
pub(crate) fn per_second(amount: f64, ps: u64) -> f64 {
    if ps == 0 {
        0.0
    } else {
        amount * 1e12 / ps as f64
    }
}
