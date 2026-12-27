//! How a recipe check's key takes the source pins and the check bodies.
//! The build script compiles this file in by path, beside its own
//! `embed_scan` and `sha256`; the crate holds it for the tests alone.

use crate::embed_scan::{cfg_test_spans, strip_comments};
use crate::sha256;
use std::collections::{BTreeMap, BTreeSet};

/// One file of a check body: its module, its code and its line of a digest.
pub struct CheckBody {
    pub module: String,
    pub code: String,
    pub digest: String,
}

/// Each body module's digest, over its files and, transitively, those of
/// the bodies whose module any word of its code is.
pub fn check_body_digests(bodies: &[CheckBody]) -> BTreeMap<&str, String> {
    let modules: BTreeSet<&str> = bodies.iter().map(|b| b.module.as_str()).collect();
    let mut out = BTreeMap::new();
    for module in &modules {
        let mut reads: BTreeSet<&str> = BTreeSet::new();
        let mut pending = vec![*module];
        while let Some(next) = pending.pop() {
            if !reads.insert(next) {
                continue;
            }
            for body in bodies.iter().filter(|b| b.module == next) {
                let words = body
                    .code
                    .split(|c: char| !(c == '_' || c.is_ascii_alphanumeric()));
                pending.extend(words.filter_map(|word| modules.get(word)));
            }
        }
        let mut h = sha256::Sha256::new();
        for body in bodies.iter().filter(|b| reads.contains(b.module.as_str())) {
            h.update(body.digest.as_bytes());
        }
        out.insert(*module, sha256::to_base16(&h.finalize()));
    }
    out
}

/// The code of the source pins' file without its rows, which a check's key
/// holds by entry, and without its test modules, where the count of the rows
/// stands: removed, since blanks would keep their length. None where the
/// rows are not one table.
pub fn without_pins(text: &str) -> Option<String> {
    const OPEN: &str = "\nconst PINS: &[PinDef] = &[\n";
    let code = strip_comments(text);
    let mut kept = String::with_capacity(code.len());
    let mut from = 0;
    for (start, end) in cfg_test_spans(&code) {
        kept.push_str(code.get(from..start)?);
        from = end + 1;
    }
    kept.push_str(code.get(from..).unwrap_or(""));
    let (before, rest) = kept.split_once(OPEN)?;
    let (_, after) = rest.split_once("\n];\n")?;
    if rest.contains(OPEN) {
        return None;
    }
    Some(format!("{before}{OPEN}{}", after.trim_end()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PINS: &str = include_str!("source_pins.rs");
    const TABLE: &str = "\nconst PINS: &[PinDef] = &[\n";

    fn with(from: &str, to: &str) -> String {
        assert_eq!(PINS.matches(from).count(), 1, "{from}");
        PINS.replace(from, to)
    }

    /// What a landing that adds a pin edits: the row, the count and a test.
    /// The row is in the key of who asks for it (`seed_component`).
    #[test]
    fn a_new_pin_leaves_the_rest_of_the_file_as_it_was() {
        let kept = without_pins(PINS).unwrap();
        assert!(kept.contains("pub fn by_key("));
        assert!(!kept.contains("https://curl.se/ca/"));
        assert!(!kept.contains("mod tests"));

        let row = "    // Why.\n    PinDef {\n        key: \"new-source\",\n    },\n";
        let added = with(TABLE, &format!("{TABLE}{row}"));
        let count = PINS.split_once("assert_eq!(all().len(), ").unwrap().1;
        let count: usize = count.split_once(')').unwrap().0.parse().unwrap();
        let from = format!("all().len(), {count})");
        assert!(added.contains(&from));
        let added = added.replace(&from, &format!("all().len(), {})", count + 1000));
        let head = "\n#[cfg(test)]\nmod tests {\n";
        assert_eq!(added.matches(head).count(), 1);
        let test = "    #[test]\n    fn the_new_pin_is_there() {\n        let _ = \"}\";\n    }\n";
        let added = added.replace(head, &format!("{head}{test}"));
        assert_eq!(without_pins(&added).as_deref(), Some(kept.as_str()));
    }

    #[test]
    fn code_beside_the_pins_is_kept() {
        let kept = without_pins(PINS).unwrap();
        let edited = with("pub fn by_key(", "pub fn by_name(");
        assert_ne!(without_pins(&edited).unwrap(), kept);
        let other = with(TABLE, "\nconst OTHER: &[PinDef] = &[\n");
        assert_eq!(without_pins(&other), None);
        assert_eq!(without_pins(&format!("{PINS}{TABLE}];\n")), None);
    }

    /// A body's digest changes with its own files and with every body it
    /// names, directly or not, and with no other.
    #[test]
    fn a_body_is_keyed_with_the_bodies_it_reaches() {
        let digests = |edited: usize| -> BTreeMap<String, String> {
            let files = [
                ("first", "super::second::run()"),
                ("second", "use super::{third as t};"),
                ("third", "fn run() {}"),
                ("third", "fn below() {}"),
                ("fourth", "fn a_third_way() {}"),
            ];
            let bodies: Vec<CheckBody> = files
                .iter()
                .enumerate()
                .map(|(at, (module, code))| CheckBody {
                    module: module.to_string(),
                    code: code.to_string(),
                    digest: format!("{at} {}\n", at == edited),
                })
                .collect();
            let digests = check_body_digests(&bodies).into_iter();
            digests.map(|(m, digest)| (m.to_string(), digest)).collect()
        };
        let none = digests(usize::MAX);
        let changed = |edited: usize| -> Vec<String> {
            let now = digests(edited).into_iter();
            now.filter(|(m, digest)| none.get(m) != Some(digest))
                .map(|(m, _)| m)
                .collect()
        };
        assert_eq!(changed(0), ["first"]);
        assert_eq!(changed(1), ["first", "second"]);
        assert_eq!(changed(2), ["first", "second", "third"]);
        assert_eq!(changed(3), ["first", "second", "third"]);
        assert_eq!(changed(4), ["fourth"]);
    }
}
