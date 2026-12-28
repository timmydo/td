#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use super::*;

fn tokens(input: &str) -> Vec<Token> {
    tokenize(input).unwrap().into_inner().into_iter().collect()
}

fn ident(input: &str) -> Token {
    Token::Ident(crate::test_tree::owned_text(input))
}

#[test]
fn syntax_section_two_rule_and_at_rule_examples() {
    // Syntax §2: the basic rule and the three shapes of at-rule.
    let parsed = parse_stylesheet(
        "p > a { color: blue; text-decoration: underline; }
         @import \"my-styles.css\";
         @page :left { margin-left: 4cm; margin-right: 3cm; }
         @media print { body { font-size: 10pt } }",
    )
    .unwrap();
    assert_eq!(parsed.errors(), 0);
    let rules = parsed.value();
    assert_eq!(rules.len(), 4);
    assert_eq!(rules[0].at_name(), None);
    let declarations = rules[0].declarations().unwrap();
    assert_eq!(declarations.value().len(), 2);
    assert_eq!(declarations.value()[0].name(), "color");
    assert_eq!(rules[1].at_name(), Some("import"));
    assert!(rules[1].block().is_none());
    assert_eq!(rules[2].at_name(), Some("page"));
    assert_eq!(rules[3].at_name(), Some("media"));
    assert!(matches!(
        rules[3].block().unwrap().last(),
        Some(Component::Token(Token::Whitespace))
    ));
}

#[test]
fn escapes_names_hash_types_and_preprocessing() {
    // Syntax §2.1 and §4.3.7: escape terminators and replacement code points.
    assert_eq!(
        tokens(r"\26 B \000026B \26B"),
        vec![
            ident("&B"),
            Token::Whitespace,
            ident("&B"),
            Token::Whitespace,
            ident("ɫ")
        ]
    );
    assert_eq!(
        tokens("\u{feff}a\r\nb\rc\x0cd\0"),
        vec![
            ident("a"),
            Token::Whitespace,
            ident("b"),
            Token::Whitespace,
            ident("c"),
            Token::Whitespace,
            ident("d�")
        ]
    );
    assert_eq!(tokens(r"\0 \d800 \110000 "), vec![ident("���")]);
    assert_eq!(
        tokens("#a #123 #\\31 23"),
        vec![
            Token::Hash {
                value: crate::test_tree::owned_text("a"),
                id: true
            },
            Token::Whitespace,
            Token::Hash {
                value: crate::test_tree::owned_text("123"),
                id: false
            },
            Token::Whitespace,
            Token::Hash {
                value: crate::test_tree::owned_text("123"),
                id: true
            },
        ]
    );
    assert_eq!(
        tokens("--x -é _x \\"),
        vec![
            ident("--x"),
            Token::Whitespace,
            ident("-é"),
            Token::Whitespace,
            ident("_x"),
            Token::Whitespace,
            ident("�")
        ]
    );
}

#[test]
fn comments_do_not_merge_tokens_or_introduce_whitespace() {
    assert_eq!(tokens("ab/**/cd"), vec![ident("ab"), ident("cd")]);
    assert_eq!(
        tokens("a/*x*/ /*y*/b"),
        vec![ident("a"), Token::Whitespace, ident("b")]
    );
    let parsed = tokenize("a/*unterminated").unwrap();
    assert_eq!(parsed.value().as_slice(), &vec![ident("a")]);
    assert_eq!(parsed.errors(), 1);
}

#[test]
fn numbers_dimensions_and_exponents_keep_integer_type() {
    let cases = [
        ("+12", "+12", true, "number"),
        ("-.5em", "-.5", false, "em"),
        ("1e-2%", "1e-2", false, "%"),
        ("1E+2px", "1E+2", false, "px"),
        ("10e", "10", true, "e"),
        ("1e9999", "1e9999", false, "number"),
    ];
    for (input, representation, integer, unit) in cases {
        let number = Number {
            representation: crate::test_tree::owned_text(representation),
            integer,
        };
        let expected = match unit {
            "number" => Token::Number(number),
            "%" => Token::Percentage(number),
            _ => Token::Dimension(number, crate::test_tree::owned_text(unit)),
        };
        assert_eq!(tokens(input), vec![expected], "{input}");
    }
    assert_eq!(
        tokens("1."),
        vec![
            Token::Number(Number {
                representation: crate::test_tree::owned_text("1"),
                integer: true
            }),
            Token::Delim('.')
        ]
    );
}

#[test]
fn strings_newlines_and_eof_recover() {
    assert_eq!(
        tokens("'ab\\\ncd'"),
        vec![Token::String(crate::test_tree::owned_text("abcd"))]
    );
    assert_eq!(
        tokens("'a\nb"),
        vec![Token::BadString, Token::Whitespace, ident("b")]
    );
    let parsed = tokenize("\"abc\\").unwrap();
    assert_eq!(
        parsed.value().as_slice(),
        &vec![Token::String(crate::test_tree::owned_text("abc"))]
    );
    assert_eq!(parsed.errors(), 1);
    assert_eq!(tokens("\\\n"), vec![Token::Delim('\\'), Token::Whitespace]);
}

#[test]
fn urls_quoted_unquoted_bad_and_eof() {
    assert_eq!(
        tokens("URL(  a\\ b )"),
        vec![Token::Url(crate::test_tree::owned_text("a b"))]
    );
    assert_eq!(
        tokens("url( 'a')"),
        vec![
            Token::Function(crate::test_tree::owned_text("url")),
            Token::Whitespace,
            Token::String(crate::test_tree::owned_text("a")),
            Token::Close(')')
        ]
    );
    assert_eq!(tokens("url(a b)z"), vec![Token::BadUrl, ident("z")]);
    assert_eq!(tokens("url(a'\\)bad)z"), vec![Token::BadUrl, ident("z")]);
    assert_eq!(tokens("url(a\x7f)z"), vec![Token::BadUrl, ident("z")]);
    assert_eq!(tokens("url(a\\\n)z"), vec![Token::BadUrl, ident("z")]);
    let parsed = tokenize("url(a").unwrap();
    assert_eq!(
        parsed.value().as_slice(),
        &vec![Token::Url(crate::test_tree::owned_text("a"))]
    );
    assert_eq!(parsed.errors(), 1);
}

#[test]
fn cdo_cdc_only_ignored_at_stylesheet_level() {
    assert_eq!(
        tokens("<!-- -->"),
        vec![Token::Cdo, Token::Whitespace, Token::Cdc]
    );
    let rules = parse_stylesheet("<!-- p{} --> q{} ").unwrap().into_inner();
    assert_eq!(rules.len(), 2);
    let declarations = parse_declarations("<!-- color:red; color:blue").unwrap();
    assert_eq!(declarations.value().len(), 1);
    assert_eq!(
        declarations.value()[0].value(),
        &[Component::Token(ident("blue"))]
    );
}

#[test]
fn balanced_components_hide_separators_and_recover_at_eof() {
    let values = parse_components("f(a; [b; {c}]) tail").unwrap();
    assert_eq!(values.errors(), 0);
    assert_eq!(values.value().len(), 3);
    let values = parse_components("f([{").unwrap();
    assert_eq!(values.errors(), 3);
    assert!(matches!(&values.value()[0], Component::Function { values, .. } if values.len() == 1));
    assert_eq!(parse_stylesheet("p {x:1").unwrap().value().len(), 1);
    assert!(parse_stylesheet("p > a").unwrap().value().is_empty());
    assert!(parse_stylesheet("@unknown a").unwrap().value()[0]
        .block()
        .is_none());
    assert_eq!(
        parse_components(")").unwrap().value().as_slice(),
        &vec![Component::Token(Token::Close(')'))]
    );
}

#[test]
fn nesting_excludes_child_rules_but_keeps_following_declarations() {
    let source =
        "p{--kit:{a:b};color:red; &:focus{margin:0} padding:1em; span{color:red} display:none}";
    let sheet = parse_stylesheet(source).unwrap();
    let declarations = sheet.value()[0].declarations().unwrap();
    assert_eq!(declarations.errors(), 0);
    let mut names = declarations.value().iter().map(Declaration::name);
    for name in ["--kit", "color", "padding", "display"] {
        assert_eq!(names.next(), Some(name));
    }
    assert_eq!(names.next(), None);
}

#[test]
fn declaration_recovery_and_importance_are_at_top_level() {
    let parsed = parse_declarations(
        "bad value; 12: red; color: red ! ImPoRtAnT ;
         @unknown { a:b; } width: f(!important;); --x:;
         color: blue!important extra; padding: 0 !/**/important;",
    )
    .unwrap();
    assert_eq!(parsed.errors(), 2);
    let decls = parsed.value();
    assert_eq!(decls.len(), 5);
    assert!(decls[0].important());
    assert_eq!(decls[0].value(), &[Component::Token(ident("red"))]);
    assert!(!decls[1].important());
    assert_eq!(decls[2].name(), "--x");
    assert!(decls[2].value().is_empty());
    assert!(!decls[3].important());
    assert!(decls[4].important());
    let decls = parse_declarations("broken {a;b}; good:yes; @x y; last:ok").unwrap();
    assert_eq!(
        decls
            .value()
            .iter()
            .map(Declaration::name)
            .collect::<Vec<_>>(),
        ["good", "last"]
    );
}

#[test]
fn eof_at_rules_recover_with_a_diagnostic() {
    // Syntax §5.4.2: EOF returns the at-rule, but is a parse error.
    for input in ["@unknown", "@unknown a", "@unknown f(x)"] {
        let sheet = parse_stylesheet(input).unwrap();
        assert_eq!(sheet.value().len(), 1);
        assert_eq!(sheet.errors(), 1, "{input}");
        let inline = parse_declarations(input).unwrap();
        assert!(inline.value().is_empty());
        assert_eq!(inline.errors(), 1, "{input}");
    }
    for input in ["@unknown;", "@unknown a;", "@unknown{}"] {
        assert_eq!(parse_stylesheet(input).unwrap().errors(), 0);
        assert_eq!(parse_declarations(input).unwrap().errors(), 0);
    }
    assert_eq!(parse_stylesheet("@unknown f(").unwrap().errors(), 2);
    assert_eq!(parse_declarations("@unknown f(").unwrap().errors(), 2);
}

#[test]
fn unmatched_closers_are_preserved_parse_errors() {
    for input in [")", "]", "}"] {
        let parsed = parse_components(input).unwrap();
        assert_eq!(parsed.errors(), 1);
        assert_eq!(parsed.value().len(), 1);
    }
    assert_eq!(parse_components("([}])").unwrap().errors(), 1);
    assert_eq!(parse_components("([])").unwrap().errors(), 0);
    assert_eq!(parse_declarations("color:red)").unwrap().errors(), 1);
    assert_eq!(parse_components("'a\n").unwrap().errors(), 1);
    assert_eq!(parse_components("url(a b)").unwrap().errors(), 1);
}

#[test]
fn input_and_token_string_limits_include_exact_edge() {
    let exact = format!("/*{}*/", "x".repeat(MAX_INPUT_BYTES - 4));
    assert!(tokenize(&exact).is_ok());
    assert_eq!(
        tokenize(&(exact + " ")),
        Err(Error::Limit("MAX_INPUT_BYTES"))
    );
    assert!(tokenize(&"x".repeat(MAX_TOKEN_BYTES)).is_ok());
    for input in [
        "x".repeat(MAX_TOKEN_BYTES + 1),
        format!("'{}'", "x".repeat(MAX_TOKEN_BYTES + 1)),
        "1".repeat(MAX_TOKEN_BYTES + 1),
        format!("url({})", "x".repeat(MAX_TOKEN_BYTES + 1)),
    ] {
        assert_eq!(tokenize(&input), Err(Error::Limit("MAX_TOKEN_BYTES")));
    }
    assert!(tokenize(&"é".repeat(MAX_TOKEN_BYTES / 2)).is_ok());
    assert_eq!(
        tokenize(&"é".repeat(MAX_TOKEN_BYTES / 2 + 1)),
        Err(Error::Limit("MAX_TOKEN_BYTES"))
    );
}

#[test]
fn token_depth_rule_and_declaration_limits() {
    assert!(tokenize(&":".repeat(MAX_TOKENS)).is_ok());
    assert_eq!(
        tokenize(&":".repeat(MAX_TOKENS + 1)),
        Err(Error::Limit("MAX_TOKENS"))
    );
    assert!(parse_components(&"(".repeat(MAX_NESTING)).is_ok());
    assert_eq!(
        parse_components(&"(".repeat(MAX_NESTING + 1)),
        Err(Error::Limit("MAX_NESTING"))
    );
    assert_eq!(
        parse_stylesheet(&format!("@skip{{{}}}", "f(".repeat(MAX_NESTING))),
        Err(Error::Limit("MAX_NESTING"))
    );
    assert_eq!(
        parse_stylesheet(&"a{}".repeat(MAX_RULES))
            .unwrap()
            .value()
            .len(),
        MAX_RULES
    );
    assert_eq!(
        parse_stylesheet(&"a{}".repeat(MAX_RULES + 1)),
        Err(Error::Limit("MAX_RULES"))
    );
    assert_eq!(
        parse_declarations(&"x:;".repeat(MAX_DECLARATIONS))
            .unwrap()
            .value()
            .len(),
        MAX_DECLARATIONS
    );
    assert_eq!(
        parse_declarations(&"x:;".repeat(MAX_DECLARATIONS + 1)),
        Err(Error::Limit("MAX_DECLARATIONS"))
    );
}

#[test]
fn deterministic_hostile_strings_terminate_without_panics() {
    let alphabet = [
        'a', '0', '\0', '\r', '\n', '\\', '"', '\'', '(', ')', '[', ']', '{', '}', '/', '*', ' ',
        ';', ':', '!', '#', '@', '-', '+', '.', '%', 'é',
    ];
    let mut state = 0x12345678u32;
    for _ in 0..1000 {
        let mut input = String::new();
        for _ in 0..128 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            input.push(alphabet[state as usize % alphabet.len()]);
        }
        let _ = parse_stylesheet(&input);
        let _ = parse_declarations(&input);
    }
}

#[test]
fn standalone_parsers_and_caller_budgets_select_their_own_policies() {
    use crate::{conditions, selectors::SelectorList};
    use td_alloc::{Budget, BudgetError, Reservations};
    let denied = Budget::with_reservation_limit(1 << 20, 0).unwrap();
    let owner = Budget::with_reservation_limit(1 << 20, 128).unwrap();
    let env = conditions::Environment::default();
    let refusal = Some(crate::Error::Memory(BudgetError::Allocation));
    let sheet = "p {color:red}";
    {
        assert!(tokenize(sheet).is_ok());
        assert!(parse_components(sheet).is_ok());
        assert!(parse_declarations("color:red").is_ok());
        let rules = parse_stylesheet(sheet).unwrap();
        assert!(rules.value().first().unwrap().declarations().is_ok());
        assert!(SelectorList::parse("p.hot").is_ok());
        assert_eq!(conditions::media_matches("screen", &env), Ok(true));
        assert_eq!(conditions::supports_matches("(color:red)"), Ok(true));

        assert_eq!(tokenize_with_budget(sheet, &denied).err(), refusal);
        assert_eq!(parse_components_with_budget(sheet, &denied).err(), refusal);
        assert_eq!(
            parse_declarations_with_budget("color:red", &denied).err(),
            refusal
        );
        assert_eq!(parse_stylesheet_with_budget(sheet, &denied).err(), refusal);
        assert_eq!(
            SelectorList::parse_with_budget("p.hot", &denied).err(),
            refusal
        );
        assert_eq!(
            conditions::media_matches_with_budget("screen", &env, &denied).err(),
            refusal
        );
        assert_eq!(
            conditions::source_size("40px", &env, &denied).err(),
            refusal
        );
        let rules = parse_stylesheet_with_budget(sheet, &owner).unwrap();
        while owner.admit_allocation().is_ok() {}
        assert_eq!(rules.value().first().unwrap().declarations().err(), refusal);
    }
    assert_eq!(owner.used(), Budget::metadata_bytes());
}

#[test]
fn inline_and_shared_text_keep_utf8_order_and_hash_across_the_boundary() {
    use std::hash::{Hash, Hasher};
    let memory = crate::memory().unwrap();
    for value in [
        "",
        "ABCDEFGHIJKLMN",
        "ABCDEFGHIJKLMNO",
        "ééééééé",
        "éééééééé",
        "語🌍aé",
        "é語🌍abcdef",
    ] {
        let text_memory = memory
            .child_with_reservation_limit(memory.limit(), 8)
            .unwrap();
        let text = super::text(&text_memory, value).unwrap();
        assert_eq!(text.as_str(), value);
        while td_alloc::Reservations::admit_allocation(&text_memory).is_ok() {}
        let retained = text_memory.used();
        let copy = text.try_clone().unwrap();
        assert_eq!(text_memory.used(), retained);
        assert_eq!(copy, text);
        let heap = td_alloc::BudgetString::copy(&memory, value).unwrap();
        let shared = super::Text(super::TextStorage::Shared(
            td_alloc::BudgetShared::new(&memory, heap).unwrap(),
        ));
        assert_eq!(text, shared);
        assert_eq!(text.cmp(&shared), std::cmp::Ordering::Equal);
        let mut a = std::collections::hash_map::DefaultHasher::new();
        let mut b = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut a);
        shared.hash(&mut b);
        assert_eq!(a.finish(), b.finish());
        let folded = super::lower_text(&memory, value).unwrap();
        assert_eq!(folded.as_str(), value.to_ascii_lowercase());
        let mut builder = super::TextBuilder::new(&memory);
        for ch in value.chars() {
            builder.try_push(ch).unwrap();
        }
        assert_eq!(builder.finish().unwrap(), text);
    }
    for len in [61, 62, 63, 64, 128] {
        let value = format!("{}é", "x".repeat(len - 2));
        let text_memory = memory
            .child_with_reservation_limit(memory.limit(), 8)
            .unwrap();
        let text = super::text(&text_memory, &value).unwrap();
        let mut builder = super::TextBuilder::new(&memory);
        for ch in value.chars() {
            builder.try_push(ch).unwrap();
        }
        assert_eq!(text, builder.finish().unwrap());
        assert_eq!(text.as_str(), value);
        while td_alloc::Reservations::admit_allocation(&text_memory).is_ok() {}
        let retained = text_memory.used();
        let copy = text.try_clone().unwrap();
        assert_eq!(text_memory.used(), retained);
        assert_eq!(text, copy);
    }
    assert_eq!(memory.used(), td_alloc::Budget::metadata_bytes());
}

#[test]
fn borrowed_ascii_and_normalized_character_storage_produce_identical_trees() {
    for source in ["", "p { color: red; font-family: LongNamedFamilyForThePage; --a: 1px }", "@media (min-width:1px) { [data-x*=abc i] { content: 'escaped\\1f30d'; padding:calc(1px + 2em) } }"] {
        let normalized = format!("\u{feff}{source}");
        assert_eq!(tokenize(source).unwrap(), tokenize(&normalized).unwrap());
        assert_eq!(parse_components(source).unwrap(), parse_components(&normalized).unwrap());
        assert_eq!(parse_stylesheet(source).unwrap(), parse_stylesheet(&normalized).unwrap());
    }
}

#[test]
fn inline_winners_and_mutations() {
    let m = crate::memory().unwrap();
    let mut out = BudgetString::new(&m).unwrap();
    let mut style = InlineStyle::parse("height: unknown; color:red; z-index:0; COLOR:blue !important; color:red; color:oops !important; --x:a; --X:b; --x:c; width:var(--x); text:hi; margin:0 1px", &m).unwrap();
    assert_eq!(style.len(), 6);
    assert!(style.get("Color").unwrap().important());
    assert!(!style.set("color", "blue", true).unwrap());
    assert!(style.set("color", "red", false).unwrap());
    assert!(style.set("width", "", true).unwrap());
    assert!(!style.set("width", "", true).unwrap());
    let old = style.remove("margin").unwrap();
    old.write_value(&mut out).unwrap();
    assert_eq!(out.as_str(), "0 1px");
    assert!(style.set("border-top", "1px solid red", false).unwrap());
    style.write(&mut out).unwrap();
    assert_eq!(
        out.as_str(),
        "z-index: 0; color: red; --X: b; --x: c; border-top: 1px solid red;"
    );
    for p in crate::Property::ALL {
        assert!(p.name().len() <= 64);
        assert!(InlineStyle::supports(p.name()));
    }
    for name in [
        "grid-gap", "font", "margin", "padding", "border", "grid", "--accent",
    ] {
        assert!(InlineStyle::supports(name));
    }
    assert!(!InlineStyle::supports("unknown"));
}

#[test]
fn inline_setting_one_property_cannot_introduce_another() {
    let m = crate::memory().unwrap();
    let mut style = InlineStyle::parse("", &m).unwrap();
    for input in [
        "red; width:100%",
        "red !important",
        "red!important;",
        "var()",
        "var(x)",
        "var(--foo, red; width:100%)",
        "a )",
        "url( unquoted url)",
    ] {
        for name in ["color", "--a"] {
            assert!(!style.set(name, input, false).unwrap(), "{name}: {input}");
        }
    }
    assert!(style.is_empty());
    let name = "--x:a;display:none;--y";
    assert!(style
        .set(name, "url(foo) '; display:none' f({;})", true)
        .unwrap());
    let mut out = BudgetString::new(&m).unwrap();
    style.write(&mut out).unwrap();
    let parsed = InlineStyle::parse(&out, &m).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed.get(name), style.get(name));
}

#[test]
fn inline_serialization_preserves_token_boundaries() {
    let m = crate::memory().unwrap();
    let mut out = BudgetString::new(&m).unwrap();
    for input in [
        r#"--a: n/**/(1px) foo/**/bar 3/**/px 4/**/.5 2/**/% 8px/**/2 3/**/url(a) --/**/> f(</**/!) -->"#,
        r#"--a: \31 hi -\32 b \- \> a\;b ; --b: a  /**/  b \1f ; --c: '#\a "' "#,
        r#"--a: 1\65 2 1\45 -30 1e\+4 #\32 x #123 @media/**/foo URL(hi\ there\)) url('a') [n(x)]"#,
        r#"--a: @/**/x #/**/-x +/**/2 ./**/3 //**/* x/**/- !important; --b:var(--a,a/**/b)"#,
    ] {
        let style = InlineStyle::parse(input, &m).unwrap();
        assert!(!style.is_empty(), "{input}");
        style.write(&mut out).unwrap();
        let round_trip = InlineStyle::parse(&out, &m).unwrap();
        assert_eq!(round_trip.len(), style.len());
        for i in 0..style.len() {
            assert_eq!(style.item(i), round_trip.item(i), "{}", out.as_str());
        }
    }
}

#[test]
fn inline_limits_propagate() {
    let m = crate::memory().unwrap();
    let tiny = Budget::new(Budget::metadata_bytes() + 1).unwrap();
    assert!(matches!(
        InlineStyle::parse("color:red", &tiny),
        Err(Error::Memory(_))
    ));
    let mut empty = InlineStyle::parse("", &tiny).unwrap();
    assert!(!empty
        .set("unsupported-property-name", "red", false)
        .unwrap());
    let mut style = InlineStyle::parse("color:red", &m).unwrap();
    let deep = core::str::from_utf8(&[b'('; MAX_NESTING + 1]).unwrap();
    assert!(matches!(
        style.set("--x", deep, false),
        Err(Error::Limit("MAX_NESTING"))
    ));
    assert_eq!(style.len(), 1);
    assert!(!style.set("unknown", deep, false).unwrap());
    assert!(style.write(&mut BudgetString::new(&tiny).unwrap()).is_err());
}

#[test]
fn adjacent_tokens_in_inline_values_survive_serialization() {
    const TOKENS: &[&str] = &[
        "x", r"\-", "--", "f(x)", "()", "[a]", "@x", "#a", "#2", "1", "2px", "3%", ".2", "-1",
        "+1", "url(u)", " ", "<!--", "-->", "-", ".", "+", "@", "#", "/", "*", "%", "<", ">", "!",
    ];
    let m = crate::memory().unwrap();
    let mut out = BudgetString::new(&m).unwrap();
    let mut source = BudgetString::new(&m).unwrap();
    for a in TOKENS {
        for b in TOKENS {
            source.clear();
            for part in ["--x:f(", a, "/**/", b, ")"] {
                source.try_push_str(part).unwrap();
            }
            let style = InlineStyle::parse(&source, &m).unwrap();
            assert_eq!(style.len(), 1, "{}", source.as_str());
            style.write(&mut out).unwrap();
            let parsed = InlineStyle::parse(&out, &m).unwrap();
            assert_eq!(
                parsed.item(0),
                style.item(0),
                "{} -> {}",
                source.as_str(),
                out.as_str()
            );
        }
    }
}

#[test]
fn inline_declarations_follow_the_cascade_grammar() {
    let memory = crate::memory().unwrap();
    let source = concat!(
        "\u{feff}color:red; --x:blue; --x: ReVeRt; ",
        "--empty: !important; --x:revert-layer !important"
    );
    let mut style = InlineStyle::parse(source, &memory).unwrap();
    let mut out = BudgetString::new(&memory).unwrap();
    style.write(&mut out).unwrap();
    assert_eq!(out.as_str(), "color: red; --x: blue; --empty: !important;");
    assert!(!style.set("--x", "revert-layer", true).unwrap());
    assert!(!style.set("--x", "REVERT", false).unwrap());
    assert!(InlineStyle::supports("--X"));
    assert!(!InlineStyle::supports("GRID-GAP"));
    assert!(!InlineStyle::supports("COLOR"));
}
