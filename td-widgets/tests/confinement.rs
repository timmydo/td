//! Every widget works solely from its caller's input.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

#[test]
fn widgets_take_no_host_or_embedded_inputs() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(!root.join("build.rs").exists());
    let mut files = Vec::new();
    let shared = root.join("../td-compositor/src/filter.rs");
    for path in std::fs::read_dir(root.join("src"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .chain([shared.clone()])
    {
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        let mut source = std::fs::read_to_string(&path).unwrap();
        if name == "lib.rs" {
            let mount = r#"#[path = "../../td-compositor/src/filter.rs"]
pub mod filter;"#;
            assert!(source.contains(mount));
            source = source.replacen(mount, "", 1);
        }
        for forbidden in [
            "extern crate std",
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
            assert!(!source.contains(forbidden), "{name} contains {forbidden}");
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
        if path != shared {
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
            "editor_error.rs",
            "editor_fill.rs",
            "editor_text.rs",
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
