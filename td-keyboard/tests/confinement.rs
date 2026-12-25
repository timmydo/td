//! The compiler, translator and repeat policy take their entire input from their caller.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

#[test]
fn production_sources_have_no_host_or_embedded_keymap() {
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
            "help.rs",
            "keyboard.rs",
            "lib.rs",
            "repeat.rs",
            "shortcuts.rs",
            "xkb.rs",
            "xkb_compat.rs",
            "xkb_keys.rs",
            "xkb_symbols.rs",
            "xkb_syntax.rs"
        ]
    );
}

#[path = "../keymap.rs"]
mod profile;

#[test]
fn shared_profile_is_self_contained_and_compiles() {
    let source = include_str!("../keymap.rs");
    for forbidden in ["unsafe", "std::", "include", "#[path", "cfg_attr"] {
        assert!(!source.contains(forbidden), "{forbidden}");
    }
    td_keyboard::keyboard::Keymap::parse(profile::XKB_KEYMAP).unwrap();
    assert_eq!(
        [
            profile::MOD_SHIFT,
            profile::MOD_CAPS,
            profile::MOD_CONTROL,
            profile::MOD_ALT,
            profile::MOD_NUM,
            profile::MOD_LOGO
        ],
        [1, 2, 4, 8, 16, 64]
    );
}
