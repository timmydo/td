//! Every widget works solely from its caller's input.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

#[test]
fn widgets_take_no_host_or_embedded_inputs() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(!root.join("build.rs").exists());
    let mut files = Vec::new();
    let shared =
        ["filter", "reportable"].map(|name| root.join(format!("../td-compositor/src/{name}.rs")));
    for path in std::fs::read_dir(root.join("src"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .chain(shared.iter().cloned())
    {
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(
            std::fs::symlink_metadata(&path).unwrap().is_file(),
            "special or symlinked source: {name}"
        );
        let mut source = std::fs::read_to_string(&path).unwrap();
        if name == "lib.rs" {
            for module in ["filter", "reportable"] {
                let mount =
                    format!("#[path = \"../../td-compositor/src/{module}.rs\"]\npub mod {module};");
                assert!(source.contains(&mount));
                source = source.replacen(&mount, "", 1);
            }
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
            assert!(!compact.contains(forbidden), "{name} contains {forbidden}");
        }
        if name.starts_with("editor") || name == "entry_model.rs" {
            assert_eq!(
                compact.matches("#[cfg(test)]").count(),
                usize::from(source.contains("#[cfg(test)]")),
                "one canonical test block in {name}"
            );
            if let Some((_, tests)) = source.split_once("#[cfg(test)]") {
                let mut lines = tests
                    .lines()
                    .skip(1)
                    .skip_while(|line| line.starts_with("#[allow("));
                assert_eq!(lines.next(), Some("mod tests {"), "{name}");
                let mut closed = false;
                for line in lines {
                    assert!(
                        line.is_empty() || (!closed && (line.starts_with(' ') || line == "}")),
                        "item below test module in {name}"
                    );
                    closed |= line == "}";
                }
                assert!(closed, "unclosed test module in {name}");
            }
        }
        if name == "finder.rs" {
            // The finder paints and handles events without allocating: its
            // status counts stream through a digit iterator, so no
            // formatting or collecting appears in the module at all.
            for allocating in [
                "format!(",
                ".to_string()",
                ".to_owned()",
                "String::from(",
                "vec![",
                ".collect()",
                "Box::new(",
            ] {
                assert!(
                    !source.contains(allocating),
                    "allocation `{allocating}` in the finder"
                );
            }
        }
        if !shared.contains(&path) {
            files.push(name);
        }
    }
    files.sort();
    assert_eq!(
        files,
        [
            "charts.rs",
            "chrome.rs",
            "confirmations.rs",
            "digits.rs",
            "editor.rs",
            "editor_clipboard.rs",
            "editor_dialog.rs",
            "editor_error.rs",
            "editor_fill.rs",
            "editor_keys.rs",
            "editor_layout.rs",
            "editor_model.rs",
            "editor_render.rs",
            "editor_search.rs",
            "editor_text.rs",
            "entry_model.rs",
            "finder.rs",
            "keys.rs",
            "lib.rs",
            "list_model.rs",
            "menus.rs",
            "split.rs",
            "theme.rs",
            "tree_table.rs",
            "tree_table_geometry.rs",
            "tree_table_model.rs",
            "tree_table_paint.rs"
        ]
    );
}

/// The editor core's half of td-editor's caret-tick fence: a tick is
/// clock-checked and changes only the clock and the caret's visibility, so
/// a host may send it outside the input context fence.
#[test]
fn an_editor_tick_moves_only_the_clock_and_the_caret() {
    let ui = include_str!("../src/editor.rs");
    assert!(ui.contains(concat!(
        "Event::Tick(now) => {\n",
        "                if now < self.clock {\n",
        "                    return Err(Error::InvalidArgument);\n",
        "                }\n",
        "                let visible = self.focused && ((now - self.blink_start) / 500).is_multiple_of(2);\n",
        "                self.clock = now;\n",
        "                let changed = visible != self.caret_visible;\n",
        "                self.caret_visible = visible;\n",
        "                Ok(if changed {\n",
        "                    Outcome::Changed\n",
        "                } else {\n",
        "                    Outcome::Ignored\n",
        "                })\n",
        "            }"
    )));
}
