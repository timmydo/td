//! Reading a report's per-check manifest for timings. Its framing and the
//! run it names are checked where the report is parsed; its entries are
//! the trusted builder's attestation from inside the guest, which nothing
//! here judges.
use super::*;

/// The kinds of steps that CHECKS.md names. `said` is none.
const KINDS: &[&str] = &["cargo", "preflight", "gate", "recipe-check", "phase", "key"];
/// The answers that it names.
const ANSWERS: &[&str] = &["pass", "fail", "reused", "deferred", "skipped", "-"];
/// The builder's bound for a name and a detail.
const FIELD: usize = 512;
/// How many characters the builder keeps of what a step wrote, a byte each
/// at least.
const SAID: usize = 16 * 1024;
/// The most bytes of one: `\u{fffd}`, for a byte that is not UTF-8.
const ESCAPED: usize = 8;

/// Counts what a reader does, for tests with a manifest made to cost much.
#[cfg(not(test))]
pub(in crate::repository::integrate) fn work(_: usize) {}
#[cfg(test)]
pub(in crate::repository::integrate) use counted::work;

#[cfg(test)]
pub(in crate::repository::integrate) mod counted {
    use std::cell::Cell;
    thread_local!(static WORK: Cell<usize> = const { Cell::new(0) });

    pub(in crate::repository::integrate) fn work(done: usize) {
        WORK.with(|w| w.set(w.get().saturating_add(done)));
    }

    /// What this thread did in `f`.
    pub(in crate::repository::integrate) fn during<T>(f: impl FnOnce() -> T) -> (T, usize) {
        WORK.with(|w| w.set(0));
        let value = f();
        (value, WORK.with(Cell::get))
    }
}

/// One entry: `KIND NAME ANSWER KEY MILLIS DETAIL ORIGIN`, tab-separated.
#[derive(Clone, Copy)]
pub(in crate::repository::integrate) struct Entry<'a> {
    pub kind: &'a str,
    pub name: &'a str,
    pub answer: &'a str,
    pub millis: u64,
    pub detail: &'a str,
}

fn lines(manifest: &[u8]) -> impl Iterator<Item = &str> {
    let text = std::str::from_utf8(manifest).unwrap_or_default();
    text.lines().inspect(|line| work(line.len() + 1))
}

/// Whether the builder writes a step so.
fn step(kind: &str, name: &str) -> bool {
    KINDS.contains(&kind) && (1..=FIELD).contains(&name.len())
}

fn entry(line: &str) -> Option<Entry<'_>> {
    let mut fields = line.split('\t');
    let kind = fields.next()?;
    let name = fields.next()?;
    let answer = fields.next()?;
    let _key = fields.next()?;
    let millis = fields.next()?.parse().ok()?;
    let detail = fields.next()?;
    let whole = fields.next()? == "this" && fields.next().is_none();
    let known = ANSWERS.contains(&answer) && detail.len() <= FIELD;
    (whole && known && step(kind, name)).then_some(Entry {
        kind,
        name,
        answer,
        millis,
        detail,
    })
}

pub(in crate::repository::integrate) fn entries(
    manifest: &[u8],
) -> impl Iterator<Item = Entry<'_>> {
    lines(manifest).filter_map(entry)
}

/// `said KIND NAME TEXT`, as the builder writes it.
fn said(line: &str) -> Option<(&str, &str, &str)> {
    let mut fields = line.strip_prefix("said\t")?.split('\t');
    let (kind, name, text) = (fields.next()?, fields.next()?, fields.next()?);
    let whole = fields.next().is_none() && text.len() <= SAID * ESCAPED;
    (whole && step(kind, name)).then_some((kind, name, text))
}

/// A step that failed. No other has its kind and name.
#[derive(Clone, Copy)]
pub(in crate::repository::integrate) struct Failed<'a> {
    pub kind: &'a str,
    pub name: &'a str,
    said: Option<&'a str>,
    /// Where it stands in the manifest, and whether an entry says so.
    at: usize,
    failed: bool,
}

impl<'a> Failed<'a> {
    /// What it wrote last, if the manifest has it: text of submitted code.
    pub(in crate::repository::integrate) fn said(&self) -> Option<impl Iterator<Item = char> + 'a> {
        self.said.map(|text| unescaped(text).take(SAID))
    }
}

/// The steps that failed, in the manifest's order, each once and with the
/// last line that has its output, for the builder writes that after the step
/// has ended. The preflight and the gate that only sum up others are left out.
pub(in crate::repository::integrate) fn failed<'a>(
    admission: &impl Reservations,
    manifest: &'a [u8],
) -> Result<Vec<Failed<'a>>, Failure> {
    let mut steps = Vec::new();
    let (mut cargo, mut recipe) = (false, false);
    for (at, line) in lines(manifest).enumerate() {
        let (kind, name, said, failed) = match (said(line), entry(line)) {
            (Some((kind, name, text)), _) => (kind, name, Some(text), false),
            (None, Some(e)) if e.answer == "fail" => (e.kind, e.name, None, true),
            _ => continue,
        };
        cargo |= failed && kind == "cargo";
        recipe |= failed && kind == "recipe-check";
        let step = Failed {
            kind,
            name,
            said,
            at,
            failed,
        };
        td_alloc::push_in(admission, &mut steps, step).map_err(|_| refs::Error::Allocation)?;
    }
    steps.sort_unstable_by(|a, b| {
        work(1);
        (a.kind, a.name, a.at).cmp(&(b.kind, b.name, b.at))
    });
    steps.dedup_by(|next, kept| {
        let same = (next.kind, next.name) == (kept.kind, kept.name);
        if same {
            kept.said = next.said.or(kept.said);
            if next.failed && !kept.failed {
                (kept.at, kept.failed) = (next.at, true);
            }
        }
        same
    });
    steps.retain(|step| {
        step.failed
            && !(cargo && (step.kind, step.name) == ("preflight", "cargo-test"))
            && !(recipe && (step.kind, step.name) == ("gate", "recipe-checks"))
    });
    steps.sort_unstable_by_key(|step| step.at);
    Ok(steps)
}

/// The characters of text escaped as Rust writes a string. A backslash that
/// begins no such escape stands for itself.
fn unescaped(text: &str) -> impl Iterator<Item = char> + '_ {
    let mut rest = text;
    std::iter::from_fn(move || {
        let (c, used) = match escape(rest) {
            Some(read) => read,
            None => rest.chars().next().map(|c| (c, c.len_utf8()))?,
        };
        work(used);
        rest = rest.get(used..)?;
        Some(c)
    })
}

/// The character of an escape that `text` begins with, and its length.
fn escape(text: &str) -> Option<(char, usize)> {
    let after = text.strip_prefix('\\')?;
    let c = match after.bytes().next()? {
        b'n' => '\n',
        b't' => '\t',
        b'r' => '\r',
        c @ (b'\\' | b'\'' | b'"') => char::from(c),
        b'u' => {
            let hex = after.strip_prefix("u{")?;
            // Six digits are the most.
            let mut near = hex.bytes().take(7).inspect(|_| work(1));
            let digits = hex.get(..near.position(|b| b == b'}')?)?;
            if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let c = char::from_u32(u32::from_str_radix(digits, 16).ok()?)?;
            return Some((c, digits.len() + r"\u{}".len()));
        }
        _ => return None,
    };
    Some((c, 2))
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
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn steps(manifest: &str) -> Vec<(String, Option<String>)> {
        let steps = failed(&td_alloc::Alloc::UNLIMITED, manifest.as_bytes());
        let read = |s: &Failed<'_>| (s.name.to_owned(), s.said().map(|text| text.collect()));
        steps.ok().unwrap().iter().map(read).collect()
    }

    #[test]
    fn what_a_step_said_is_read_as_it_was_written() {
        let read = |text: &str| {
            let step = "cargo\ta\tfail\t-\t1\t-\tthis\n";
            let all = steps(&format!("{step}said\tcargo\ta\t{text}\nend 1 0\n"));
            all.first().and_then(|(_, said)| said.clone())
        };
        let text = r#"a\n\tb\\n\r\u{1b}\u{3bb}\'\"\u{fffd}\u{10ffff}"#;
        let want = "a\n\tb\\n\r\u{1b}λ'\"\u{fffd}\u{10ffff}";
        assert_eq!(read(text).as_deref(), Some(want));
        assert_eq!(read("").as_deref(), Some(""));
        // What Rust does not write so stands for itself.
        let not = r"\u{110000}\u{zz}\u{+1b}\ux\u{0000001b}\u{}\q\u{\";
        assert_eq!(read(not).as_deref(), Some(not));
        assert_eq!(read(&"x".repeat(SAID * ESCAPED)).unwrap().len(), SAID);
        assert_eq!(read(&"x".repeat(SAID * ESCAPED + 1)), None);
        assert_eq!(read("a\tb"), None);
    }

    #[test]
    fn a_step_that_failed_is_listed_once_with_its_last_words() {
        let fail = |kind: &str, name: &str| format!("{kind}\t{name}\tfail\t-\t1\t-\tthis\n");
        let said = |kind: &str, name: &str, text: &str| format!("said\t{kind}\t{name}\t{text}\n");
        let manifest = [
            said("gate", "b", "early"),
            fail("gate", "b"),
            fail("cargo", "a"),
            fail("gate", "a"),
            fail("gate", "b"),
            fail("said", "c"),
            fail("other", "d"),
            fail("gate", ""),
            fail("gate", &"e".repeat(FIELD + 1)),
            format!("gate\tf\tfail\t-\t1\t{}\tthis\n", "e".repeat(FIELD + 1)),
            "gate\tf\tfailed\t-\t1\t-\tthis\n".to_owned(),
            said("cargo", "a", "one"),
            said("gate", "b", "last"),
            said("gate", "passed", "nothing"),
            said("other", "a", "nothing"),
        ];
        let some = |name: &str, text: &str| (name.to_owned(), Some(text.to_owned()));
        assert_eq!(
            steps(&manifest.concat()),
            [some("b", "last"), some("a", "one"), ("a".to_owned(), None)]
        );
    }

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
