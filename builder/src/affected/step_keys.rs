//! What a crate's Cargo step depends on, as one digest of contents alone,
//! so a pass answers the same step of another commit on a machine that has
//! neither the commit nor its journal (CHECKS.md, "Reused passes").
//!
//! The key follows `narrow_cargo_commands`: a path whose change selects a
//! step is in the step's key. One class is not: a file of `builder/`, where
//! the crate neither runs td-builder nor reads its files. The running
//! td-builder's code that builds, runs and judges a step is in every key
//! (`engine_set::STEP_JUDGES`, `PREFLIGHT_RECORDER_DIGEST`).

use super::*;
use crate::sha256::{to_base16, Sha256};

/// What one tracked path is to the crate steps.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum Class {
    /// A file of the roster crate at this place.
    Crate(usize),
    Builder,
    /// A document outside the crates: its readers'.
    Document,
    ControlEngine,
    RecipeDefinition,
    Evaluator,
    /// Every step's.
    Shared,
    /// The debt inventory, which a guard reads before every run.
    Nothing,
}

pub(super) fn class(roster: &[GateCrate], path: &str) -> Class {
    let top = path.split('/').next().unwrap_or(path);
    if path == crate::allocation_guard::INVENTORY {
        Class::Nothing
    } else if let Some(at) = roster.iter().position(|c| c.name == top && c.name != path) {
        Class::Crate(at)
    } else if top == "builder" {
        Class::Builder
    } else if outside_document(roster, path) {
        Class::Document
    } else if CONTROL_ENGINE_SOURCES.contains(&path) {
        Class::ControlEngine
    } else if recipe_definition(path) {
        Class::RecipeDefinition
    } else if evaluator_source(path) {
        Class::Evaluator
    } else {
        Class::Shared
    }
}

fn refused<E>(_: E) -> String {
    String::new()
}

/// A tree's entry as git lists it: `MODE TYPE OBJECT\tPATH`.
type Entry<'a> = (&'a str, &'a str);

/// Every entry of `tree`, in path order, with its path.
fn entries<'a>(admission: &allocation::Alloc, listing: &'a str) -> Result<Vec<Entry<'a>>, String> {
    let mut out = Vec::new();
    for entry in listing.split_terminator('\0') {
        let (_, path) = entry.split_once('\t').ok_or("an unreadable tree entry")?;
        allocation::push_in(admission, &mut out, (path, entry)).map_err(refused)?;
    }
    Ok(out)
}

/// What the checked-out crates read, by their places in the roster.
struct Reads<'a> {
    roster: &'a [GateCrate],
    graph: &'a CrateReaderGraph,
    /// Which crate is read by which.
    edges: Vec<(usize, usize)>,
    /// Which document is read by which crate.
    documents: Vec<(&'a str, usize)>,
    /// The crates whose sources do not say all they read.
    unknown: Vec<usize>,
    control_engine: bool,
}

impl<'a> Reads<'a> {
    fn of(
        admission: &allocation::Alloc,
        root: &Path,
        roster: &'a [GateCrate],
        graph: &'a CrateReaderGraph,
        entries: &[Entry<'a>],
    ) -> Result<Self, String> {
        let regular = entries
            .iter()
            .filter(|(path, _)| class(roster, path) == Class::ControlEngine)
            .all(|(path, _)| regular_source(root, path));
        let mut out = Self {
            roster,
            graph,
            edges: Vec::new(),
            documents: Vec::new(),
            unknown: Vec::new(),
            control_engine: !regular || control_engine_reader(root, roster)?,
        };
        let place = |name: &str| roster.iter().position(|c| c.name == name);
        for (read, readers) in &graph.readers {
            for reader in readers {
                let edge = place(read).zip(place(reader)).ok_or("an unknown reader")?;
                allocation::push_in(admission, &mut out.edges, edge).map_err(refused)?;
            }
        }
        for (at, krate) in roster.iter().enumerate() {
            let scan = DocumentScan::of(root, roster, krate)?;
            if !scan.complete {
                allocation::push_in(admission, &mut out.unknown, at).map_err(refused)?;
                continue;
            }
            for (path, _) in entries {
                if class(roster, path) == Class::Document && scan.may_read(admission, path)? {
                    let read = (*path, at);
                    allocation::push_in(admission, &mut out.documents, read).map_err(refused)?;
                }
            }
            // What a file it mounts from outside the crates reads in turn.
            let mut stored = Ok(());
            each_crate_dir_named(&scan.text, roster, |read| {
                if let Some(edge) = place(&read.name).map(|read| (read, at)) {
                    if edge.0 != at && !out.edges.contains(&edge) {
                        stored = stored.and(allocation::push_in(admission, &mut out.edges, edge));
                    }
                }
            });
            stored.map_err(refused)?;
        }
        Ok(out)
    }

    /// For each place, whether the crate at `at` reads the one there:
    /// itself, what it reads, and what those read.
    fn read_by(&self, admission: &allocation::Alloc, at: usize) -> Result<Vec<bool>, String> {
        let mut out =
            allocation::filled_vec(admission, self.roster.len(), false).map_err(refused)?;
        *out.get_mut(at).ok_or("a crate out of place")? = true;
        loop {
            let mut grew = false;
            for (read, reader) in &self.edges {
                if out.get(*reader) == Some(&true) {
                    if let Some(read) = out.get_mut(*read).filter(|read| !**read) {
                        *read = true;
                        grew = true;
                    }
                }
            }
            if !grew {
                return Ok(out);
            }
        }
    }
}

/// The digests of one tree that the keys are made of.
struct Digests {
    shared: [u8; 32],
    builder: [u8; 32],
    /// Each crate's own files and what else it alone reads, by its place.
    crates: Vec<[u8; 32]>,
}

impl Digests {
    fn of(
        admission: &allocation::Alloc,
        reads: &Reads<'_>,
        entries: &[Entry<'_>],
    ) -> Result<Self, String> {
        let (mut shared, mut builder) = (Sha256::new(), Sha256::new());
        let (mut evaluator, mut whole) = (Sha256::new(), Sha256::new());
        let mut crates = Vec::new();
        for _ in reads.roster {
            allocation::push_in(admission, &mut crates, Sha256::new()).map_err(refused)?;
        }
        for (path, entry) in entries {
            let feed = |digest: &mut Sha256| {
                digest.update(entry.as_bytes());
                digest.update(b"\0");
            };
            feed(&mut whole);
            match class(reads.roster, path) {
                Class::Crate(at) => feed(crates.get_mut(at).ok_or("a crate out of place")?),
                Class::Builder => feed(&mut builder),
                Class::Evaluator => feed(&mut evaluator),
                Class::Document => {
                    for (_, at) in reads.documents.iter().filter(|(read, _)| read == path) {
                        feed(crates.get_mut(*at).ok_or("a crate out of place")?);
                    }
                }
                Class::ControlEngine if !reads.control_engine => {}
                Class::RecipeDefinition if !reads.graph.recipe_definitions => {}
                Class::ControlEngine | Class::RecipeDefinition | Class::Shared => feed(&mut shared),
                Class::Nothing => {}
            }
        }
        let (evaluator, whole) = (evaluator.finalize(), whole.finalize());
        let mut digests = Vec::new();
        for (at, (krate, mut digest)) in reads.roster.iter().zip(crates).enumerate() {
            if reads.graph.evaluator_readers.contains(&krate.name) {
                digest.update(b"evaluator\0");
                digest.update(&evaluator);
            }
            if reads.unknown.contains(&at) {
                digest.update(b"whole\0");
                digest.update(&whole);
            }
            allocation::push_in(admission, &mut digests, digest.finalize()).map_err(refused)?;
        }
        Ok(Self {
            shared: shared.finalize(),
            builder: builder.finalize(),
            crates: digests,
        })
    }

    /// The key of `cmd`, spelled `line`; None for a workspace step, which
    /// reads the whole tree and so always runs.
    fn key(
        &self,
        admission: &allocation::Alloc,
        reads: &Reads<'_>,
        coupled: &[String],
        host: &PreflightHost,
        cmd: &CargoLeg,
        line: &str,
    ) -> Result<Option<String>, String> {
        let Some(name) = cmd.member_name() else {
            return Ok(None);
        };
        let at = reads.roster.iter().position(|c| c.name == name);
        let read = reads.read_by(admission, at.ok_or("a step of no roster crate")?)?;
        let mut key = Sha256::new();
        key.update(b"td-forge-step 1\0");
        key.update(line.as_bytes());
        key.update(b"\0");
        key.update(&host.step);
        key.update(&self.shared);
        for ((krate, digest), read) in reads.roster.iter().zip(&self.crates).zip(&read) {
            if *read {
                key.update(krate.name.as_bytes());
                key.update(b"\0");
                key.update(digest);
            }
        }
        if coupled.iter().any(|c| c == name) {
            key.update(b"builder\0");
            key.update(&host.full);
            key.update(&self.builder);
        }
        Ok(Some(to_base16(&key.finalize())))
    }
}

/// The canonical line and the key of each step of `cmds` that has one.
pub(super) fn step_keys(
    admission: &allocation::Alloc,
    root: &Path,
    tree: &str,
    memo: &mut ReaderGraphMemo,
    coupled: &[String],
    host: &PreflightHost,
    cmds: &[CargoLeg],
    canon: &impl Fn(&str) -> String,
) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    if cmds.iter().all(|cmd| cmd.member_name().is_none()) {
        return Ok(out);
    }
    let listing = preflight_git(root, &["ls-tree", "-r", "-z", "--full-tree", tree], None)
        .and_then(|raw| String::from_utf8(raw).ok())
        .ok_or("git could not list the tree")?;
    let entries = entries(admission, &listing)?;
    let roster = discover_gate_crates(root)?;
    let reads = Reads::of(
        admission,
        root,
        &roster,
        memo.graph(root, &roster)?,
        &entries,
    )?;
    let digests = Digests::of(admission, &reads, &entries)?;
    for cmd in cmds {
        let line = canon(&cmd.line);
        if let Some(key) = digests.key(admission, &reads, coupled, host, cmd, &line)? {
            allocation::push_in(admission, &mut out, (line, key)).map_err(refused)?;
        }
    }
    Ok(out)
}

/// Per command of `keys` that a lent pass answers, the commit it passed at.
pub(super) fn lent(
    admission: &allocation::Alloc,
    passes: &td_engine::forge_passes::Passes,
    keys: &[(String, String)],
) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for (line, key) in keys {
        if let Some(commit) = passes.commit(key) {
            let line = allocation::string_in(admission, line).map_err(refused)?;
            let commit = allocation::string_in(admission, commit).map_err(refused)?;
            allocation::push_in(admission, &mut out, (line, commit)).map_err(refused)?;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_engine::forge_passes::{self, ANSWERS, LENT, MAGIC};

    const ALLOC: allocation::Alloc = allocation::Alloc::UNLIMITED;

    fn host(byte: u8) -> PreflightHost {
        PreflightHost {
            full: [byte; 32],
            engine: [0; 32],
            step: [1; 32],
        }
    }

    /// The narrowing decides what a change can break, so a path it selects
    /// a step for is in that step's key: but for `builder/`, and there
    /// only where the crate is not coupled to it.
    #[test]
    fn a_path_that_selects_a_step_is_in_its_key() {
        let root = tests_root();
        let listing = preflight_git(&root, &["ls-files", "-s", "-z"], None).unwrap();
        // `MODE OBJECT STAGE\tPATH`, which serves as an entry here.
        let listing = String::from_utf8(listing).unwrap();
        let all = entries(&ALLOC, &listing).unwrap();
        let roster = discover_gate_crates(&root).unwrap();
        let cmds = cargo_test_cmds_all(&ALLOC, &root).unwrap();
        let mut memo = ReaderGraphMemo::default();
        let coupled = builder_coupled(&ALLOC, &root, &mut memo).unwrap();
        let graph = crate_reader_graph(&root, &roster).unwrap();
        let reads = Reads::of(&ALLOC, &root, &roster, &graph, &all).unwrap();
        let keys = |entries: &[Entry<'_>]| -> Vec<(String, String)> {
            let digests = Digests::of(&ALLOC, &reads, entries).unwrap();
            cmds.iter()
                .filter_map(|cmd| {
                    let key = digests.key(&ALLOC, &reads, &coupled, &host(2), cmd, &cmd.line);
                    Some((cmd.line.clone(), key.unwrap()?))
                })
                .collect()
        };
        let before = keys(&all);
        assert_eq!(
            before.len(),
            cmds.iter().filter(|c| c.member_name().is_some()).count()
        );
        let named = [
            "UNSAFE.md",
            "CHECKS.md",
            "unsafe/td-sh.md",
            "engine/src/exit.rs",
            "engine/src/local_source.rs",
            "recipes/src/recipes/td-sh.rs",
            "recipes/src/bin/td_recipe_eval/check_runner.rs",
            "recipes/src/source_pins.rs",
            "net/src/infra/syntax.rs",
            "seed/seed-digests.txt",
            ".cargo/config.toml",
            "Cargo.lock",
            "start",
            "td-sh/Cargo.lock",
            "td-compositor/src/scene.rs",
            "td-ui/src/lib.rs",
            "builder/src/host_bin.rs",
        ];
        let stride = all.iter().step_by(all.len() / 16).map(|(path, _)| *path);
        let mut narrowed = 0;
        for path in named.into_iter().chain(stride) {
            let mut changed = all.clone();
            let entry = changed.iter_mut().find(|(p, _)| *p == path);
            entry.unwrap_or_else(|| panic!("{path} is not tracked")).1 = "changed";
            let after = keys(&changed);
            let selected =
                narrow_cargo_commands(&ALLOC, Some(&mut memo), &root, &roster, &[path.into()])
                    .unwrap();
            for ((line, old), (_, new)) in before.iter().zip(&after) {
                narrowed += usize::from(old == new);
                let Some(cmd) = selected.iter().find(|cmd| cmd.line == *line) else {
                    continue;
                };
                let free = path.starts_with("builder/")
                    && !coupled
                        .iter()
                        .any(|c| Some(c.as_str()) == cmd.member_name());
                assert_eq!(old == new, free, "{path} and {line}");
            }
        }
        assert!(narrowed > 0);
    }

    /// What decides a crate step in td-builder is in every key or named here
    /// as deciding none: it selects, schedules or refuses steps.
    #[test]
    fn every_source_of_a_step_is_judged_or_only_selects() {
        const SELECTS: &[&str] = &[
            "builder/src/affected.rs",
            "builder/src/affected/source_reads.rs",
            "builder/src/allocation_guard.rs",
            "builder/src/check_loop.rs",
            "builder/src/gate_defs/325-cargo-test.rs",
        ];
        let mut named: Vec<&str> = SELECTS
            .iter()
            .chain(crate::engine_set::STEP_JUDGES)
            .copied()
            .collect();
        let mut sources: Vec<&str> = CRATE_LEG_SOURCES.to_vec();
        named.sort_unstable();
        sources.sort_unstable();
        assert_eq!(named, sources);
    }

    const CRATES: &[&str] = &["td-bin", "td-dep", "td-doc", "td-run"];

    /// A small repository: `td-bin` mounts a file of `td-dep`, which mounts
    /// one outside the crates that reads a file of `td-doc`. `td-doc`
    /// reads a document and `td-run` runs td-builder. Each crate's test
    /// notes that it ran, and fails while `out/red-CRATE` exists.
    struct Fixture {
        root: PathBuf,
        shared: PathBuf,
    }

    impl Fixture {
        fn write(&self, path: &str, text: &str) {
            let path = self.root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn new(tmp: &Path) -> Self {
            let fixture = Self {
                root: tmp.join("repo"),
                shared: tmp.join("shared"),
            };
            for (path, text) in [
                (".gitignore", "target/\nout/\n.td-build-cache/\n"),
                (".cargo/config.toml", ""),
                ("NOTES.md", "one\n"),
                ("OTHER.md", "one\n"),
                ("seed/pins", "one\n"),
                ("builder/src/x.rs", ""),
                ("out/any", ""),
                ("target/release/td-builder", "one\n"),
                ("td-dep/src/shared.rs", ""),
                (
                    "seed/lent.rs",
                    "pub const LENT: &str = include_str!(\"../td-doc/lent\");",
                ),
                ("td-doc/lent", "one\n"),
            ] {
                fixture.write(path, text);
            }
            for name in CRATES {
                let reads = match *name {
                    "td-bin" => "#[path = \"../../td-dep/src/shared.rs\"] pub mod shared;",
                    "td-doc" => "pub const NOTES: &str = include_str!(\"../../NOTES.md\");",
                    "td-run" => "pub const RUNS: &str = \"td-builder\";",
                    _ => "#[path = \"../../seed/lent.rs\"] pub mod lent; pub mod shared;",
                };
                let out = "concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../out/";
                fixture.write(
                    &format!("{name}/src/lib.rs"),
                    &format!(
                        "{reads}\n#[test] fn probe() {{ use std::io::Write; \
                         std::fs::OpenOptions::new().create(true).append(true)\
                         .open({out}{name}\")).unwrap().write_all(b\"r\\n\").unwrap(); \
                         if std::path::Path::new({out}red-{name}\")).exists() \
                         {{ std::process::exit(101); }} }}\n"
                    ),
                );
                fixture.write(
                    &format!("{name}/Cargo.toml"),
                    &format!(
                        "[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n[workspace]\n"
                    ),
                );
                fixture.write(
                    &format!("{name}/Cargo.lock"),
                    &format!(
                        "version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n"
                    ),
                );
            }
            assert!(git_ok(&fixture.root, &["init", "-q"]));
            assert!(git_ok(&fixture.root, &["add", "."]));
            fixture
        }

        /// The crates whose step ran, and whether every step passed.
        fn check(&self) -> (Vec<&'static str>, bool) {
            for name in CRATES {
                let _ = std::fs::remove_file(self.root.join("out").join(name));
            }
            forge_passes::start(&self.root).unwrap();
            let steps: Vec<String> = CRATES
                .iter()
                .map(|name| format!("cargo test --frozen --manifest-path {name}/Cargo.toml"))
                .collect();
            let code = run_cargo_groups_on(
                &ALLOC,
                &self.root,
                &super::super::tests::fixture_legs(&steps),
                preflight_reuse(),
                Some(&self.shared),
                None,
                None,
            );
            let ran = |name: &&&str| self.root.join("out").join(name).exists();
            (CRATES.iter().filter(ran).copied().collect(), code == 0)
        }

        /// What the worker does with the answers: a pass is lent from now on.
        fn lend(&self) {
            let answers = std::fs::read_to_string(self.root.join(ANSWERS)).unwrap();
            let mut list = std::fs::read_to_string(self.root.join(LENT)).unwrap();
            for key in answers.lines().filter_map(|l| l.strip_prefix("pass ")) {
                list.push_str(&format!("{key} {}\n", "0".repeat(40)));
            }
            self.write(LENT, &list);
        }
    }

    #[test]
    fn a_forge_run_repeats_only_steps_whose_inputs_changed() {
        crate::forge_manifest::in_both_modes(
            "affected::step_keys::tests::a_forge_run_repeats_only_steps_whose_inputs_changed",
            repeats_only_what_changed,
        );
    }

    fn repeats_only_what_changed(forge: bool) {
        let tmp = crate::test_temp::TempDir::new("step-keys").unwrap();
        let f = Fixture::new(&tmp);
        f.write(LENT, MAGIC);
        assert_eq!(f.check(), (CRATES.to_vec(), true));
        if !forge {
            assert!(std::fs::read(f.root.join(ANSWERS)).unwrap().is_empty());
            return;
        }
        // The journal of the run's own machine still answers nothing.
        assert_eq!(f.check(), (CRATES.to_vec(), true));
        f.lend();
        assert_eq!(f.check(), (vec![], true));

        let changes: &[(&str, &[&str])] = &[
            ("td-bin/src/new.rs", &["td-bin"]),
            // Included by its path, not as a dependency.
            ("td-dep/src/shared.rs", &["td-bin", "td-dep"]),
            ("td-doc/lent", &["td-bin", "td-dep", "td-doc"]),
            // And so a change for the crates that read td-doc.
            ("NOTES.md", &["td-bin", "td-dep", "td-doc"]),
            ("OTHER.md", &[]),
            ("builder/src/x.rs", &["td-run"]),
            ("seed/pins", CRATES),
        ];
        for (path, owed) in changes {
            f.write(path, "// two\n");
            assert_eq!(f.check(), (owed.to_vec(), true), "{path}");
            f.lend();
            assert_eq!(f.check(), (vec![], true), "{path}");
        }

        // Another test runner, and another compiler.
        f.write("target/release/td-builder", "two\n");
        assert_eq!(f.check(), (CRATES.to_vec(), true));
        f.lend();
        assert_eq!(f.check(), (vec![], true));
        let before = std::env::var_os("RUSTC");
        let rustc = tmp.join("rustc");
        f.write(
            rustc.to_str().unwrap(),
            "#!/bin/sh\n[ \"$1\" != -vV ] || echo 'patched: yes'\nexec rustc \"$@\"\n",
        );
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("RUSTC", &rustc);
        assert_eq!(f.check(), (CRATES.to_vec(), true));
        match before {
            Some(path) => std::env::set_var("RUSTC", path),
            None => std::env::remove_var("RUSTC"),
        }
        assert_eq!(f.check(), (vec![], true));

        // A failed step is no pass, and the others of its run are.
        f.write("seed/pins", "three\n");
        f.write("out/red-td-doc", "");
        assert_eq!(f.check(), (CRATES.to_vec(), false));
        f.lend();
        let answers = std::fs::read_to_string(f.root.join(ANSWERS)).unwrap();
        let count = |word: &str| answers.lines().filter(|l| l.starts_with(word)).count();
        assert_eq!((count("pass "), count("fail ")), (3, 1), "{answers}");
        assert_eq!(f.check(), (vec!["td-doc"], false));
        std::fs::remove_file(f.root.join("out/red-td-doc")).unwrap();
        assert_eq!(f.check(), (vec!["td-doc"], true));

        // A forced run reuses nothing and answers all the same.
        std::env::set_var("TD_CHECK_FULL", "1");
        assert_eq!(f.check(), (CRATES.to_vec(), true));
        std::env::remove_var("TD_CHECK_FULL");
        let answers = std::fs::read_to_string(f.root.join(ANSWERS)).unwrap();
        assert_eq!(answers.lines().count(), CRATES.len());

        // Without the worker's list nothing is reused.
        std::fs::remove_file(f.root.join(LENT)).unwrap();
        assert_eq!(f.check(), (CRATES.to_vec(), true));
    }

    fn tests_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf()
    }
}
