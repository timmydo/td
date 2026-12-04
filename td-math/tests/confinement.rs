#[test]
fn production_uses_only_core() {
    let root = include_str!("../src/lib.rs");
    for attr in ["#![no_std]", "#![forbid(unsafe_code)]"] {
        assert!(root.lines().any(|line| line == attr), "{attr}");
    }
    for body in [
        include_str!("../src/lib.rs"),
        include_str!("../src/f64.rs"),
        include_str!("../src/trig.rs"),
    ] {
        for line in body
            .lines()
            .map(str::trim_start)
            .filter(|line| !line.starts_with("//"))
        {
            for token in line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
                assert!(
                    !matches!(
                        token,
                        "std" | "alloc" | "extern" | "include" | "path" | "cfg_attr"
                    ),
                    "{line}"
                );
                if token == "mod" {
                    assert!(
                        line == "mod trig;" || line == "pub mod f64;" || line == "pub mod f32 {",
                        "{line}"
                    );
                }
            }
        }
    }
    assert!(!include_str!("../Cargo.toml").contains("dependencies"));
}
