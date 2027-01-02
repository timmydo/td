#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use super::*;
use crate::test_tree::{tree, Handle};
use crate::values::{
    Breadth, Color, ComputedValue as V, Decoration, Family, Length, TrackItem, TrackSize,
};

fn compute(css: &str, inline: &str) -> ComputedStyle {
    let nodes = tree();
    StyleSet::new(&[(Origin::Author, css)])
        .unwrap()
        .compute(
            &Handle {
                nodes: &nodes,
                index: 3,
            },
            Some(&ComputedStyle::new(&crate::memory().unwrap()).unwrap()),
            16.0,
            inline,
        )
        .unwrap()
}

fn red() -> V {
    V::Color(Color {
        red: 255,
        green: 0,
        blue: 0,
        alpha: 255,
    })
}
fn blue() -> V {
    V::Color(Color {
        red: 0,
        green: 0,
        blue: 255,
        alpha: 255,
    })
}

#[cfg(test)]
mod layers {
    use super::*;

    #[test]
    fn parent_bounds_do_not_refuse_a_child_alone_or_after_a_sibling() {
        let a = [ImportScope {
            parent: 1,
            child: 2,
            ordinal: 0,
            layer: None,
        }];
        let b = [ImportScope {
            parent: 1,
            child: 3,
            ordinal: 1,
            layer: Some("ui"),
        }];
        let sibling = Sheet::new(Origin::Author, "").with_imports(2, &a);
        let child = Sheet::new(Origin::Author, "p{color:red}").with_imports(3, &b);
        let env = Environment::default();
        let memory = crate::memory().unwrap();
        let mut compiler = Compiler::new(&env, &memory).unwrap();
        compiler.sheet(sibling, &memory).unwrap();
        compiler.sheet(child, &memory).unwrap();
        assert_eq!(
            Compiler::new(&env, &memory)
                .unwrap()
                .alone(child, &memory)
                .unwrap(),
            None
        );

        for (head, limit) in [
            ("@layer x;".repeat(crate::MAX_RULES), "MAX_RULES"),
            (" ".repeat(crate::MAX_INPUT_BYTES + 1), "MAX_INPUT_BYTES"),
        ] {
            let source = format!("{head}@import 'a';@import 'b' layer(ui);");
            let parent = Sheet::new(Origin::Author, &source).with_imports(1, &[]);
            for first in [sibling, sibling.with_media(&["print"])] {
                let (_, refused) =
                    StyleSet::from_sheets(&[first, child, parent], &env, &memory).unwrap();
                assert_eq!(refused.len(), 1);
                let refusal = refused.iter().next().unwrap();
                assert_eq!((refusal.index, refusal.error), (2, Error::Limit(limit)));
            }
        }
    }

    #[test]
    fn imported_layer_names_are_charged_and_rolled_back() {
        let path = [ImportScope {
            parent: 1,
            child: 2,
            ordinal: 0,
            layer: Some("ui"),
        }];
        let source = " ".repeat(crate::MAX_INPUT_BYTES - 1);
        let oversize = Sheet::new(Origin::Author, &source).with_imports(2, &path);
        let memory = crate::memory().unwrap();
        let env = Environment::default();
        assert_eq!(
            Compiler::new(&env, &memory)
                .unwrap()
                .alone(oversize, &memory)
                .unwrap(),
            Some(Error::Limit("MAX_INPUT_BYTES"))
        );

        let broken = "@layer broken {".repeat(MAX_GROUP_DEPTH + 1);
        let child = Sheet::new(Origin::Author, &broken).with_imports(2, &path);
        let other = Sheet::new(
            Origin::Author,
            "@layer base{p{color:blue}} @layer ui{p{color:red}}",
        );
        let (set, refused) = StyleSet::from_sheets(&[child, other], &env, &memory).unwrap();
        assert_eq!(refused.len(), 1);
        let nodes = tree();
        let element = Handle {
            nodes: &nodes,
            index: 3,
        };
        let style = set.compute(&element, None, 16.0, "").unwrap();
        assert_eq!(style.get(Property::Color), Some(&red()));
    }

    #[test]
    fn imported_layer_order_applies_to_pseudo_elements() {
        use crate::selectors::PseudoElement::{After, Before};

        let path = [ImportScope {
            parent: 1,
            child: 2,
            ordinal: 0,
            layer: Some("ui"),
        }];
        let child = Sheet::new(Origin::Author, "p::before,p::after{content:'x';color:red}")
            .with_imports(2, &path);
        let parent = Sheet::new(
            Origin::Author,
            "@layer base,ui; @import 'child' layer(ui); \
             @layer base { #target::before,#target::after{color:blue} }",
        )
        .with_imports(1, &[]);
        let memory = crate::memory().unwrap();
        let (set, refused) =
            StyleSet::from_sheets(&[child, parent], &Environment::default(), &memory).unwrap();
        assert!(refused.is_empty());
        let nodes = tree();
        let element = Handle {
            nodes: &nodes,
            index: 3,
        };
        let own = set.compute(&element, None, 16.0, "").unwrap();
        for target in [Before, After] {
            let style = set
                .compute_pseudo_with_stats_and_budget(
                    &element,
                    target,
                    &own,
                    16.0,
                    &mut ComputeStats::default(),
                    &memory,
                )
                .unwrap()
                .unwrap();
            assert_eq!(style.get(Property::Color), Some(&red()));
        }
    }

    #[test]
    fn invalid_css_wide_keywords_cannot_name_layers() {
        for name in [
            "default",
            "initial",
            "Inherit",
            "x.unset",
            "revert",
            "revert-layer",
        ] {
            let css = format!("p{{color:red}} @layer {name}{{p{{color:blue!important}}}}");
            assert_eq!(
                compute(&css, "").get(Property::Color),
                Some(&red()),
                "{css}"
            );
        }
    }

    #[test]
    fn entering_layers_does_not_change_origin_order_of_faces() {
        for suffix in ["", "@layer unused;"] {
            let author = format!("@font-face{{font-family:App;src:url(author)}} {suffix}");
            let set = StyleSet::new(&[
                (Origin::Author, &author),
                (Origin::UserAgent, "@font-face{font-family:App;src:url(ua)}"),
            ])
            .unwrap();
            assert_eq!(set.font_faces()[0].sources()[0].url(), "ua");
        }
    }

    #[test]
    fn cascade_layers_outrank_specificity_and_reverse_for_important() {
        for (css, inline) in [
            ("@layer base, ui; @layer ui {p{color:red}} @layer base{#container p{color:blue}}", ""),
            ("@layer base, ui; @layer ui{p{color:blue!important}} @layer base{p{color:red!important}} #container p{color:blue!important}", ""),
            ("@layer base{p{color:blue!important}}", "color:red!important"),
            ("p{color:red}@layer{#container p{color:blue}}", ""),
            ("@layer{#container p{color:blue}} @layer{p{color:red}}", ""),
            ("@layer ui.parts, ui.controls; @layer ui { @layer controls {p{color:red}} } @layer ui.parts{.hot{color:blue}}", ""),
            ("@layer reset,ui; @layer reset{p{color:blue}} @layer ui{p{color:red} @layer theme{.first{color:blue}}}", ""),
            ("@layer ui{ @layer one{p{color:red!important}} p{color:blue!important} }", ""),
            ("@layer x,y; @layer y{p{--c:red}} @layer x{.first{--c:blue}} p{color:var(--c)}", ""),
            ("@media print{@layer late;} @layer early{p{color:blue}} @layer late{p{color:red}}", ""),
            ("@layer A{p{color:blue}} @layer a{p{color:red}} @layer A{p{color:blue}}", ""),
            ("@layer a,; @layer x{p{color:blue}} @layer a {p{color:red}} @layer none, other{p{color:blue}}", ""),
        ] {
            assert_eq!(compute(css, inline).get(Property::Color), Some(&red()), "{css}");
        }
    }

    #[test]
    fn failed_import_still_declares_its_layer_when_its_conditions_hold() {
        for css in [
            "@import 'bad' layer(low); @layer other{p{color:red}} @layer low{p{color:blue}}",
            "@import url('bad') layer(low) print; @layer other{p{color:blue}} @layer low{p{color:red}}",
            "p{} @import 'bad' layer(low); @layer other{p{color:blue}} @layer low{p{color:red}}",
        ] {
            assert_eq!(compute(css, "").get(Property::Color), Some(&red()), "{css}");
        }
    }

    #[test]
    fn faces_in_layers_are_ordered_by_layer_then_source() {
        let css = "@layer first,last; @layer last{@font-face{font-family:App;src:url(z)}} @layer first{@font-face{font-family:App;src:url(a)}}";
        let set = StyleSet::new(&[(Origin::Author, css)]).unwrap();
        assert_eq!(
            set.font_faces()
                .iter()
                .map(|f| f.sources()[0].url())
                .collect::<Vec<_>>(),
            ["a", "z"]
        );
    }

    #[test]
    fn layer_order_crosses_sheets_but_not_origins_or_failed_sheets() {
        let nodes = tree();
        let e = Handle {
            nodes: &nodes,
            index: 3,
        };
        let bad = format!(
            "@layer late; {}{}",
            "@layer z {".repeat(MAX_GROUP_DEPTH + 1),
            "}".repeat(MAX_GROUP_DEPTH + 1)
        );
        let (set, refused) = StyleSet::from_sheets(
            &[
                Sheet::new(Origin::User, "@layer late, early;"),
                Sheet::new(Origin::Author, &bad),
                Sheet::new(Origin::Author, "@layer early,late;"),
                Sheet::new(Origin::Author, "@layer late{p,.first{color:red}}"),
                Sheet::new(Origin::Author, "@layer early{#container p{color:blue}}"),
            ],
            &Environment::default(),
            &crate::memory().unwrap(),
        )
        .unwrap();
        assert_eq!(refused.len(), 1);
        let indexed = set.compute(&e, None, 16.0, "").unwrap();
        assert_eq!(indexed.get(Property::Color), Some(&red()));
        let mut reference = Work {
            unindexed: true,
            ..Work::new(&crate::memory().unwrap()).unwrap()
        };
        assert_eq!(
            indexed,
            set.compute_inner(&e, None, 16.0, "", &mut reference)
                .unwrap()
        );
        let exact = format!(
            "{}p{{color:red}}{}",
            "@layer z {".repeat(MAX_GROUP_DEPTH),
            "}".repeat(MAX_GROUP_DEPTH)
        );
        assert_eq!(compute(&exact, "").get(Property::Color), Some(&red()));
    }
}

#[test]
fn every_origin_and_importance_pair_has_the_specified_precedence() {
    let ranks = [
        (Origin::UserAgent, false),
        (Origin::User, false),
        (Origin::Author, false),
        (Origin::Author, true),
        (Origin::User, true),
        (Origin::UserAgent, true),
    ];
    let nodes = tree();
    let element = Handle {
        nodes: &nodes,
        index: 3,
    };
    for (low_index, &(low_origin, low_important)) in ranks.iter().enumerate() {
        for &(high_origin, high_important) in ranks.iter().skip(low_index + 1) {
            let low = format!(
                "#container > p.first{{color:red{}}}",
                if low_important { "!important" } else { "" }
            );
            let high = format!(
                "p{{color:blue{}}}",
                if high_important { "!important" } else { "" }
            );
            for sheets in [
                vec![(low_origin, low.as_str()), (high_origin, high.as_str())],
                vec![(high_origin, high.as_str()), (low_origin, low.as_str())],
            ] {
                let result = StyleSet::new(&sheets)
                    .unwrap()
                    .compute(&element, None, 16.0, "")
                    .unwrap();
                assert_eq!(result.get(Property::Color), Some(&blue()), "{sheets:?}");
            }
        }
    }
}

#[test]
fn inline_specificity_and_source_order_are_independent_tiers() {
    assert_eq!(
        compute("#container p.first {color:blue}", "color:red").get(Property::Color),
        Some(&red())
    );
    assert_eq!(
        compute("p {color:blue!important}", "color:red").get(Property::Color),
        Some(&blue())
    );
    assert_eq!(
        compute("#container p {color:blue!important}", "color:red!important").get(Property::Color),
        Some(&red())
    );
    let nodes = tree();
    let set = StyleSet::new(&[(Origin::User, "p{color:blue!important}")]).unwrap();
    assert_eq!(
        set.compute(
            &Handle {
                nodes: &nodes,
                index: 3
            },
            None,
            16.0,
            "color:red!important"
        )
        .unwrap()
        .get(Property::Color),
        Some(&blue())
    );
    assert_eq!(
        compute(".first{color:red} p{color:blue}", "").get(Property::Color),
        Some(&red())
    );
    assert_eq!(
        compute("p{color:red;color:blue}", "").get(Property::Color),
        Some(&blue())
    );
    assert_eq!(
        compute("p{color:red}p{color:blue}", "").get(Property::Color),
        Some(&blue())
    );
    assert_eq!(
        compute(":where(#container p){color:blue}p{color:red}", "").get(Property::Color),
        Some(&red())
    );
    assert_eq!(
        compute("p:is(.first,#absent){color:red}.first{color:blue}", "").get(Property::Color),
        Some(&red())
    );
    let sheets = StyleSet::new(&[
        (Origin::Author, "p{color:red}"),
        (Origin::Author, "p{color:blue}"),
    ])
    .unwrap();
    assert_eq!(
        sheets
            .compute(
                &Handle {
                    nodes: &nodes,
                    index: 3
                },
                None,
                16.0,
                ""
            )
            .unwrap()
            .get(Property::Color),
        Some(&blue())
    );
}

#[test]
fn inherited_values_are_computed_once_and_font_dependencies_are_ordered() {
    let nodes = tree();
    let set = StyleSet::new(&[]).unwrap();
    let parent = set.compute(&Handle { nodes:&nodes,index:2 }, None,16.0,
        "font-size:20px; margin:2em; color:blue; background-color:currentcolor; font-weight:500; width:50%").unwrap();
    let child = set.compute(&Handle { nodes:&nodes,index:3 },Some(&parent),20.0,
        "font-size:2em; margin:inherit; padding:1em 2rem; color:red; background-color:inherit; font-weight:bolder").unwrap();
    assert_eq!(child.font_size(), 40.0);
    assert_eq!(
        child.get(Property::MarginLeft),
        Some(&V::Length(Length::Px(40.0)))
    );
    assert_eq!(
        child.get(Property::PaddingTop),
        Some(&V::Length(Length::Px(40.0)))
    );
    assert_eq!(
        child.get(Property::PaddingRight),
        Some(&V::Length(Length::Px(40.0)))
    );
    assert_eq!(child.get(Property::BackgroundColor), Some(&blue()));
    assert_eq!(child.get(Property::FontWeight), Some(&V::Weight(700)));
    assert_eq!(child.get(Property::Width), Some(&V::Length(Length::Auto)));
    let inherited = set
        .compute(
            &Handle {
                nodes: &nodes,
                index: 3,
            },
            Some(&parent),
            20.0,
            "width:inherit",
        )
        .unwrap();
    assert_eq!(inherited.font_size(), 20.0);
    assert_eq!(
        inherited.get(Property::Width),
        Some(&V::Length(Length::Percent(50.0)))
    );
    assert_eq!(
        inherited.get(Property::MarginLeft),
        Some(&V::Length(Length::Px(0.0)))
    );
    let current = set
        .compute(
            &Handle {
                nodes: &nodes,
                index: 3,
            },
            Some(&parent),
            20.0,
            "color:currentcolor;background-color:currentcolor",
        )
        .unwrap();
    assert_eq!(current.get(Property::Color), Some(&blue()));
    assert_eq!(current.get(Property::BackgroundColor), Some(&blue()));
}

#[test]
fn root_rem_uses_initial_size_only_for_its_font_size() {
    // CSS Values 3 §5.1.1: rem on the root's font-size breaks the cycle
    // with the initial size; other properties use its computed size.
    let nodes = tree();
    let root = Handle {
        nodes: &nodes,
        index: 0,
    };
    let set = StyleSet::new(&[]).unwrap();
    for (source, size) in [
        ("font-size:2rem;margin:1rem", 32.0),
        ("font-size:20px;margin:1rem", 20.0),
        ("font-size:0;margin:1rem", 0.0),
    ] {
        let style = set.compute(&root, None, 16.0, source).unwrap();
        assert_eq!(style.font_size(), size);
        assert_eq!(
            style.get(Property::MarginTop),
            Some(&V::Length(Length::Px(size))),
            "{source}"
        );
    }
}

#[test]
fn line_breaks_compute_and_inherit_wrap_keywords() {
    for (p, css, keyword) in [
        (Property::WordBreak, "word-break:break-all", "break-all"),
        (Property::WordBreak, "word-break:keep-all", "keep-all"),
        (Property::WordBreak, "word-break:break-word", "break-word"),
        (Property::WordBreak, "word-break:bad", "normal"),
        (Property::OverflowWrap, "overflow-wrap:anywhere", "anywhere"),
        (
            Property::OverflowWrap,
            "overflow-wrap:break-word",
            "break-word",
        ),
        (Property::OverflowWrap, "overflow-wrap:bad", "normal"),
        (Property::OverflowWrap, "word-wrap:break-word", "break-word"),
    ] {
        assert!(p.inherited());
        assert_eq!(compute("", css).get(p), Some(&V::Keyword(keyword)));
    }
}
#[test]
fn every_property_has_initial_inherit_and_unset() {
    let nodes = tree();
    let set = StyleSet::new(&[]).unwrap();
    let parent = compute("", "display:block;color:red;background-color:blue;font-family:monospace;font-size:30px;font-weight:700;font-style:italic;text-decoration:underline;white-space:pre;margin:5px;padding:6px;border-width:7px;width:25%;height:2em;list-style-type:square;text-align:right");
    for property in Property::ALL {
        assert!(parent.get(*property).is_some(), "{property:?}");
        for keyword in ["initial", "inherit", "unset"] {
            let style = set
                .compute(
                    &Handle {
                        nodes: &nodes,
                        index: 3,
                    },
                    Some(&parent),
                    30.0,
                    &format!("{}:{keyword}", property.name()),
                )
                .unwrap();
            let expected = if matches!(
                property,
                Property::BorderTopWidth
                    | Property::BorderRightWidth
                    | Property::BorderBottomWidth
                    | Property::BorderLeftWidth
            ) {
                V::Length(Length::Px(0.0))
            } else if matches!(
                property,
                Property::BorderTopColor
                    | Property::BorderRightColor
                    | Property::BorderBottomColor
                    | Property::BorderLeftColor
            ) {
                V::Color(parent.color())
            } else if keyword == "inherit" || (keyword == "unset" && property.inherited()) {
                parent.get(*property).unwrap().try_clone().unwrap()
            } else {
                property.initial(&crate::memory().unwrap()).unwrap()
            };
            assert_eq!(
                style.get(*property),
                Some(&expected),
                "{property:?}:{keyword}"
            );
        }
    }
}

#[test]
fn all_first_properties_compute_typed_values() {
    let cases = [
        (
            "display",
            "table-cell",
            Property::Display,
            V::Keyword("table-cell"),
        ),
        (
            "color",
            "#1234",
            Property::Color,
            V::Color(Color {
                red: 17,
                green: 34,
                blue: 51,
                alpha: 68,
            }),
        ),
        (
            "background-color",
            "#abcdef80",
            Property::BackgroundColor,
            V::Color(Color {
                red: 171,
                green: 205,
                blue: 239,
                alpha: 128,
            }),
        ),
        (
            "font-family",
            "\"serif\", Times New Roman, sans-serif",
            Property::FontFamily,
            V::FontFamily(crate::test_tree::families(vec![
                Family::Named(crate::test_tree::owned_text("serif")),
                Family::Named(crate::test_tree::owned_text("Times New Roman")),
                Family::Generic("sans-serif"),
            ])),
        ),
        (
            "font-size",
            "150%",
            Property::FontSize,
            V::Length(Length::Px(24.0)),
        ),
        ("font-weight", "900", Property::FontWeight, V::Weight(900)),
        (
            "font-style",
            "oblique",
            Property::FontStyle,
            V::Keyword("oblique"),
        ),
        (
            "text-decoration",
            "underline overline line-through",
            Property::TextDecoration,
            V::Decoration(Decoration {
                underline: true,
                overline: true,
                line_through: true,
            }),
        ),
        (
            "white-space",
            "break-spaces",
            Property::WhiteSpace,
            V::Keyword("break-spaces"),
        ),
        (
            "margin-top",
            "-2em",
            Property::MarginTop,
            V::Length(Length::Px(-32.0)),
        ),
        (
            "margin-right",
            "auto",
            Property::MarginRight,
            V::Length(Length::Auto),
        ),
        (
            "margin-bottom",
            "25%",
            Property::MarginBottom,
            V::Length(Length::Percent(25.0)),
        ),
        (
            "margin-left",
            "2rem",
            Property::MarginLeft,
            V::Length(Length::Px(32.0)),
        ),
        (
            "padding-top",
            "1px",
            Property::PaddingTop,
            V::Length(Length::Px(1.0)),
        ),
        (
            "padding-right",
            "2px",
            Property::PaddingRight,
            V::Length(Length::Px(2.0)),
        ),
        (
            "padding-bottom",
            "3px",
            Property::PaddingBottom,
            V::Length(Length::Px(3.0)),
        ),
        (
            "padding-left",
            "4px",
            Property::PaddingLeft,
            V::Length(Length::Px(4.0)),
        ),
        (
            "border-top-width",
            "thin",
            Property::BorderTopWidth,
            V::Length(Length::Px(1.0)),
        ),
        (
            "border-right-width",
            "medium",
            Property::BorderRightWidth,
            V::Length(Length::Px(3.0)),
        ),
        (
            "border-bottom-width",
            "thick",
            Property::BorderBottomWidth,
            V::Length(Length::Px(5.0)),
        ),
        (
            "border-left-width",
            "0",
            Property::BorderLeftWidth,
            V::Length(Length::Px(0.0)),
        ),
        (
            "width",
            "80%",
            Property::Width,
            V::Length(Length::Percent(80.0)),
        ),
        ("height", "auto", Property::Height, V::Length(Length::Auto)),
        (
            "list-style-type",
            "lower-roman",
            Property::ListStyleType,
            V::Keyword("lower-roman"),
        ),
        (
            "text-align",
            "center",
            Property::TextAlign,
            V::Keyword("center"),
        ),
    ];
    assert_eq!(cases.len(), 25);
    for (name, value, property, expected) in cases {
        assert_eq!(
            compute("", &format!("border-style:solid;{name}:{value}")).get(property),
            Some(&expected),
            "{name}:{value}"
        );
    }
}

#[test]
fn shorthand_expansion_is_atomic_and_has_longhand_precedence() {
    for (input, expected) in [
        ("1px", [1.0, 1.0, 1.0, 1.0]),
        ("1px 2px", [1.0, 2.0, 1.0, 2.0]),
        ("1px 2px 3px", [1.0, 2.0, 3.0, 2.0]),
        ("1px 2px 3px 4px", [1.0, 2.0, 3.0, 4.0]),
    ] {
        let style = compute("", &format!("margin:{input}"));
        for (property, value) in [
            Property::MarginTop,
            Property::MarginRight,
            Property::MarginBottom,
            Property::MarginLeft,
        ]
        .into_iter()
        .zip(expected)
        {
            assert_eq!(style.get(property), Some(&V::Length(Length::Px(value))));
        }
    }
    let style = compute("", "margin:1px 2px!important;margin-left:9px; padding:4px;padding:1px -2px; border-style:solid; border-width:thin thick");
    assert_eq!(
        style.get(Property::MarginLeft),
        Some(&V::Length(Length::Px(2.0)))
    );
    assert_eq!(
        style.get(Property::PaddingTop),
        Some(&V::Length(Length::Px(4.0)))
    );
    assert_eq!(
        style.get(Property::BorderRightWidth),
        Some(&V::Length(Length::Px(5.0)))
    );
    for invalid in [
        "inherit 1px",
        "initial initial",
        "1px unset",
        "1px 2px 3px 4px 5px",
        "1px,2px",
    ] {
        assert_eq!(
            compute("", &format!("margin:7px;margin:{invalid}")).get(Property::MarginTop),
            Some(&V::Length(Length::Px(7.0))),
            "{invalid}"
        );
    }
}

#[test]
fn unsupported_or_invalid_values_do_not_erase_valid_ones() {
    for invalid in [
        "nonsense",
        "rgb(1,2%,3)",
        "#12",
        "red blue",
        "revert",
        "revert-layer",
    ] {
        assert_eq!(
            compute("", &format!("color:red;color:{invalid}!important")).get(Property::Color),
            Some(&red()),
            "{invalid}"
        );
    }
    for invalid in [
        "-1px",
        "1vi",
        "1",
        "calc(1px * 2px)",
        "1e999px",
        "NaN",
        "auto junk",
    ] {
        assert_eq!(
            compute("", &format!("width:9px;width:{invalid}")).get(Property::Width),
            Some(&V::Length(Length::Px(9.0))),
            "{invalid}"
        );
    }
    for invalid in [
        "0",
        "0.99",
        "1000.01",
        "-1",
        "auto",
        "300 700",
        "bolder lighter",
    ] {
        assert_eq!(
            compute("", &format!("font-weight:bold;font-weight:{invalid}"))
                .get(Property::FontWeight),
            Some(&V::Weight(700))
        );
    }
    assert_eq!(
        compute("", "font-family:monospace;font-family:serif foo").get(Property::FontFamily),
        Some(&V::FontFamily(crate::test_tree::families(vec![
            Family::Generic("monospace")
        ])))
    );
    assert_eq!(
        compute(
            "",
            "text-decoration:underline;text-decoration:underline underline"
        )
        .get(Property::TextDecoration),
        Some(&V::Decoration(Decoration {
            underline: true,
            ..Decoration::default()
        }))
    );
    assert_eq!(
        compute("", "border-style:solid;border-width:thin;border-width:10%")
            .get(Property::BorderTopWidth),
        Some(&V::Length(Length::Px(1.0)))
    );
    assert_eq!(
        compute("", "font-size:20px;font-size:-1px").font_size(),
        20.0
    );
}

#[test]
fn escaped_non_hex_characters_do_not_become_color_digits() {
    for color in [
        r"#\+f0000",
        r"#00\+f00",
        r"#0000\+f",
        r"#000000\+f",
        r"#\-00000",
    ] {
        assert_eq!(
            compute("", &format!("color:red;color:{color}")).get(Property::Color),
            Some(&red()),
            "{color}"
        );
    }
}

#[test]
fn lengths_resolve_absolute_units_and_clamp_finite_overflow() {
    for value in ["1in", "72pt", "6pc", "2.54cm", "25.4mm", "101.6q", "96px"] {
        let style = compute("", &format!("width:{value}"));
        let Some(V::Length(Length::Px(px))) = style.get(Property::Width) else {
            panic!("missing px")
        };
        assert!((px - 96.0).abs() < 0.000001, "{value}: {px}");
    }
    let style = compute(
        "",
        "font-size:1e308em;width:1e308em;margin:-1e308em;padding:1e308%;height:1e999px",
    );
    assert_eq!(style.font_size(), MAX_ABSOLUTE_VALUE);
    assert_eq!(
        style.get(Property::Width),
        Some(&V::Length(Length::Px(MAX_ABSOLUTE_VALUE)))
    );
    assert_eq!(
        style.get(Property::MarginTop),
        Some(&V::Length(Length::Px(-MAX_ABSOLUTE_VALUE)))
    );
    assert_eq!(
        style.get(Property::PaddingTop),
        Some(&V::Length(Length::Percent(MAX_ABSOLUTE_VALUE)))
    );
    assert_eq!(style.get(Property::Height), Some(&V::Length(Length::Auto)));
    let zero = compute("", "font-size:0;width:1e308em");
    assert_eq!(zero.get(Property::Width), Some(&V::Length(Length::Px(0.0))));
}

#[test]
fn forge_weights_use_the_same_numeric_range_as_font_faces() {
    for (decl, weight) in [
        ("font-weight:550", 550),
        ("font:650 1rem/1.55 system-ui,sans-serif", 650),
        ("font-weight:750", 750),
        ("font-weight:749.5", 750),
        ("font-weight:1e2", 100),
        ("font-weight:1000", 1000),
    ] {
        assert_eq!(
            compute("", decl).get(Property::FontWeight),
            Some(&V::Weight(weight)),
            "{decl}"
        );
    }
}

#[test]
fn relative_font_weights_and_keyword_sizes_follow_ua_tables() {
    let nodes = tree();
    let set = StyleSet::new(&[]).unwrap();
    for (weight, bolder, lighter) in [
        (1, 400, 1),
        (99, 400, 99),
        (100, 400, 100),
        (101, 400, 100),
        (349, 400, 100),
        (350, 700, 100),
        (549, 700, 100),
        (550, 900, 400),
        (749, 900, 400),
        (750, 900, 700),
        (1000, 1000, 700),
        (200, 400, 100),
        (300, 400, 100),
        (400, 700, 100),
        (500, 700, 100),
        (600, 900, 400),
        (700, 900, 400),
        (800, 900, 700),
        (899, 900, 700),
        (900, 900, 700),
        (901, 901, 700),
    ] {
        let parent = compute("", &format!("font-weight:{weight}"));
        for (keyword, expected) in [("bolder", bolder), ("lighter", lighter)] {
            let child = set
                .compute(
                    &Handle {
                        nodes: &nodes,
                        index: 3,
                    },
                    Some(&parent),
                    16.0,
                    &format!("font-weight:{keyword}"),
                )
                .unwrap();
            assert_eq!(child.get(Property::FontWeight), Some(&V::Weight(expected)));
        }
    }
    for (keyword, px) in [
        ("xx-small", 9.0),
        ("x-small", 10.0),
        ("small", 13.0),
        ("medium", 16.0),
        ("large", 18.0),
        ("x-large", 24.0),
        ("xx-large", 32.0),
        ("larger", 19.2),
        ("smaller", 16.0 / 1.2),
    ] {
        assert!((compute("", &format!("font-size:{keyword}")).font_size() - px).abs() < 0.000001);
    }
}

#[test]
fn selector_queries_gate_the_popover_fallback_without_matching_a_node() {
    let css = "p{color:blue}
        @supports selector(:popover-open){p{color:red}}
        @supports not selector(:popover-open){p{display:none}}
        @supports selector(:is(p,:future)){p{color:blue}}";
    let style = compute(css, "");
    assert_eq!(style.get(Property::Color), Some(&red()));
    assert_ne!(style.get(Property::Display), Some(&V::Keyword("none")));
}

#[test]
fn inactive_at_rules_and_invalid_selector_lists_never_leak_styles() {
    let css =
        "@import 'x'; @media print{p{color:blue!important}} @supports(display:block){p{color:blue}}
        @layer{p{color:blue}} @font-face{color:blue} p,:unknown{color:blue} p{color:red}";
    assert_eq!(compute(css, "").get(Property::Color), Some(&red()));
    assert_eq!(
        compute("p{color:red}p:is(:unknown,*){color:blue}", "").get(Property::Color),
        Some(&blue())
    );
    assert_eq!(
        compute("p{color:red; &:unknown{color:blue}}", "").get(Property::Color),
        Some(&red())
    );
}

#[test]
fn ua_sheet_uses_the_same_pipeline_and_has_no_hidden_injection() {
    let mut nodes = tree();
    let body = Handle {
        nodes: &nodes,
        index: 1,
    };
    assert_eq!(
        StyleSet::new(&[])
            .unwrap()
            .compute(
                &body,
                Some(&ComputedStyle::new(&crate::memory().unwrap()).unwrap()),
                16.0,
                ""
            )
            .unwrap()
            .get(Property::Display),
        Some(&V::Keyword("inline"))
    );
    let set = StyleSet::new(&[(Origin::UserAgent, HTML_UA_CSS)]).unwrap();
    let body_style = set
        .compute(
            &body,
            Some(&ComputedStyle::new(&crate::memory().unwrap()).unwrap()),
            16.0,
            "",
        )
        .unwrap();
    assert_eq!(
        body_style.get(Property::Display),
        Some(&V::Keyword("block"))
    );
    assert_eq!(
        body_style.get(Property::MarginTop),
        Some(&V::Length(Length::Px(8.0)))
    );
    for (tag, display) in [
        ("script", "none"),
        ("datalist", "none"),
        ("noembed", "none"),
        ("noframes", "none"),
        ("rp", "inline"),
        ("table", "table"),
        ("tr", "table-row"),
        ("td", "table-cell"),
        ("li", "list-item"),
        ("details", "block"),
        ("summary", "block"),
    ] {
        nodes[3].tag = tag;
        assert_eq!(
            set.compute(
                &Handle {
                    nodes: &nodes,
                    index: 3
                },
                Some(&body_style),
                16.0,
                ""
            )
            .unwrap()
            .get(Property::Display),
            Some(&V::Keyword(display))
        );
    }
    nodes[3].tag = "h1";
    assert_eq!(
        set.compute(
            &Handle {
                nodes: &nodes,
                index: 3
            },
            None,
            16.0,
            ""
        )
        .unwrap()
        .font_size(),
        32.0
    );
    nodes[3].tag = "pre";
    let pre = set
        .compute(
            &Handle {
                nodes: &nodes,
                index: 3,
            },
            None,
            16.0,
            "",
        )
        .unwrap();
    assert_eq!(pre.get(Property::WhiteSpace), Some(&V::Keyword("pre")));
    let link = set
        .compute(
            &Handle {
                nodes: &nodes,
                index: 6,
            },
            None,
            16.0,
            "",
        )
        .unwrap();
    assert_eq!(link.get(Property::Color), Some(&blue()));
    let overridden = StyleSet::new(&[
        (Origin::UserAgent, HTML_UA_CSS),
        (Origin::Author, "a{color:red}"),
    ])
    .unwrap();
    assert_eq!(
        overridden
            .compute(
                &Handle {
                    nodes: &nodes,
                    index: 6
                },
                Some(&body_style),
                16.0,
                ""
            )
            .unwrap()
            .get(Property::Color),
        Some(&red())
    );
}

#[test]
fn aggregate_admission_limits_and_context_are_enforced() {
    assert!(StyleSet::new(&vec![(Origin::Author, ""); MAX_SHEETS]).is_ok());
    assert!(matches!(
        StyleSet::new(&vec![(Origin::Author, ""); MAX_SHEETS + 1]),
        Err(Error::Limit("MAX_SHEETS"))
    ));
    let one = " ".repeat(crate::MAX_INPUT_BYTES);
    let sheets = vec![(Origin::Author, one.as_str()); 4];
    assert!(StyleSet::new(&sheets).is_ok());
    assert!(matches!(
        StyleSet::new(&[(Origin::Author, one.as_str()); 5]),
        Err(Error::Limit("MAX_STYLE_BYTES"))
    ));
    let many_rules = "p{}".repeat(crate::MAX_RULES);
    let mut rule_sheets = vec![(Origin::Author, many_rules.as_str()); 3];
    assert!(StyleSet::new(&rule_sheets).is_ok());
    rule_sheets.push((Origin::Author, "p{}"));
    assert!(matches!(
        StyleSet::new(&rule_sheets),
        Err(Error::Limit("MAX_COMPILED_RULES"))
    ));
    let many_declarations = format!("p{{{}}}", "margin:0;".repeat(MAX_COMPILED_DECLARATIONS / 4));
    assert!(StyleSet::new(&[(Origin::Author, &many_declarations)]).is_ok());
    assert!(matches!(
        StyleSet::new(&[
            (Origin::Author, &many_declarations),
            (Origin::Author, "p{color:red}")
        ]),
        Err(Error::Limit("MAX_COMPILED_DECLARATIONS"))
    ));
    let nodes = tree();
    let element = Handle {
        nodes: &nodes,
        index: 3,
    };
    let set = StyleSet::new(&[]).unwrap();
    let mut inline = td_alloc::BudgetString::new(&crate::memory().unwrap()).unwrap();
    for _ in 0..MAX_DECLARATIONS / 4 {
        inline.try_push_str("margin:0;").unwrap();
    }
    assert!(set.compute(&element, None, 16.0, &inline).is_ok());
    inline.try_push_str("--extra:1").unwrap();
    assert_eq!(
        set.compute(&element, None, 16.0, &inline),
        Err(Error::Limit("MAX_DECLARATIONS"))
    );
    for bad in [f64::NAN, f64::INFINITY, -1.0, MAX_ABSOLUTE_VALUE + 1.0] {
        assert_eq!(
            StyleSet::new(&[]).unwrap().compute(
                &Handle {
                    nodes: &nodes,
                    index: 3
                },
                None,
                bad,
                ""
            ),
            Err(Error::InvalidContext)
        );
    }
    let families = vec!["Arial"; values::MAX_FAMILIES].join(",");
    assert!(StyleSet::new(&[])
        .unwrap()
        .compute(
            &Handle {
                nodes: &nodes,
                index: 3
            },
            None,
            16.0,
            &format!("font-family:{families}")
        )
        .is_ok());
    assert!(matches!(
        StyleSet::new(&[]).unwrap().compute(
            &Handle {
                nodes: &nodes,
                index: 3
            },
            None,
            16.0,
            &format!("font-family:{families},Arial")
        ),
        Err(Error::Limit("MAX_FAMILIES"))
    ));
    let selector = ".first".repeat(crate::selectors::MAX_SELECTOR_PARTS);
    let sheet = format!("{selector}{{color:red}}");
    let set = StyleSet::new(&vec![(Origin::Author, sheet.as_str()); 16]).unwrap();
    assert_eq!(
        set.compute(
            &Handle {
                nodes: &nodes,
                index: 3
            },
            None,
            16.0,
            ""
        ),
        Err(Error::Limit("MAX_MATCH_STEPS"))
    );
}

#[test]
fn realistic_class_rule_fanout_avoids_unrelated_work() {
    // Original synthetic shape: thousands of unrelated utility classes,
    // and a modest multi-class element. No downloaded stylesheet bytes.
    let css: String = (0..5000)
        .map(|i| format!(".utility-{i}{{color:red}}"))
        .collect();
    let mut nodes = tree();
    nodes[3].attrs = vec![("class", "article body primary wide visible".into())];
    let set = StyleSet::new(&[(Origin::Author, &css)]).unwrap();
    let element = Handle {
        nodes: &nodes,
        index: 3,
    };
    let mut stats = ComputeStats::default();
    assert!(set
        .compute_with_stats(&element, None, 16.0, "", &mut stats)
        .is_ok());
    assert_eq!(stats.candidate_rules, 0);
    assert!(stats.match_steps < 100);
    let mut reference = Work {
        unindexed: true,
        ..Work::new(&crate::memory().unwrap()).unwrap()
    };
    assert_eq!(
        set.compute_inner(&element, None, 16.0, "", &mut reference),
        Err(Error::Limit("MAX_MATCH_STEPS"))
    );
}

#[test]
fn conditional_variables_do_not_masquerade_as_supported_coverage() {
    let css = ":root { --ink:blue } @media screen { p { color:blue } } \
               p { color:red; color:var(--ink); width:calc(100% - 2px) } \
               p:hover { color:blue } p::before { color:blue } p::marker { color:blue }";
    let set = StyleSet::new(&[(Origin::Author, css)]).unwrap();
    // `::marker` is unsupported; `::before` compiles but colours no `p`.
    assert_eq!(set.rules.len(), 5);
    assert_eq!(
        compute(css, "").get(Property::Color),
        Some(&V::Color(Color::BLACK))
    );
    assert_eq!(
        compute(css, "").get(Property::Width),
        Some(&V::Length(Length::Calc {
            px: -2.0,
            percent: 100.0,
            non_negative: true
        }))
    );
}

#[cfg(test)]
mod nesting {
    use super::*;

    #[test]
    fn toolkit_rules_keep_order_specificity_and_the_index() {
        let mut nodes = tree();
        nodes[2].states = vec![crate::selectors::State::Hover];
        let e = Handle {
            nodes: &nodes,
            index: 3,
        };
        for css in [
            "div{ & > p.hot {color:red} }",
            "div{ p {color:red} }",
            "div{ > p {color:red} }",
            "p{ #container & {color:red} }",
            "p{ &:is(.hot,.cold){color:red} }",
            "p{ &:has(+ span){color:red} }",
            "span{ p:has(+ &){color:red} }",
            "p{ :is(&.first) {color:red} }",
            "div:hover{ & > p{ &.first{color:red} } }",
            ".hot, #missing { &.first{color:red} } .hot.first{color:blue}",
            ".hot{ && {color:red} } .hot{color:blue}",
            "p{ color:blue; &{color:red} }",
            "p{ &{color:blue} color:red }",
            "p{ --kit:{a:b}; &{--ink:red} color:var(--ink) }",
            "p{ @media screen{color:red} @media print{color:blue} }",
            "@layer theme{ div{ @supports (display:block) { p{color:red} } } }",
            "p{ @layer kit{&{color:red!important}} color:blue!important }",
            "p{ &:unknown{color:blue} color:red }",
            "div{ .bad, &.nope{color:blue} & > p, .other {color:red} }",
            "p{ & + p{color:blue} &.first{color:red} }",
        ] {
            let set = StyleSet::new(&[(Origin::Author, css)]).unwrap();
            let indexed = set.compute(&e, None, 16., "").unwrap();
            assert_eq!(indexed.get(Property::Color), Some(&red()), "{css}");
            let mut reference = Work {
                unindexed: true,
                ..Work::new(&crate::memory().unwrap()).unwrap()
            };
            assert_eq!(
                indexed,
                set.compute_inner(&e, None, 16., "", &mut reference)
                    .unwrap(),
                "{css}"
            );
            assert_eq!(
                set.uses_state(crate::selectors::State::Hover),
                css.contains(":hover")
            );
        }
    }

    #[test]
    fn inactive_nested_groups_obey_the_same_walk_depth() {
        let deep = format!(
            "@media print{{p{{{}color:blue{}}}}}",
            "@supports(display:block){".repeat(MAX_GROUP_DEPTH),
            "}".repeat(MAX_GROUP_DEPTH),
        );
        assert!(matches!(
            StyleSet::new(&[(Origin::Author, &deep)]),
            Err(Error::Limit("MAX_GROUP_DEPTH"))
        ));
    }

    #[test]
    fn a_nested_group_carries_pseudos_but_an_ampersand_matches_elements_only() {
        use crate::selectors::PseudoElement::Before;
        let memory = crate::memory().unwrap();
        let nodes = tree();
        let e = Handle {
            nodes: &nodes,
            index: 3,
        };
        let css = "p { &::before {content:'x'; color:blue;
                          @media screen {color:red}
                          & {color:blue!important}
                   } }";
        let set = StyleSet::new(&[(Origin::Author, css)]).unwrap();
        let own = set.compute(&e, None, 16., "").unwrap();
        let before = set
            .compute_pseudo_with_stats_and_budget(
                &e,
                Before,
                &own,
                16.,
                &mut ComputeStats::default(),
                &memory,
            )
            .unwrap()
            .unwrap();
        assert_eq!(before.get(Property::Color), Some(&red()));
    }

    #[test]
    fn nested_depth_is_bounded_and_a_bad_sheet_rolls_back() {
        let nested = |n| format!("p{{{}color:red{}}}", "&{".repeat(n), "}".repeat(n));
        let good = nested(crate::selectors::MAX_SELECTOR_DEPTH);
        let bad = nested(crate::selectors::MAX_SELECTOR_DEPTH + 1);
        let (_, refused) = StyleSet::from_sheets(
            &[
                Sheet::new(Origin::Author, &bad),
                Sheet::new(Origin::Author, &good),
            ],
            &Environment::default(),
            &crate::memory().unwrap(),
        )
        .unwrap();
        assert_eq!(refused.len(), 1);
        let first = refused.iter().next().unwrap();
        assert_eq!(
            (first.index, first.error),
            (0, Error::Limit("MAX_SELECTOR_DEPTH"))
        );
        assert_eq!(compute(&good, "").get(Property::Color), Some(&red()));
    }

    #[test]
    fn repeated_parent_matching_spends_the_same_element_budget() {
        let css = format!("p{{{}color:red{}}}", "&&&&&{".repeat(8), "}".repeat(8));
        let nodes = tree();
        let e = Handle {
            nodes: &nodes,
            index: 3,
        };
        let set = StyleSet::new(&[(Origin::Author, &css)]).unwrap();
        assert!(matches!(
            set.compute(&e, None, 16., ""),
            Err(Error::Limit("MAX_MATCH_STEPS"))
        ));
    }

    #[test]
    fn relational_rules_track_only_requested_state_and_recompute() {
        use crate::selectors::State;
        let mut nodes = tree();
        nodes[3].tag = "input";
        let set = StyleSet::new(&[(
            Origin::Author,
            "div {color:blue} div:has(> input:checked) {color:red}",
        )])
        .unwrap();
        assert!(set.uses_state(State::Checked));
        assert!(!set.uses_state(State::Hover));
        for expected in [blue(), red(), blue()] {
            let e = Handle {
                nodes: &nodes,
                index: 2,
            };
            assert_eq!(
                set.compute(&e, None, 16., "").unwrap().get(Property::Color),
                Some(&expected)
            );
            if nodes[3].states.is_empty() {
                nodes[3].states.push(State::Checked);
            } else {
                nodes[3].states.clear();
            }
        }
        let nested = StyleSet::new(&[(
            Origin::Author,
            "div {color:blue} p:has(a) {div:has(&) {color:red}}",
        )])
        .unwrap();
        assert_eq!(
            nested
                .compute(
                    &Handle {
                        nodes: &nodes,
                        index: 2
                    },
                    None,
                    16.,
                    ""
                )
                .unwrap()
                .get(Property::Color),
            Some(&blue())
        );
    }
}

#[test]
fn indexed_and_reference_cascade_agree_on_lists_logic_and_order() {
    let mut nodes = tree();
    nodes[3].tag = "P";
    nodes[3].states = vec![
        crate::selectors::State::Hover,
        crate::selectors::State::Focus,
    ];
    nodes[6].states = vec![crate::selectors::State::Checked];
    let selectors = [
        "p:hover",
        ":has(.hot)",
        ".zone:has(> p)",
        ":is(div:has(> .first),:has(+ aside))",
        ":not(:has(~ .hot))",
        "p:active, :focus-within",
        "p:placeholder-shown, a:disabled, div:required, :enabled",
        "p::selection, .hot, a::-webkit-search-cancel-button",
        ":is(.hot:focus,a:checked)",
        ":not(:hover)",
        "*",
        "p",
        "P.hot",
        "#container",
        ".hot",
        ".first,.last",
        "p,#target",
        ":is(.hot,#container)",
        ":where(p,a)",
        ":not(.second)",
        ":is(.second,:not(.hot))",
        ":where(:is(.first,p),a)",
        ":is(p > a,div > p)",
        "body :is(p,a)",
        ":is(:future)",
        "[lang]",
        "p:empty",
        "p:nth-child(2n+1)",
        ".zone > .hot + span",
        "p ~ p",
        ":is([data-x],.hot)",
        "#container .hot",
    ];
    for shift in 0..selectors.len() {
        let css: String = selectors
            .iter()
            .cycle()
            .skip(shift)
            .take(selectors.len())
            .enumerate()
            .map(|(i, s)| {
                format!(
                    "{s}{{color:{};margin:{}px{}}}",
                    if i % 2 == 0 { "red" } else { "blue" },
                    i,
                    if i % 3 == 0 { "!important" } else { "" }
                )
            })
            .collect();
        let set = StyleSet::new(&[
            (Origin::UserAgent, "*{font-size:12px}"),
            (Origin::Author, &css),
            (Origin::User, ".hot{margin-left:17px!important}"),
        ])
        .unwrap();
        for i in 0..nodes.len() {
            let e = Handle {
                nodes: &nodes,
                index: i,
            };
            for inline in ["", "color:rebeccapurple;margin:2px!important"] {
                let mut reference = Work {
                    unindexed: true,
                    ..Work::new(&crate::memory().unwrap()).unwrap()
                };
                assert_eq!(
                    set.compute(&e, None, 16.0, inline),
                    set.compute_inner(&e, None, 16.0, inline, &mut reference),
                    "{shift}/{i}/{inline}"
                );
            }
        }
    }
}

#[test]
fn generated_index_matches_unindexed_values() {
    let nodes = tree();
    let atoms = ["p", "span", ".hot", "#target", "[lang]", "*", ":not(.hot)"];
    let mut seed = 91u64;
    for _ in 0..64 {
        let mut css = String::new();
        for i in 0..48 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let a = atoms[(seed as usize) % atoms.len()];
            let b = atoms[((seed >> 16) as usize) % atoms.len()];
            let selector = match (seed >> 32) % 4 {
                0 => format!("{a},{b}"),
                1 => format!(":is({a},{b})"),
                2 => format!("{a} > {b}"),
                _ => format!("{a} {b}"),
            };
            css.push_str(&format!(
                "{selector}{{margin:{}px;color:{}}}",
                i,
                if i % 2 == 0 { "red" } else { "blue" }
            ));
        }
        let set = StyleSet::new(&[(Origin::Author, &css)]).unwrap();
        for index in 0..nodes.len() {
            let e = Handle {
                nodes: &nodes,
                index,
            };
            let mut work = Work {
                unindexed: true,
                ..Work::new(&crate::memory().unwrap()).unwrap()
            };
            assert_eq!(
                set.compute(&e, None, 16.0, ""),
                set.compute_inner(&e, None, 16.0, "", &mut work)
            );
        }
    }
}

#[test]
fn candidate_collection_and_diagnostics_are_bounded() {
    let mut nodes = tree();
    nodes[3].attrs = vec![("class", "hot ".repeat(1000))];
    let set = StyleSet::new(&[(Origin::Author, &".hot{color:red}".repeat(200))]).unwrap();
    let mut stats = ComputeStats::default();
    assert_eq!(
        set.compute_with_stats(
            &Handle {
                nodes: &nodes,
                index: 3
            },
            None,
            16.0,
            "",
            &mut stats
        ),
        Err(Error::Limit("MAX_MATCH_STEPS"))
    );
    assert!(stats.match_steps > 99_000);
    assert_eq!(
        set.compute_with_stats(
            &Handle {
                nodes: &nodes,
                index: 3
            },
            None,
            f64::NAN,
            "",
            &mut stats
        ),
        Err(Error::InvalidContext)
    );
    assert_eq!(stats, ComputeStats::default());
    nodes[3].attrs = vec![("class", "x".repeat(crate::selectors::MAX_ELEMENT_BYTES + 1))];
    assert_eq!(
        set.compute(
            &Handle {
                nodes: &nodes,
                index: 3
            },
            None,
            16.0,
            ""
        ),
        Err(Error::Limit("MAX_ELEMENT_BYTES"))
    );
    let universal = ":not(.missing)".repeat(200) + "{color:red}";
    let set = StyleSet::new(&vec![(Origin::Author, universal.as_str()); 64]).unwrap();
    let mut normal = tree();
    let compute =
        |nodes: &[crate::test_tree::Node]| set.compute(&Handle { nodes, index: 3 }, None, 16.0, "");
    assert_eq!(compute(&normal), Err(Error::Limit("MAX_MATCH_STEPS")));
    normal[3].key = Some(3);
    assert_eq!(compute(&normal).unwrap().get(Property::Color), Some(&red()));
}

#[test]
fn index_entry_bound_has_an_exact_admitted_edge() {
    let sheets: Vec<String> = (0..64)
        .map(|sheet| {
            (0..16)
                .map(|rule| {
                    let selectors = (0..256)
                        .map(|n| format!(".k{sheet}-{rule}-{n}"))
                        .collect::<Vec<_>>()
                        .join(",");
                    format!("{selectors}{{}}")
                })
                .collect()
        })
        .collect();
    let input: Vec<_> = sheets
        .iter()
        .map(|s| (Origin::Author, s.as_str()))
        .collect();
    assert!(StyleSet::new(&input).is_ok());
    let mut more = sheets;
    more[63].push_str(".extra{}");
    let input: Vec<_> = more.iter().map(|s| (Origin::Author, s.as_str())).collect();
    assert!(matches!(
        StyleSet::new(&input),
        Err(Error::Limit("MAX_INDEX_ENTRIES"))
    ));
    let input: Vec<_> = more
        .iter()
        .map(|source| Sheet::new(Origin::Author, source))
        .collect();
    assert_eq!(
        StyleSet::from_sheets(&input, &Environment::default(), &crate::memory().unwrap()).err(),
        Some(Error::Limit("MAX_INDEX_ENTRIES")),
        "a set-wide bound leaves no sheet out"
    );
}

#[test]
fn media_math_moves_narrow_actions_at_the_fractional_breakpoint() {
    let css = "@media (width<=calc(48rem - .02px)){p{flex-wrap:wrap}}";
    let nodes = tree();
    let e = Handle {
        nodes: &nodes,
        index: 3,
    };
    for (width, wrap) in [
        (480.0, "wrap"),
        (767.98, "wrap"),
        (767.99, "nowrap"),
        (768.0, "nowrap"),
    ] {
        let env = crate::conditions::Environment {
            width,
            ..Default::default()
        };
        let set = StyleSet::new_with_environment(&[(Origin::Author, css)], &env).unwrap();
        let style = set.compute(&e, None, 16.0, "").unwrap();
        assert_eq!(
            style.get(Property::FlexWrap),
            Some(&V::Keyword(wrap)),
            "{width}"
        );
    }
}

#[test]
fn conditional_rules_keep_nested_order_and_explicit_environment() {
    use crate::conditions::{ColorScheme, Environment, MediaType};
    let css = "p{color:red} @media screen and (width >= 600px) { \
        @supports (color:blue) { p{color:blue} } } \
        @media print {p{color:rebeccapurple}} \
        @media (prefers-color-scheme:dark) and (prefers-reduced-motion:reduce) {p{color:orange}}";
    let nodes = tree();
    let e = Handle {
        nodes: &nodes,
        index: 3,
    };
    let default = StyleSet::new(&[(Origin::Author, css)]).unwrap();
    assert_eq!(
        default
            .compute(&e, None, 16.0, "")
            .unwrap()
            .get(Property::Color),
        Some(&blue())
    );
    let small = Environment {
        width: 320.0,
        ..Environment::default()
    };
    let set = StyleSet::new_with_environment(&[(Origin::Author, css)], &small).unwrap();
    assert_eq!(
        set.compute(&e, None, 16.0, "")
            .unwrap()
            .get(Property::Color),
        Some(&red())
    );
    let print = Environment {
        media_type: MediaType::Print,
        ..Environment::default()
    };
    let set = StyleSet::new_with_environment(&[(Origin::Author, css)], &print).unwrap();
    assert_eq!(
        set.compute(&e, None, 16.0, "")
            .unwrap()
            .get(Property::Color),
        compute("", "color:rebeccapurple").get(Property::Color)
    );
    let dark = Environment {
        color_scheme: ColorScheme::Dark,
        reduced_motion: true,
        ..small
    };
    let set = StyleSet::new_with_environment(&[(Origin::Author, css)], &dark).unwrap();
    assert_eq!(
        set.compute(&e, None, 16.0, "")
            .unwrap()
            .get(Property::Color),
        compute("", "color:orange").get(Property::Color)
    );
    assert_eq!(
        compute("@media screen{p{color:blue}}p{color:red}", "").get(Property::Color),
        Some(&red())
    );
    assert_eq!(
        compute("@media screen{<!-- p{color:blue}}p{color:red}", "").get(Property::Color),
        Some(&red())
    );
}

#[test]
fn inactive_conditional_trees_still_have_global_bounds() {
    let nested = format!(
        "{}p{{color:red}}{}",
        "@media print{".repeat(MAX_GROUP_DEPTH),
        "}".repeat(MAX_GROUP_DEPTH)
    );
    assert!(StyleSet::new(&[(Origin::Author, &nested)]).is_ok());
    assert!(matches!(
        StyleSet::new(&[(Origin::Author, &format!("@media print{{{nested}}}"))]),
        Err(Error::Limit("MAX_GROUP_DEPTH"))
    ));
    let sheets: Vec<String> = (0..64)
        .map(|_| "@media print{p{}}".repeat(MAX_GROUP_RULES / 64 / 2))
        .collect();
    let refs: Vec<_> = sheets
        .iter()
        .map(|s| (Origin::Author, s.as_str()))
        .collect();
    assert!(StyleSet::new(&refs).is_ok());
    let mut more = sheets;
    more[63].push_str("p{}");
    let refs: Vec<_> = more.iter().map(|s| (Origin::Author, s.as_str())).collect();
    assert!(matches!(
        StyleSet::new(&refs),
        Err(Error::Limit("MAX_GROUP_RULES"))
    ));
    let huge = format!(
        "@media print{{@media future({}){{p{{}}}}}}",
        "x ".repeat(conditions::MAX_CONDITION_PARTS)
    );
    assert!(matches!(
        StyleSet::new(&[(Origin::Author, &huge)]),
        Err(Error::Limit("MAX_CONDITION_PARTS"))
    ));
}

#[test]
fn every_compile_and_compute_allocation_refusal_releases_owned_storage() {
    use td_alloc::{Budget, BudgetError};
    let storage = |attempts| Budget::with_reservation_limit(16 << 20, attempts).unwrap();
    let source = "@media (min-width: 1px) { p.hot[data-x*='BETA' i] { --a-very-long-custom-name: 2px; --b: var(--a-very-long-custom-name); margin: var(--b); color: red; font-family: 'Test Face é語🌍 with a long name that crosses the fixed token storage boundary and spills to a heap string', serif } }";
    let mut complete = false;
    for allowed in 0..2048 {
        let memory = storage(allowed);
        let result = StyleSet::new_with_budget(&[(Origin::Author, source)], &memory);
        match result {
            Ok(value) => {
                drop(value);
                complete = true;
            }
            Err(error) => assert_eq!(error, Error::Memory(BudgetError::Allocation)),
        }
        assert_eq!(memory.used(), Budget::metadata_bytes());
        if complete {
            assert!(allowed > 0);
            break;
        }
    }
    assert!(complete);
    let memory = storage(usize::MAX);
    let sheets = StyleSet::new_with_budget(&[(Origin::Author, source)], &memory).unwrap();
    let retained = memory.used();
    let nodes = crate::test_tree::tree();
    let element = crate::test_tree::Handle {
        nodes: &nodes,
        index: 3,
    };
    complete = false;
    for allowed in 0..2048 {
        let output = storage(allowed);
        let result = sheets.compute_with_budget(
            &element,
            None,
            16.0,
            "padding: calc(1px + 2px); --c: blue",
            &output,
        );
        match result {
            Ok(value) => {
                drop(value);
                complete = true;
            }
            Err(error) => assert_eq!(error, Error::Memory(BudgetError::Allocation)),
        }
        assert_eq!(output.used(), Budget::metadata_bytes());
        assert_eq!(memory.used(), retained);
        if complete {
            assert!(allowed > 0);
            break;
        }
    }
    assert!(complete);
    {
        let standalone = StyleSet::new(&[(Origin::Author, source)]).unwrap();
        let computed = standalone.compute(&element, None, 16.0, "").unwrap();
        let mut pool =
            crate::sharing::StylePool::new(crate::sharing::PoolLimits::default()).unwrap();
        pool.intern(computed).unwrap();
    }
    let output = storage(usize::MAX);
    let style = sheets
        .compute_with_budget(&element, None, 16.0, "", &output)
        .unwrap();
    drop(sheets);
    assert!(
        memory.used() > Budget::metadata_bytes(),
        "shared custom tokens retain their original budget"
    );
    drop(style);
    assert_eq!(memory.used(), Budget::metadata_bytes());
    assert_eq!(output.used(), Budget::metadata_bytes());
}

#[test]
fn shared_root_exhaustion_refuses_scratch_without_disturbing_retained_styles() {
    use td_alloc::{Budget, BudgetError};
    let root = Budget::new(2 * 1024 * 1024).unwrap();
    let compilation = root.child(1024 * 1024).unwrap();
    let computation = root.child(1024 * 1024).unwrap();
    let source = "p { --a-very-long-custom-name: 'é語🌍a very long token'; font-family: 'a long family name'; color: red }";
    let sheets = StyleSet::new_with_budget(&[(Origin::Author, source)], &compilation).unwrap();
    let nodes = crate::test_tree::tree();
    let element = crate::test_tree::Handle {
        nodes: &nodes,
        index: 3,
    };
    let style = sheets
        .compute_with_budget(&element, None, 16.0, "", &computation)
        .unwrap();
    let before = root.used();
    let full = root.charge(root.limit() - root.used()).unwrap();
    assert!(matches!(
        sheets.compute_with_budget(&element, Some(&style), 16.0, "margin: 2px", &computation),
        Err(Error::Memory(BudgetError::Limit))
    ));
    drop(full);
    assert_eq!(root.used(), before);
    let replacement = sheets
        .compute_with_budget(&element, Some(&style), 16.0, "margin: 2px", &computation)
        .unwrap();
    drop(replacement);
    drop(style);
    drop(sheets);
    drop(compilation);
    drop(computation);
    assert_eq!(root.used(), Budget::metadata_bytes());
}

#[test]
fn stats_count_declarations_local_custom_names_and_inspected_bytes() {
    let nodes = tree();
    let element = Handle {
        nodes: &nodes,
        index: 3,
    };
    let set =
        StyleSet::new(&[(Origin::Author, "p{color:red;width:1px;--a:1;--b:2;--a:3}")]).unwrap();
    let mut stats = ComputeStats::default();
    set.compute_with_stats(&element, None, 16.0, "--c:1;height:2px", &mut stats)
        .unwrap();
    assert_eq!(stats.declarations, 7);
    assert_eq!(stats.local_custom_properties, 3);
    set.compute_with_stats(
        &element,
        None,
        16.0,
        "min-width:min(100%,16rem);top:clamp(1px,50%,3em)",
        &mut stats,
    )
    .unwrap();
    assert_eq!(stats.grid_items, 5);
    // Only the attribute test reads strings: its value and the element's.
    let set = StyleSet::new(&[(Origin::Author, "*[data-x=zz]{color:blue}")]).unwrap();
    set.compute_with_stats(&element, None, 16.0, "", &mut stats)
        .unwrap();
    assert_eq!(stats.match_bytes, 2 + "Alpha Beta".len());
    assert!(stats.match_steps > stats.match_bytes);
    assert_eq!((stats.declarations, stats.local_custom_properties), (0, 0));
}

#[test]
fn unset_inherited_values_keep_their_sign_and_negative_zero() {
    let nodes = tree();
    let element = Handle {
        nodes: &nodes,
        index: 3,
    };
    let set = StyleSet::new(&[]).unwrap();
    let root = ComputedStyle::new(&crate::memory().unwrap()).unwrap();
    let parent = set
        .compute(
            &element,
            Some(&root),
            16.0,
            "text-indent: -5px; letter-spacing: -0px; line-height: -0",
        )
        .unwrap();
    let child = set.compute(&element, Some(&parent), 16.0, "").unwrap();
    // Bits tell -0.0 from 0.0, which equality does not.
    let bits = |style: &ComputedStyle, property| match style.get(property) {
        Some(V::Length(Length::Px(n)) | V::Number(n)) => n.to_bits(),
        other => panic!("{other:?}"),
    };
    for (property, value) in [
        (Property::TextIndent, -5.0f64),
        (Property::LetterSpacing, -0.0),
        (Property::LineHeight, -0.0),
    ] {
        assert_eq!(bits(&parent, property), value.to_bits());
        assert_eq!(bits(&child, property), value.to_bits());
    }
}

#[test]
fn the_html_sheet_tests_no_rule_against_every_element() {
    // Its table, form and hidden-input rules are keyed by tag, so a page
    // without those elements does not test them.
    let set = StyleSet::new(&[(Origin::UserAgent, HTML_UA_CSS)]).unwrap();
    assert_eq!(set.index.universal_count(), 0);
}

#[test]
fn viewport_units_compute_against_the_environment() {
    let nodes = tree();
    let e = Handle {
        nodes: &nodes,
        index: 3,
    };
    let wide = Environment {
        width: 800.0,
        height: 400.0,
        ..Environment::default()
    };
    let css = "p { width: 50vw; height: 25vh; margin-left: 10vmin; margin-right: 10vmax; \
               padding-top: calc(10vw - 1vh + 2px); padding-bottom: calc(50% + 1vw); \
               font-size: 4svw; min-width: 2DVH; max-width: 3lvmax; text-indent: -1vw; \
               border-spacing: 1vw 1vh; grid-template-columns: 10vw 1fr; \
               grid-template-rows: calc(5vh + 1px) }";
    let set = StyleSet::new_with_environment(&[(Origin::Author, css)], &wide).unwrap();
    let style = set.compute(&e, None, 16.0, "").unwrap();
    let px = |property| match style.get(property) {
        Some(V::Length(length)) => *length,
        other => panic!("{property:?} {other:?}"),
    };
    assert_eq!(px(Property::Width), Length::Px(400.0));
    assert_eq!(px(Property::Height), Length::Px(100.0));
    assert_eq!(px(Property::MarginLeft), Length::Px(40.0));
    assert_eq!(px(Property::MarginRight), Length::Px(80.0));
    assert_eq!(px(Property::PaddingTop), Length::Px(78.0));
    assert_eq!(
        px(Property::PaddingBottom),
        Length::Calc {
            px: 8.0,
            percent: 50.0,
            non_negative: true
        }
    );
    assert_eq!(px(Property::FontSize), Length::Px(32.0));
    assert_eq!(px(Property::MinWidth), Length::Px(8.0));
    assert_eq!(px(Property::MaxWidth), Length::Px(24.0));
    assert_eq!(px(Property::TextIndent), Length::Px(-8.0));
    assert_eq!(
        style.get(Property::BorderSpacing),
        Some(&V::Spacing {
            horizontal: 8.0,
            vertical: 4.0
        })
    );
    let first = |property| {
        let Some(V::GridTracks(list)) = style.get(property) else {
            panic!("{:?}", style.get(property));
        };
        match list.items().first() {
            Some(TrackItem::Size(TrackSize::Breadth(Breadth::Length(length)))) => *length,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(first(Property::GridTemplateColumns), Length::Px(80.0));
    assert_eq!(first(Property::GridTemplateRows), Length::Px(21.0));
    // The default environment is 1280 by 720.
    let default = StyleSet::new(&[(Origin::Author, "p { width: 10vw; height: 10vh }")]).unwrap();
    let style = default.compute(&e, None, 16.0, "").unwrap();
    assert_eq!(
        style.get(Property::Width),
        Some(&V::Length(Length::Px(128.0)))
    );
    assert_eq!(
        style.get(Property::Height),
        Some(&V::Length(Length::Px(72.0)))
    );
    // Units td does not compute stay invalid: the declaration is dropped.
    for inline in ["width: 10vi", "width: 10vb", "width: 10cqw", "width: 10ex"] {
        let style = compute("", inline);
        assert_eq!(
            style.get(Property::Width),
            Some(&V::Length(Length::Auto)),
            "{inline}"
        );
    }
}

#[test]
fn resolved_text_uses_typed_values_and_preserves_custom_boundaries() {
    use crate::Property::*;
    let s = compute(
        "",
        r#"
        --Name: 3; --x:var(--Name)px; color:#1238; background-color:rgba(0,0,0,0.5);
        font-family:"A\" B", monospace; line-height:1.25; font-size:12px;
        width:calc(50% - 3px);min-width:min(256.1px,90.1%);font-weight:bold; letter-spacing:-0px;
        border-radius:5% / 1em; text-decoration:line-through underline;
        border-spacing: 2px 4px; margin-top:10%; background-image:url(secret);
    "#,
    );
    let b = crate::memory().unwrap();
    let mut out = td_alloc::BudgetString::new(&b).unwrap();
    for (p, want) in [
        (Color, "rgba(17, 34, 51, 0.533)"),
        (BackgroundColor, "rgba(0, 0, 0, 0.5)"),
        (FontFamily, r#""A\" B", monospace"#),
        (FontWeight, "700"),
        (FontSize, "12px"),
        (LineHeight, "15px"),
        (Width, "calc(50% - 3px)"),
        (MinWidth, "clamp(0px, 90.1%, 256.1px)"),
        (Height, "auto"),
        (BorderTopLeftRadius, "5% 12px"),
        (TextDecoration, "underline line-through"),
        (LetterSpacing, "0px"),
        (MarginTop, "10%"),
        (BorderSpacing, "2px 4px"),
        (BackgroundImage, ""),
    ] {
        s.write_property(p, None, &mut out).unwrap();
        assert_eq!(out.as_str(), want, "{p:?}");
    }
    s.write_property(Width, Some(21.5), &mut out).unwrap();
    assert_eq!(out.as_str(), "21.5px");
    assert!(s
        .write_property(Width, Some(f64::INFINITY), &mut out)
        .is_err());
    s.write_custom_property("--x", &mut out).unwrap();
    assert_eq!(out.as_str(), "3/**/px");
    s.write_custom_property("--name", &mut out).unwrap();
    assert_eq!(out.as_str(), "");
    let mut empty = td_alloc::BudgetString::new(&b).unwrap();
    let _full = b.charge(b.limit() - b.used()).unwrap();
    assert!(matches!(
        s.write_property(FontFamily, None, &mut empty),
        Err(Error::Memory(_))
    ));
}

#[test]
fn computed_text_preserves_zero_units_and_clamps_constrained_lengths() {
    use crate::Property::*;
    let s = compute(
        "",
        "color:red;line-height:1000000;width:0%;height:calc(0% - 5px);\
        margin-top:calc(0% - 5px);padding-top:calc(-10% + 0px);\
        border-radius:16.2px 33.3%;top:calc(50% - 0.0000001px);\
        border-bottom-left-radius:calc(0% - 5px) 0px;\
        border-bottom-right-radius:calc(50% - 0.0000001px) 50%",
    );
    let mut out = td_alloc::BudgetString::new(&crate::memory().unwrap()).unwrap();
    for (p, expected) in [
        (Color, "rgb(255, 0, 0)"),
        (LineHeight, "1000000px"),
        (Width, "0%"),
        (Height, "0px"),
        (MarginTop, "-5px"),
        (PaddingTop, "0px"),
        (BorderTopLeftRadius, "16.2px"),
        (BorderTopRightRadius, "33.3%"),
        (BorderBottomLeftRadius, "0px"),
        (BorderBottomRightRadius, "50%"),
        (Top, "50%"),
        (BorderSpacing, "0px 0px"),
    ] {
        s.write_property(p, None, &mut out).unwrap();
        assert_eq!(out.as_str(), expected, "{p:?}");
    }
    for n in [f64::NAN, f64::MAX] {
        assert!(s.write_property(Width, Some(n), &mut out).is_err());
    }
}
