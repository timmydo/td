//! What a crate's Cargo step depends on, as one digest of contents alone,
//! so a pass answers the same step of another commit on a machine that has
//! neither the commit nor its journal (CHECKS.md, "Reused passes").
//!
//! The key is the digest of the files the step sees (`crate_view`), and they
//! follow `narrow_cargo_commands`: a path whose change selects a step is one
//! of them. One class is not: a file of `builder/`, where
//! the crate neither runs td-builder nor reads its files. The running
//! td-builder's code that builds, runs and judges a step is in every key
//! (`engine_set::STEP_JUDGES`, `PREFLIGHT_RECORDER_DIGEST`).

use super::reads::{class, Class, Reads};
use super::*;
use crate::sha256::{to_base16, Sha256};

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

/// The files of one tree that each crate's steps see, in path order.
pub(super) struct Files {
    listing: String,
    /// Each crate, whether its steps run in the checkout itself, and the
    /// places of its files in the listing.
    crates: Vec<(String, bool, Vec<u32>)>,
}

/// The places of the `entries` that each crate of `of` sees. Those of
/// `builder/` are seen by a crate marked as coupled to it.
fn seen(
    admission: &allocation::Alloc,
    roster: &[GateCrate],
    reads: &Reads,
    entries: &[Entry<'_>],
    of: &[(usize, bool)],
) -> Result<Vec<Vec<u32>>, String> {
    let mut out = Vec::new();
    for (at, coupled) in of {
        let made_of = reads.made_of(admission, *at)?;
        allocation::push_in(admission, &mut out, (made_of, *coupled, Vec::new()))
            .map_err(refused)?;
    }
    let mut marked = reads.nodes(admission)?;
    for (place, (path, _)) in (0u32..).zip(entries) {
        let kind = class(roster, path);
        marked.fill(false);
        if matches!(kind, Class::Crate(_) | Class::Outside) {
            reads.mark(roster, path, &mut marked);
        }
        for (made_of, coupled, files) in &mut out {
            let one = match kind {
                Class::Builder => *coupled,
                Class::Shared => true,
                Class::Nothing => false,
                Class::Crate(_) | Class::Outside => {
                    marked.iter().zip(made_of.iter()).any(|(m, of)| *m && *of)
                }
            };
            if one {
                allocation::push_in(admission, files, place).map_err(refused)?;
            }
        }
    }
    let mut files = Vec::new();
    for (_, _, seen) in out {
        allocation::push_in(admission, &mut files, seen).map_err(refused)?;
    }
    Ok(files)
}

impl Files {
    pub(super) fn of(
        admission: &allocation::Alloc,
        root: &Path,
        tree: &str,
        memo: &mut ReaderGraphMemo,
        coupled: &[String],
        cmds: &[CargoLeg],
    ) -> Result<Self, String> {
        let mut out = Self {
            listing: String::new(),
            crates: Vec::new(),
        };
        if cmds.iter().all(|cmd| cmd.member_name().is_none()) {
            return Ok(out);
        }
        let listing = preflight_git(root, &["ls-tree", "-r", "-z", "--full-tree", tree], None)
            .and_then(|raw| String::from_utf8(raw).ok())
            .ok_or("git could not list the tree")?;
        let entries = entries(admission, &listing)?;
        let roster = discover_gate_crates(root)?;
        let reads = memo.reads(admission, root, &roster)?;
        let mut known = Vec::new();
        for name in cmds.iter().filter_map(CargoLeg::member_name) {
            if out.crates.iter().any(|(krate, ..)| krate == name) {
                continue;
            }
            // Of a crate the roster does not know nothing is known.
            let at = roster.iter().position(|c| c.name == name);
            let mut files = Vec::new();
            match at {
                Some(at) => {
                    let coupled = coupled.iter().any(|c| c == name);
                    allocation::push_in(admission, &mut known, (at, coupled)).map_err(refused)?;
                }
                None => {
                    for place in (0u32..).take(entries.len()) {
                        allocation::push_in(admission, &mut files, place).map_err(refused)?;
                    }
                }
            }
            let name = allocation::string_in(admission, name).map_err(refused)?;
            allocation::push_in(admission, &mut out.crates, (name, at.is_none(), files))
                .map_err(refused)?;
        }
        let seen = seen(admission, &roster, reads, &entries, &known)?;
        let viewed = out.crates.iter_mut().filter(|(_, whole, _)| !whole);
        for ((_, _, files), seen) in viewed.zip(seen) {
            *files = seen;
        }
        drop(entries);
        out.listing = listing;
        Ok(out)
    }

    /// Whether `name` sees each entry of the tree, in order.
    fn each(&self, name: &str) -> impl Iterator<Item = (Entry<'_>, bool)> {
        let held = self.crates.iter().find(|(krate, ..)| krate == name);
        let mut held = held
            .map_or(&[][..], |(_, _, files)| files)
            .iter()
            .peekable();
        (0u32..)
            .zip(self.listing.split_terminator('\0'))
            .filter_map(move |(place, entry)| {
                let (_, path) = entry.split_once('\t')?;
                Some(((path, entry), held.next_if(|at| **at == place).is_some()))
            })
    }

    /// The paths `name`'s steps see. None if they run in the checkout.
    pub(super) fn view(&self, name: &str) -> Option<impl Iterator<Item = &str>> {
        let known = self.crates.iter().find(|(krate, ..)| krate == name)?;
        let paths = self.each(name).filter(|(_, held)| *held);
        (!known.1).then(|| paths.map(|((path, _), _)| path))
    }

    /// The paths they do not see, in order.
    pub(super) fn hidden<'a>(
        &'a self,
        admission: &allocation::Alloc,
        name: &str,
    ) -> Result<Vec<&'a str>, String> {
        let mut out = Vec::new();
        for ((path, _), held) in self.each(name) {
            if !held {
                allocation::push_in(admission, &mut out, path).map_err(refused)?;
            }
        }
        out.sort_unstable();
        Ok(out)
    }

    /// The canonical line and the key of each step of `cmds` that has one: a
    /// workspace step reads the whole tree and so always runs.
    pub(super) fn keys(
        &self,
        admission: &allocation::Alloc,
        coupled: &[String],
        host: &PreflightHost,
        cmds: &[CargoLeg],
        canon: &impl Fn(&str) -> String,
    ) -> Result<Vec<(String, String)>, String> {
        let mut digests: Vec<(&str, [u8; 32])> = Vec::new();
        let mut out = Vec::new();
        for cmd in cmds {
            let Some(name) = cmd.member_name() else {
                continue;
            };
            let known = digests.iter().find(|(krate, _)| *krate == name);
            let digest = match known {
                Some((_, digest)) => *digest,
                None => {
                    let mut files = Sha256::new();
                    for ((_, entry), _) in self.each(name).filter(|(_, held)| *held) {
                        files.update(entry.as_bytes());
                        files.update(b"\0");
                    }
                    let digest = files.finalize();
                    allocation::push_in(admission, &mut digests, (name, digest))
                        .map_err(refused)?;
                    digest
                }
            };
            let line = canon(&cmd.line);
            let mut key = Sha256::new();
            key.update(b"td-forge-step 2\0");
            key.update(line.as_bytes());
            key.update(b"\0");
            key.update(&host.step);
            key.update(&digest);
            if coupled.iter().any(|c| c == name) {
                key.update(b"builder\0");
                key.update(&host.full);
            }
            let key = to_base16(&key.finalize());
            allocation::push_in(admission, &mut out, (line, key)).map_err(refused)?;
        }
        Ok(out)
    }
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

    /// The narrowing decides what a change can break, so a path it selects
    /// a step for is in that step's key: but for `builder/`, and there
    /// only where the crate is not coupled to it. What it selects none for is
    /// in none, but for what td-mta's mail client is built from.
    #[test]
    fn a_path_that_selects_a_step_is_in_its_key() {
        let root = tests_root();
        let listing = preflight_git(&root, &["ls-files", "-s", "-z"], None).unwrap();
        // `MODE OBJECT STAGE\tPATH`, which serves as an entry here.
        let listing = String::from_utf8(listing).unwrap();
        let all = entries(&ALLOC, &listing).unwrap();
        let roster = discover_gate_crates(&root).unwrap();
        let mut memo = ReaderGraphMemo::default();
        let coupled = builder_coupled(&ALLOC, &root, &mut memo).unwrap();
        let reads = Reads::of(&ALLOC, &root, &roster).unwrap();
        let of: Vec<(usize, bool)> = roster
            .iter()
            .enumerate()
            .map(|(at, krate)| (at, coupled.contains(&krate.name)))
            .collect();
        let held = seen(&ALLOC, &roster, &reads, &all, &of).unwrap();
        let held: std::collections::BTreeMap<&str, Vec<u32>> =
            roster.iter().map(|c| c.name.as_str()).zip(held).collect();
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
            let place = all.iter().position(|(p, _)| *p == path);
            let place = place.unwrap_or_else(|| panic!("{path} is not tracked"));
            let sees = |name: &str| held[name].contains(&u32::try_from(place).unwrap());
            narrowed += roster.iter().filter(|c| !sees(&c.name)).count();
            let selected =
                narrow_cargo_commands(&ALLOC, Some(&mut memo), &root, &roster, &[path.into()])
                    .unwrap();
            for krate in &roster {
                let is_coupled = coupled.contains(&krate.name);
                let builder = path.starts_with("builder/");
                let is_selected = selected
                    .iter()
                    .any(|cmd| cmd.member_name() == Some(&krate.name));
                if is_selected || builder {
                    let free = builder && !is_coupled;
                    assert_eq!(sees(&krate.name), !free, "{path} and {}", krate.name);
                } else if !PRIVATE_COMPOSITOR_SOURCES.contains(&path) {
                    // It is built from what alters it only through td-mail.
                    let built = mail_client(&krate.name, "td-mail") && sees("td-mail");
                    assert!(built || !sees(&krate.name), "{path} and {}", krate.name);
                }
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
            "builder/src/affected/judging.rs",
            "builder/src/affected/reads.rs",
            "builder/src/affected/source_reads.rs",
            "builder/src/affected/step_keys.rs",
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
                (".gitignore", "target/\n.td-build-cache/\n"),
                (".cargo/config.toml", ""),
                ("NOTES.md", "one\n"),
                ("OTHER.md", "one\n"),
                ("pins", "one\n"),
                ("seed/pins", "one\n"),
                ("builder/src/x.rs", ""),
                ("../out/any", ""),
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
                let out = tmp.join("out");
                let out = out.display();
                fixture.write(
                    &format!("{name}/src/lib.rs"),
                    &format!(
                        "{reads}\n#[test] fn probe() {{ use std::io::Write; \
                         std::fs::OpenOptions::new().create(true).append(true)\
                         .open(\"{out}/{name}\").unwrap().write_all(b\"r\\n\").unwrap(); \
                         if std::path::Path::new(\"{out}/red-{name}\").exists() \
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
                let _ = std::fs::remove_file(self.root.join("../out").join(name));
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
                preflight_reuse().into(),
                Some(&self.shared),
                None,
                None,
            );
            let ran = |name: &&&str| self.root.join("../out").join(name).exists();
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
            // What a crate reads is nothing to those that read one file of it.
            ("td-doc/lent", &["td-dep", "td-doc"]),
            ("NOTES.md", &["td-doc"]),
            ("OTHER.md", &[]),
            ("builder/src/x.rs", &["td-run"]),
            ("seed/pins", &[]),
            ("pins", CRATES),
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
        f.write("pins", "three\n");
        f.write("../out/red-td-doc", "");
        assert_eq!(f.check(), (CRATES.to_vec(), false));
        f.lend();
        let answers = std::fs::read_to_string(f.root.join(ANSWERS)).unwrap();
        let count = |word: &str| answers.lines().filter(|l| l.starts_with(word)).count();
        assert_eq!((count("pass "), count("fail ")), (3, 1), "{answers}");
        assert_eq!(f.check(), (vec!["td-doc"], false));
        std::fs::remove_file(f.root.join("../out/red-td-doc")).unwrap();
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
