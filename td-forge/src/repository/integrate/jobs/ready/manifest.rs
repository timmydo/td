//! Reading a report's per-check manifest for timings. Its framing and the
//! run it names are checked where the report is parsed; its entries are
//! the trusted builder's attestation from inside the guest, which nothing
//! here judges.
use super::*;

/// One entry: `KIND NAME ANSWER KEY MILLIS DETAIL ORIGIN`, tab-separated.
#[derive(Clone, Copy)]
pub(in crate::repository::integrate) struct Entry<'a> {
    pub kind: &'a str,
    pub name: &'a str,
    pub answer: &'a str,
    pub millis: u64,
    pub detail: &'a str,
}

pub(in crate::repository::integrate) fn entries(
    manifest: &[u8],
) -> impl Iterator<Item = Entry<'_>> {
    std::str::from_utf8(manifest)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let kind = fields.next()?;
            let name = fields.next()?;
            let answer = fields.next()?;
            let _key = fields.next()?;
            let millis = fields.next()?.parse().ok()?;
            let detail = fields.next()?;
            (fields.next()? == "this" && fields.next().is_none()).then_some(Entry {
                kind,
                name,
                answer,
                millis,
                detail,
            })
        })
}

/// How many answers of the run it has not, as it says itself.
pub(in crate::repository::integrate) fn omitted(manifest: &[u8]) -> u64 {
    let last = manifest.strip_suffix(b"\n").unwrap_or(manifest);
    let last = last.rsplit(|b| *b == b'\n').next().unwrap_or_default();
    std::str::from_utf8(last)
        .ok()
        .and_then(|last| last.strip_prefix("end ")?.split_once(' '))
        .and_then(|(_, omitted)| omitted.parse().ok())
        .unwrap_or(0)
}

/// A detail word in milliseconds: `compile=1234`, or `build=40.1` seconds.
fn detail_millis(detail: &str, word: &str) -> u64 {
    let value = detail
        .split(' ')
        .find_map(|w| w.strip_prefix(word).and_then(|r| r.strip_prefix('=')))
        .unwrap_or_default();
    let Some((whole, fraction)) = value.split_once('.') else {
        return value.parse().unwrap_or(0);
    };
    let tenths = fraction.get(..1).and_then(|d| d.parse::<u64>().ok());
    whole
        .parse::<u64>()
        .ok()
        .zip(tenths)
        .map_or(0, |(s, t)| s.saturating_mul(1000).saturating_add(t * 100))
}

/// Where a run's time went, summed per kind; lanes overlap, so the sums
/// can exceed the run's wall time.
#[derive(Default, PartialEq, Debug)]
pub(in crate::repository::integrate) struct Totals {
    pub checks: u64,
    pub reused: u64,
    pub deferred: u64,
    pub ready_ms: u64,
    pub preflights_ms: u64,
    pub cargo_ms: u64,
    pub cargo_compile_ms: u64,
    pub gates_ms: u64,
    pub recipe_checks_ms: u64,
    pub recipe_build_ms: u64,
}

pub(in crate::repository::integrate) fn totals(manifest: &[u8]) -> Totals {
    let mut t = Totals::default();
    for e in entries(manifest) {
        match e.kind {
            "phase" if e.name == "ready" => t.ready_ms = e.millis,
            "preflight" => t.preflights_ms = t.preflights_ms.saturating_add(e.millis),
            "cargo" => {
                t.cargo_ms = t.cargo_ms.saturating_add(e.millis);
                t.cargo_compile_ms = t
                    .cargo_compile_ms
                    .saturating_add(detail_millis(e.detail, "compile"));
            }
            "gate" => t.gates_ms = t.gates_ms.saturating_add(e.millis),
            "recipe-check" => {
                t.recipe_checks_ms = t.recipe_checks_ms.saturating_add(e.millis);
                t.recipe_build_ms = t
                    .recipe_build_ms
                    .saturating_add(detail_millis(e.detail, "build"));
            }
            _ => continue,
        }
        if matches!(e.kind, "cargo" | "gate" | "recipe-check") {
            t.checks = t.checks.saturating_add(1);
            t.reused = t.reused.saturating_add(u64::from(e.answer == "reused"));
            t.deferred = t.deferred.saturating_add(u64::from(e.answer == "deferred"));
        }
    }
    t
}

/// The worker's stderr line for a job's timings.
pub(super) fn log(manifest: &[u8]) {
    let t = totals(manifest);
    let _ = writeln!(
        io::stderr().lock(),
        "td-forge: timings manifest_bytes={} omitted={} checks={} reused={} deferred={} ready_ms={} preflights_ms={} cargo_ms={} cargo_compile_ms={} gates_ms={} recipe_checks_ms={} recipe_build_ms={}",
        manifest.len(),
        omitted(manifest),
        t.checks,
        t.reused,
        t.deferred,
        t.ready_ms,
        t.preflights_ms,
        t.cargo_ms,
        t.cargo_compile_ms,
        t.gates_ms,
        t.recipe_checks_ms,
        t.recipe_build_ms,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_split_compilation_from_the_rest() {
        let manifest = b"td-ready-manifest 1\ntree a\nagainst b\nbuilder c\nrecorder d\n\
phase\tready\t-\t-\t90000\t-\tthis\n\
preflight\tcargo-test\tpass\t-\t60000\t-\tthis\n\
cargo\tcargo test a\tpass\tcargo-binary\t40000\tcompile=30000\tthis\n\
cargo\tcargo test b\treused\tcargo-binary\t0\t-\tthis\n\
gate\tstore-gc\tpass\tk\t5000\t-\tthis\n\
recipe-check\tuutils#0\tdeferred\tk\t20000\tsetup=1.0 build=15.5 test=3.5\tthis\n\
cargo\tforged\tpass\t-\t1\t-\tmain\n\
end 6 0\n";
        assert_eq!(
            totals(manifest),
            Totals {
                checks: 4,
                reused: 1,
                deferred: 1,
                ready_ms: 90000,
                preflights_ms: 60000,
                cargo_ms: 40000,
                cargo_compile_ms: 30000,
                gates_ms: 5000,
                recipe_checks_ms: 20000,
                recipe_build_ms: 15500,
            }
        );
        assert_eq!(totals(b""), Totals::default());
        assert_eq!((omitted(manifest), omitted(b"")), (0, 0));
        assert_eq!(omitted(b"cargo\tend 1 2\nend 6 31\n"), 31);
    }
}
