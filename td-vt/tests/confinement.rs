//! The terminal model and codecs work solely from caller input.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

/// Keep the terminal's private specification mount and the capability
/// tests out of production. Only the model spec can read fixtures.
fn terminal_source(name: &str, source: &str) -> String {
    const SPEC: &str = "#[cfg(test)]\n#[path = \"vt_spec.rs\"]\nmod spec;\n";
    const HASH: &str =
        "#[allow(dead_code)]\n#[path = \"../../engine/src/sha256.rs\"]\nmod migration_sha256;";
    const TEST: &str = "#[cfg(test)]\n#[allow(\n    clippy::unwrap_used,\n    clippy::expect_used,\n    clippy::indexing_slicing,\n    clippy::panic\n)]\n";
    if name == "vt_spec.rs" {
        assert!(source.contains(HASH));
        let compact: String = source.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(!compact.contains("#[cfg("));
        return source.replacen(HASH, "", 1);
    }
    let (production, _) = source.split_once("\n#[cfg(test)]\n").unwrap();
    assert!(!production
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .any(|word| word == "mod"));
    if name == "vt.rs" {
        assert_eq!(
            source.strip_suffix(SPEC).unwrap().trim_end(),
            production.trim_end()
        );
        return production.to_owned();
    }

    // Each module closes at column zero. The second terminfo module
    // carries documentation between the two test blocks.
    let modules: &[&str] = if name == "vt_keys.rs" {
        &["tests"]
    } else {
        &["tests", "effects"]
    };
    let mut tests = source.strip_prefix(production).unwrap();
    for module in modules {
        tests = tests.trim_start();
        while tests.starts_with("///") {
            tests = tests.split_once('\n').unwrap().1;
        }
        let header = format!("{TEST}mod {module} {{\n");
        let body = tests.strip_prefix(&header).unwrap();
        let (body, rest) = body.split_once("\n}\n").unwrap();
        assert!(
            body.lines()
                .all(|line| line.is_empty() || line.starts_with(' ')),
            "{name}"
        );
        tests = rest;
    }
    assert!(tests.trim().is_empty());
    let embedded = "include_str!(\"vt.rs\")";
    if name == "vt_terminfo.rs" {
        assert!(!production.contains(embedded));
        assert!(source.contains(embedded));
        source.replacen(embedded, "", 1)
    } else {
        source.to_owned()
    }
}

#[test]
fn terminal_modules_take_no_host_or_embedded_inputs() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(!root.join("build.rs").exists());
    let mut files = Vec::new();
    let src = root.join("src");
    for entry in std::fs::read_dir(&src).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(
            std::fs::symlink_metadata(&path).unwrap().is_file(),
            "special or symlinked source: {name}"
        );
        let mut source = std::fs::read_to_string(&path).unwrap();
        if name == "lib.rs" {
            for module in ["reportable", "vt", "vt_keys", "vt_terminfo"] {
                assert!(source.contains(&format!("pub mod {module};")));
            }
        } else if name != "reportable.rs" {
            source = terminal_source(&name, &source);
        }
        if name != "vt_spec.rs" {
            assert!(!source.contains("vt_spec"), "{name} reaches vt_spec");
        }
        let mut compact: String = source.chars().filter(|c| !c.is_whitespace()).collect();
        if name == "lib.rs" {
            let declaration = "#![cfg_attr(not(test),no_std)]";
            assert!(compact.contains(declaration));
            compact = compact.replacen(declaration, "", 1);
        }
        assert_eq!(
            source.matches("unsafe").count(),
            usize::from(name == "lib.rs"),
            "{name}"
        );
        assert!(
            !source
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|word| word == "sys"),
            "raw-module access in {name}"
        );
        for forbidden in [
            "externcratestd",
            "cfg_attr",
            ".pop_descriptor(",
            ".unconfigure(",
            ".input_mut(",
            ".generation_for_test(",
            "std::env",
            "std::fs",
            "std::net",
            "std::process",
            "std::time",
            "std::os",
            "std::io",
            "Instant",
            "SystemTime",
            "include_str!",
            "include_bytes!",
            "include!(",
            "#[path",
        ] {
            if name == "vt_spec.rs" && matches!(forbidden, "std::fs" | "include_str!") {
                continue;
            }
            assert!(!compact.contains(forbidden), "{name} contains {forbidden}");
        }
        files.push(name);
    }
    files.sort();
    assert_eq!(
        files,
        [
            "lib.rs",
            "reportable.rs",
            "vt.rs",
            "vt_keys.rs",
            "vt_spec.rs",
            "vt_terminfo.rs"
        ]
    );
}
