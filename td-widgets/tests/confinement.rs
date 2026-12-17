//! Every widget works solely from its caller's input.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

/// Keep the terminal's private specification mount and the capability
/// tests out of production. Only the two specs can read fixtures.
fn terminal_source(name: &str, source: &str) -> String {
    const SPEC: &str = "#[cfg(test)]\n#[path = \"vt_spec.rs\"]\nmod spec;\n";
    const HASH: &str =
        "#[allow(dead_code)]\n#[path = \"../../engine/src/sha256.rs\"]\nmod migration_sha256;";
    const TEST: &str = "#[cfg(test)]\n#[allow(\n    clippy::unwrap_used,\n    clippy::expect_used,\n    clippy::indexing_slicing,\n    clippy::panic\n)]\n";
    if name == "vt_render_spec.rs" {
        let compact: String = source.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(!compact.contains("#[cfg("));
        let image = r#"include_bytes!(concat!("../spec/vt_render/", $name, ".ppm"))"#;
        assert!(source.contains(image));
        return source.replacen(image, "", 1);
    }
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
    if matches!(name, "vt.rs" | "vt_render.rs") {
        let spec = SPEC.replace("vt_spec.rs", &name.replace(".rs", "_spec.rs"));
        assert!(source.ends_with(&spec));
        assert_eq!(
            source.strip_suffix(&spec).unwrap().trim_end(),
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
fn widgets_take_no_host_or_embedded_inputs() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(!root.join("build.rs").exists());
    let mut files = Vec::new();
    let shared = ["filter", "font", "font_data", "reportable", "wire"]
        .map(|name| root.join(format!("../td-compositor/src/{name}.rs")));
    let src = root.join("src");
    let mut paths: Vec<_> = std::fs::read_dir(&src)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .chain(shared.iter().cloned())
        .collect();
    while let Some(path) = paths.pop() {
        if path == src.join("prose") {
            assert!(std::fs::symlink_metadata(&path).unwrap().is_dir());
            paths.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            continue;
        }
        let name = path
            .strip_prefix(&src)
            .unwrap_or_else(|_| std::path::Path::new(path.file_name().unwrap()))
            .to_str()
            .unwrap()
            .to_owned();
        assert!(
            std::fs::symlink_metadata(&path).unwrap().is_file(),
            "special or symlinked source: {name}"
        );
        let mut source = std::fs::read_to_string(&path).unwrap();
        if name == "font_search.rs" {
            assert_eq!(source.matches("td_std").count(), 1);
            assert!(source.contains("use td_std::vec::Vec;"));
        }
        if name == "font.rs" {
            // td-recipe-eval provides these through alloc as td_std.
            assert_eq!(source.matches("td_std").count(), 2);
            assert!(source.contains("use td_std::string::String;"));
            assert!(source.contains("use td_std::vec::Vec;"));
        }
        if name == "lib.rs" {
            const FONTS: &str = r#"#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
#[path = "../../td-font/tests/fonts/mod.rs"]
mod test_fonts;"#;
            assert!(source.contains(FONTS));
            source = source.replacen(FONTS, "", 1);
            for module in ["filter", "font", "font_data", "reportable", "wire"] {
                let visibility = if module == "font_data" { "" } else { "pub " };
                let mount = format!(
                    "#[path = \"../../td-compositor/src/{module}.rs\"]\n{visibility}mod {module};"
                );
                assert!(source.contains(&mount));
                source = source.replacen(&mount, "", 1);
            }
        }
        if matches!(
            name.as_str(),
            "vt.rs"
                | "vt_keys.rs"
                | "vt_terminfo.rs"
                | "vt_spec.rs"
                | "vt_render.rs"
                | "vt_render_spec.rs"
        ) {
            source = terminal_source(&name, &source);
        }
        for spec in ["vt_spec", "vt_render_spec"] {
            if name != format!("{spec}.rs") {
                assert!(!source.contains(spec), "{name} reaches {spec}");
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
            if (name == "vt_spec.rs" && matches!(forbidden, "std::fs" | "include_str!"))
                || (name == "vt_render_spec.rs" && forbidden == "std::fs")
            {
                continue;
            }
            assert!(!compact.contains(forbidden), "{name} contains {forbidden}");
        }
        if name.starts_with("editor")
            || matches!(
                name.as_str(),
                "client.rs"
                    | "clipboard.rs"
                    | "clipboard_text.rs"
                    | "data.rs"
                    | "dmabuf.rs"
                    | "control.rs"
                    | "control_socket.rs"
                    | "control_worker.rs"
                    | "driven.rs"
                    | "messages.rs"
                    | "open.rs"
                    | "viewer.rs"
                    | "font_search.rs"
                    | "frames.rs"
                    | "pinned.rs"
                    | "outbox.rs"
                    | "pointer.rs"
                    | "present.rs"
                    | "selection.rs"
                    | "session.rs"
                    | "endpoint.rs"
                    | "entry_model.rs"
                    | "inbox.rs"
                    | "prose.rs"
                    | "prose/pages.rs"
                    | "raster.rs"
                    | "text.rs"
                    | "theme.rs"
                    | "transfer.rs"
                    | "typeface.rs"
                    | "window.rs"
                    | "wire.rs"
                    | "xdg.rs"
            )
        {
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
            "client.rs",
            "clipboard.rs",
            "clipboard_text.rs",
            "confirmations.rs",
            "control.rs",
            "control_socket.rs",
            "control_worker.rs",
            "data.rs",
            "digits.rs",
            "dmabuf.rs",
            "driven.rs",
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
            "endpoint.rs",
            "entry_model.rs",
            "finder.rs",
            "font_search.rs",
            "frames.rs",
            "inbox.rs",
            "keys.rs",
            "lib.rs",
            "list_model.rs",
            "menus.rs",
            "messages.rs",
            "open.rs",
            "outbox.rs",
            "pinned.rs",
            "pointer.rs",
            "present.rs",
            "prose.rs",
            "prose/pages.rs",
            "raster.rs",
            "rich.rs",
            "selection.rs",
            "session.rs",
            "split.rs",
            "text.rs",
            "theme.rs",
            "transfer.rs",
            "tree_table.rs",
            "tree_table_geometry.rs",
            "tree_table_model.rs",
            "tree_table_paint.rs",
            "typeface.rs",
            "viewer.rs",
            "vt.rs",
            "vt_keys.rs",
            "vt_render.rs",
            "vt_render_spec.rs",
            "vt_spec.rs",
            "vt_terminfo.rs",
            "window.rs",
            "xdg.rs"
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
