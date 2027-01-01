#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use super::*;
use crate::test_tree::{tree, Handle, Node};

#[test]
fn a_cascade_checks_filter_hits_and_refreshes_evicted_keys() {
    let mut nodes = tree();
    let memory = crate::memory().unwrap();
    for (i, node) in nodes.iter_mut().enumerate() {
        node.key = Some(i * CLASS_BUCKETS);
    }
    nodes[3].attrs[0].1 = td_alloc::string_in(&memory, " hot  first\t").unwrap();
    let element = |index| Handle {
        nodes: &nodes,
        index,
    };
    let mut budget = MatchBudget::for_cascade();
    assert!(matches_class(&element(3), "hot", &mut budget).unwrap());
    let charged = budget.bytes();
    assert_eq!(class_bit("ae"), class_bit(""));
    assert!(!matches_class(&element(3), "ae", &mut budget).unwrap());
    assert_eq!(budget.bytes(), charged);
    assert_eq!(class_bit("en"), class_bit("hot"));
    assert!(!matches_class(&element(3), "en", &mut budget).unwrap());
    assert_eq!(budget.bytes(), 2 * charged);
    for i in 1..=4 {
        let _ = matches_class(&element(3 + i), "absent", &mut budget).unwrap();
    }
    let before = budget.bytes();
    assert!(matches_class(&element(3), "first", &mut budget).unwrap());
    assert_eq!(budget.bytes(), before + charged);

    let mut other = tree();
    other[3].key = Some(3 * CLASS_BUCKETS);
    other[3].attrs[0].1 = td_alloc::string_in(&memory, "ae").unwrap();
    let mut next = MatchBudget::for_cascade();
    assert!(matches_class(
        &Handle {
            nodes: &other,
            index: 3
        },
        "ae",
        &mut next
    )
    .unwrap());
    let mut public = MatchBudget::new();
    assert!(!matches_class(&element(3), "ae", &mut public).unwrap());
    assert!(matches_class(
        &Handle {
            nodes: &other,
            index: 3
        },
        "ae",
        &mut public
    )
    .unwrap());
}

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
mod relational {
    use super::*;

    #[test]
    fn anchored_paths_backtrack_without_leaving_their_axis() {
        assert_eq!(matching("div:HAS(> p + span ~ p > a#target)"), [2]);
        assert_eq!(matching("div:has(.hot > #target)"), [2]);
        assert_eq!(matching("p:has(+ span)"), [3]);
        assert_eq!(matching("div:has(+ aside .hot)"), [2]);
        assert_eq!(matching("p:has(~ p a)"), [3]);
        assert_eq!(matching("p:has( > a, + span )"), [3, 5]);
        assert_eq!(matching("p:not(:has(> a, + span))"), [8]);
        assert_eq!(matching("p:has(:is(:unknown,a))"), [5]);
        assert_eq!(matching(":is(:has(:bad),p):has(a)"), [5]);
        assert_eq!(matching(":has(#target)"), [0, 1, 2, 5]);
        assert!(matching("div:has(> #target, aside, .zone)").is_empty());
        assert!(matching("p:has(+ p)").is_empty());
        let nodes = tree();
        let el = Handle {
            nodes: &nodes,
            index: 2,
        };
        for (css, ids) in [
            ("div:has(.hot,#missing)", 1),
            ("div:where(:has(#target))", 0),
        ] {
            assert_eq!(
                SelectorList::parse(css)
                    .unwrap()
                    .matching_specificity(&el)
                    .unwrap(),
                Some(Specificity {
                    ids,
                    classes: 0,
                    types: 1
                })
            );
        }
    }

    #[test]
    fn private_state_is_invisible_in_both_polarities() {
        let mut nodes = tree();
        nodes[3].tag = "input";
        nodes[3].attrs.push(("placeholder", "hint".into()));
        nodes[3].attrs.push(("type", "password".into()));
        for states in [vec![], vec![State::PlaceholderShown]] {
            nodes[3].states = states;
            assert!(matching_in(&nodes, "div:has(:visited, :placeholder-shown)").is_empty());
            assert_eq!(
                matching_in(&nodes, "div:not(:has(:visited, :placeholder-shown))"),
                [2]
            );
            assert_eq!(
                matching_in(
                    &nodes,
                    "div:has(input:not(:placeholder-shown),a:not(:visited))"
                ),
                [2]
            );
        }
    }

    #[test]
    fn private_attributes_never_even_charge_the_hidden_bytes() {
        let mut nodes = tree();
        nodes[3].tag = "input";
        nodes[3].attrs.push(("value", "secret".into()));
        let selector = SelectorList::parse("div:has([value],[VALUE$=ret], [VaLuE*=EC i])").unwrap();
        for (name, kind, public) in [
            ("type", "PASSWORD", false),
            ("type", "hidden", false),
            ("type", "file", false),
            ("autocomplete", "cc-number", false),
            ("autocomplete", "one-time-code", false),
            ("type", "text", true),
            ("type", "Search", true),
            ("type", "CheckBox", true),
            ("autocomplete", "off", true),
        ] {
            nodes[3].attrs.push((name, kind.into()));
            let el = Handle {
                nodes: &nodes,
                index: 2,
            };
            let mut budget = MatchBudget::default();
            assert_eq!(selector.test(&el, &mut budget), Ok(public), "{kind}");
            assert_eq!(matching_in(&nodes, "input:not([value])").is_empty(), public);
            if !public {
                let used = budget.used();
                let index = nodes[3].attrs.len() - 2;
                nodes[3].attrs[index].1 = "s".repeat(MAX_ELEMENT_BYTES + 1);
                let mut budget = MatchBudget::default();
                assert_eq!(
                    selector.test(
                        &Handle {
                            nodes: &nodes,
                            index: 2
                        },
                        &mut budget
                    ),
                    Ok(false)
                );
                assert_eq!(budget.used(), used);
                nodes[3].attrs[index].1 = "secret".into();
            }
            nodes[3].attrs.pop();
        }
    }

    #[derive(Clone, Copy)]
    struct Line {
        index: usize,
        last: usize,
        deep: bool,
    }
    impl Element for Line {
        fn tag_name(&self) -> &str {
            "p"
        }
        fn attribute(&self, name: &str) -> Option<&str> {
            (name == "class" && self.index != 0).then_some("panel-item container")
        }
        fn attribute_count(&self) -> usize {
            usize::from(self.index != 0)
        }
        fn parent(&self) -> Option<Self> {
            (self.index > 0).then(|| Self {
                index: if self.deep { self.index - 1 } else { 0 },
                ..*self
            })
        }
        fn first_child(&self) -> Option<Self> {
            ((self.index == 0 || self.deep) && self.index < self.last).then(|| Self {
                index: self.index + 1,
                ..*self
            })
        }
        fn previous_sibling(&self) -> Option<Self> {
            (!self.deep && self.index > 1).then(|| Self {
                index: self.index - 1,
                ..*self
            })
        }
        fn next_sibling(&self) -> Option<Self> {
            (!self.deep && self.index > 0 && self.index < self.last).then(|| Self {
                index: self.index + 1,
                ..*self
            })
        }
        fn has_text(&self) -> bool {
            false
        }
        fn is_link(&self) -> bool {
            false
        }
    }

    #[test]
    fn synthetic_documents_at_the_eight_corpus_sizes_keep_ordinary_rules() {
        // td-css/DESIGN.md §8 subject counts. All synthetic children have
        // a 20-byte class, so a single absent class costs 23 steps each.
        for (css, peak) in [
            ("p:has(.modal-open){color:red} p{color:blue}", 147_304),
            (
                "p:has(dialog[open]), p:has(dialog[hidden]), p:has(dialog[aria-label]) \
              {color:red} p{color:blue}",
                76_870,
            ),
        ] {
            let sheet = crate::StyleSet::new(&[(crate::Origin::Author, css)]).unwrap();
            for last in [267, 272, 325, 1_422, 2_246, 4_831, 5_239, 6_404] {
                let el = Line {
                    index: 0,
                    last,
                    deep: false,
                };
                let mut stats = crate::ComputeStats::default();
                let style = sheet
                    .compute_with_stats(&el, None, 16., "", &mut stats)
                    .unwrap();
                assert_eq!(style.color().blue, 255);
                if last == 6_404 {
                    assert_eq!(stats.match_steps, peak);
                }
            }
        }
    }

    #[test]
    fn a_missing_ancestor_skips_a_large_relative_search() {
        let subject = Line {
            index: 1,
            last: 10_000,
            deep: true,
        };
        let absent = SelectorList::parse(".missing :has(.absent)").unwrap();
        let mut work = MatchBudget::default();
        assert_eq!(absent.test(&subject, &mut work), Ok(false));
        assert!(work.used() < 10);
        let present = SelectorList::parse("p :has(.container)").unwrap();
        assert_eq!(present.test(&subject, &mut work), Ok(true));
        let expensive = SelectorList::parse("p :has(.absent)").unwrap();
        assert_eq!(
            expensive.test(&subject, &mut work),
            Err(Error::Limit("MAX_MATCH_STEPS"))
        );
    }

    #[test]
    fn distinct_searches_share_only_the_element_meter() {
        let root = Line {
            index: 0,
            last: 20_000,
            deep: false,
        };
        let search = SelectorList::parse(":has(> :visited)").unwrap();
        let mut budget = MatchBudget::default();
        for _ in 0..3 {
            assert_eq!(search.test(&root, &mut budget), Ok(false));
        }
        assert_eq!(
            search.test(&root, &mut budget),
            Err(Error::Limit("MAX_MATCH_STEPS"))
        );
    }

    #[test]
    fn bound_one_search_then_start_the_next_fresh() {
        for (css, deep, last) in [
            (":not(:has(> :root))", false, 32_768),
            (":not(:has(:visited))", true, 32_768),
        ] {
            let selector = SelectorList::parse(css).unwrap();
            let root = Line {
                index: 0,
                last,
                deep,
            };
            let more = Line {
                last: last + 1,
                ..root
            };
            assert!(selector.matching_specificity(&root).unwrap().is_some());
            let mut budget = MatchBudget::default();
            assert_eq!(
                selector.test(&more, &mut budget),
                Err(Error::Limit("MAX_HAS_CANDIDATES"))
            );
            assert!(budget.used() >= 2 * last);
            assert!(selector
                .matching_specificity(&Line { index: 1, ..more })
                .unwrap()
                .is_some());
        }
        let wide = Line {
            index: 0,
            last: 20_000,
            deep: false,
        };
        let sheet = crate::StyleSet::new(&[(
            crate::Origin::Author,
            ":has(> :root, > :visited) {color:red}",
        )])
        .unwrap();
        assert!(matches!(
            sheet.compute(&wide, None, 16., ""),
            Err(Error::Limit("MAX_HAS_CANDIDATES"))
        ));
        assert!(sheet
            .compute(&Line { index: 1, ..wide }, None, 16., "")
            .is_ok());
    }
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
        ":has()",
        ":has(> )",
        ":has(p,)",
        ":has(p,:bad)",
        ":has(p::before)",
        ":has(:has(a))",
        ":has(:not(:has(*)))",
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
    nodes[0].first = Some(0);
    let root = Handle {
        nodes: &nodes,
        index: 0,
    };
    for input in [":has(.missing)", ":has(> .missing)", ":has(~ .missing)"] {
        assert_eq!(
            SelectorList::parse(input)
                .unwrap()
                .matching_specificity(&root),
            Err(Error::Limit("MAX_HAS_CANDIDATES")),
            "{input}"
        );
    }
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
    nodes[3].states = vec![
        State::Hover,
        State::Focus,
        State::Target,
        State::PopoverOpen,
    ];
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
        (":popover-open", 6, false),
        (":popover-open", 3, true),
        (":not(:POPOVER-OPEN)", 3, false),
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
