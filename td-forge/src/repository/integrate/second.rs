//! One second run of a check that may have failed by chance (DESIGN.md, "A
//! second run").
use super::*;
use jobs::ready::{self, failed_steps as failed, manifest_entries as entries, Failed, Record};

/// What the store keeps of a failure.
const KEPT: usize = 4096;

/// The first run of a check that the forge runs again by itself.
pub(super) struct First {
    pub(super) attempt: u64,
    pub(super) evidence: [u8; 32],
    pub(super) job: [u8; 32],
    /// When it ended, since when the second one waits.
    pub(super) finished_ms: u64,
    failed: String,
}

impl First {
    pub(super) fn read(
        admission: &impl Reservations,
        db: &mut Db<'_>,
        revision: u64,
        key: &[u8; 32],
    ) -> Result<Option<Self>, Failure> {
        let mut first = None;
        let args = [Arg::Value(Uint(revision)), Arg::Value(Bytes(key))];
        db.query("second_run", &args, |r| {
            first = Some(Self {
                attempt: number(&r, 0)?,
                evidence: bytes(&r, 1)?,
                job: bytes(&r, 2)?,
                failed: td_alloc::string_in(admission, text(&r, 3)?)
                    .map_err(|_| refs::Error::Allocation)?,
                finished_ms: number(&r, 4)?,
            });
            Ok::<_, Failure>(())
        })?;
        Ok(first)
    }

    /// The first run of this check, if it was given another.
    pub(super) fn of(
        admission: &impl Reservations,
        db: &mut Db<'_>,
        revision: u64,
        key: &[u8; 32],
        check: &Check,
    ) -> Result<Option<Self>, Failure> {
        match check.second {
            true => Self::read(admission, db, revision, key),
            false => Ok(None),
        }
    }

    /// The first run of the check that the branch passed on the main it lands
    /// on, where that is another than its own, and how that check stands.
    pub(super) fn on_main(
        admission: &impl Reservations,
        db: &mut Db<'_>,
        revision: u64,
        (ticket, context): (&[u8; 32], &[u8; 32]),
        full: &Check,
    ) -> Result<Option<(Self, &'static str)>, Failure> {
        let key = match standing::exact(db, ticket, full)? {
            standing::Exact::Met(proof) if proof.key != *context => proof.key,
            _ => return Ok(None),
        };
        let check = Check::read(db, revision, &key)?;
        let first = Self::of(admission, db, revision, &key, &check)?;
        Ok(first.map(|first| (first, check.state)))
    }

    fn lines<'a>(&'a self, word: &'a str) -> impl Iterator<Item = &'a str> {
        let named = move |line: &'a str| line.strip_prefix(word)?.strip_prefix(' ');
        self.failed.lines().filter_map(named)
    }

    pub(super) fn steps(&self) -> impl Iterator<Item = &str> {
        self.lines("step")
    }

    /// The tests that the output named. Submitted code writes it.
    pub(super) fn tests(&self) -> impl Iterator<Item = &str> {
        self.lines("test")
    }

    /// The group's branches that change what a failed step tests.
    pub(super) fn branches(&self) -> impl Iterator<Item = &str> {
        self.lines("by")
    }

    /// Whether there was more to name than is kept.
    pub(super) fn more(&self) -> bool {
        self.failed.lines().last() == Some("more")
    }
}

/// Lines for the store, a word and a text each. One that finds no room
/// ends them.
struct Lines {
    buf: [u8; KEPT],
    used: usize,
    full: bool,
}

impl Lines {
    const MORE: &str = "more\n";

    fn new() -> Self {
        Self {
            buf: [0; KEPT],
            used: 0,
            full: false,
        }
    }

    fn put(&mut self, word: &str, text: std::fmt::Arguments<'_>) {
        let room = KEPT - Self::MORE.len();
        let Some(rest) = self.buf.get_mut(self.used..room).filter(|_| !self.full) else {
            return;
        };
        let size = rest.len();
        let mut out = &mut *rest;
        if writeln!(out, "{word} {text}").is_ok() {
            self.used += size - out.len();
        } else {
            self.full = true;
        }
    }

    fn text(&mut self) -> Result<&str, Failure> {
        if self.full {
            let end = self.used + Self::MORE.len();
            let place = self.buf.get_mut(self.used..end).ok_or_else(invalid)?;
            place.copy_from_slice(Self::MORE.as_bytes());
            self.used = end;
            self.full = false;
        }
        let kept = self.buf.get(..self.used).ok_or_else(invalid)?;
        Ok(std::str::from_utf8(kept).map_err(|_| invalid())?)
    }
}

/// What a step's tests are about.
#[derive(Debug, PartialEq)]
enum About<'a> {
    Crate(&'a str),
    /// td-builder, the engine and the recipes.
    Workspace,
    /// A recipe's own check, whose closure only the builder knows.
    Recipe(&'a str),
}

/// None for a step that runs no tests, which does not fail by chance.
fn about<'a>(kind: &str, name: &'a str) -> Option<About<'a>> {
    if kind == "recipe-check" {
        let (recipe, _) = name.rsplit_once('#')?;
        return Some(About::Recipe(recipe));
    }
    let tests = name.starts_with("cargo test ")
        || [
            " gate-crates crypto-cargo test ",
            " gate-crates native-compositor ",
        ]
        .iter()
        .any(|verb| name.contains(verb));
    if kind != "cargo" || !tests {
        return None;
    }
    if name.split(' ').any(|w| w == "--workspace") {
        return Some(About::Workspace);
    }
    let mut words = name.split(' ');
    words.find(|w| *w == "--manifest-path")?;
    let dir = words.next()?.strip_suffix("/Cargo.toml")?;
    Some(About::Crate(dir))
}

/// What failed steps test, in order, so that a path is looked up in it and
/// not compared with each.
#[derive(Default)]
struct Tested<'a> {
    workspace: bool,
    dirs: Vec<&'a str>,
    recipes: Vec<&'a str>,
}

impl<'a> Tested<'a> {
    fn of(
        admission: &impl Reservations,
        steps: impl Iterator<Item = About<'a>>,
    ) -> Result<Self, Failure> {
        let mut all = Self::default();
        let push = |to: &mut Vec<&'a str>, name| {
            td_alloc::push_in(admission, to, name).map_err(|_| refs::Error::Allocation)
        };
        for about in steps {
            match about {
                About::Crate(dir) => push(&mut all.dirs, dir)?,
                About::Workspace => all.workspace = true,
                About::Recipe(name) => {
                    push(&mut all.recipes, name)?;
                    push(&mut all.dirs, name.strip_suffix("-test").unwrap_or(name))?;
                }
            }
        }
        all.dirs.sort_unstable();
        all.recipes.sort_unstable();
        Ok(all)
    }

    /// Whether a change of this path is one of what is tested.
    fn has(&self, path: &[u8]) -> bool {
        let among = |names: &[&str], name: &[u8]| {
            let look = names.binary_search_by(|n| {
                ready::work(1);
                n.as_bytes().cmp(name)
            });
            look.is_ok()
        };
        // Its members and what they read stand beside the crates.
        let workspace = !path.starts_with(b"td-") && !path.ends_with(b".md");
        let file = path.rsplit(|b| *b == b'/').next();
        let recipe = file.and_then(|file| file.strip_suffix(b".rs"));
        let mut above = path.iter().enumerate().filter(|(_, b)| **b == b'/');
        (self.workspace && workspace)
            || recipe.is_some_and(|name| among(&self.recipes, name))
            || above.any(|(end, _)| path.get(..end).is_some_and(|dir| among(&self.dirs, dir)))
    }
}

/// Whether every step that failed ran again and passed. One whose pass was
/// earned by another run did not.
pub(super) fn ran(
    admission: &impl Reservations,
    first: &[u8],
    second: &[u8],
) -> Result<bool, Failure> {
    let mut answers = Vec::new();
    for e in entries(second) {
        let answer = (e.kind, e.name, e.answer == "pass");
        td_alloc::push_in(admission, &mut answers, answer).map_err(|_| refs::Error::Allocation)?;
    }
    // One that did not pass comes before the passes of its step.
    answers.sort_unstable();
    let passed = |step: &Failed<'_>| {
        let at = answers.partition_point(|(kind, name, _)| {
            ready::work(1);
            (*kind, *name) < (step.kind, step.name)
        });
        answers.get(at) == Some(&(step.kind, step.name, true))
    };
    let steps = failed(admission, first)?;
    Ok(!steps.is_empty() && steps.iter().all(passed))
}

/// What the store keeps of a red report that calls for a second run, or None
/// for one that does not: there is no whole account of it, as after a guest
/// that did not complete or where its manifest was cut, or a step failed that
/// runs no tests.
pub(super) struct Account {
    /// The tests that the output names.
    tests: Lines,
    lines: Lines,
    /// The report's manifest, to see whose change a step is about.
    manifest: Vec<u8>,
}

impl Account {
    pub(super) fn of(
        admission: &impl Reservations,
        report: &Record<'_>,
    ) -> Result<Option<Self>, Failure> {
        let steps = failed(admission, report.manifest)?;
        if report.verdict != "fail"
            || ready::manifest_omitted(report.manifest) > 0
            || steps.is_empty()
            || steps.iter().any(|s| about(s.kind, s.name).is_none())
        {
            return Ok(None);
        }
        let mut tests = Lines::new();
        let heading = ready::FAILED_TESTS.as_bytes();
        let mut at = report.log.windows(heading.len());
        let at = at.rposition(|w| w == heading).map(|at| at + heading.len());
        let names = at.and_then(|at| report.log.get(at..)?.strip_prefix(b"\n"));
        for name in names.unwrap_or_default().split(|b| *b == b'\n') {
            let Some(name) = name.strip_prefix(b"  ") else {
                break;
            };
            if name == ready::MORE_TESTS.as_bytes() {
                tests.full = true;
            }
            let plain = name.iter().all(|b| matches!(b, b' '..=b'~'));
            if let (true, Ok(name)) = (plain, std::str::from_utf8(name)) {
                tests.put("test", format_args!("{name}"));
            }
        }
        let mut manifest = Vec::new();
        td_alloc::extend_from_slice_in(admission, &mut manifest, report.manifest)
            .map_err(|_| refs::Error::Allocation)?;
        Ok(Some(Self {
            tests,
            lines: Lines::new(),
            manifest,
        }))
    }

    /// What the store keeps, after the branches that are in it already. The
    /// names of tests come last, as submitted code writes them.
    fn text<'l>(
        tests: &mut Lines,
        lines: &'l mut Lines,
        steps: &[Failed<'_>],
    ) -> Result<&'l str, Failure> {
        for step in steps {
            lines.put("step", format_args!("{}: {}", step.kind, step.name));
        }
        let more = tests.full;
        for name in tests.text()?.lines() {
            if let Some(name) = name.strip_prefix("test ") {
                lines.put("test", format_args!("{name}"));
            }
        }
        lines.full |= more;
        lines.text()
    }

    /// Whether the candidate's branch changes what a failed step tests, as far
    /// as the step's name says. The push that was checked says so, wherever
    /// main, the PRs below it and the branch are by now: a check outlives a
    /// move of main.
    fn changed(
        admission: &impl Reservations,
        path: &Path,
        ticket: &[u8; 32],
        tested: &Tested<'_>,
    ) -> Result<bool, Failure> {
        let mut own = None;
        connect(|db| {
            let revision = stack::lease(db, ticket)?.revision;
            db.query("ticket", &[Arg::Value(Bytes(ticket))], |r| {
                let copy = |s: std::fmt::Arguments<'_>| {
                    td_alloc::format_in(admission, s).map_err(|_| refs::Error::Allocation)
                };
                let topic = copy(format_args!("{}", text(&r, 0)?))?;
                let push = copy(format_args!("{revision}:{}", text(&r, 1)?))?;
                own = Some((topic, push, copy(format_args!("{}", text(&r, 6)?))?));
                Ok::<_, Failure>(())
            })
        })?;
        let (topic, push, source) = own.ok_or(Failure::MissingCandidate)?;
        let raw = jobs::collect(admission, |out| {
            let paths = Comparison::Paths;
            compare(admission, path, &topic, &push, &source, paths, out)
        })?;
        let hit = light::paths(&raw).flatten().any(|path| tested.has(path));
        Ok(hit)
    }

    /// Whether the check is run again, and then what the store keeps.
    pub(super) fn again(
        &mut self,
        admission: &impl Reservations,
        path: &Path,
        ticket: &[u8; 32],
        group: Option<&group::Formed>,
    ) -> Result<Option<&str>, Failure> {
        let Self {
            tests,
            lines,
            manifest,
        } = self;
        let steps = failed(admission, manifest)?;
        let abouts = || steps.iter().map(|s| about(s.kind, s.name));
        let tested = Tested::of(admission, abouts().flatten())?;
        if let Some(group) = group {
            for (ticket, topic) in group.branches() {
                match Self::changed(admission, path, ticket, &tested) {
                    Ok(true) => lines.put("by", format_args!("{topic}")),
                    Ok(false) => {}
                    // The pages lack a name. That is no reason to call the
                    // group's failure one of its branches'.
                    Err(e) => {
                        let mut err = io::stderr().lock();
                        let _ = write!(err, "td-forge: what {topic} changes is not known: ");
                        let _ = crate::report(&e, &mut err);
                    }
                }
            }
            return Self::text(tests, lines, &steps).map(Some);
        }
        // On hold it waits for its second run too.
        if standing::mark_of(admission, path, ticket)?.is_none() {
            return Ok(None);
        }
        // Only the builder knows what else a recipe's check reads.
        let unknown = abouts().any(|about| matches!(about, None | Some(About::Recipe(_))));
        if unknown || Self::changed(admission, path, ticket, &tested)? {
            return Ok(None);
        }
        Self::text(tests, lines, &steps).map(Some)
    }
}

/// How an issue names a step.
struct Short<'a>(&'a str);

impl std::fmt::Display for Short<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (kind, name) = self.0.split_once(": ").unwrap_or(("", self.0));
        match about(kind, name) {
            Some(About::Crate(dir)) if name.contains(" native-compositor ") => {
                write!(f, "{dir}'s window tests")
            }
            Some(About::Crate(dir)) => write!(f, "{dir}'s tests"),
            Some(About::Workspace) => f.write_str("the workspace's tests"),
            Some(About::Recipe(name)) => write!(f, "recipe check {name}"),
            None => f.write_str(name),
        }
    }
}

/// Who files them. No person or agent has this name.
const ACTOR: &str = "td-forge";
const ABOUT: &str = "These tests failed in a check and passed when the forge ran the check \
a second time on the same tree. The newest are last.\n";

/// File what failed by chance: an issue for each step, or a line more in the
/// open one it has. `topics` are all the check covered. It has passed whatever
/// becomes of this.
pub(super) fn file<'a, I: Iterator<Item = &'a str>>(
    admission: &impl Reservations,
    first: &First,
    topics: impl Fn() -> I,
) {
    for step in first.steps() {
        if let Err(e) = file_step(admission, first, step, topics()) {
            let mut err = io::stderr().lock();
            let _ = write!(err, "td-forge: no issue for {}: ", Short(step));
            let _ = crate::report(&e, &mut err);
        }
    }
}

fn file_step<'a>(
    admission: &impl Reservations,
    first: &First,
    step: &str,
    topics: impl Iterator<Item = &'a str>,
) -> Result<(), Failure> {
    let mut title = [0; issues::MAX_TITLE];
    let title = format_into(&mut title, format_args!("Fails by chance: {}", Short(step)))
        .map_err(|_| invalid())?;
    let mut line = [0; LINE];
    let line = in_issue(&mut line, first, topics)?;
    issues::note(admission, title, ABOUT, line, issues::By::person(ACTOR))
}

/// Room for the names of a group's branches, of 200 bytes each, eight tests'
/// names of 95 bytes and the job. An issue's description takes 4096.
const LINE: usize = 2560;

fn in_issue<'a, 'l>(
    line: &'l mut [u8; LINE],
    first: &First,
    topics: impl Iterator<Item = &'a str>,
) -> Result<&'l str, Failure> {
    let mut out = line.as_mut_slice();
    write!(out, "- {}", overrides::Utc(checks::timestamp_ms()))?;
    let mut topics = topics.map(issues::short).peekable();
    let mut named = 0;
    while let Some(topic) = topics.next() {
        let between = match topics.peek() {
            None if named > 0 => " and ",
            _ => ", ",
        };
        write!(out, "{between}{topic}")?;
        named += 1;
    }
    if named > 1 {
        out.write_all(b" together")?;
    }
    out.write_all(b":")?;
    // A name too many is on the PR's page.
    for test in first.tests().take(8).filter(|t| t.len() < 96) {
        write!(out, " {test}")?;
    }
    writeln!(out, " (job {})", Id::Sha256(first.job))?;
    let left = out.len();
    let line = line.get(..LINE - left).ok_or_else(invalid)?;
    Ok(std::str::from_utf8(line).map_err(|_| invalid())?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_step_is_about_the_crate_whose_tests_it_runs() {
        let cargo = |name| about("cargo", name).map(|a| format!("{a:?}"));
        let one = Some(r#"Crate("td-one")"#.to_owned());
        for (name, want) in [
            (
                "cargo test --frozen --manifest-path td-one/Cargo.toml",
                &one,
            ),
            (
                "td-builder gate-crates native-compositor --manifest-path td-one/Cargo.toml",
                &one,
            ),
            (
                "/x/td-builder gate-crates crypto-cargo test --manifest-path td-one/Cargo.toml",
                &one,
            ),
            (
                "cargo test --frozen --workspace",
                &Some("Workspace".to_owned()),
            ),
            (
                "cargo clippy --frozen --manifest-path td-one/Cargo.toml",
                &None,
            ),
            (
                "/x/td-builder gate-crates crypto-cargo clippy --manifest-path td-one/Cargo.toml",
                &None,
            ),
            ("cargo test --frozen", &None),
        ] {
            assert_eq!(&cargo(name), want, "{name}");
        }
        assert_eq!(about("gate", "store-gc"), None);
        assert_eq!(about("preflight", "net-test"), None);
        // The tests of the recipes, as the builder names them, and what it
        // records where nothing says why the check targets failed.
        let tests = about("recipe-check", "recipe-rs#0").unwrap();
        assert_eq!(tests, About::Recipe("recipe-rs"));
        assert_eq!(about("gate", "check-targets"), None);
        let recipe = about("recipe-check", "td-one-test#1").unwrap();
        assert_eq!(recipe, About::Recipe("td-one-test"));
        for (about, path, own) in [
            (About::Crate("td-one"), "td-one/src/main.rs", true),
            (About::Crate("td-one"), "td-ones/src/main.rs", false),
            (About::Crate("td-one"), "td-one", false),
            (About::Workspace, "Cargo.lock", true),
            (About::Workspace, "other/src/lib.rs", true),
            (About::Workspace, "other/README.md", false),
            (About::Workspace, "td-one/src/main.rs", false),
            (About::Recipe("td-one-test"), "other/td-one-test.rs", true),
            (About::Recipe("td-one-test"), "td-one/src/main.rs", true),
            (About::Recipe("td-one-test"), "other/td-one.rs", false),
        ] {
            let what = format!("{about:?} {path}");
            let alloc = td_alloc::Alloc::UNLIMITED;
            // Beside others, as each is looked up among all.
            let others = ["a", "td-on", "td-one-", "z"].map(About::Crate);
            let tested = Tested::of(&alloc, others.into_iter().chain([about]));
            assert_eq!(tested.ok().unwrap().has(path.as_bytes()), own, "{what}");
        }
    }

    #[test]
    fn each_step_that_failed_must_have_passed_again() {
        let alloc = td_alloc::Alloc::UNLIMITED;
        let line = |name: &str, answer: &str| format!("gate\t{name}\t{answer}\t-\t1\t-\tthis\n");
        let first = line("a", "fail") + &line("b", "fail") + &line("c", "pass");
        let ran = |second: &str| {
            ran(&alloc, first.as_bytes(), second.as_bytes())
                .ok()
                .unwrap()
        };
        let passed = line("b", "pass") + &line("a", "pass");
        assert!(ran(&passed));
        assert!(ran(&(passed.clone()
            + &line("c", "fail")
            + &line("a", "pass"))));
        assert!(!ran(&(passed.clone() + &line("a", "fail"))));
        assert!(!ran(&(passed + &line("b", "reused"))));
        assert!(!ran(&line("a", "pass")));
        assert!(!ran(""));
        assert!(!super::ran(&alloc, b"", line("a", "pass").as_bytes())
            .ok()
            .unwrap());
    }

    /// Submitted code can write a manifest of all the bytes it may have.
    #[test]
    fn a_hostile_manifest_costs_a_second_run_little_more_than_its_size() {
        const SIZE: usize = 4 << 20;
        let alloc = td_alloc::Alloc::UNLIMITED;
        let all = |answer: &str| -> String {
            let line = |i| format!("recipe-check\tr{i}#0\t{answer}\t-\t1\t-\tthis\n");
            (0..100_000).map(line).collect()
        };
        let (first, second) = (all("fail"), all("pass"));
        assert!(first.len() > SIZE - SIZE / 8 && first.len() <= SIZE);
        let (hit, work) = ready::counted::during(|| {
            assert!(ran(&alloc, first.as_bytes(), second.as_bytes())
                .ok()
                .unwrap());
            let steps = failed(&alloc, first.as_bytes()).ok().unwrap();
            let abouts = steps.iter().filter_map(|s| about(s.kind, s.name));
            let tested = Tested::of(&alloc, abouts).ok().unwrap();
            (0..10_000).any(|i| tested.has(format!("a/b/c/{i}.rs").as_bytes()))
        });
        assert!(!hit);
        assert!(work < 6 * SIZE, "{work}");
    }

    /// `said` is what a step wrote, never a step.
    #[test]
    fn a_line_of_output_is_no_failed_step() {
        let alloc = td_alloc::Alloc::UNLIMITED;
        let line = "said\tgate\tfail\t-\t1\t-\tthis\n";
        let manifest = line.repeat((4 << 20) / line.len());
        let (steps, work) = ready::counted::during(|| failed(&alloc, manifest.as_bytes()));
        assert!(steps.ok().unwrap().is_empty());
        assert_eq!(entries(manifest.as_bytes()).count(), 0);
        assert!(work <= manifest.len(), "{work}");
    }

    #[test]
    fn what_sums_up_other_steps_is_none_of_its_own() {
        let named = |text: &str| {
            let steps = failed(&td_alloc::Alloc::UNLIMITED, text.as_bytes());
            let steps = steps.ok().unwrap();
            steps.iter().map(|s| s.name.to_owned()).collect::<Vec<_>>()
        };
        let sums = "preflight\tcargo-test\tfail\tk\t1\t-\tthis\n\
gate\trecipe-checks\tfail\tk\t1\t-\tthis\n";
        assert_eq!(named(sums), ["cargo-test", "recipe-checks"]);
        let leaves = "cargo\tone\tfail\tk\t1\t-\tthis\n\
cargo\ttwo\tpass\tk\t1\t-\tthis\nrecipe-check\tthree#0\tfail\tk\t1\t-\tthis\n";
        assert_eq!(named(&format!("{sums}{leaves}")), ["one", "three#0"]);
    }

    #[test]
    fn names_that_find_no_room_are_said_to_be_more() {
        let mut lines = Lines::new();
        lines.put("step", format_args!("cargo: one"));
        lines.put("test", format_args!("{}", "x".repeat(KEPT)));
        lines.put("test", format_args!("short"));
        assert_eq!(lines.text().ok().unwrap(), "step cargo: one\nmore\n");
        let mut full = Lines::new();
        for _ in 0..KEPT {
            full.put("test", format_args!("a"));
        }
        let text = full.text().ok().unwrap();
        assert!(text.len() <= KEPT && text.ends_with("test a\nmore\n"));
        let first = First {
            attempt: 1,
            evidence: [0; 32],
            job: [0; 32],
            finished_ms: 0,
            failed: "step cargo: one\ntest a b\nby refs/heads/x\nmore\n".to_owned(),
        };
        assert_eq!(first.steps().collect::<Vec<_>>(), ["cargo: one"]);
        assert_eq!(first.tests().collect::<Vec<_>>(), ["a b"]);
        assert_eq!(first.branches().collect::<Vec<_>>(), ["refs/heads/x"]);
        assert!(first.more());
        let whole = First {
            failed: "step cargo: one\ntest reads_more\n".to_owned(),
            ..first
        };
        assert!(!whole.more());
    }

    #[test]
    fn the_longest_names_fit_an_issue_s_line() {
        let test = format!("test {}\n", "t".repeat(95));
        let first = First {
            attempt: 1,
            evidence: [0; 32],
            job: [0; 32],
            finished_ms: 0,
            failed: test.repeat(9),
        };
        let topic = format!("refs/heads/{}", "b".repeat(200));
        let mut line = [0; LINE];
        let topics = std::iter::repeat_n(topic.as_str(), group::MOST);
        let line = in_issue(&mut line, &first, topics).ok().unwrap();
        assert_eq!(line.matches(&"t".repeat(95)).count(), 8);
        assert_eq!(line.matches(&"b".repeat(200)).count(), group::MOST);
        assert!(line.ends_with(")\n"));
        for (topics, named) in [
            (&["a", "b"][..], ", a and b together: t"),
            (&["a"], ", a: t"),
        ] {
            let mut line = [0; LINE];
            let line = in_issue(&mut line, &first, topics.iter().copied());
            assert!(line.ok().unwrap().contains(named));
        }
    }

    #[test]
    fn an_issue_s_title_says_the_step_shortly() {
        for (step, title) in [
            (
                "cargo: cargo test --frozen --manifest-path td-one/Cargo.toml",
                "td-one's tests",
            ),
            (
                "cargo: td-builder gate-crates native-compositor --manifest-path td-two/Cargo.toml",
                "td-two's window tests",
            ),
            (
                "cargo: cargo test --frozen --workspace",
                "the workspace's tests",
            ),
            ("recipe-check: td-one-test#1", "recipe check td-one-test"),
        ] {
            assert_eq!(Short(step).to_string(), title);
        }
    }
}
