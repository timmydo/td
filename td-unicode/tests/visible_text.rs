//! td-encoding's hand-written lists of what a reader cannot see, held to
//! the Unicode tables here.
#![cfg(test)]
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]
#[path = "../../td-encoding/src/invisible.rs"]
mod invisible;
#[path = "../../td-encoding/src/visible.rs"]
mod visible;

use invisible::is_invisible;
use td_unicode::RegExpProperty;
use visible::{parts, Part};

fn property(name: &str) -> RegExpProperty {
    RegExpProperty::parse(name.as_bytes()).unwrap()
}

/// Format characters that draw a sign of their own.
fn draws(c: char) -> bool {
    matches!(
        c,
        '\u{600}'..='\u{605}'
            | '\u{6dd}'
            | '\u{70f}'
            | '\u{890}'..='\u{891}'
            | '\u{8e2}'
            | '\u{110bd}'
            | '\u{110cd}'
    )
}

#[test]
fn every_character_that_shows_nothing_is_named() {
    let hidden = ["Default_Ignorable_Code_Point", "Bidi_Control", "Zl", "Zp"].map(property);
    let format = property("Cf");
    for c in '\0'..=char::MAX {
        let code = u32::from(c);
        let want = hidden.iter().any(|p| p.accepts(code))
            || (format.accepts(code) && !draws(c))
            || c == '\u{2800}';
        assert_eq!(is_invisible(c), want, "U+{code:04X}");
    }
}

#[test]
fn every_emoji_and_combining_mark_is_shown_whole() {
    let whole = |text: &str| parts(text).eq([Part::Text(text)]);
    let mark = property("M");
    for c in '\0'..=char::MAX {
        if mark.accepts(u32::from(c)) && !is_invisible(c) {
            assert!(whole(&format!("a{c}{c}")), "U+{:04X}", u32::from(c));
        }
    }
    let mut seen = 0;
    for file in ["emoji-sequences.txt", "emoji-zwj-sequences.txt"] {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("unicode/17.0.0");
        let text = std::fs::read_to_string(root.join(file)).unwrap();
        for line in text.lines() {
            let codes = line.split(['#', ';']).next().unwrap().trim();
            if codes.is_empty() || codes.contains("..") {
                continue;
            }
            let emoji: String = codes
                .split(' ')
                .map(|code| char::from_u32(u32::from_str_radix(code, 16).unwrap()).unwrap())
                .collect();
            assert!(whole(&emoji), "{codes}");
            assert!(whole(&format!("{emoji}{emoji} x")), "{codes}");
            seen += 1;
        }
    }
    assert!(seen > 2000, "{seen}");
}
