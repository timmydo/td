//! `auto-land.policy` held against the tree: what the forge may land
//! without the owner must not reach the checks (td-forge/DESIGN.md,
//! "Landing policy"). The forge owns the grammar and tests it; the policy
//! names the whole tree, so it is held to it here, where any change to the
//! tree is tested.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    const NAME: &str = "auto-land.policy";

    /// The rules about paths, as the forge applies them.
    struct Policy<'a>(&'a str);

    impl<'a> Policy<'a> {
        fn parse(text: &'a str) -> Self {
            assert!(
                text.contains("\nauto-land 1\n"),
                "{NAME} changed its grammar"
            );
            Self(text)
        }

        fn rules(&self) -> impl Iterator<Item = (&'a str, &'a str)> {
            self.0
                .lines()
                .filter(|l| !l.starts_with('#'))
                .filter_map(|l| l.split_once(' '))
        }

        fn protects(&self, path: &str) -> bool {
            let top = path.split('/').next().unwrap();
            path == NAME || !self.rules().any(|r| r == ("open", top)) || self.reserves(path)
        }

        fn reserves(&self, path: &str) -> bool {
            self.rules().any(|(kind, value)| match kind {
                "path" => path
                    .strip_prefix(value)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/')),
                "name" => path.split('/').any(|c| c == value),
                "part" => path.split('/').any(|c| c.contains(value)),
                _ => false,
            })
        }
    }

    fn repository(root: &Path) -> String {
        fs::read_to_string(root.join(NAME)).unwrap()
    }

    /// A builder-only sandbox holds neither the forge nor the policy.
    fn whole_tree() -> bool {
        let whole = root().join("td-forge/Cargo.toml").is_file();
        if !whole {
            eprintln!("SKIP: no forge (builder-only sandbox)");
        }
        whole
    }

    /// Whether the forge takes a file of this name for a test.
    fn tested(name: &str) -> bool {
        name == "tests.rs" || name.ends_with("_test.rs") || name.ends_with("_tests.rs")
    }

    fn root() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
    }

    fn directory(path: &Path) -> Vec<PathBuf> {
        let mut list: Vec<_> = fs::read_dir(path)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        list.sort();
        list
    }

    fn skipped(path: &Path) -> bool {
        let name = path.file_name().unwrap().to_str().unwrap();
        matches!(name, "target" | "vendor" | ".git" | ".td-build-cache")
    }

    /// Every Rust source below a directory, builds and vendored code aside.
    fn sources(path: &Path, out: &mut Vec<PathBuf>) {
        for path in directory(path) {
            if path.is_symlink() || skipped(&path) {
                continue;
            }
            if path.is_dir() {
                sources(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn td_s_policy_classifies_every_entry_of_the_root() {
        if !whole_tree() {
            return;
        }
        let data = repository(root());
        let p = Policy::parse(&data);
        for (kind, value) in p.rules() {
            if matches!(kind, "path" | "open") {
                assert!(root().join(value).symlink_metadata().is_ok(), "{value}");
            }
        }
        for path in directory(root()) {
            let name = path.file_name().unwrap().to_str().unwrap();
            // An editor's or a tool's own directory is no part of the tree.
            if skipped(&path) || name.starts_with('.') {
                continue;
            }
            let open = p.rules().any(|r| r == ("open", name));
            assert!(
                open != p.reserves(name),
                "{name} must be open or reserved in {NAME}, not both"
            );
        }
    }

    /// The crates `manifest` names by path, but for development.
    fn dependencies(manifest: &Path) -> Vec<PathBuf> {
        let text = fs::read_to_string(manifest).unwrap();
        let home = manifest.parent().unwrap();
        let mut wanted = false;
        let mut list = Vec::new();
        for line in text.lines() {
            if line.starts_with('[') {
                wanted = line.contains("dependencies") && !line.contains("dev-dependencies");
            }
            let path = line
                .split_once("path = \"")
                .and_then(|(_, rest)| rest.split_once('"'));
            if let Some((path, _)) = path.filter(|_| wanted) {
                list.push(home.join(path).canonicalize().unwrap());
            }
        }
        list
    }

    /// Whether the item that starts where this text ends is under
    /// `cfg(test)`: by its own attributes, or by those of a module that
    /// opens on the line above.
    fn under_test(before: &str) -> bool {
        let mut lines = before.rsplit('\n').map(str::trim);
        let own = lines.next().into_iter();
        own.chain(lines.take_while(|l| {
            (l.starts_with("#[") && l.ends_with(']')) || (l.contains("mod ") && l.ends_with('{'))
        }))
        .any(|l| l.starts_with("#[cfg(test)]"))
    }

    /// The files a source compiles in by path, but for those under
    /// `cfg(test)`.
    fn included(file: &Path) -> Vec<PathBuf> {
        let text = fs::read_to_string(file).unwrap();
        let mut list = Vec::new();
        for start in ["path = \"", "include!(\"", "include!(\n"] {
            for (at, _) in text.match_indices(start) {
                let before = text.get(..at).unwrap();
                if under_test(before) {
                    continue;
                }
                let rest = text.get(at..).unwrap();
                let Some((path, _)) = rest.split_once('"').and_then(|(_, r)| r.split_once('"'))
                else {
                    continue;
                };
                // Text about an attribute names no file.
                if let Ok(path) = file.parent().unwrap().join(path).canonicalize() {
                    if path.is_file() {
                        list.push(path);
                    }
                }
            }
        }
        list
    }

    /// The sources compiled into these crates: their own, those of every
    /// crate they depend on by path, and those they include by path.
    fn closure(root: &Path, mut crates: Vec<PathBuf>) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut at = 0;
        while let Some(home) = crates.get(at).cloned() {
            at += 1;
            sources(&home, &mut files);
            for next in dependencies(&home.join("Cargo.toml")) {
                if !crates.contains(&next) {
                    crates.push(next);
                }
            }
        }
        let mut at = 0;
        while let Some(file) = files.get(at).cloned() {
            at += 1;
            for next in included(&file) {
                if next.starts_with(root) && !files.contains(&next) {
                    files.push(next);
                }
            }
        }
        files
    }

    /// The files of these the forge may land without the owner.
    fn open(p: &Policy<'_>, root: &Path, files: &[PathBuf]) -> std::collections::BTreeSet<String> {
        files
            .iter()
            .map(|f| f.strip_prefix(root).unwrap().to_str().unwrap())
            .filter(|f| !p.protects(f))
            .map(str::to_owned)
            .collect()
    }

    /// The builder, the recipes and the forge check and land every change:
    /// no code compiled into them may change by itself.
    #[test]
    fn code_compiled_into_the_checks_is_reserved() {
        if !whole_tree() {
            return;
        }
        let data = repository(root());
        let p = Policy::parse(&data);
        let root = root().canonicalize().unwrap();
        let crates = ["builder", "engine", "net", "recipes", "td-forge"]
            .iter()
            .map(|name| root.join(name))
            .collect();
        let files = closure(&root, crates);
        // The commit record's gate and the forge's allocator among them.
        for known in ["td-review/src/reviewer.rs", "td-alloc/src/lib.rs"] {
            assert!(files.contains(&root.join(known)), "{known}");
        }
        let open = open(&p, &root, &files);
        assert!(open.is_empty(), "{open:?}");
    }

    /// Login, secrets, encryption, updates, installation, the compositor
    /// and the trusted prompts always need the owner, and so does whatever
    /// is compiled into them. Every reserved crate is held to this, so one
    /// added to the policy brings what it is made of.
    #[test]
    fn code_compiled_into_a_reserved_crate_is_reserved() {
        if !whole_tree() {
            return;
        }
        let data = repository(root());
        let p = Policy::parse(&data);
        let root = root().canonicalize().unwrap();
        let crates: Vec<_> = directory(&root)
            .into_iter()
            .filter(|path| {
                path.join("Cargo.toml").is_file()
                    && p.protects(path.file_name().unwrap().to_str().unwrap())
            })
            .collect();
        for known in [
            "td-authd",
            "td-compositor",
            "td-crypto",
            "td-fido",
            "td-firstboot",
            "td-init",
            "td-install",
            "td-login",
            "td-luks",
            "td-pass",
            "td-pinentry",
            "td-portal",
            "td-protector",
            "td-secret",
            "td-setup",
            "td-software",
            "td-ssh",
            "td-tpm",
            "td-update",
        ] {
            assert!(crates.contains(&root.join(known)), "{known}");
        }
        let files = closure(&root, crates);
        let open = open(&p, &root, &files);
        assert!(open.is_empty(), "{open:?}");
    }

    /// The forge's own reading of the grammar passes these cases too.
    #[test]
    fn shared_cases_hold() {
        if !whole_tree() {
            return;
        }
        let text = fs::read_to_string(root().join("tests/auto-land.cases")).unwrap();
        let (_, rest) = text.split_once("\nrules\n").unwrap();
        let (rules, cases) = rest.split_once("\nend\n").unwrap();
        let p = Policy::parse(rules);
        let mut seen = [0; 4];
        for line in cases.lines().filter(|l| !l.is_empty()) {
            let (kind, value) = line.split_once(' ').unwrap();
            let (at, holds) = match kind {
                "protected" => (0, p.protects(value)),
                "free" => (1, !p.protects(value)),
                "test" => (2, tested(value.split_once(' ').unwrap().0)),
                "source" => (3, !tested(value)),
                _ => panic!("unknown case {line}"),
            };
            assert!(holds, "{line}");
            seen[at] += 1;
        }
        let least = [18, 12, 5, 9];
        assert!(seen.iter().zip(least).all(|(n, m)| *n >= m), "{seen:?}");
    }

    /// Weighing lets a test file change beside the file it tests, by its
    /// name alone, unless the policy reserves it.
    #[test]
    fn what_is_named_a_test_is_one() {
        if !whole_tree() {
            return;
        }
        let data = repository(root());
        let p = Policy::parse(&data);
        let mut files = Vec::new();
        sources(root(), &mut files);
        let texts: Vec<_> = files
            .iter()
            .map(|f| (f, fs::read_to_string(f).unwrap()))
            .collect();
        let mut seen = 0;
        for file in &files {
            let path = file.strip_prefix(root()).unwrap().to_str().unwrap();
            let name = file.file_name().unwrap().to_str().unwrap();
            if !tested(name) || p.protects(path) {
                continue;
            }
            let mut parts = path.split('/');
            let krate = parts.next().unwrap();
            if parts.next() == Some("tests") && root().join(krate).join("Cargo.toml").exists() {
                continue;
            }
            seen += 1;
            let stem = name.strip_suffix(".rs").unwrap();
            // Whoever declares it does so under cfg(test).
            let home = file.parent().unwrap();
            let mut found = false;
            for (by, text) in &texts {
                if !by.starts_with(root().join(krate)) {
                    continue;
                }
                for (at, declared) in text
                    .match_indices(&format!("mod {stem};"))
                    .chain(text.match_indices(&format!("{name}\"")))
                {
                    let direct = declared.starts_with("mod")
                        && (by.parent() == Some(home) || by.with_extension("") == home);
                    let named =
                        !declared.starts_with("mod")
                            && text.get(..at).unwrap().rsplit_once('"').is_some_and(
                                |(before, dir)| {
                                    (before.ends_with("path = ") || before.ends_with("include!("))
                                        && by
                                            .parent()
                                            .unwrap()
                                            .join(dir)
                                            .join(name)
                                            .canonicalize()
                                            .ok()
                                            == file.canonicalize().ok()
                                },
                            );
                    if !(direct || named) {
                        continue;
                    }
                    // A test's own modules are tests.
                    let by_name = by.file_name().unwrap().to_str().unwrap();
                    if tested(by_name) {
                        found = true;
                        continue;
                    }
                    assert!(
                        under_test(text.get(..at).unwrap()) || text.contains("#![cfg(test)]"),
                        "{path} is no test in {}",
                        by.display()
                    );
                    found = true;
                }
            }
            assert!(found, "nothing declares {path}");
        }
        assert!(seen > 0);
    }
}
