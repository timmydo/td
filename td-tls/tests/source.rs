//! What the shipped sources may name.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

/// Nothing of `std` or `alloc`, so the crate can be `no_std` when
/// td-primitives is, and no way to print or copy a secret.
#[test]
fn the_sources_use_core_alone_and_show_no_secret() {
    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let mut files = 0;
    let mut crate_wide = String::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let shipped = text.split("#[cfg(test)]\nimpl").next().unwrap();
        let shipped = shipped.split("#[cfg(test)]\n#[allow").next().unwrap();
        for word in [
            "std::", "alloc::", "Vec", "String", "Box", "format!", "vec!", "to_owned", "to_vec",
        ] {
            assert!(!shipped.contains(word), "{} has {word}", path.display());
        }
        crate_wide.push_str(shipped);
        crate_wide.push_str("\n\n");
        files += 1;
    }
    assert!(files >= 5, "{files}");
    for secret in [
        "struct Secret",
        "struct Master",
        "struct MasterSecret",
        "struct Traffic",
        "struct HandshakeSecrets",
        "struct ApplicationSecrets",
        "struct Keys",
        "enum Cipher",
        "struct Sealer",
        "struct Opener",
        "enum Private",
        "struct KeyShare",
        "struct Shared",
        "struct Entropy",
        "struct Connection",
    ] {
        // Whatever follows the name: a body, a tuple's or a parameter list.
        let goes_on = |rest: &str| rest.starts_with(|c: char| c.is_alphanumeric() || c == '_');
        let mut found = crate_wide
            .match_indices(secret)
            .filter(|(at, _)| !goes_on(&crate_wide[at + secret.len()..]));
        // One that is renamed must not drop out of this list unseen.
        let (Some((at, _)), None) = (found.next(), found.next()) else {
            panic!("{secret} is not defined once");
        };
        let above = crate_wide[..at].rsplit("\n\n").next().unwrap();
        assert!(!above.contains("derive"), "{secret}");
        let name = secret.split(' ').next_back().unwrap();
        for shown in ["Debug", "Display", "Clone", "Copy"] {
            assert!(!crate_wide.contains(&format!("{shown} for {name}")));
        }
    }
}
