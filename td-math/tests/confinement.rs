#[test]
fn production_uses_only_core() -> std::io::Result<()> {
    let crate_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(!crate_dir.join("build.rs").exists());
    assert!(!crate_dir.join("src/bin").exists());
    let manifest = include_str!("../Cargo.toml");
    assert!(manifest.lines().any(|l| l == "unsafe_code = \"deny\""));
    for section in manifest.lines().filter(|l| l.trim_start().starts_with('[')) {
        assert!(
            matches!(
                section,
                "[package]"
                    | "[workspace]"
                    | "[package.metadata.td-gate]"
                    | "[lints.rust]"
                    | "[lints.clippy]"
            ),
            "{section}"
        );
    }
    assert!(!manifest
        .lines()
        .any(|l| l.trim_start().starts_with("build") || l.trim_start().starts_with("path")));
    let mut files: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src"))?
        .map(|entry| {
            let entry = entry?;
            assert!(entry.file_type()?.is_file());
            Ok(entry.file_name())
        })
        .collect::<std::io::Result<_>>()?;
    files.sort();
    assert_eq!(
        files,
        ["exp.rs", "f64.rs", "lib.rs", "soft.rs", "sse2.rs", "trig.rs"]
    );
    let root = include_str!("../src/lib.rs");
    for attr in ["#![no_std]", "#![deny(unsafe_code)]"] {
        assert!(root.lines().any(|line| line == attr), "{attr}");
    }
    let positive = r#"#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]"#;
    let negative = r#"#[cfg(not(all(target_arch = "x86_64", target_feature = "sse2")))]"#;
    for body in [
        include_str!("../src/lib.rs"),
        include_str!("../src/f64.rs"),
        include_str!("../src/trig.rs"),
        include_str!("../src/exp.rs"),
        include_str!("../src/soft.rs"),
    ] {
        assert!(!body.contains("/*"));
        for line in body.lines().filter(|line| line.contains('"')) {
            assert!(
                body == root && (line == positive || line == negative),
                "{line}"
            );
        }
        if body != root {
            assert!(body.lines().any(|line| line == "#![forbid(unsafe_code)]"));
        }
        for line in body
            .lines()
            .map(str::trim_start)
            .filter(|line| !line.starts_with("//"))
        {
            for token in line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
                assert!(
                    !matches!(
                        token,
                        "std"
                            | "alloc"
                            | "extern"
                            | "include"
                            | "path"
                            | "cfg_attr"
                            | "unsafe"
                            | "allow"
                            | "expect"
                            | "asm"
                            | "global_asm"
                            | "naked_asm"
                            | "include_bytes"
                            | "include_str"
                            | "macro_rules"
                    ),
                    "{line}"
                );
                if token == "mod" {
                    assert!(
                        matches!(
                            line,
                            "mod exp;"
                                | "mod trig;"
                                | "mod sse2;"
                                | "mod soft;"
                                | "pub mod f64;"
                                | "pub mod f32 {"
                        ),
                        "{line}"
                    );
                }
            }
        }
    }
    assert!(!include_str!("../Cargo.toml").contains("dependencies"));
    Ok(())
}

#[test]
fn square_roots_require_the_target_feature() {
    let root = include_str!("../src/lib.rs");
    let feature = r#"all(target_arch = "x86_64", target_feature = "sse2")"#;
    for (condition, module) in [
        (feature.to_owned(), "sse2"),
        (format!("not({feature})"), "soft"),
    ] {
        for declaration in [format!("mod {module};"), format!("use {module} as roots;")] {
            assert_eq!(root.matches(&declaration).count(), 1);
            assert!(root.contains(&format!("#[cfg({condition})]\n{declaration}")));
        }
    }
    let sse2 = include_str!("../src/sse2.rs");
    assert!(!sse2.contains("/*") && !sse2.contains('"'));
    let backend: String = sse2
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::split_whitespace)
        .collect();
    let expected = "
        use core::arch::x86_64::{_mm_cvtsd_f64, _mm_cvtss_f32, _mm_set_sd,
            _mm_set_ss, _mm_sqrt_sd, _mm_sqrt_ss,};
        #[allow(unsafe_code)] #[inline] pub fn sqrt32(value: f32) -> f32 {
            unsafe { _mm_cvtss_f32(_mm_sqrt_ss(_mm_set_ss(value))) }
        }
        #[allow(unsafe_code)] #[inline] pub fn sqrt64(value: f64) -> f64 {
            unsafe { _mm_cvtsd_f64(_mm_sqrt_sd(_mm_set_sd(0.0), _mm_set_sd(value))) }
        }";
    assert_eq!(backend, expected.split_whitespace().collect::<String>());
}
