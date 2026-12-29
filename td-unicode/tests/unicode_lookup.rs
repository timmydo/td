#![cfg(test)]
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic)]
#[path = "../examples/support/unicode_inputs.rs"]
mod inputs;
use td_unicode as unicode;

#[test]
fn line_breaks_match_the_approved_17_corpus() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("unicode/17.0.0");
    let data = inputs::load(&root).unwrap();
    let text = &data
        .iter()
        .find(|x| x.pin.name == "LineBreak.txt")
        .unwrap()
        .text;
    let mut next = 0;
    for raw in text.lines() {
        let Some((range, value)) = raw.split('#').next().unwrap().split_once(';') else {
            continue;
        };
        let mut ends = range.trim().split("..");
        let start = u32::from_str_radix(ends.next().unwrap(), 16).unwrap();
        let end = ends
            .next()
            .map_or(start, |s| u32::from_str_radix(s, 16).unwrap());
        for c in (next..start).filter_map(char::from_u32) {
            assert_eq!(unicode::line_break(c), unicode::LineBreak::Xx);
        }
        for c in (start..=end).filter_map(char::from_u32) {
            assert!(
                format!("{:?}", unicode::line_break(c)).eq_ignore_ascii_case(value.trim()),
                "{c:?}"
            );
        }
        next = end + 1;
    }
    assert_eq!(unicode::line_break(char::MAX), unicode::LineBreak::Xx);
}

#[test]
fn assigned_bidi_classes_and_single_letter_forms_match_the_corpus() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("unicode/17.0.0");
    let corpus = inputs::load(&root).unwrap();
    let data = corpus
        .iter()
        .find(|i| i.pin.name == "UnicodeData.txt")
        .unwrap();
    for line in data.text.lines() {
        let mut fields = line.split(';');
        let code = u32::from_str_radix(fields.next().unwrap(), 16).unwrap();
        let Some(c) = char::from_u32(code) else {
            continue;
        };
        let kind = fields.nth(3).unwrap();
        assert!(
            format!("{:?}", unicode::bidi_class(c)).eq_ignore_ascii_case(kind),
            "{line}"
        );
        let mut parts = fields.next().unwrap().split_ascii_whitespace();
        if let (Some(tag), Some(single), None) = (parts.next(), parts.next(), parts.next()) {
            let Some(i) = ["<isolated>", "<final>", "<initial>", "<medial>"]
                .iter()
                .position(|&v| v == tag)
            else {
                continue;
            };
            let base = char::from_u32(u32::from_str_radix(single, 16).unwrap()).unwrap();
            assert_eq!(unicode::arabic_forms(base).unwrap().get(i), Some(&Some(c)));
        }
    }
    assert_eq!(unicode::arabic_forms('A'), None);
}

#[test]
fn every_official_hangul_vector_matches_and_composes_back() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("unicode/17.0.0");
    let corpus = inputs::load(&root).unwrap();
    let vectors = corpus
        .iter()
        .find(|i| i.pin.name == "NormalizationTest.txt")
        .unwrap();
    let mut tested = std::collections::BTreeSet::new();
    for line in vectors.text.lines() {
        let content = line.split('#').next().unwrap().trim();
        if content.is_empty() || content.starts_with('@') {
            continue;
        }
        let fields: Vec<_> = content.split(';').collect();
        let first = *fields.first().unwrap();
        let mut first = first.split_ascii_whitespace();
        let code = u32::from_str_radix(first.next().unwrap(), 16).unwrap();
        if first.next().is_some() || !(0xac00..=0xd7a3).contains(&code) {
            continue;
        }
        let expected: Vec<_> = fields
            .get(2)
            .unwrap()
            .split_ascii_whitespace()
            .map(|v| char::from_u32(u32::from_str_radix(v, 16).unwrap()).unwrap())
            .collect();
        let scalar = char::from_u32(code).unwrap();
        let decomposition = unicode::decompose(scalar).unwrap();
        assert!(
            decomposition.iter().eq(expected.iter().copied()),
            "U+{code:04X}"
        );
        let mut actual = *expected.first().unwrap();
        for &next in expected.iter().skip(1) {
            actual = unicode::compose(actual, next).unwrap().unwrap();
        }
        assert_eq!(actual, scalar);
        tested.insert(code);
    }
    assert_eq!(tested.len(), 11172);
}
