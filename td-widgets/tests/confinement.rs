//! Every widget works solely from its caller's input.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

#[test]
fn widgets_take_no_host_or_embedded_inputs() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(!root.join("build.rs").exists());
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root.join("src")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        let source = std::fs::read_to_string(&path).unwrap();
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
        files.push(name);
    }
    files.sort();
    assert_eq!(
        files,
        [
            "charts.rs",
            "chrome.rs",
            "confirmations.rs",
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
