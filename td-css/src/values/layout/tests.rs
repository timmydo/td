#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use super::*;
use crate::{syntax, values::Color as Rgba};
use crate::{
    test_tree::{tree, Handle},
    Origin, StyleSet,
};
pub(super) fn style(input: &str, parent: Option<&ComputedStyle>) -> ComputedStyle {
    let nodes = tree();
    StyleSet::new(&[])
        .unwrap()
        .compute(
            &Handle {
                nodes: &nodes,
                index: 3,
            },
            parent,
            16.0,
            input,
        )
        .unwrap()
}
pub(super) fn child(input: &str) -> ComputedStyle {
    style(
        input,
        Some(&ComputedStyle::new(&crate::memory().unwrap()).unwrap()),
    )
}
#[test]
fn aspect_ratio_parses_and_serializes_without_losing_either_term() {
    let p = Property::longhand("aspect-ratio").unwrap();
    for (input, expected) in [
        ("auto", "auto"),
        ("16 / 9", "16 / 9"),
        ("3", "3 / 1"),
        ("2 / 3 auto", "auto 2 / 3"),
        ("auto 2", "auto 2 / 1"),
        ("var(--r)", "4 / 3"),
        ("0/1", "0 / 1"),
        ("3/0", "3 / 0"),
        ("auto auto", "1 / 2"),
        ("1 /", "1 / 2"),
        ("-1 / 2", "1 / 2"),
        ("2px/2", "1 / 2"),
        ("2/1/3", "1 / 2"),
        ("1 auto / 3", "1 / 2"),
    ] {
        let style = child(
            td_alloc::format_into(
                &mut [0; 96],
                format_args!("--r:4/3;aspect-ratio:1/2;aspect-ratio:{input}"),
            )
            .unwrap(),
        );
        let mut out = td_alloc::BudgetString::new(&crate::memory().unwrap()).unwrap();
        style.write_property(p, None, &mut out).unwrap();
        assert_eq!(out.as_str(), expected, "{input}");
    }
}

#[test]
fn object_fit_is_non_inherited_and_rejects_unknown_modes() {
    let p = Property::longhand("object-fit").unwrap();
    for k in ["fill", "contain", "cover", "none", "scale-down"] {
        let own = child(
            td_alloc::format_into(&mut [0; 64], format_args!("object-fit:{k};object-fit:foo"))
                .unwrap(),
        );
        assert_eq!(own.get(p), Some(&ComputedValue::Keyword(k)));
        assert_eq!(
            style("", Some(&own)).get(p),
            Some(&ComputedValue::Keyword("fill"))
        );
    }
}

#[test]
fn text_overflow_keywords_are_non_inherited() {
    let p = Property::longhand("text-overflow").unwrap();
    let own = child("text-overflow:ELLIPSIS;text-overflow:'..';text-overflow:clip clip");
    assert_eq!(own.get(p), Some(&ComputedValue::Keyword("ellipsis")));
    assert_eq!(
        style("", Some(&own)).get(p),
        Some(&ComputedValue::Keyword("clip"))
    );
    assert!(crate::conditions::supports_matches("(text-overflow:ellipsis)").unwrap());
}

#[test]
fn comparison_lengths_wait_for_the_right_basis() {
    for (value, basis, want) in [
        ("min-width:min(16rem, 100%)", 180.0, 180.0),
        ("min-width:MIN(16rem,100%)", 480.0, 256.0),
        ("min-width:min(32px,calc(18px - 2px), 30px)", 0.0, 16.0),
        ("min-width:max(80%,42px)", 25.0, 42.0),
        ("min-width:clamp(10px, 50% + 2px, 80px)", 50.0, 27.0),
        ("min-width:clamp(80px, 50%, 10px)", 100.0, 80.0),
        ("min-width:max(-20px,-5px)", 0.0, 0.0),
    ] {
        let style = child(value);
        let Some(ComputedValue::Length(length)) = style.get(MinWidth) else {
            panic!("{value}")
        };
        assert_eq!(length.resolve(basis), Some(want), "{value}");
    }
    assert_eq!(
        child("font-size:clamp(1.55rem,5vw,2.2rem)").font_size(),
        35.2
    );
    assert_eq!(
        child("letter-spacing:1px;letter-spacing:max(10% - 10%,3px)").get(LetterSpacing),
        Some(&ComputedValue::Length(Length::Px(1.0)))
    );
    let signed = child("margin-left:min(-4px,10%)");
    let Some(ComputedValue::Length(margin)) = signed.get(MarginLeft) else {
        panic!("missing margin")
    };
    assert_eq!(margin.resolve(32.0), Some(-4.0));
    assert_eq!(child("font-size:max(150%, 80%, 16px)").font_size(), 24.0);
    for value in [
        "width:1px;width:clamp(10%,20px,30px)",
        "width:1px;width:clamp(1px,2px,3px,4px)",
        "width:1px;width:min(1px,max(2px,3px))",
        "width:1px;width:min()",
        "width:1px;width:min(1px,)",
        "width:1px;width:max(1px,2)",
        "width:1px;width:clamp(10px,12px)",
        "width:1px;width:clamp(0,1px,3px)",
        "width:1px;width:min(10%,90%)",
    ] {
        assert_eq!(
            child(value).get(Width),
            Some(&ComputedValue::Length(Length::Px(1.0))),
            "{value}"
        );
    }
}

#[test]
fn each_added_longhand_has_a_typed_value() {
    let radii = |h, hp, v, vp| {
        ComputedValue::Corner(Corner {
            horizontal: Radius { px: h, percent: hp },
            vertical: Radius { px: v, percent: vp },
        })
    };
    let cases = [
        (LineHeight, "1.5", ComputedValue::Number(1.5)),
        (
            FontVariant,
            "small-caps",
            ComputedValue::Keyword("small-caps"),
        ),
        (BorderTopStyle, "solid", ComputedValue::Keyword("solid")),
        (BorderRightStyle, "dashed", ComputedValue::Keyword("dashed")),
        (
            BorderBottomStyle,
            "double",
            ComputedValue::Keyword("double"),
        ),
        (BorderLeftStyle, "hidden", ComputedValue::Keyword("hidden")),
        (
            BorderTopColor,
            "red",
            ComputedValue::Color(Rgba {
                red: 255,
                green: 0,
                blue: 0,
                alpha: 255,
            }),
        ),
        (
            BorderRightColor,
            "currentcolor",
            ComputedValue::Color(Rgba::BLACK),
        ),
        (BorderBottomColor, "#000", ComputedValue::Color(Rgba::BLACK)),
        (
            BorderLeftColor,
            "transparent",
            ComputedValue::Color(Rgba::TRANSPARENT),
        ),
        (
            VerticalAlign,
            "-20%",
            ComputedValue::Length(Length::Percent(-20.0)),
        ),
        (TextIndent, "-2em", ComputedValue::Length(Length::Px(-32.0))),
        (
            TextTransform,
            "uppercase",
            ComputedValue::Keyword("uppercase"),
        ),
        (Visibility, "hidden", ComputedValue::Keyword("hidden")),
        (OverflowX, "scroll", ComputedValue::Keyword("scroll")),
        (OverflowY, "auto", ComputedValue::Keyword("auto")),
        (Float, "left", ComputedValue::Keyword("left")),
        (Clear, "both", ComputedValue::Keyword("both")),
        (Position, "relative", ComputedValue::Keyword("relative")),
        (ZIndex, "-2", ComputedValue::Number(-2.0)),
        (
            PointerEvents,
            "visiblePainted",
            ComputedValue::Keyword("visiblepainted"),
        ),
        (
            BoxSizing,
            "border-box",
            ComputedValue::Keyword("border-box"),
        ),
        (UserSelect, "all", ComputedValue::Keyword("all")),
        (
            ColorScheme,
            "light DARK",
            ComputedValue::Keyword("light dark"),
        ),
        (TabSize, "4", ComputedValue::Number(4.0)),
        (
            TextUnderlineOffset,
            ".25em",
            ComputedValue::Length(Length::Px(4.0)),
        ),
        (MinWidth, "2em", ComputedValue::Length(Length::Px(32.0))),
        (
            MaxWidth,
            "50%",
            ComputedValue::Length(Length::Percent(50.0)),
        ),
        (MinHeight, "1px", ComputedValue::Length(Length::Px(1.0))),
        (MaxHeight, "none", ComputedValue::Keyword("none")),
        (
            LetterSpacing,
            "-.5em",
            ComputedValue::Length(Length::Px(-8.0)),
        ),
        (Opacity, "40%", ComputedValue::Number(0.4)),
        (Top, "auto", ComputedValue::Length(Length::Auto)),
        (Right, "-3px", ComputedValue::Length(Length::Px(-3.0))),
        (Bottom, "25%", ComputedValue::Length(Length::Percent(25.0))),
        (Left, "2em", ComputedValue::Length(Length::Px(32.0))),
        (
            ListStylePosition,
            "inside",
            ComputedValue::Keyword("inside"),
        ),
        (
            BorderCollapse,
            "collapse",
            ComputedValue::Keyword("collapse"),
        ),
        (
            BorderSpacing,
            "1em 3pt",
            ComputedValue::Spacing {
                horizontal: 16.0,
                vertical: 4.0,
            },
        ),
        (TableLayout, "fixed", ComputedValue::Keyword("fixed")),
        (
            FlexDirection,
            "column-reverse",
            ComputedValue::Keyword("column-reverse"),
        ),
        (FlexWrap, "wrap", ComputedValue::Keyword("wrap")),
        (FlexGrow, "2.5", ComputedValue::Number(2.5)),
        (FlexShrink, "0", ComputedValue::Number(0.0)),
        (FlexBasis, "2em", ComputedValue::Length(Length::Px(32.0))),
        (
            JustifyContent,
            "space-between",
            ComputedValue::Keyword("space-between"),
        ),
        (AlignItems, "center", ComputedValue::Keyword("center")),
        (AlignSelf, "flex-end", ComputedValue::Keyword("flex-end")),
        (AlignContent, "stretch", ComputedValue::Keyword("stretch")),
        (RowGap, "10%", ComputedValue::Length(Length::Percent(10.0))),
        (ColumnGap, "1em", ComputedValue::Length(Length::Px(16.0))),
        (Order, "-3", ComputedValue::Number(-3.0)),
        // The grid longhands' keywords; grid_tests.rs has their lists,
        // areas and lines.
        (GridTemplateColumns, "none", ComputedValue::Keyword("none")),
        (GridTemplateRows, "NONE", ComputedValue::Keyword("none")),
        (GridTemplateAreas, "none", ComputedValue::Keyword("none")),
        (GridAutoColumns, "auto", ComputedValue::Keyword("auto")),
        (GridAutoRows, "Auto", ComputedValue::Keyword("auto")),
        (
            GridAutoFlow,
            "dense column",
            ComputedValue::Keyword("column dense"),
        ),
        (GridRowStart, "auto", ComputedValue::Keyword("auto")),
        (GridRowEnd, "auto", ComputedValue::Keyword("auto")),
        (GridColumnStart, "auto", ComputedValue::Keyword("auto")),
        (GridColumnEnd, "auto", ComputedValue::Keyword("auto")),
        (
            JustifyItems,
            "right legacy",
            ComputedValue::Keyword("legacy right"),
        ),
        (JustifySelf, "left", ComputedValue::Keyword("left")),
        (Content, "none", ComputedValue::Keyword("none")),
        (BorderTopLeftRadius, "4px", radii(4.0, 0.0, 4.0, 0.0)),
        (BorderTopRightRadius, "4px 50%", radii(4.0, 0.0, 0.0, 50.0)),
        (
            BorderBottomRightRadius,
            "1em 2px",
            radii(16.0, 0.0, 2.0, 0.0),
        ),
        (
            BorderBottomLeftRadius,
            "calc(10% + 1px) 0",
            radii(1.0, 10.0, 0.0, 0.0),
        ),
        (BoxShadow, "None", ComputedValue::Keyword("none")),
        (BackgroundImage, "none", ComputedValue::Keyword("none")),
        // A list of initial values is the initial keyword.
        (
            BackgroundPosition,
            "left top, 0 0",
            ComputedValue::Keyword("0% 0%"),
        ),
        (BackgroundSize, "auto auto", ComputedValue::Keyword("auto")),
        (BackgroundRepeat, "repeat", ComputedValue::Keyword("repeat")),
        (
            BackgroundOrigin,
            "padding-box",
            ComputedValue::Keyword("padding-box"),
        ),
        (
            BackgroundClip,
            "border-box",
            ComputedValue::Keyword("border-box"),
        ),
        (
            ScrollMarginTop,
            "-7px",
            ComputedValue::Length(Length::Px(-7.0)),
        ),
        (AspectRatio, "auto", ComputedValue::Keyword("auto")),
        (ObjectFit, "contain", ComputedValue::Keyword("contain")),
        (OverflowWrap, "anywhere", ComputedValue::Keyword("anywhere")),
        (WordBreak, "keep-all", ComputedValue::Keyword("keep-all")),
        (TextOverflow, "ellipsis", ComputedValue::Keyword("ellipsis")),
    ];
    assert_eq!(cases.len() + 25, Property::ALL.len());
    assert_eq!(Property::ALL.len(), 107);
    assert_eq!(
        child("color-scheme:only light;color-scheme:only normal").get(ColorScheme),
        Some(&ComputedValue::Keyword("light"))
    );
    assert_eq!(
        child("color-scheme:dark only;color-scheme:only light only").get(ColorScheme),
        Some(&ComputedValue::Keyword("dark"))
    );
    let scheme = child("color-scheme:dark light;color-scheme:normal dark;color-scheme:light light;color-scheme:dark light light");
    assert_eq!(
        style("", Some(&scheme)).get(ColorScheme),
        Some(&ComputedValue::Keyword("dark light"))
    );
    let parent = child("user-select:none;user-select:no;tab-size:2.5;tab-size:50%;tab-size:-2;text-underline-offset:-3px");
    let inherited = style("", Some(&parent));
    assert_eq!(
        parent.get(UserSelect),
        Some(&ComputedValue::Keyword("none"))
    );
    assert_eq!(
        inherited.get(UserSelect),
        Some(&ComputedValue::Keyword("auto"))
    );
    assert_eq!(inherited.get(TabSize), Some(&ComputedValue::Number(2.5)));
    assert_eq!(
        inherited.get(TextUnderlineOffset),
        Some(&ComputedValue::Length(Length::Px(-3.0)))
    );
    for bad in [
        "scroll-margin-top:calc(2px + 3px);scroll-margin-top:50%",
        "scroll-margin-top:calc(2px + 3px);scroll-margin-top:calc(10% + 1px)",
        "scroll-margin-top:calc(2px + 3px);scroll-margin-top:auto",
    ] {
        let style = child(bad);
        assert_eq!(
            style.get(ScrollMarginTop),
            Some(&ComputedValue::Length(Length::Px(5.0))),
            "{bad}"
        );
    }
    for (p, value, want) in cases {
        assert_eq!(
            child(&format!("{}:{value}", p.name())).get(p),
            Some(&want),
            "{p:?}"
        );
    }
}
#[test]
fn line_height_inherits_numbers_but_computes_lengths_and_percentages() {
    for (source, want) in [
        ("line-height:1.5", ComputedValue::Number(1.5)),
        ("line-height:150%", ComputedValue::Length(Length::Px(30.0))),
        ("line-height:1.5em", ComputedValue::Length(Length::Px(30.0))),
        (
            "line-height:calc(100% + 2px)",
            ComputedValue::Length(Length::Px(22.0)),
        ),
    ] {
        let parent = child(&format!("font-size:20px;{source}"));
        let child = style("font-size:10px", Some(&parent));
        assert_eq!(parent.get(LineHeight), Some(&want));
        assert_eq!(child.get(LineHeight), Some(&want));
    }
    assert_eq!(
        child("line-height:calc(-1px)").get(LineHeight),
        Some(&ComputedValue::Length(Length::Px(0.0)))
    );
    assert_eq!(
        child("line-height:2;line-height:-1").get(LineHeight),
        Some(&ComputedValue::Number(2.0))
    );
}
#[test]
fn borders_reset_components_compute_current_color_and_zero_invisible_widths() {
    let s = child(
        "color:red;border:thick solid currentcolor;border-left:blue;border-right-style:hidden",
    );
    assert_eq!(
        s.get(BorderTopWidth),
        Some(&ComputedValue::Length(Length::Px(5.0)))
    );
    assert_eq!(
        s.get(BorderLeftWidth),
        Some(&ComputedValue::Length(Length::Px(0.0)))
    );
    assert_eq!(
        s.get(BorderRightWidth),
        Some(&ComputedValue::Length(Length::Px(0.0)))
    );
    assert_eq!(s.get(BorderTopColor), s.get(Color));
    assert_eq!(
        s.get(BorderLeftStyle),
        Some(&ComputedValue::Keyword("none"))
    );
    for text in [
        "border:solid dashed",
        "border:1px 2px",
        "border:red blue",
        "border:solid!important red",
    ] {
        assert_eq!(
            child(&format!("border:7px solid;{text}")).get(BorderTopWidth),
            Some(&ComputedValue::Length(Length::Px(7.0))),
            "{text}"
        );
    }
    let s = child(
        "border:solid;border-style:solid dashed dotted double;border-color:red blue green black",
    );
    assert_eq!(
        s.get(BorderLeftStyle),
        Some(&ComputedValue::Keyword("double"))
    );
    assert_eq!(
        s.get(BorderTopWidth),
        Some(&ComputedValue::Length(Length::Px(3.0)))
    );
    assert_eq!(
        s.get(BorderLeftColor),
        Some(&ComputedValue::Color(Rgba::BLACK))
    );
}
#[test]
fn font_shorthand_resets_optional_parts_and_handles_pending_tokens() {
    let s = child("font:italic small-caps bold 20px/150% 'Example Face',sans-serif");
    assert_eq!(s.font_size(), 20.0);
    assert_eq!(
        s.get(LineHeight),
        Some(&ComputedValue::Length(Length::Px(30.0)))
    );
    assert_eq!(s.get(FontWeight), Some(&ComputedValue::Weight(700)));
    assert_eq!(
        s.get(FontVariant),
        Some(&ComputedValue::Keyword("small-caps"))
    );
    assert_eq!(
        s.get(FontFamily),
        Some(&ComputedValue::FontFamily(crate::test_tree::families(
            vec![
                Family::Named(crate::test_tree::owned_text("Example Face")),
                Family::Generic("sans-serif")
            ]
        )))
    );
    let s = child("font:italic bold 20px/2 serif;font:12px monospace");
    assert_eq!(s.get(FontStyle), Some(&ComputedValue::Keyword("normal")));
    assert_eq!(s.get(LineHeight), Some(&ComputedValue::Keyword("normal")));
    assert_eq!(s.get(FontWeight), Some(&ComputedValue::Weight(400)));
    for value in [
        "italic italic 12px serif",
        "normal normal normal normal 12px serif",
        "12px/ serif",
        "12px",
        "caption",
        "bold 12px initial",
    ] {
        assert_eq!(
            child(&format!("font-size:9px;font:{value}")).font_size(),
            9.0,
            "{value}"
        );
    }
    let s = child("--f:italic 12px/1.2 monospace;font:var(--f);font-weight:900");
    assert_eq!(s.font_size(), 12.0);
    assert_eq!(s.get(FontWeight), Some(&ComputedValue::Weight(900)));
    let s = child("font-size:9px;font:var(--bad);font-style:italic");
    assert_eq!(s.font_size(), 16.0);
    assert_eq!(s.get(FontStyle), Some(&ComputedValue::Keyword("italic")));
}
#[test]
fn overflow_pair_computation_and_display_blockification() {
    let mut out = td_alloc::BudgetString::new(&crate::memory().unwrap()).unwrap();
    for (input, x, y, shorthand) in [
        ("", "visible", "visible", "visible"),
        ("overflow:hidden", "hidden", "hidden", "hidden"),
        ("overflow:visible scroll", "auto", "scroll", "auto scroll"),
        ("overflow:clip auto", "hidden", "auto", "hidden auto"),
        ("overflow:visible clip", "visible", "clip", "visible clip"),
        (
            "overflow:scroll;overflow-x:visible",
            "auto",
            "scroll",
            "auto scroll",
        ),
        ("overflow:visible auto", "auto", "auto", "auto"),
    ] {
        let s = child(input);
        assert_eq!(s.get(OverflowX), Some(&ComputedValue::Keyword(x)));
        assert_eq!(s.get(OverflowY), Some(&ComputedValue::Keyword(y)));
        s.write_overflow(&mut out).unwrap();
        assert_eq!(out.as_str(), shorthand);
    }
    for (input, display) in [
        ("float:left", "block"),
        ("float:right;display:inline-flex", "flex"),
        ("float:right;display:inline-grid", "grid"),
        ("float:left;display:inline-table", "table"),
        ("float:left;display:none", "none"),
        ("position:relative;display:inline", "inline"),
        ("position:sticky;display:inline-block", "inline-block"),
        ("position:absolute", "block"),
        ("position:fixed;display:inline-table", "table"),
        ("position:absolute;display:inline-flex", "flex"),
        ("position:fixed;display:table-cell", "block"),
        ("position:absolute;display:none", "none"),
    ] {
        assert_eq!(
            child(input).get(Display),
            Some(&ComputedValue::Keyword(display)),
            "{input}"
        );
    }
    // An absolutely positioned box does not float (CSS 2.2 §9.7); a
    // relatively or sticky positioned one does.
    for (input, float) in [
        ("position:absolute;float:left", "none"),
        ("position:fixed;float:right", "none"),
        ("position:relative;float:left", "left"),
        ("position:sticky;float:right", "right"),
    ] {
        assert_eq!(
            child(input).get(Float),
            Some(&ComputedValue::Keyword(float)),
            "{input}"
        );
    }
    assert_eq!(
        style("", None).get(Display),
        Some(&ComputedValue::Keyword("block"))
    );
}
mod logical {
    use super::*;

    #[test]
    fn axes_match_their_horizontal_ltr_geometry() {
        for (logical, physical) in [
            (
                "margin-inline: auto -8px;margin-block:3% 2em",
                "margin:3% -8px 2em auto",
            ),
            (
                "padding-inline:4px;padding-block:1em 8px",
                "padding:1em 4px 8px",
            ),
            (
                "inset-block:auto -1%;inset-inline:3px 6em",
                "inset:auto 6em -1% 3px",
            ),
            (
                "inline-size:30%;block-size:24px;min-inline-size:4px;\
                 max-block-size:70vh",
                "width:30%;height:24px;min-width:4px;max-height:70vh",
            ),
            (
                "min-block-size:8em;max-inline-size:90vw;overflow-block:auto;\
                 overflow-inline:hidden",
                "min-height:8em;max-width:90vw;overflow-y:auto;overflow-x:hidden",
            ),
            (
                "border-inline:2px solid red;border-block:3px dashed blue",
                "border-left:2px solid red;border-right:2px solid red;\
                 border-top:3px dashed blue;border-bottom:3px dashed blue",
            ),
            (
                "border-inline-start:3px solid red;\
                 border-block-end:dotted 8px blue",
                "border-left:3px solid red;border-bottom:dotted 8px blue",
            ),
            (
                "border-inline-width:1px 2px;border-block-width:3px 4px;\
                 border-inline-style:solid dashed;border-block-style:dotted;\
                 border-inline-color:red blue;border-block-color:black white",
                "border-width:3px 2px 4px 1px;\
                 border-style:dotted dashed dotted solid;\
                 border-color:black blue white red",
            ),
            (
                "border-start-start-radius:5px 3px;border-start-end-radius:6px;\
                 border-end-start-radius:2px;border-end-end-radius:1px",
                "border-top-left-radius:5px 3px;border-top-right-radius:6px;\
                 border-bottom-left-radius:2px;border-bottom-right-radius:1px",
            ),
            (
                "float:inline-start;clear:inline-end;\
                 scroll-margin-block-start:2em",
                "float:left;clear:right;scroll-margin-top:2em",
            ),
        ] {
            assert_eq!(child(logical), child(physical), "{logical}");
        }
    }

    #[test]
    fn physical_and_logical_names_compete_in_the_same_cascade() {
        for (input, expected) in [
            (
                "margin:1px;margin-inline-start:3px!important;\
                 margin-inline:4px 5px;margin-right:8px",
                "margin:1px 8px 1px 3px",
            ),
            (
                "margin:2px;MARGIN-BLOCK-END:var(--unknown, 8px);\
                 margin-inline:var(--s);--s:3px 6px",
                "margin:2px 6px 8px 3px;--s:3px 6px",
            ),
            (
                "padding:2px;padding-inline-start:9px;padding-block:initial",
                "padding:0 2px 0 9px",
            ),
            (
                "inset:2px;inset-block-start:4px;inset-inline-end:7px",
                "inset:4px 7px 2px 2px",
            ),
            (
                "border:solid 2px red;border-inline:var(--kit);\
                 --kit:5px dashed blue;border-inline-end-color:red",
                "border:solid 2px red;border-left:5px dashed blue;\
                 border-right:5px dashed red;--kit:5px dashed blue",
            ),
            (
                "margin:3px;margin-block:2px 4px 6px;margin-inline:inherit 8px;\
                 padding-inline:9px -1px",
                "margin:3px",
            ),
            (
                "padding:3px;padding-inline:var(--bad);--bad:2px 4px 6px",
                "padding:3px 0;--bad:2px 4px 6px",
            ),
        ] {
            assert_eq!(child(input), child(expected), "{input}");
        }
    }

    #[test]
    fn feature_tests_and_inline_styles_agree_with_computed_properties() {
        let css = "(margin-inline: auto 4px) and (border-block-end: solid) and (inline-size: 10px)";
        assert!(crate::conditions::supports_matches(css).unwrap());
        assert!(!crate::conditions::supports_matches("(padding-inline:1px 2px 3px)").unwrap());
        assert!(syntax::InlineStyle::supports("inset-inline-start"));
        assert_eq!(
            Property::longhand("BORDER-BLOCK-END-COLOR"),
            Some(BorderBottomColor)
        );
        assert_eq!(Property::longhand("border-inline"), None);
        let inline = syntax::InlineStyle::parse(
            "margin-left:1px; margin-inline-start:2px;",
            &crate::memory().unwrap(),
        )
        .unwrap();
        assert_eq!(inline.len(), 2);
        assert_eq!(
            inline.get("margin-inline-start").unwrap().name(),
            "margin-inline-start"
        );
    }
}

/// `inset` sets the four insets as `margin` sets its sides: one to four
/// lengths, percentages, `auto` or calc()s in TRBL order; anything else
/// leaves them as they were.
#[test]
fn inset_shorthand_sets_the_four_insets() {
    let px = |n| ComputedValue::Length(Length::Px(n));
    let auto = || ComputedValue::Length(Length::Auto);
    let percent = |n| ComputedValue::Length(Length::Percent(n));
    let calc = || {
        ComputedValue::Length(Length::Calc {
            px: -4.0,
            percent: 50.0,
            non_negative: false,
        })
    };
    for (input, want) in [
        ("inset:0", [px(0.0), px(0.0), px(0.0), px(0.0)]),
        ("inset:1px 2px", [px(1.0), px(2.0), px(1.0), px(2.0)]),
        (
            "inset:auto 10% -3px",
            [auto(), percent(10.0), px(-3.0), percent(10.0)],
        ),
        (
            "inset:1px 2px 3px 1em",
            [px(1.0), px(2.0), px(3.0), px(16.0)],
        ),
        (
            "inset:calc(50% - 4px) auto",
            [calc(), auto(), calc(), auto()],
        ),
        (
            "--i:5px;inset:var(--i) 0",
            [px(5.0), px(0.0), px(5.0), px(0.0)],
        ),
        (
            "top:9px;inset:1px 2px 3px 4px 5px",
            [px(9.0), auto(), auto(), auto()],
        ),
        ("top:9px;inset:red", [px(9.0), auto(), auto(), auto()]),
        (
            "top:9px;inset:1px inherit",
            [px(9.0), auto(), auto(), auto()],
        ),
        ("top:9px;inset:initial", [auto(), auto(), auto(), auto()]),
        ("inset:0;left:auto", [px(0.0), px(0.0), px(0.0), auto()]),
    ] {
        let s = child(input);
        for (property, value) in [Top, Right, Bottom, Left].into_iter().zip(want) {
            assert_eq!(s.get(property), Some(&value), "{input} {property:?}");
        }
    }
}

/// `pointer-events` takes `auto`, `none` and SVG's values, and is
/// inherited.
#[test]
fn pointer_events_is_inherited() {
    let word = |s: &ComputedStyle| s.get(PointerEvents).map(|v| v.try_clone().unwrap());
    let parent = child("pointer-events:NONE");
    assert_eq!(word(&parent), Some(ComputedValue::Keyword("none")));
    assert_eq!(
        word(&style("", Some(&parent))),
        Some(ComputedValue::Keyword("none"))
    );
    assert_eq!(
        word(&style("pointer-events:auto", Some(&parent))),
        Some(ComputedValue::Keyword("auto"))
    );
    assert_eq!(
        word(&style(
            "pointer-events:stroke;pointer-events:sometimes",
            Some(&parent)
        )),
        Some(ComputedValue::Keyword("stroke"))
    );
    assert_eq!(word(&child("")), Some(ComputedValue::Keyword("auto")));
}

/// `z-index` is `auto` or an integer, clamped to 32 bits, and is not
/// inherited.
#[test]
fn z_index_is_auto_or_an_integer() {
    for (input, want) in [
        ("", ComputedValue::Keyword("auto")),
        ("z-index:4;z-index:AUTO", ComputedValue::Keyword("auto")),
        ("z-index:-3", ComputedValue::Number(-3.0)),
        ("z-index:+12", ComputedValue::Number(12.0)),
        (
            "z-index:99999999999",
            ComputedValue::Number(f64::from(i32::MAX)),
        ),
        (
            "z-index:-99999999999",
            ComputedValue::Number(f64::from(i32::MIN)),
        ),
        ("z-index:4;z-index:2.5", ComputedValue::Number(4.0)),
        ("z-index:4;z-index:2px", ComputedValue::Number(4.0)),
        ("z-index:4;z-index:none", ComputedValue::Number(4.0)),
        ("--z:7;z-index:var(--z)", ComputedValue::Number(7.0)),
    ] {
        assert_eq!(child(input).get(ZIndex), Some(&want), "{input}");
    }
    let parent = child("z-index:5");
    assert_eq!(
        style("", Some(&parent)).get(ZIndex),
        Some(&ComputedValue::Keyword("auto"))
    );
    assert_eq!(
        style("z-index:inherit", Some(&parent)).get(ZIndex),
        Some(&ComputedValue::Number(5.0))
    );
}

#[test]
fn list_style_shorthand_sets_type_and_position_and_drops_an_image() {
    let parent = child("list-style-type:square;list-style-position:inside");
    let word = |p| ComputedValue::Keyword(p);
    for (input, kind, position) in [
        ("list-style:none", "none", "outside"),
        ("list-style:inside", "disc", "inside"),
        ("list-style:upper-roman inside", "upper-roman", "inside"),
        ("list-style:inside none", "none", "inside"),
        ("list-style:none url(a.png)", "none", "outside"),
        (
            "list-style:url(a.png) lower-alpha",
            "lower-alpha",
            "outside",
        ),
        ("list-style:lower-latin inside", "lower-latin", "inside"),
        ("list-style:UPPER-LATIN", "upper-latin", "outside"),
        (
            "list-style:linear-gradient(red, blue) square",
            "square",
            "outside",
        ),
        (
            "list-style:inside image-set(\"a.png\" 1x)",
            "disc",
            "inside",
        ),
        (
            "list-style:repeating-conic-gradient(red, blue) none",
            "none",
            "outside",
        ),
        ("list-style:none none", "none", "outside"),
        ("list-style:none circle", "circle", "outside"),
        (
            "list-style:inside;list-style-type:decimal",
            "decimal",
            "inside",
        ),
        (
            "--l:inside decimal;list-style:var(--l)",
            "decimal",
            "inside",
        ),
        // Invalid: the declaration is dropped and the initials stay.
        ("list-style:none none disc", "disc", "outside"),
        ("list-style:inside outside", "disc", "outside"),
        ("list-style:square circle", "disc", "outside"),
        ("list-style:url(a) url(b)", "disc", "outside"),
        ("list-style:bogus", "disc", "outside"),
        ("list-style:inside calc(1px)", "disc", "outside"),
        (
            "list-style:url(a) linear-gradient(red, blue)",
            "disc",
            "outside",
        ),
        ("list-style-position:middle", "disc", "outside"),
    ] {
        let s = child(input);
        assert_eq!(s.get(ListStyleType), Some(&word(kind)), "{input}");
        assert_eq!(s.get(ListStylePosition), Some(&word(position)), "{input}");
    }
    // The longhand takes the shorthand's keywords, none included.
    for (input, kind) in [
        ("list-style-type:none", "none"),
        ("list-style-type:lower-latin", "lower-latin"),
        ("list-style-type:upper-latin", "upper-latin"),
        (
            "list-style-type:decimal-leading-zero",
            "decimal-leading-zero",
        ),
    ] {
        assert_eq!(
            child(input).get(ListStyleType),
            Some(&word(kind)),
            "{input}"
        );
    }
    assert_eq!(
        child("list-style-type:linear-gradient(red, blue)").get(ListStyleType),
        Some(&word("disc"))
    );
    // Both inherit.
    let s = style("", Some(&parent));
    assert_eq!(s.get(ListStyleType), Some(&word("square")));
    assert_eq!(s.get(ListStylePosition), Some(&word("inside")));
}
#[test]
fn extra_grammars_reject_unsupported_values_and_clamp_numeric_ranges() {
    for (p, bad) in [
        (MinWidth, "-1px"),
        (MinHeight, "none"),
        (LetterSpacing, "10%"),
        (LetterSpacing, "calc(10% - 10%)"),
        (Opacity, "NaN"),
        (FontVariant, "all-small-caps"),
        (VerticalAlign, "auto"),
    ] {
        assert!(
            parse_declaration(
                syntax::parse_declarations(&format!("{}:{bad}", p.name()))
                    .unwrap()
                    .value()
                    .first()
                    .unwrap(),
                None,
                &crate::memory().unwrap()
            )
            .unwrap()
            .is_empty(),
            "{p:?}:{bad}"
        );
    }
    assert_eq!(
        child("opacity:2").get(Opacity),
        Some(&ComputedValue::Number(1.0))
    );
    assert_eq!(
        child("opacity:-1").get(Opacity),
        Some(&ComputedValue::Number(0.0))
    );
    let s = child("text-indent:calc(10% - 2px);left:calc(-1em);letter-spacing:calc(1px - 1em)");
    assert_eq!(s.get(Left), Some(&ComputedValue::Length(Length::Px(-16.0))));
    assert_eq!(
        s.get(LetterSpacing),
        Some(&ComputedValue::Length(Length::Px(-15.0)))
    );
}
#[test]
fn state_selectors_join_indexed_cascade_without_exposing_history() {
    let mut nodes = tree();
    nodes[3].states = vec![crate::selectors::State::Hover];
    let css =
        "p{opacity:1} p:hover{opacity:.5} :is(p:focus,p:checked){opacity:.2} p:visited{opacity:0}";
    let set = StyleSet::new(&[(Origin::Author, css)]).unwrap();
    let handle = Handle {
        nodes: &nodes,
        index: 3,
    };
    assert_eq!(
        set.compute(&handle, None, 16.0, "").unwrap().get(Opacity),
        Some(&ComputedValue::Number(0.5))
    );
}
#[test]
fn table_properties_inherit_but_the_layout_and_take_no_percentage() {
    let word = |p| ComputedValue::Keyword(p);
    fn spacing(s: &ComputedStyle) -> (f64, f64) {
        match s.get(BorderSpacing) {
            Some(ComputedValue::Spacing {
                horizontal,
                vertical,
            }) => (*horizontal, *vertical),
            other => panic!("{other:?}"),
        }
    }
    let initial = child("");
    assert_eq!(spacing(&initial), (0.0, 0.0));
    assert_eq!(initial.get(BorderCollapse), Some(&word("separate")));
    assert_eq!(initial.get(TableLayout), Some(&word("auto")));
    for (input, x, y) in [
        ("border-spacing:2px", 2.0, 2.0),
        ("border-spacing:2px 1em", 2.0, 16.0),
        ("border-spacing:0 calc(1px + 1em)", 0.0, 17.0),
        ("border-spacing:1em;font-size:10px", 10.0, 10.0),
        ("border-spacing:0.5in 2rem", 48.0, 32.0),
        // One longhand, as CSS 2.2 has it: no per-axis names.
        (
            "border-spacing:2px;-webkit-border-vertical-spacing:5px",
            2.0,
            2.0,
        ),
        ("--s:3px 4px;border-spacing:var(--s)", 3.0, 4.0),
        // Invalid: dropped, the initials stay.
        ("border-spacing:10%", 0.0, 0.0),
        ("border-spacing:-1px", 0.0, 0.0),
        ("border-spacing:1px 2px 3px", 0.0, 0.0),
        ("border-spacing:auto", 0.0, 0.0),
        ("border-spacing:1px red", 0.0, 0.0),
        ("border-spacing:calc(10% + 1px)", 0.0, 0.0),
    ] {
        let s = child(input);
        assert_eq!(spacing(&s), (x, y), "{input}");
    }
    assert_eq!(
        spacing(&child("border-spacing:calc(1px - 5px)")),
        (0.0, 0.0)
    );
    for bad in ["border-collapse:bogus", "table-layout:none"] {
        let s = child(bad);
        assert_eq!(s.get(BorderCollapse), Some(&word("separate")), "{bad}");
        assert_eq!(s.get(TableLayout), Some(&word("auto")), "{bad}");
    }
    let parent = child("border-spacing:3px 4px;border-collapse:collapse;table-layout:fixed");
    let s = style("", Some(&parent));
    assert_eq!(spacing(&s), (3.0, 4.0));
    assert_eq!(s.get(BorderCollapse), Some(&word("collapse")));
    assert_eq!(s.get(TableLayout), Some(&word("auto")));
    let s = style("border-spacing:inherit;table-layout:inherit", Some(&parent));
    assert_eq!(s.get(TableLayout), Some(&word("fixed")));
    assert_eq!(spacing(&s), (3.0, 4.0));
}
