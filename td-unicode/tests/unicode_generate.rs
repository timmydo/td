#![forbid(unsafe_code)]
#![cfg(test)]
#![allow(clippy::unwrap_used, clippy::panic)]
#[path = "../examples/support/unicode_generate.rs"]
mod generator;
#[path = "../src/unicode_tables.rs"]
mod tables;
use std::{collections::BTreeSet, mem::size_of_val, path::PathBuf};

#[test]
fn exact_offline_regeneration_and_compiled_table_bounds() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let generated = generator::generate(&root.join("unicode/17.0.0")).unwrap();
    assert_eq!(generated, include_str!("../src/unicode_tables.rs"));
    assert_eq!(
        generator::generate(&root.join("unicode/17.0.0")).unwrap(),
        generated
    );
    assert_eq!(tables::LINE_BREAK.len(), 3616);
    assert_eq!(size_of_val(tables::LINE_BREAK), 28928);
    assert!(tables::LINE_BREAK.windows(2).all(|w| {
        let (a, b) = (w.first().unwrap(), w.get(1).unwrap());
        a.0 < b.0 && a.1 != b.1
    }));
    assert_eq!(tables::BIDI.len(), 810);
    assert_eq!(tables::ARABIC_FORMS.len(), 76);
    assert_eq!(
        size_of_val(tables::BIDI) + size_of_val(tables::ARABIC_FORMS),
        10_632
    );
    assert!(tables::BIDI
        .windows(2)
        .all(|w| w.first().unwrap().1 < w.get(1).unwrap().0));
    assert!(tables::BIDI
        .iter()
        .all(|&(first, last, class)| first <= last && class != tables::Bidi::L));
    assert!(tables::ARABIC_FORMS
        .windows(2)
        .all(|w| w.first().unwrap().0 < w.get(1).unwrap().0));
    assert!(tables::DECOMPOSITION
        .windows(2)
        .all(|w| w.first().unwrap().0 < w.get(1).unwrap().0));
    let mut offset = 0;
    for &(code, start, len) in tables::DECOMPOSITION {
        assert!(char::from_u32(code).is_some());
        assert_eq!(start as usize, offset);
        assert!((1..=4).contains(&len));
        offset += len as usize;
        assert!(tables::DECOMPOSED.get(start as usize..offset).is_some());
    }
    assert_eq!(offset, tables::DECOMPOSED.len());
    assert!(tables::DECOMPOSED
        .iter()
        .all(|c| char::from_u32(*c).is_some()));
    assert!(tables::CLASSES
        .windows(2)
        .all(|w| w.first().unwrap().1 < w.get(1).unwrap().0));
    assert!(tables::CLASSES
        .iter()
        .all(|&(start, end, class)| start <= end
            && class != 0
            && char::from_u32(start).is_some()
            && char::from_u32(end).is_some()));
    assert_eq!(
        tables::CLASSES
            .iter()
            .map(|r| r.2)
            .collect::<BTreeSet<_>>()
            .len(),
        55
    );
    assert!(tables::COMPOSITION.windows(2).all(|w| {
        let a = w.first().unwrap();
        let b = w.get(1).unwrap();
        (a.0, a.1) < (b.0, b.1)
    }));
    assert!(tables::COMPOSITION
        .iter()
        .all(|&(a, b, c)| [a, b, c].iter().all(|c| char::from_u32(*c).is_some())));
    assert!(tables::LOWERCASE
        .windows(2)
        .all(|w| w.first().unwrap().0 < w.get(1).unwrap().0));
    assert!(tables::LOWERCASE
        .iter()
        .all(|&(a, b)| char::from_u32(a).is_some() && char::from_u32(b).is_some()));
    let bytes = size_of_val(tables::DECOMPOSITION)
        + size_of_val(tables::DECOMPOSED)
        + size_of_val(tables::CLASSES)
        + size_of_val(tables::COMPOSITION)
        + size_of_val(tables::LOWERCASE);
    println!(
        "table rows: {} {} {} {} {}; payload bytes: {bytes}",
        tables::DECOMPOSITION.len(),
        tables::DECOMPOSED.len(),
        tables::CLASSES.len(),
        tables::COMPOSITION.len(),
        tables::LOWERCASE.len()
    );
    assert_eq!(bytes, 58_720);
    assert_eq!(
        (
            tables::DECOMPOSITION.len(),
            tables::DECOMPOSED.len(),
            tables::CLASSES.len(),
            tables::COMPOSITION.len(),
            tables::LOWERCASE.len()
        ),
        (2081, 3450, 403, 961, 1488)
    );
}

#[test]
fn javascript_tables_are_sorted_bounded_and_reachable() {
    let mut bytes = 0;
    for rows in [
        tables::ID_START,
        tables::ID_CONTINUE,
        tables::CASED,
        tables::CASE_IGNORABLE,
        tables::WHITE_SPACE,
        tables::SEPARATORS,
    ] {
        bytes += size_of_val(rows);
        assert!(rows
            .windows(2)
            .all(|w| w.first().unwrap().1 < w.get(1).unwrap().0));
        assert!(rows.iter().all(|&(a, b)| a <= b
            && !(a..=b).contains(&0xd800)
            && char::from_u32(a).is_some()
            && char::from_u32(b).is_some()));
    }
    for (rows, pool, max) in [
        (tables::COMPATIBILITY, tables::COMPATIBLE, 18),
        (tables::UPPERCASE, tables::UPPER, 3),
    ] {
        bytes += size_of_val(rows) + size_of_val(pool);
        assert!(rows
            .windows(2)
            .all(|w| w.first().unwrap().0 < w.get(1).unwrap().0));
        let mut offset = 0;
        for &(code, start, len) in rows {
            assert_eq!(start as usize, offset);
            assert!((1..=max).contains(&len));
            offset += len as usize;
            let expected = pool.get(start as usize..offset).unwrap().iter().copied();
            let c = char::from_u32(code).unwrap();
            if max == 18 {
                assert!(td_unicode::normalization_decomposition(c, true)
                    .unwrap()
                    .iter()
                    .map(u32::from)
                    .eq(expected));
            } else {
                assert!(td_unicode::full_uppercase(c)
                    .unwrap()
                    .iter()
                    .map(u32::from)
                    .eq(expected));
            }
        }
        assert_eq!(offset, pool.len());
    }
    assert_eq!(tables::SPECIAL_LOWERCASE, (0x130, 0x69, 0x307));
    bytes += size_of_val(tables::FOLDING);
    assert!(tables::FOLDING
        .windows(2)
        .all(|w| w.first().unwrap().0 < w.get(1).unwrap().0));
    for &(a, b) in tables::FOLDING {
        assert_eq!(
            td_unicode::simple_fold(char::from_u32(a).unwrap()).unwrap(),
            char::from_u32(b).unwrap()
        );
    }
    for (rows, unicode) in [(tables::UNFOLD, true), (tables::UNUPPER, false)] {
        bytes += size_of_val(rows);
        assert!(rows.windows(2).all(|pair| pair.first() < pair.last()));
        for &(key, code) in rows {
            let c = char::from_u32(code).unwrap();
            if unicode {
                assert_eq!(u32::from(td_unicode::simple_fold(c).unwrap()), key);
            } else {
                assert!(code <= 0xffff && key <= 0xffff && (code < 128 || key >= 128));
                assert!(td_unicode::full_uppercase(c)
                    .unwrap()
                    .iter()
                    .map(u32::from)
                    .eq([key]));
            }
            assert!(td_unicode::regexp_equivalents(key, unicode).any(|v| v == code));
        }
    }
    assert_eq!(bytes, 123_912);
}

#[test]
fn property_and_default_case_examples() {
    assert!(td_unicode::is_id_start('\u{323B0}'));
    assert!(!td_unicode::is_id_start('\u{301}'));
    assert!(td_unicode::is_id_continue('\u{301}'));
    assert!(!td_unicode::is_id_continue('😀'));
    assert!(td_unicode::is_white_space('\u{85}'));
    assert!(!td_unicode::is_space_separator('\u{85}'));
    assert!(td_unicode::is_case_ignorable('\u{345}'));
    assert!(td_unicode::is_cased('\u{345}'));
    assert_eq!(td_unicode::simple_fold('ς').unwrap(), 'σ');
    assert_eq!(td_unicode::simple_fold('ẞ').unwrap(), 'ß');
    assert_eq!(td_unicode::simple_fold('İ').unwrap(), 'İ');
    assert!(td_unicode::full_lowercase('İ')
        .unwrap()
        .iter()
        .eq("i\u{307}".chars()));
    assert!(td_unicode::full_uppercase('ß')
        .unwrap()
        .iter()
        .eq("SS".chars()));
}

#[test]
fn property_aliases_ranges_and_sequences() {
    use td_unicode::RegExpProperty;
    let mut last = None;
    let mut groups = BTreeSet::new();
    for &(name, first, end, mask, lengths) in tables::PROPERTY_NAMES {
        assert!(last.is_none_or(|s| s < name));
        last = Some(name);
        let p = RegExpProperty::parse(name.as_bytes()).unwrap();
        assert_eq!(mask != 0, p.has_strings());
        let mut bits = 0;
        for n in p.lengths() {
            bits |= 1 << n;
        }
        assert_eq!(bits, lengths | if first != end { 2 } else { 0 });
        if !groups.insert((first, end)) {
            continue;
        }
        let ranges = tables::PROPERTY_RANGES
            .get(usize::from(first)..usize::from(end))
            .unwrap();
        let mut previous = None;
        for &(lo, hi) in ranges {
            assert!(previous.is_none_or(|x: u32| x + 1 < lo));
            previous = Some(hi);
            assert!(lo <= hi && hi <= 0x10ffff);
            assert!(p.accepts(lo) && p.accepts(hi));
            assert!(!p.accepts(hi + 1));
            if lo != 0 {
                assert!(!p.accepts(lo - 1));
            }
        }
    }
    let all = RegExpProperty::parse(b"RGI_Emoji").unwrap();
    let mut previous = None;
    let mut next = 0;
    let mut previous_fold = None;
    for &(at, n, mask) in tables::EMOJI_SEQUENCES {
        assert_eq!(next, usize::from(at));
        next += usize::from(n);
        let sequence = tables::EMOJI_VALUES.get(usize::from(at)..next).unwrap();
        assert!(previous.is_none_or(|s| s < sequence));
        previous = Some(sequence);
        let folded = sequence
            .iter()
            .map(|&c| u32::from(td_unicode::simple_fold(char::from_u32(c).unwrap()).unwrap()))
            .collect::<Vec<_>>();
        assert!(previous_fold.is_none_or(|s| s < folded));
        assert!(all.accepts_sequence(&folded, true));
        previous_fold = Some(folded);
        assert!(all.accepts_sequence(sequence, false));
        for &(name, _, _, group, _) in tables::PROPERTY_NAMES.iter().filter(|row| row.3 != 0) {
            let p = RegExpProperty::parse(name.as_bytes()).unwrap();
            assert_eq!(p.accepts_sequence(sequence, false), group & mask != 0);
            if group & mask != 0 {
                assert!(p.lengths().any(|length| length == sequence.len()));
            }
        }
    }
    assert_eq!(next, tables::EMOJI_VALUES.len());
    assert!(RegExpProperty::parse(b"Cs").unwrap().accepts(0xdfff));
    assert!(RegExpProperty::parse(b"space").unwrap().accepts(0x2029));
    assert!(RegExpProperty::parse(b"WSpace").is_none());
    assert!(RegExpProperty::parse(b"Script_Extensions=Hira")
        .unwrap()
        .accepts(0x30fc));
    assert!(!RegExpProperty::parse(b"Script=Hiragana")
        .unwrap()
        .accepts(0x30fc));
    let bytes = size_of_val(tables::PROPERTY_NAMES)
        + size_of_val(tables::PROPERTY_RANGES)
        + size_of_val(tables::EMOJI_SEQUENCES)
        + size_of_val(tables::EMOJI_VALUES);
    assert_eq!(bytes, 274_976);
}
