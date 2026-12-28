#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use super::*;
use crate::test_tree::{tree, Handle, Node};

fn matching(input: &str) -> Vec<usize> {
    matching_in(&tree(), input)
}

fn matching_in(nodes: &[Node], input: &str) -> Vec<usize> {
    let selector = SelectorList::parse(input).unwrap();
    (0..nodes.len())
        .filter(|&index| {
            selector
                .matching_specificity(&Handle { nodes, index })
                .unwrap()
                .is_some()
        })
        .collect()
}

#[cfg(test)]
mod css_controls {
    use super::*;

    #[test]
    fn cannot_match_a_private_placeholder_even_with_a_stale_provider() {
        let mut nodes = tree();
        nodes[3].tag = "input";
        nodes[3].attrs.push(("placeholder", "hint".into()));
        nodes[3].states = vec![State::PlaceholderShown, State::Active, State::FocusWithin];
        assert_eq!(
            matching_in(&nodes, ":active:focus-within:placeholder-shown"),
            [3]
        );
        nodes[3].attrs.push(("type", "PassWord".into()));
        assert!(matching_in(&nodes, ":placeholder-shown").is_empty());
        nodes[3].attrs.pop();
        nodes[3]
            .attrs
            .push(("autocomplete", "current-password".into()));
        assert!(matching_in(&nodes, ":placeholder-shown").is_empty());
    }

    #[test]
    fn bound_a_cycle_in_the_fieldset_search() {
        let mut nodes = tree();
        nodes[3].tag = "input";
        nodes[3].parent = Some(3);
        let input = Handle {
            nodes: &nodes,
            index: 3,
        };
        assert_eq!(
            SelectorList::parse(":disabled")
                .unwrap()
                .matching_specificity(&input),
            Err(Error::Limit("MAX_MATCH_STEPS"))
        );
    }

    #[test]
    fn follow_fieldsets_and_eligible_required_types() {
        let mut nodes = tree();
        nodes[2].tag = "fieldset";
        nodes[2].attrs.push(("disabled", String::new()));
        nodes[3].tag = "input";
        nodes[3].attrs.push(("required", String::new()));
        nodes[4].tag = "legend";
        nodes[5].tag = "legend";
        nodes[6].tag = "button";
        nodes[8].tag = "input";
        nodes[8].attrs.push(("required", String::new()));
        nodes[8].attrs.push(("type", "hidden".into()));
        assert_eq!(matching_in(&nodes, ":disabled"), [2, 3, 6]);
        assert_eq!(matching_in(&nodes, ":enabled"), [8]);
        assert_eq!(matching_in(&nodes, ":required"), [3]);
        nodes[4].tag = "span";
        assert_eq!(matching_in(&nodes, ":enabled"), [6, 8]);
    }

    #[test]
    fn inert_pseudo_elements_keep_list_neighbors() {
        for name in ["::placeholder", "::SELECTION", "::-webkit-slider-thumb"] {
            assert!(matching(name).is_empty());
            assert_eq!(matching(&format!("p{name}, #target")), [6]);
            assert!(SelectorList::parse(&format!("{name}:hover")).is_err());
        }
        assert!(SelectorList::parse("p:unknown, #target").is_err());
        assert!(SelectorList::parse("p::unknown, #target").is_err());
    }
}

#[test]
fn type_id_class_attribute_and_combinator_examples() {
    assert_eq!(matching("DIV > p.hot"), [3, 5]);
    assert_eq!(matching("#container p"), [3, 5]);
    assert_eq!(matching("p + span"), [4]);
    assert_eq!(matching("p ~ p"), [5]);
    assert_eq!(matching("body > aside p"), [8]);
    assert_eq!(matching(r"#\74 arget"), [6]);
    assert_eq!(matching("[href]"), [6]);
    assert_eq!(matching("[LANG|=en]"), [3]);
    assert_eq!(matching("[class~=hot]"), [3, 5, 8]);
    assert_eq!(matching("[data-x^=Alpha][data-x$=Beta][data-x*=ha]"), [3]);
    assert_eq!(matching("[data-x='alpha beta' i]"), [3]);
    assert!(matching("[data-x='alpha beta' s]").is_empty());
    assert!(matching("[data-x^='']").is_empty());
    assert!(matching("[data-x$='']").is_empty());
    assert!(matching("[data-x*='']").is_empty());
    assert!(matching("[class~='']").is_empty());
    assert!(matching("[class~='hot first']").is_empty());
    assert_eq!(matching("* > #target"), [6]);
    assert_eq!(matching("div, aside"), [2, 7]);
}

/// An attribute selector's name is folded to match an HTML element's,
/// matched as written against another's: `[viewBox]` matches an SVG
/// element's `viewBox`, not `[viewbox]`, nor `[LANG]` its `lang`.
#[test]
fn attribute_names_fold_only_for_html_elements() {
    let mut nodes = tree();
    for (at, name) in [(5, "lang"), (8, "viewBox")] {
        nodes[at].html = false;
        nodes[at].attrs[0].0 = name;
    }
    let matching = |input: &str| matching_in(&nodes, input);
    assert_eq!(matching("[viewBox]"), [8]);
    assert!(matching("[viewbox]").is_empty());
    assert!(matching("[VIEWBOX]").is_empty());
    assert_eq!(matching("[LANG]"), [3]);
    assert_eq!(matching("[lang]"), [3, 5]);
}

#[test]
fn structural_pseudos_count_elements_and_types() {
    assert_eq!(matching(":root"), [0]);
    assert_eq!(matching(":sCoPe"), [0]);
    assert_eq!(matching("div > :first-child"), [3]);
    assert_eq!(matching("div > :last-child"), [5]);
    assert_eq!(matching("p:only-child"), [8]);
    assert_eq!(matching(":root:only-child"), [0]);
    assert_eq!(matching("div > p:first-of-type"), [3]);
    assert_eq!(matching("div > p:last-of-type"), [5]);
    assert_eq!(matching("div > :only-of-type"), [4]);
    assert_eq!(matching("div > :nth-child(odd)"), [3, 5]);
    assert_eq!(matching("div > :nth-last-child(2)"), [4]);
    assert_eq!(matching("div > :nth-of-type(2)"), [5]);
    assert_eq!(matching("div > p:nth-last-of-type(2)"), [3]);
    assert_eq!(matching("div > :nth-child(-n+2)"), [3, 4]);
    assert_eq!(matching(":empty"), [3, 6, 8]);
    assert!(matching("span:empty").is_empty());
}

#[test]
fn nth_spec_grammar_preserves_sign_and_whitespace_rules() {
    // CSS Syntax §6 examples and token grammar.
    for (text, expected) in [
        ("2n+0", (2, 0)),
        ("even", (2, 0)),
        ("4n+1", (4, 1)),
        ("-1n+6", (-1, 6)),
        ("-4n+10", (-4, 10)),
        ("0n+5", (0, 5)),
        ("5", (0, 5)),
        ("n", (1, 0)),
        ("3n-6", (3, -6)),
        ("3n + 1", (3, 1)),
        ("+3n - 2", (3, -2)),
        ("-n+ 6", (-1, 6)),
        ("+6", (0, 6)),
        ("+n- 2", (1, -2)),
        ("n-2", (1, -2)),
        ("-n-2", (-1, -2)),
        ("3n- 6", (3, -6)),
        ("n/**/+1", (1, 1)),
        ("N", (1, 0)),
        ("ODD", (2, 1)),
    ] {
        let components = syntax::parse_components(text).unwrap();
        assert_eq!(nth(components.value()).unwrap(), expected, "{text}");
    }
    for text in [
        "3 n", "+ 2n", "+ 2", "3n + -6", "n 1", "n--1", "n-+1", "+-n", "2.0n", "1.0", "n of p", "",
        "n + 1 2", "n- 1.0", "+ n", "nfoo",
    ] {
        assert!(
            SelectorList::parse(&format!(":nth-child({text})")).is_err(),
            "{text}"
        );
    }
}

#[test]
fn logical_lists_specificity_and_privacy() {
    assert_eq!(matching("p:not(.first)"), [5, 8]);
    assert_eq!(matching(":is(div > .first, aside > p)"), [3, 8]);
    assert_eq!(matching("p:where(.first, .last)"), [3, 5]);
    assert_eq!(matching(":is(:unsupported, .first)"), [3]);
    assert!(matching(":is(:unsupported)").is_empty());
    assert!(matching(":where()").is_empty());
    assert_eq!(matching(":link"), [6]);
    assert!(matching(":visited").is_empty());
    assert_eq!(matching(":link:not(:visited)"), [6]);
    assert_eq!(
        matching(":not(:is(:visited, :link))"),
        [0, 1, 2, 3, 4, 5, 7, 8]
    );
    let selector = SelectorList::parse("p:is(.first, #absent)").unwrap();
    let nodes = tree();
    assert_eq!(
        selector
            .matching_specificity(&Handle {
                nodes: &nodes,
                index: 3
            })
            .unwrap(),
        Some(Specificity {
            ids: 1,
            classes: 0,
            types: 1
        })
    );
    assert_eq!(
        SelectorList::parse("#a:where(#b.x p):not(.a,p)")
            .unwrap()
            .specificities()
            .collect::<Vec<_>>(),
        [Specificity {
            ids: 1,
            classes: 1,
            types: 0
        }]
    );
    assert_eq!(
        SelectorList::parse("p, .hot, #no")
            .unwrap()
            .matching_specificity(&Handle {
                nodes: &nodes,
                index: 3
            })
            .unwrap(),
        Some(Specificity {
            ids: 0,
            classes: 1,
            types: 0
        })
    );
}

#[test]
fn invalid_selectors_do_not_get_repaired_into_other_selectors() {
    for input in [
        "",
        "p,",
        ",p",
        "p,:unknown",
        ":not()",
        ":not(p,:unknown)",
        "a/**/b",
        "#123",
        ". a",
        "p > ",
        ">p",
        "p++p",
        "p||p",
        "p|a",
        "[a~ =b]",
        "[a=]",
        "[a=1]",
        "[a=b q]",
        "::marker",
        "p::first-line",
        ":lang(en)",
        ":has(p)",
        ":nth-child()",
        "p()",
        "*p",
        "p*",
        "p [",
        "[a|b]",
        ": is(p)",
    ] {
        assert!(SelectorList::parse(input).is_err(), "{input}");
    }
}

/// `::before` and `::after`, or `:before` and `:after`, end a selector
/// and select a pseudo-element of the element its parts match, never the
/// element; they count as a type, and nothing may follow them or hold
/// them (Selectors 4 §3.6, §17).
#[test]
fn before_and_after_select_pseudo_elements_and_end_their_selector() {
    let nodes = tree();
    let at = |index| Handle {
        nodes: &nodes,
        index,
    };
    let pseudo = |input: &str, index, which| {
        SelectorList::parse(input)
            .unwrap()
            .matching_pseudo_specificity(&at(index), which)
            .unwrap()
    };
    let types = |ids, classes, types| {
        Some(Specificity {
            ids,
            classes,
            types,
        })
    };
    use PseudoElement::{After, Before};
    // Node 3 is a `p.hot`; node 6 an `a#target`.
    assert_eq!(pseudo("p.hot::before", 3, Before), types(0, 1, 2));
    assert_eq!(pseudo("p.hot::before", 3, After), None);
    assert_eq!(pseudo("p:AFTER", 3, After), types(0, 0, 2));
    assert_eq!(pseudo("p:before", 3, Before), types(0, 0, 2));
    assert_eq!(pseudo("::after", 6, After), types(0, 0, 1));
    assert_eq!(pseudo("#target::after", 6, After), types(1, 0, 1));
    assert_eq!(pseudo("div p::before", 3, Before), types(0, 0, 3));
    // A list's members each choose their target.
    assert_eq!(pseudo("p, a::after", 3, After), None);
    assert_eq!(pseudo("p, a::after", 6, After), types(0, 0, 2));
    // The element itself matches only members without one.
    let own = |input: &str, index| {
        SelectorList::parse(input)
            .unwrap()
            .matching_specificity(&at(index))
            .unwrap()
    };
    assert_eq!(own("p::before", 3), None);
    assert_eq!(own("p::before, .hot", 3), types(0, 1, 0));
    for input in [
        "p::before::after",
        "p::before:hover",
        "p::before.hot",
        "p::before span",
        "p::before > span",
        "p:before p",
        "::before()",
        ":not(::before)",
        ":not(p:after)",
        "p :: before",
    ] {
        assert!(SelectorList::parse(input).is_err(), "{input}");
    }
    // A forgiving list drops a member holding one, as any invalid member.
    assert_eq!(own(":is(p::before, .hot)", 3), types(0, 1, 0));
    assert_eq!(pseudo(":is(p::before)::before", 3, Before), None);
}

#[test]
fn compile_bounds_cannot_be_hidden_in_forgiving_lists() {
    assert!(SelectorList::parse(&vec!["p"; MAX_SELECTORS].join(",")).is_ok());
    assert!(matches!(
        SelectorList::parse(&vec!["p"; MAX_SELECTORS + 1].join(",")),
        Err(Error::Limit("MAX_SELECTORS"))
    ));
    assert!(matches!(
        SelectorList::parse(&format!(
            ":is({})",
            vec![":unknown"; MAX_SELECTORS].join(",")
        )),
        Err(Error::Limit("MAX_SELECTORS"))
    ));
    assert!(SelectorList::parse(&".a".repeat(MAX_SELECTOR_PARTS)).is_ok());
    assert!(matches!(
        SelectorList::parse(&".a".repeat(MAX_SELECTOR_PARTS + 1)),
        Err(Error::Limit("MAX_SELECTOR_PARTS"))
    ));
    assert!(SelectorList::parse(&vec!["p"; MAX_COMPOUNDS].join(" ")).is_ok());
    assert!(matches!(
        SelectorList::parse(&vec!["p"; MAX_COMPOUNDS + 1].join(" ")),
        Err(Error::Limit("MAX_COMPOUNDS"))
    ));
    let nested = |count| format!("{}p{}", ":is(".repeat(count), ")".repeat(count));
    assert!(SelectorList::parse(&nested(MAX_SELECTOR_DEPTH)).is_ok());
    assert!(matches!(
        SelectorList::parse(&nested(MAX_SELECTOR_DEPTH + 1)),
        Err(Error::Limit("MAX_SELECTOR_DEPTH"))
    ));
    assert!(SelectorList::parse(":nth-child(1000000000n-1000000000)").is_ok());
    assert!(matches!(
        SelectorList::parse(":nth-child(1000000001n)"),
        Err(Error::Limit("MAX_NTH_COEFFICIENT"))
    ));
}

#[test]
fn matching_budgets_bound_cycles_and_large_attributes() {
    let mut nodes = tree();
    nodes[0].parent = Some(0);
    nodes[0].previous = Some(0);
    nodes[0].next = Some(0);
    let root = Handle {
        nodes: &nodes,
        index: 0,
    };
    for input in [
        ".missing html",
        ".missing ~ html",
        ":nth-child(n+1)",
        ":nth-last-child(2n+1)",
    ] {
        assert_eq!(
            SelectorList::parse(input)
                .unwrap()
                .matching_specificity(&root),
            Err(Error::Limit("MAX_MATCH_STEPS")),
            "{input}"
        );
    }
    // A walk goes no further than the place asked for: a step for the
    // compound, its test and each sibling, and an of-type name's bytes.
    for (input, most) in [
        (":first-child", 3),
        (":last-of-type", 12),
        (":only-child", 3),
        (":nth-child(-n+20)", 22),
        (":nth-last-child(20)", 22),
        (":nth-child(0)", 2),
        (":nth-of-type(0)", 11),
        (":nth-last-of-type(-n)", 11),
        (":nth-of-type(-2n-3)", 11),
    ] {
        let mut budget = MatchBudget::default();
        let list = SelectorList::parse(input).unwrap();
        assert!(list.test(&root, &mut budget).is_ok(), "{input}");
        assert!(budget.used() <= most, "{input}: {}", budget.used());
    }
    nodes[3].attrs.push(("huge", "x".repeat(MAX_ELEMENT_BYTES)));
    let node = Handle {
        nodes: &nodes,
        index: 3,
    };
    assert!(SelectorList::parse("[huge]")
        .unwrap()
        .matching_specificity(&node)
        .unwrap()
        .is_some());
    assert_eq!(
        SelectorList::parse(&"[huge]".repeat(MAX_MATCH_STEPS / MAX_ELEMENT_BYTES + 1))
            .unwrap()
            .matching_specificity(&node),
        Err(Error::Limit("MAX_MATCH_STEPS"))
    );
    nodes[3].attrs.last_mut().unwrap().1.push('x');
    let node = Handle {
        nodes: &nodes,
        index: 3,
    };
    assert_eq!(
        SelectorList::parse("[huge]")
            .unwrap()
            .matching_specificity(&node),
        Err(Error::Limit("MAX_ELEMENT_BYTES"))
    );
    let mut budget = MatchBudget::new();
    assert!(budget.charge(MAX_MATCH_STEPS).is_ok());
    assert_eq!(budget.step(), Err(Error::Limit("MAX_MATCH_STEPS")));
}

#[test]
fn query_budget_charges_every_member_until_the_first_match() {
    let nodes = tree();
    let root = Handle {
        nodes: &nodes,
        index: 0,
    };
    let list = SelectorList::parse("::before, *, div").unwrap();
    let mut budget = MatchBudget::default();
    assert_eq!(list.test(&root, &mut budget), Ok(true));
    assert_eq!(budget.used(), 3);
    budget.charge(MAX_MATCH_STEPS - 5).unwrap();
    assert_eq!(
        list.test(&root, &mut budget),
        Err(Error::Limit("MAX_MATCH_STEPS"))
    );
    assert_eq!(budget.used(), MAX_MATCH_STEPS);
}

#[test]
fn backtracking_keeps_searching_after_an_ancestor_candidate_fails() {
    let mut nodes = tree();
    nodes[2].tag = "body";
    assert_eq!(
        SelectorList::parse("html > body a")
            .unwrap()
            .matching_specificity(&Handle {
                nodes: &nodes,
                index: 6
            })
            .unwrap(),
        Some(Specificity {
            types: 3,
            ..Specificity::default()
        })
    );
}

#[test]
fn deterministic_selector_inputs_terminate() {
    let alphabet = [
        "p", ".", "#x", ":", "not(", "is(", ")", "[a]", " ", ">", "+", "~", ",", "*", "0", "é",
    ];
    let mut state = 123456789u32;
    let nodes = tree();
    for _ in 0..1000 {
        let mut input = String::new();
        for _ in 0..32 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            input.push_str(alphabet[state as usize % alphabet.len()]);
        }
        if let Ok(selector) = SelectorList::parse(&input) {
            for index in 0..nodes.len() {
                let _ = selector.matching_specificity(&Handle {
                    nodes: &nodes,
                    index,
                });
            }
        }
    }
}

#[test]
fn combined_logical_and_compound_depth_fits_the_test_thread_stack() {
    let mut selector = "html".to_owned();
    for _ in 0..MAX_SELECTOR_DEPTH {
        selector = format!("{}:is({selector})", "html > ".repeat(60));
    }
    let selector = SelectorList::parse(&selector).unwrap();
    let mut nodes = tree();
    nodes[0].parent = Some(0);
    assert!(selector
        .matching_specificity(&Handle {
            nodes: &nodes,
            index: 0
        })
        .unwrap()
        .is_some());
}

#[test]
fn attribute_flags_fold_ascii_only_and_classes_use_html_space() {
    let mut nodes = tree();
    nodes[3].attrs.push(("label", "ÄBC".into()));
    nodes[3].attrs.push(("empty", String::new()));
    let node = Handle {
        nodes: &nodes,
        index: 3,
    };
    for (selector, expected) in [
        ("[label='Äbc' i]", true),
        ("[label='äbc' i]", false),
        ("[empty='']", true),
        ("[empty~='']", false),
    ] {
        assert_eq!(
            SelectorList::parse(selector)
                .unwrap()
                .matching_specificity(&node)
                .unwrap()
                .is_some(),
            expected
        );
    }
    nodes[3]
        .attrs
        .iter_mut()
        .find(|(name, _)| *name == "class")
        .unwrap()
        .1 = "hot\x0bfirst".into();
    assert!(SelectorList::parse(".hot")
        .unwrap()
        .matching_specificity(&Handle {
            nodes: &nodes,
            index: 3
        })
        .unwrap()
        .is_none());
}

#[test]
fn forgiving_lists_first_require_valid_any_value_syntax() {
    // Selectors §16.1 and Syntax §8.2: recovery starts after <any-value>.
    for selector in [
        ":is(p, ])",
        ":where(p, url(a b))",
        ":is(p, \"bad\n)",
        ":is(p, :unknown(url(a b)))",
        ":is(p, [x=bad) ])",
        ":is(p, :where(a, ]))",
    ] {
        assert!(
            matches!(SelectorList::parse(selector), Err(Error::InvalidSelector)),
            "{selector}"
        );
    }
    assert_eq!(matching(":is(p, :unknown(url(a)))"), [3, 5, 8]);
    assert_eq!(matching(":where(p, !; :unknown)"), [3, 5, 8]);
}

#[test]
fn interaction_states_are_caller_reported_and_history_stays_absent() {
    use super::State;
    let mut nodes = tree();
    nodes[3].states = vec![State::Hover, State::Focus, State::Target];
    nodes[6].states = vec![State::Checked, State::FocusVisible];
    for (selector, index, expected) in [
        (":hover:focus", 3, true),
        (":is(:target)", 3, true),
        (":not(:target)", 6, true),
        (":focus-visible", 3, false),
        (":focus-visible", 6, true),
        (":hover", 6, false),
        (":checked", 6, true),
        (":visited", 6, false),
        (":is(:hover,:checked)", 6, true),
        (":not(:focus)", 6, true),
    ] {
        let matched = SelectorList::parse(selector)
            .unwrap()
            .matching_specificity(&Handle {
                nodes: &nodes,
                index,
            })
            .unwrap();
        assert_eq!(matched.is_some(), expected, "{selector}");
    }
    assert_eq!(
        SelectorList::parse(":hover")
            .unwrap()
            .matching_specificity(&Handle {
                nodes: &nodes,
                index: 3
            })
            .unwrap(),
        Some(Specificity {
            ids: 0,
            classes: 1,
            types: 0
        })
    );
}

#[test]
fn insensitive_substring_matches_ascii_folding_for_repetitive_and_unicode_inputs() {
    let memory = crate::memory().unwrap();
    let mut seed = 0x134ab33fu64;
    for _ in 0..4000 {
        let mut strings = Vec::new();
        for max in [80, 15] {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let count = seed as usize % max;
            let mut text = String::new();
            for _ in 0..count {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                text.push(['a', 'A', 'b', 'B', 'é', 'É', '語'][seed as usize % 7]);
            }
            strings.push(text);
        }
        let actual = &strings[0];
        let needle = &strings[1];
        let prefix = super::substring_prefix(needle.as_bytes(), &memory).unwrap();
        assert_eq!(
            super::insensitive_contains(actual.as_bytes(), needle.as_bytes(), &prefix),
            actual
                .to_ascii_lowercase()
                .contains(&needle.to_ascii_lowercase())
        );
    }
    let needle = format!("{}b", "a".repeat(8000));
    let actual = format!("{}B", "A".repeat(32000));
    let prefix = super::substring_prefix(needle.as_bytes(), &memory).unwrap();
    assert!(super::insensitive_contains(
        actual.as_bytes(),
        needle.as_bytes(),
        &prefix
    ));
}
