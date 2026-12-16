#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use super::*;
use td_alloc::Budget;

fn budget() -> Budget {
    Budget::new(32 << 20).unwrap()
}
fn flags(s: &str) -> Flags {
    Flags::parse(s.encode_utf16()).unwrap()
}
fn compile(source: &str, mods: &str) -> R<Program> {
    Program::compile(
        &source.encode_utf16().collect::<Vec<_>>(),
        flags(mods),
        &budget(),
        &mut || true,
    )
}
fn matches(pattern: &str, mods: &str, text: &str) -> Vec<Option<String>> {
    let program = compile(pattern, mods).unwrap();
    let mut scratch = Scratch::new(&budget()).unwrap();
    let input: Vec<_> = text.encode_utf16().collect();
    let mut fuel = 1_000_000;
    program
        .find(
            Text::Utf16(&input),
            0,
            program.flags().has(Flags::STICKY),
            &mut scratch,
            &mut || {
                fuel -= 1;
                fuel > 0
            },
        )
        .unwrap();
    scratch
        .captures()
        .iter()
        .map(|s| s.map(|span| String::from_utf16_lossy(span.slice(&input).unwrap())))
        .collect()
}
#[test]
fn patterns_and_early_errors() {
    assert_eq!(flags("dgimsuy").0, 191);
    for bad in ["a", "gg", "uv", "ygiy"] {
        assert_eq!(Flags::parse(bad.encode_utf16()), Err(Error::Syntax));
    }
    for (p, m) in [
        ("(", ""),
        (")", ""),
        ("(?x)", ""),
        ("*", ""),
        ("a++", ""),
        ("a{2,1}", ""),
        ("a{18446744073709551616,18446744073709551615}", ""),
        ("(?-:a)", ""),
        (r"[\k](?<x>a)", ""),
        ("a{1,", "u"),
        ("a{2}{3}", ""),
        ("^+", ""),
        ("(?<=a)?", ""),
        ("(?=a)?", "u"),
        ("(?<x>a)(?<x>b)", ""),
        ("(?<1>)", ""),
        (r"\k<no>", "u"),
        (r"\1", "u"),
        (r"\08", "u"),
        (r"\u{110000}", "u"),
        (r"\c1", "u"),
        (r"\x", "u"),
        (r"\-", "u"),
        ("[", ""),
        ("[b-a]", ""),
        (r"[\w-z]", "u"),
        ("[a&&]", "v"),
        ("[a--b&&c]", "v"),
        ("[a-z&&b]", "v"),
        ("[a&v--z]", "v"),
        ("[!!]", "v"),
        (r"[^\q{ab}]", "v"),
        (r"[\q{a|b}]", "u"),
        (r"\p{unknown}", "u"),
        (r"\p{RGI_Emoji}", "u"),
        (r"\P{Basic_Emoji}", "v"),
        (r"[^\p{RGI_Emoji_Flag_Sequence}]", "v"),
        (r"\p{script=Grek}", "u"),
        (r"\p{Greek}", "u"),
        (r"\p{sc=grek}", "v"),
        (r"\p{Hyphen}", "u"),
        (r"[^\p{RGI_Emoji}--\p{ASCII}]", "v"),
        (r"[^\p{Basic_Emoji}&&\q{ab}]", "v"),
    ] {
        assert_eq!(compile(p, m).err(), Some(Error::Syntax), "{p:?} {m}");
    }
    for p in ["a{", "]", "[\\w-x]", r"\8", r"\u", r"\c", r"\k", r"(?=a)?"] {
        assert!(compile(p, "").is_ok(), "{p:?}");
    }
}
#[test]
fn repetition_alternatives_lookarounds_and_capture_lifetimes() {
    for (pattern, text, want) in [
        ("(ab|a)b", "ab", vec![Some("ab"), Some("a")]),
        ("(a|ab)+?b", "ababb", vec![Some("ab"), Some("a")]),
        ("(a|(b))+", "aba", vec![Some("aba"), Some("a"), None]),
        ("(a|(b))+b", "ab", vec![Some("ab"), Some("a"), None]),
        ("(a?){2,4}", "a", vec![Some("a"), Some("")]),
        ("(|z)*", "zz", vec![Some("zz"), Some("z")]),
        ("(?:a(b)?)+", "aba", vec![Some("aba"), None]),
        ("(?=(a+))a*b\\1", "baabac", vec![Some("aba"), Some("a")]),
        ("(?!(a))b\\1", "b", vec![Some("b"), None]),
        (r"\1(a)", "a", vec![Some("a"), Some("a")]),
        (
            r"(?<π>a*)b\k<\u03c0>",
            "xaabaa",
            vec![Some("aabaa"), Some("aa")],
        ),
        (
            "(?<=([ab]+)([bc]+))$",
            "abc",
            vec![Some(""), Some("a"), Some("bc")],
        ),
        (r"(?<=\1(a))b", "aab", vec![Some("b"), Some("a")]),
        ("(?<!a)b", "abdb", vec![Some("b")]),
        ("(?=(a|ab))\\1c", "abc", vec![]),
        ("(?:(?=x)|x)*", "xxx", vec![Some("xxx")]),
        ("(?!x)?x", "x", vec![Some("x")]),
        ("(?i-:ab)", "aB", vec![Some("aB")]),
        ("(?i:ab)(?-i:C)", "aBC", vec![Some("aBC")]),
        ("((?=a)a|b)*c", "abbc", vec![Some("abbc"), Some("b")]),
    ] {
        let got = matches(pattern, "", text);
        assert_eq!(
            got.iter().map(|s| s.as_deref()).collect::<Vec<_>>(),
            want,
            "{pattern:?}"
        );
    }
    let re = compile(r"(?<\u{10400}>x)(y)(?<z>)", "u").unwrap();
    assert_eq!(re.captures(), 4);
    assert_eq!(
        re.names()
            .map(|(k, n)| (k, String::from_utf16(n).unwrap()))
            .collect::<Vec<_>>(),
        [(1, "𐐀".into()), (3, "z".into())]
    );
}
#[test]
fn sets_and_case() {
    for (pattern, mods, text, want) in [
        (r"[\u{80}-\u{10FFFF}]", "iu", "ak", Some("k")),
        (r"[\x80-\uFFFF]", "i", "ak", None),
        (r"\p{ASCII}", "iu", "ſ", Some("ſ")),
        (r"\P{ASCII}", "iu", "k", Some("k")),
        (r"\P{ASCII}", "iv", "k", None),
        (r"\p{space}", "u", " ", Some(" ")),
        (
            r"\p{L}\p{gc=Mark}+\p{Decimal_Number}",
            "u",
            "Γ́1",
            Some("Γ́1"),
        ),
        (
            r"\p{sc=Grek}+\p{Script_Extensions=Katakana}",
            "u",
            "αβー",
            Some("αβー"),
        ),
        (r"\p{Script=Katakana}", "u", "ー", None),
        (r"\p{Script=Unknown}", "u", "A\u{378}", Some("\u{378}")),
        (r"\p{sc=Hrkt}", "u", "あア", None),
        (r"\p{Assigned}", "u", "\u{378}A", Some("A")),
        (r"\p{Cn}", "u", "A\u{378}", Some("\u{378}")),
        (r"\p{Basic_Emoji}", "iv", "ⓜ️", Some("ⓜ️")),
        (r"\p{Basic_Emoji}", "v", "ⓜ️", None),
        (r"(?i:\p{RGI_Emoji})", "v", "ⓜ️", Some("ⓜ️")),
        (r"[\p{Basic_Emoji}&&\q{ⓜ️}]", "iv", "ⓜ️", Some("ⓜ️")),
        (r"[\q{ⓜ️}--\p{Basic_Emoji}]", "iv", "ⓜ️", None),
        (r"[^\p{Basic_Emoji}&&\p{ASCII}]", "v", "a", Some("a")),
        (r"[^\p{ASCII}--\p{Basic_Emoji}]", "v", "abπ", Some("π")),
        (r"\p{Emoji_Presentation}", "u", "😀", Some("😀")),
        (r"\p{RGI_Emoji}", "v", "a👨‍👩‍👧‍👧", Some("👨‍👩‍👧‍👧")),
        (r"\p{RGI_Emoji}🏻", "v", "👍🏻", Some("👍🏻")),
        (r"(?<=\p{RGI_Emoji_Flag_Sequence})x", "v", "🇩🇪x", Some("x")),
        (
            r"[\p{RGI_Emoji}--\p{RGI_Emoji_Flag_Sequence}]",
            "v",
            "🇩🇪😀",
            Some("😀"),
        ),
        (r"[\p{Basic_Emoji}&&\q{😀|a}]", "v", "a😀", Some("😀")),
        (r"[\D]+", "", "23aa4", Some("aa")),
        (r"^[^]*$", "", "a\nb", Some("a\nb")),
        (r"\babc\b", "i", "abcé", Some("abc")),
        (r"^\w+$", "iu", "ſK", Some("ſK")),
        (r"^\w+$", "i", "ſK", None),
        (r"^\S+\s+\D$", "", "a\u{feff}x", Some("a\u{feff}x")),
        ("^b$", "m", "a\rb\n", Some("b")),
        (r"^.$", "su", "😀", Some("😀")),
        (r"^.$", "s", "😀", None),
        (r"^\uD83D\uDE00+$", "u", "😀😀", Some("😀😀")),
        (r"\u{1f600}", "u", "x😀", Some("😀")),
        (r"[\ud83d\ude00]", "u", "😀", Some("😀")),
        (r"^[a-z]+$", "iu", "Kſ", Some("Kſ")),
        (r"^[Σ]+$", "i", "Σσς", Some("Σσς")),
        (r"\p{ID_Start}\p{ID_Continue}*", "u", "123π2", Some("π2")),
        (r"[\p{ASCII}&&\D]+", "v", "π2AZ", Some("AZ")),
        (r"[[a-z]--[aeiou]]+", "v", "school", Some("sch")),
        (r"[\q{a|abc|ab}]", "v", "abc", Some("abc")),
        (r"[\q{ab|a}]b", "v", "ab", Some("ab")),
        (r"[\q{ab|a}--\q{ab}]", "v", "ab", Some("a")),
        (r"(?<=[\q{xy|z}])$", "v", "xy", Some("")),
        (r"[\q{|z}]+", "v", "a", Some("")),
        (r"[\c_-\x20]", "", "\u{1f}", Some("\u{1f}")),
        (r"\141\8", "", "a8", Some("a8")),
        (r"\c", "", "\\c", Some("\\c")),
        ("a", "y", "ba", None),
    ] {
        let got = matches(pattern, mods, text);
        assert_eq!(
            got.first().and_then(|s| s.as_deref()),
            want,
            "{pattern:?} {mods}"
        );
    }
}
#[test]
fn code_units_offsets_and_reused_scratch() {
    let input = Text::Utf16(&[0xd800, 0xdc00, 0xdfff]);
    assert_eq!(input.advance(0, true), 2);
    assert_eq!(input.advance(2, true), 3);
    assert_eq!(input.advance(3, true), 4);
    let mut s = Scratch::new(&budget()).unwrap();
    let mut fuel = || true;
    assert!(compile(".", "u")
        .unwrap()
        .find(input, 1, true, &mut s, &mut fuel)
        .unwrap());
    assert_eq!(s.captures(), &[Some(Span { start: 0, end: 2 })]);
    assert!(compile(r"\uDFFF", "u")
        .unwrap()
        .find(input, 2, true, &mut s, &mut fuel)
        .unwrap());
    assert_eq!(s.captures(), &[Some(Span { start: 2, end: 3 })]);
    for name in [r"\p{Cs}", r"\p{Assigned}"] {
        assert!(compile(name, "u")
            .unwrap()
            .find(input, 2, true, &mut s, &mut fuel)
            .unwrap());
    }
    let re = compile("(.)", "").unwrap();
    assert!(re
        .find(Text::Latin1(&[0xff]), 0, true, &mut s, &mut fuel)
        .unwrap());
    assert!(!re
        .find(input, usize::MAX, false, &mut s, &mut fuel)
        .unwrap());
    assert!(s.captures().is_empty());
}
#[test]
fn bounded_storage_steps_and_explicit_stacks() {
    let b = budget();
    assert_eq!(
        Program::compile(&vec![0; MAX_PATTERN + 1], Flags(0), &b, &mut || true).err(),
        Some(Error::TooLong)
    );
    assert_eq!(
        Program::compile(
            &[97],
            Flags(0),
            &Budget::new(Budget::metadata_bytes()).unwrap(),
            &mut || true
        )
        .err(),
        Some(Error::Storage(BudgetError::Limit))
    );
    assert_eq!(
        Program::compile(&[97], Flags(0), &b, &mut || false).err(),
        Some(Error::Fuel)
    );
    let p = format!("{}a{}", "(?:".repeat(12000), ")".repeat(12000));
    assert_eq!(matches(&p, "", "a"), [Some("a".into())]);
    let mut work = 5000u32;
    let mut s = Scratch::new(&b).unwrap();
    let input = Text::Latin1(b"aaaaaaaaaaaaaaaaaaaaaaaa");
    assert_eq!(
        compile("(a+)+b", "")
            .unwrap()
            .find(input, 0, false, &mut s, &mut || {
                work -= 1;
                work > 0
            }),
        Err(Error::Fuel)
    );
    assert!(s.captures().is_empty());
    assert!(compile("a{24}", "")
        .unwrap()
        .find(input, 0, false, &mut s, &mut || true)
        .unwrap());
}

#[test]
fn arbitrary_syntax_and_input_never_produce_an_internal_error() {
    let alphabet = b"()[]{}?*+.:/=!-|<>$^,01\\bcdqsa";
    let mut seed = 0x1a71_u32;
    for n in 0..30000 {
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed as usize
        };
        let src: String = (0..next() % 24)
            .map(|_| char::from(alphabet[next() % alphabet.len()]))
            .collect();
        let mods = ["", "u", "v", "is"][n % 4];
        let result = compile(&src, mods).and_then(|p| {
            let mut s = Scratch::new(&budget())?;
            let mut steps = 1000;
            p.find(Text::Latin1(b"aa1.bcc"), 0, false, &mut s, &mut || {
                steps -= 1;
                steps > 0
            })
        });
        assert!(
            !matches!(result, Err(Error::InvalidState)),
            "{src:?} {mods}"
        );
    }
}

#[test]
fn mandatory_end_assertion_avoids_per_character_history() {
    let subject = vec![b'a'; 100_000];
    let mut scratch = Scratch::new(&Budget::new(4096).unwrap()).unwrap();
    for pattern in [r"^\p{ASCII}+$", r"^[a-z]+?$", r"$(?<=^a+)"] {
        let p = compile(pattern, "u").unwrap();
        assert!(p
            .find(Text::Latin1(&subject), 0, false, &mut scratch, &mut || true)
            .unwrap());
        assert_eq!(scratch.captures()[0].unwrap().end, subject.len());
    }
    assert_eq!(matches(r"^a+$", "m", "aaa\nb"), [Some("aaa".into())]);
    assert_eq!(matches(r"^a+?$", "m", "aaa\nb"), [Some("aaa".into())]);
    assert_eq!(matches(r"^a+?$(?=b)|b", "m", "aaa\nb"), [Some("b".into())]);
}
