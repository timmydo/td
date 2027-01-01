//! The trees a local-source recipe's build reads by name: every file its
//! crates name by a literal `#[path]` or `include` macro in the root
//! package's source and example trees, and every file those name in turn.
//! Integration tests and benches run on the host. Their fixtures are not
//! target inputs. The root's dev-dependencies still enter lock resolution.

#[cfg(test)]
pub(crate) use tests::{named, normal};

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::{Component, Path, PathBuf};

    // A path argument must be directly inside cfg_attr, including
    // nested cfg_attr. Ignore closed siblings and other attributes.
    fn conditional_path(prefix: &str) -> bool {
        let Some((_, args)) = prefix.rsplit_once("#[cfg_attr") else {
            return false;
        };
        if !args.ends_with(',') || args.contains(']') {
            return false;
        }
        let mut closes = 0usize;
        for (at, token) in args.rmatch_indices(['(', ')']) {
            if token == ")" {
                closes += 1;
            } else if closes > 0 {
                closes -= 1;
            } else {
                let parent = args.get(..at).unwrap().trim_end();
                return parent.is_empty()
                    || parent
                        .strip_suffix("cfg_attr")
                        .is_some_and(|before| before.trim_end().ends_with(','));
            }
        }
        false
    }

    /// Every literal `#[path]`, `include!`, `include_str!` and
    /// `include_bytes!` in `text`, with any `cfg_attr` path, as the file
    /// spells it; a name built with `concat!` is not one, and neither is a
    /// `path = "..."` that is not an attribute's, such as a `let path` or a
    /// manifest's `{ path = ...`. An attribute's follows `#[` or, in a
    /// `cfg_attr` rustfmt may split across lines, a comma.
    pub(crate) fn named(text: &str) -> Vec<String> {
        use td_engine::embed_scan::{
            blank_literals, code_embed_literals, string_literal_at, strip_comments,
        };
        if !text.contains("include") && !text.contains("#[path") && !text.contains("#[cfg_attr") {
            return Vec::new();
        }
        let code = strip_comments(text);
        let bare = blank_literals(&code);
        let mut found = code_embed_literals(&code);
        // The engine handles direct paths. Include conditional paths too,
        // regardless of the host's active configuration.
        for (at, _) in bare.match_indices("path") {
            let prefix = bare.get(..at).unwrap_or_default().trim_end();
            if !conditional_path(prefix) {
                continue;
            }
            if let Some(name) = code
                .get(at + 4..)
                .unwrap_or_default()
                .trim_start()
                .strip_prefix('=')
                .and_then(|value| string_literal_at(value.trim_start()))
            {
                found.push((at, name.to_owned()));
            }
        }
        found.sort_by_key(|(at, _)| *at);
        found.into_iter().map(|(_, path)| path).collect()
    }

    /// `path` with its `..` and `.` components taken out lexically.
    pub(crate) fn normal(path: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for part in path.components() {
            match part {
                Component::ParentDir => {
                    assert!(out.pop(), "{} leaves the checkout", path.display());
                }
                Component::CurDir => {}
                other => out.push(other),
            }
        }
        out
    }

    // The roster spells target paths as one quoted value on one line.
    fn fields(manifest: &str) -> impl Iterator<Item = (&str, &str, &str)> {
        let mut table = "";
        manifest.lines().filter_map(move |line| {
            let line = line.trim();
            if line.starts_with('[') {
                table = line.split('#').next()?.trim();
                return None;
            }
            let (key, value) = line.split_once('=')?;
            Some((table, key.trim(), value.trim()))
        })
    }

    fn targets(manifest: &str, package: bool) -> impl Iterator<Item = &str> {
        fields(manifest).filter_map(move |(table, key, value)| {
            if key == "path"
                && (table == "[lib]" || package && matches!(table, "[[bin]]" | "[[example]]"))
            {
                td_engine::embed_scan::string_literal_at(value)
            } else {
                None
            }
        })
    }

    fn build_script(manifest: &str) -> Option<&str> {
        let Some((_, _, value)) =
            fields(manifest).find(|(table, key, _)| *table == "[package]" && *key == "build")
        else {
            return Some("build.rs");
        };
        match value.split('#').next()?.trim() {
            "false" => None,
            "true" => Some("build.rs"),
            _ => Some(
                td_engine::embed_scan::string_literal_at(value)
                    .expect("quoted package build script"),
            ),
        }
    }

    fn inline_path(body: &str) -> bool {
        body.contains("#[path")
            || body.split("#[cfg_attr").skip(1).any(|attr| {
                attr.split(']')
                    .next()
                    .is_some_and(|tokens| tokens.contains("path"))
            })
    }

    // A dependency contributes its library, without its own test modules.
    fn trees_named(crates: &[String], roots: usize) -> BTreeSet<String> {
        use td_engine::embed_scan::{
            blank_literals, block_end, module_declarations, production_code,
        };
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut pending = Vec::new();
        for (i, krate) in crates.iter().enumerate() {
            let dir = Path::new(krate);
            let manifest = std::fs::read_to_string(root.join(dir).join("Cargo.toml")).unwrap();
            if let Some(path) = build_script(&manifest) {
                let build = dir.join(path);
                if root.join(&build).is_file() {
                    pending.push((build, false, false));
                }
            }
            if i >= roots {
                let lib = targets(&manifest, false).next().unwrap_or("src/lib.rs");
                pending.push((dir.join(lib), false, false));
                continue;
            }
            for path in targets(&manifest, true) {
                pending.push((dir.join(path), true, false));
            }
            for subdir in ["src", "examples"] {
                let dir = root.join(dir).join(subdir);
                if !dir.is_dir() {
                    continue;
                }
                let mut dirs = vec![dir];
                while let Some(dir) = dirs.pop() {
                    for entry in std::fs::read_dir(dir).unwrap() {
                        let path = entry.unwrap().path();
                        if path.is_dir() {
                            dirs.push(path);
                        } else if path.extension().is_some_and(|e| e == "rs") {
                            pending.push((
                                path.strip_prefix(root).unwrap().to_path_buf(),
                                true,
                                false,
                            ));
                        }
                    }
                }
            }
        }
        let mut seen = BTreeSet::new();
        let mut trees = BTreeSet::new();
        while let Some((file, tests, child)) = pending.pop() {
            if !seen.insert((file.clone(), tests, child)) {
                continue;
            }
            let text = std::fs::read_to_string(root.join(&file))
                .unwrap_or_else(|e| panic!("{}: {e}", file.display()));
            if !text.contains("mod")
                && !text.contains("include")
                && !text.contains("#[path")
                && !text.contains("#[cfg_attr")
            {
                continue;
            }
            let text = if tests {
                td_engine::embed_scan::strip_comments(&text)
            } else {
                production_code(&text)
            };
            let mut dir = file.parent().unwrap().to_path_buf();
            if child && !file.ends_with("mod.rs") {
                dir.push(file.file_stem().unwrap());
            }
            let bare = blank_literals(&td_engine::embed_scan::without_path_modules(&text));
            let mut ends = Vec::new();
            for (at, module, inline) in module_declarations(&bare) {
                while ends.last().is_some_and(|end| *end < at) {
                    ends.pop();
                    dir.pop();
                }
                if inline {
                    let end = block_end(&bare, at).unwrap();
                    assert!(
                        !inline_path(bare.get(at..end).unwrap()),
                        "{}: inline path requires its module base",
                        file.display()
                    );
                    ends.push(end);
                    dir.push(module);
                    continue;
                }
                let base = dir.join(module);
                for path in [base.with_extension("rs"), base.join("mod.rs")] {
                    if root.join(&path).is_file() {
                        pending.push((path, tests, true));
                    }
                }
            }
            for name in named(&text) {
                let target = normal(&file.parent().unwrap().join(&name));
                assert!(
                    root.join(&target).is_file(),
                    "{} names {name}, which is not a file",
                    file.display()
                );
                let tree = target.components().next().unwrap();
                trees.insert(tree.as_os_str().to_string_lossy().into_owned());
                if target.extension().is_some_and(|e| e == "rs") {
                    pending.push((target, tests, false));
                }
            }
        }
        trees
    }

    /// Cargo's transitive sibling closure and every source tree its literal file
    /// mounts reach. The named crates' dev-dependencies count, as their tests
    /// build them; a dependency's do not, as Cargo builds none of them.
    fn cargo_trees_named(crates: &[&str]) -> BTreeSet<String> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let named = crates.len();
        let mut crates: Vec<String> = crates.iter().map(|name| name.to_string()).collect();
        let mut next = 0;
        while next < crates.len() {
            let manifest =
                std::fs::read_to_string(root.join(&crates[next]).join("Cargo.toml")).unwrap();
            let mut dev = false;
            for line in manifest
                .lines()
                .filter(|line| !line.trim_start().starts_with('#'))
            {
                let trimmed = line.trim_start();
                if trimmed.starts_with('[') {
                    dev = trimmed.contains("dev-dependencies");
                    continue;
                }
                if dev && next >= named {
                    continue;
                }
                if let Some((_, rest)) = line.split_once("{ path = \"../") {
                    let name = rest.split('"').next().unwrap();
                    if !crates.iter().any(|value| value == name) {
                        crates.push(name.to_string());
                    }
                }
            }
            next += 1;
        }
        let mut trees = trees_named(&crates, named);
        trees.extend(crates);
        trees
    }

    #[test]
    fn local_cargo_recipes_stage_exactly_their_sibling_sources() {
        let mut differences = Vec::new();
        let mut checked = 0;
        for (name, recipe) in crate::catalog::all() {
            let Some(root) = recipe.local_source.as_deref() else {
                continue;
            };
            // The net workspace has its own staging test.
            if root == "net" || !matches!(recipe.build_system, crate::types::BuildSystem::Rust) {
                continue;
            }
            checked += 1;
            // The glibc test fixture is the only dynamic Cargo target.
            assert_eq!(
                recipe.static_link,
                (name != "td-txt-dynamic").then_some(true),
                "{name}"
            );
            assert_eq!(recipe.cargo_subdir.as_deref(), Some(root), "{name}");
            let mut expected = cargo_trees_named(&[root]);
            expected.remove(root);
            let siblings = recipe.local_source_trees.unwrap_or_default();
            let actual: BTreeSet<_> = siblings.iter().cloned().collect();
            assert_eq!(actual.len(), siblings.len(), "{name}: repeated source tree");
            if actual != expected {
                differences.push(format!(
                    "{name}: missing {:?}, extra {:?}",
                    &expected - &actual,
                    &actual - &expected
                ));
            }
        }
        assert!(checked > 0);
        assert!(differences.is_empty(), "{}", differences.join("\n"));
    }

    #[test]
    fn script_selection_and_inline_path_guards() {
        assert_eq!(build_script("[package]\nbuild = false # disabled"), None);
        assert_eq!(
            build_script("[package]\nbuild = \"src/custom.rs\" # driver"),
            Some("src/custom.rs")
        );
        assert_eq!(
            build_script("[package.metadata.test]\nbuild = false"),
            Some("build.rs")
        );
        assert!(inline_path("#[path =   ] mod child;"));
        assert!(inline_path("#[cfg_attr(test, path =   )] mod child;"));
        assert!(!inline_path("#[cfg_attr(test, allow(unused))] mod path;"));
    }

    #[test]
    fn only_library_targets_are_followed_in_dependencies() {
        let manifest = "[lib]\n  path = \"src/owned.rs\"\n[[example]]\npath = \"fixtures/control.rs\"\n[[test]]\npath = \"tests/host.rs\"\n[metadata]\npath = \"ignored\"";
        assert_eq!(
            targets(manifest, false).collect::<Vec<_>>(),
            ["src/owned.rs"]
        );
        assert_eq!(
            targets(manifest, true).collect::<Vec<_>>(),
            ["src/owned.rs", "fixtures/control.rs"]
        );
    }

    #[test]
    fn named_takes_attribute_paths_and_include_macros_and_nothing_else() {
        let text = concat!(
            "#[path = \"a.rs\"]\nmod a;\n",
            "#[cfg_attr(test, path = \"b.rs\")]\nmod b;\n",
            "#[cfg_attr(\n    feature = \"x\",\n    path = \"e.rs\"\n)]\nmod e;\n",
            "const C: &str = include_str!(\"c.txt\");\n",
            "// include!(\"comment.rs\")\n",
            "const EXAMPLE: &str = r#\"#[path = \"example.rs\"]\"#;\n",
            "let path = \"/org/freedesktop/portal/desktop\";\n",
            "#[cfg_attr(test, cfg_attr(unix, path = \"nested.rs\"))]\n",
            "#[cfg_attr(test, other(x, path = \"no.rs\"))]\n",
            "#[cfg_attr(test, cfg_attr(unix, foo), other(x, path = \"no.rs\"))]\n",
            "#[cfg_attr(test, my_cfg_attr(x, path = \"no.rs\"))]\n",
            "other!(x, path = \"bogus\");\n",
            "Dependency { path = \"../d\" }\n",
        );
        assert_eq!(named(text), ["a.rs", "b.rs", "e.rs", "c.txt", "nested.rs"]);
    }
}
