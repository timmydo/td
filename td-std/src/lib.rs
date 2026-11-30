//! The facade a `no_std` td library names for heap types (DESIGN.md). It
//! links no std; exporting a std item is a reviewed amendment there.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub use alloc::{borrow, boxed, format, rc, string, sync, vec};

pub mod collections {
    pub use alloc::collections::{
        btree_map, btree_set, vec_deque, BTreeMap, BTreeSet, TryReserveError, VecDeque,
    };
}

/// The heap names std's prelude would bring: `use td_std::prelude::*;`.
pub mod prelude {
    pub use alloc::borrow::ToOwned;
    pub use alloc::boxed::Box;
    pub use alloc::string::{String, ToString};
    pub use alloc::vec::Vec;
    pub use alloc::{format, vec};
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    extern crate std;
    use super::prelude::*;

    const TESTS: &str = "#[cfg(test)]\n#[allow(clippy::unwrap_used)]\nmod tests {\n";

    /// Whether `line` names the identifier `std`, as a path segment, an
    /// `extern crate`, a rename or a re-export alike.
    fn names_std(line: &str) -> bool {
        words(line).any(|word| word == "std")
    }

    fn words(line: &str) -> impl Iterator<Item = &str> {
        line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
    }

    /// DESIGN.md, "Exports": no production source names std. The tests
    /// module is the file's last item, and lib.rs is the crate's only file
    /// and declares no out-of-line module, so nothing escapes the scan.
    #[test]
    fn production_names_no_std() {
        let source = include_str!("lib.rs");
        let (production, tests) = source.split_once(TESTS).unwrap();
        assert!(!production.contains("#[cfg(test)]"));
        let mut tail = tests
            .lines()
            .filter(|l| !l.starts_with(char::is_whitespace));
        assert_eq!(tail.find(|l| !l.is_empty()), Some("}"));
        assert_eq!(tail.find(|l| !l.is_empty()), None, "an item after tests");
        let named: Vec<&str> = production
            .lines()
            .filter(|l| !l.trim_start().starts_with("//") && names_std(l))
            .collect();
        assert_eq!(named, Vec::<&str>::new());
        for line in production.lines().map(str::trim) {
            let has = |token: &str| words(line).any(|word| word == token);
            assert!(!has("mod") || line.ends_with('{'), "out-of-line: {line}");
            for token in ["path", "cfg_attr", "include"] {
                assert!(!has(token), "{token}: {line}");
            }
        }
        let manifest = include_str!("../Cargo.toml");
        assert!(
            !manifest.lines().any(|l| l.contains("dependencies")),
            "td-std depends on nothing"
        );
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(files, ["lib.rs"]);
        assert!(names_std("pub use std as host;"));
        assert!(names_std("pub extern crate std;"));
        assert!(!names_std("use td_std::prelude::*;"));
    }

    /// The facade's types are std's, so values cross into std callers and
    /// td-alloc's helpers unchanged.
    #[test]
    fn facade_types_are_std_types() {
        let mut map: super::collections::BTreeMap<u8, Vec<u8>> = std::collections::BTreeMap::new();
        map.insert(1, vec![2]);
        let text: std::string::String = format!("{}", map.len()).to_string();
        assert_eq!(text, "1");
    }
}
