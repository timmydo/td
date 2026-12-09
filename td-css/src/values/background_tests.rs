#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
// Wrapped so the allocation guard reads it as test code.
#[cfg(test)]
mod cases {
    use super::super::*;
    use crate::test_tree::{tree, Handle};
    use crate::{Origin, Sheet, StyleSet};

    /// Element 3's style under `css` and `inline`, its font size 16px in a
    /// 1280 by 720 viewport.
    fn style(css: &str, inline: &str) -> ComputedStyle {
        let nodes = tree();
        let parent = ComputedStyle::new(&crate::memory().unwrap()).unwrap();
        StyleSet::new(&[(Origin::Author, css)])
            .unwrap()
            .compute(
                &Handle {
                    nodes: &nodes,
                    index: 3,
                },
                Some(&parent),
                16.0,
                inline,
            )
            .unwrap()
    }

    fn px(px: f64) -> Offset {
        Offset { px, percent: 0.0 }
    }
    fn pc(percent: f64) -> Offset {
        Offset::percent(percent)
    }

    /// Layer 0's geometry under an inline style.
    fn geometry(inline: &str) -> LayerGeometry {
        style("", inline).background_layer(0)
    }

    /// §2.6's positions: one value, two either way round for keywords,
    /// and the three- and four-value edge offsets.
    #[test]
    fn positions_compute_from_keywords_lengths_and_edges() {
        let at = |value: &str| {
            let g = geometry(&format!("background-position: {value}"));
            (g.x, g.y)
        };
        for (value, x, y) in [
            ("left", pc(0.0), pc(50.0)),
            ("top", pc(50.0), pc(0.0)),
            ("bottom", pc(50.0), pc(100.0)),
            ("10px", px(10.0), pc(50.0)),
            ("right bottom", pc(100.0), pc(100.0)),
            ("bottom right", pc(100.0), pc(100.0)),
            ("center left", pc(0.0), pc(50.0)),
            ("top center", pc(50.0), pc(0.0)),
            ("25% 4px", pc(25.0), px(4.0)),
            (
                "1em calc(50% + 2px)",
                px(16.0),
                Offset {
                    px: 2.0,
                    percent: 50.0,
                },
            ),
            (
                "right 10px top",
                Offset {
                    px: -10.0,
                    percent: 100.0,
                },
                pc(0.0),
            ),
            ("left top 5%", pc(0.0), pc(5.0)),
            (
                "bottom 2px right 30%",
                pc(70.0),
                Offset {
                    px: -2.0,
                    percent: 100.0,
                },
            ),
            (
                "center bottom 3px",
                pc(50.0),
                Offset {
                    px: -3.0,
                    percent: 100.0,
                },
            ),
            ("left 4px center", px(4.0), pc(50.0)),
        ] {
            assert_eq!(at(value), (x, y), "{value}");
        }
        // Each invalid one leaves the kept rule's.
        let kept = "* { background-position: 1px 2px }";
        for invalid in [
            "top 10px",
            "10px left",
            "left right",
            "top bottom",
            "left 10px 20px",
            "center 10px top",
            "left 1px top 2px 3px",
            "left top center",
            "left left 10px",
            "auto",
            "1ex",
            "min(1px, 2px)",
            "",
        ] {
            let g = style(kept, &format!("background-position: {invalid}")).background_layer(0);
            assert_eq!((g.x, g.y), (px(1.0), px(2.0)), "{invalid}");
        }
    }

    /// Sizes, repeat styles and boxes, and what each refuses.
    #[test]
    fn sizes_repeats_and_boxes_compute() {
        let size = |value: &str| geometry(&format!("background-size: {value}")).size;
        assert_eq!(size("cover"), LayerSize::Cover);
        assert_eq!(size("contain"), LayerSize::Contain);
        assert_eq!(size("auto"), LayerSize::Given(None, None));
        assert_eq!(size("10px"), LayerSize::Given(Some(px(10.0)), None));
        assert_eq!(size("auto 50%"), LayerSize::Given(None, Some(pc(50.0))));
        assert_eq!(
            size("2em 25vw"),
            LayerSize::Given(Some(px(32.0)), Some(px(320.0)))
        );
        for invalid in ["cover auto", "-1px", "1px -2%", "1px 2px 3px", "left"] {
            let g = style(
                "* { background-size: contain }",
                &format!("background-size: {invalid}"),
            );
            assert_eq!(g.background_layer(0).size, LayerSize::Contain, "{invalid}");
        }
        let repeat = |value: &str| {
            let g = geometry(&format!("background-repeat: {value}"));
            (g.repeat_x, g.repeat_y)
        };
        use RepeatStyle::*;
        assert_eq!(repeat("repeat-x"), (Repeat, NoRepeat));
        assert_eq!(repeat("repeat-y"), (NoRepeat, Repeat));
        assert_eq!(repeat("space"), (Space, Space));
        assert_eq!(repeat("round no-repeat"), (Round, NoRepeat));
        for invalid in ["repeat-x repeat", "repeat repeat repeat", "both"] {
            let g = style(
                "* { background-repeat: space }",
                &format!("background-repeat: {invalid}"),
            );
            assert_eq!(g.background_layer(0).repeat_x, Space, "{invalid}");
        }
        let g = geometry("background-origin: content-box; background-clip: padding-box");
        assert_eq!(
            (g.origin, g.clip),
            (BoxArea::ContentBox, BoxArea::PaddingBox)
        );
        // `text`, which needs glyphs as a mask, is not taken.
        let g = style(
            "* { background-clip: content-box }",
            "background-clip: text",
        );
        assert_eq!(g.background_layer(0).clip, BoxArea::ContentBox);
    }

    /// Each longhand's list matches the layers from the first, repeated
    /// where it is shorter; past the layers its values are not read.
    #[test]
    fn lists_repeat_over_the_layers() {
        let layered = style(
            "",
            "background-image: url(a), url(b), url(c); \
         background-repeat: no-repeat, repeat-x; \
         background-size: 1px, 2px, 3px, 4px",
        );
        assert_eq!(layered.background_layers(), 3);
        let repeats: Vec<_> = (0..3)
            .map(|n| layered.background_layer(n).repeat_x)
            .collect();
        assert_eq!(
            repeats,
            [
                RepeatStyle::NoRepeat,
                RepeatStyle::Repeat,
                RepeatStyle::NoRepeat
            ]
        );
        assert_eq!(layered.background_layer(2).repeat_y, RepeatStyle::NoRepeat);
        assert_eq!(
            layered.background_layer(2).size,
            LayerSize::Given(Some(px(3.0)), None)
        );
        // Past MAX_LAYERS the declaration is dropped.
        let many = vec!["no-repeat"; MAX_LAYERS + 1].join(",");
        let kept = style(
            "* { background-repeat: space }",
            &format!("background-repeat: {many}"),
        );
        assert_eq!(kept.background_layer(0).repeat_x, RepeatStyle::Space);
    }

    /// `background` sets each layer's geometry, its initial value where a
    /// layer gives none, and one box its origin and clip.
    #[test]
    fn the_shorthand_sets_every_layer_longhand() {
        let layered = style(
            "",
            "background: url(a.png) right 10px top / 20px auto no-repeat content-box \
         padding-box, url(b.png) fixed border-box #00f",
        );
        let first = layered.background_layer(0);
        assert_eq!(
            (first.x, first.y),
            (
                Offset {
                    px: -10.0,
                    percent: 100.0
                },
                pc(0.0)
            )
        );
        assert_eq!(first.size, LayerSize::Given(Some(px(20.0)), None));
        assert_eq!(
            (first.repeat_x, first.repeat_y),
            (RepeatStyle::NoRepeat, RepeatStyle::NoRepeat)
        );
        assert_eq!(
            (first.origin, first.clip),
            (BoxArea::ContentBox, BoxArea::PaddingBox)
        );
        let second = layered.background_layer(1);
        assert_eq!(
            second,
            LayerGeometry {
                origin: BoxArea::BorderBox,
                clip: BoxArea::BorderBox,
                ..LayerGeometry::INITIAL
            }
        );
        assert_eq!(layered.background_layers(), 2);
        // A value td-css does not compute keeps the declaration, and its
        // colour, the layer's position initial.
        let lenient = style("", "background: url(a) 1ex 2px red");
        assert_eq!(lenient.background_layer(0), LayerGeometry::INITIAL);
        assert!(matches!(
            lenient.get(Property::BackgroundColor),
            Some(ComputedValue::Color(Color { red: 255, .. }))
        ));
        // A colour alone resets each longhand to its initial keyword, so the
        // rare group stays its style set's initial one.
        let plain = style("* { background-repeat: no-repeat }", "background: red");
        for property in [
            Property::BackgroundPosition,
            Property::BackgroundSize,
            Property::BackgroundRepeat,
            Property::BackgroundOrigin,
            Property::BackgroundClip,
        ] {
            assert!(
                matches!(plain.get(property), Some(ComputedValue::Keyword(_))),
                "{property:?}"
            );
        }
        assert_eq!(plain.rare.set, 0);
    }

    /// A list with font-relative or viewport lengths computes for each
    /// element, charged as cascade work; one without is computed once.
    #[test]
    fn relative_lists_compute_per_element() {
        let nodes = tree();
        let e = Handle {
            nodes: &nodes,
            index: 3,
        };
        let compute = |css: &str, font: f64| {
            let parent = style(&format!("* {{ font-size: {font}px }}"), "");
            let set = StyleSet::new(&[(Origin::Author, css)]).unwrap();
            let mut stats = crate::ComputeStats::default();
            let style = set
                .compute_with_stats(&e, Some(&parent), 16.0, "", &mut stats)
                .unwrap();
            (style.background_layer(0), stats.grid_items)
        };
        let css = "* { font-size: inherit; background-position: 1em 0, 2px; \
               background-size: 1vw }";
        let (small, work) = compute(css, 10.0);
        let (large, _) = compute(css, 20.0);
        assert_eq!((small.x, large.x), (px(10.0), px(20.0)));
        assert_eq!(small.size, LayerSize::Given(Some(px(12.8)), None));
        // The position's components, its two layers' three and the size's one.
        assert_eq!(work, 4);
        let (_, fixed) = compute("* { background-position: 1px 0 }", 10.0);
        assert_eq!(fixed, 0);
        let memory = crate::memory().unwrap();
        let parsed = |property, text: &str| {
            let v = syntax::parse_components(text).unwrap();
            longhand(property, v.value(), &memory).unwrap().unwrap()
        };
        assert!(matches!(
            parsed(Property::BackgroundPosition, "left 1em top"),
            Specified::Placed(_)
        ));
        assert!(matches!(
            parsed(Property::BackgroundPosition, "left 1px top"),
            Specified::Ready(ComputedValue::Placements(_))
        ));
        // Initial throughout: the keyword, as no rule set it.
        assert!(matches!(
            parsed(Property::BackgroundPosition, "0% 0%, left top"),
            Specified::Ready(ComputedValue::Keyword(INITIAL_POSITION))
        ));
    }

    /// `@supports` answers the longhands' grammar.
    #[test]
    fn supports_queries_the_longhands() {
        use crate::conditions::supports_matches;
        for (query, want) in [
            ("(background-position: right 10px top)", true),
            ("(background-position: top 10px)", false),
            ("(background-size: cover)", true),
            ("(background-repeat: space round)", true),
            ("(background-origin: content-box)", true),
            ("(background-clip: text)", false),
            ("(background: url(x) center / contain no-repeat)", true),
        ] {
            assert_eq!(supports_matches(query).unwrap(), want, "{query}");
        }
    }

    /// A URL is kept as written, escapes undone, beside the index of the
    /// sheet that declared it; a `style` attribute's has none.
    #[test]
    fn urls_keep_their_text_and_sheet() {
        let nodes = tree();
        let e = Handle {
            nodes: &nodes,
            index: 3,
        };
        let memory = crate::memory().unwrap();
        let sheets = [
            Sheet::new(Origin::UserAgent, "p { color: red }"),
            Sheet::new(
                Origin::Author,
                "* { background-image: url(a\\).png), url(\"b c.png\"), src('d.png'), url(), \
             url('') , none, linear-gradient(red, blue) }",
            ),
        ];
        let env = crate::conditions::Environment::default();
        let (set, _) = StyleSet::from_sheets(&sheets, &env, &memory).unwrap();
        let style = set.compute(&e, None, 16.0, "").unwrap();
        let Some(ComputedValue::Images(images)) = style.get(Property::BackgroundImage) else {
            panic!("no images");
        };
        let urls: Vec<_> = images
            .layers()
            .iter()
            .map(|layer| images.url(layer))
            .collect();
        assert_eq!(
            urls,
            [
                Some("a).png"),
                Some("b c.png"),
                Some("d.png"),
                None,
                None,
                None,
                None
            ]
        );
        assert_eq!(images.sheet(), Some(1));
        let inline = set
            .compute(&e, None, 16.0, "background: url(e.png) red")
            .unwrap();
        let Some(ComputedValue::Images(images)) = inline.get(Property::BackgroundImage) else {
            panic!("no images");
        };
        assert_eq!(images.sheet(), None);
        assert_eq!(images.url(&images.layers()[0]), Some("e.png"));
        // A var() substituted keeps its declaring sheet.
        let sheets = [
            Sheet::new(Origin::UserAgent, ""),
            Sheet::new(Origin::Author, ""),
            Sheet::new(
                Origin::Author,
                "* { --u: url(f.png); background: var(--u) }",
            ),
        ];
        let (set, _) = StyleSet::from_sheets(&sheets, &env, &memory).unwrap();
        let style = set.compute(&e, None, 16.0, "").unwrap();
        let Some(ComputedValue::Images(images)) = style.get(Property::BackgroundImage) else {
            panic!("no images");
        };
        assert_eq!(images.sheet(), Some(2));
    }

    /// Values compare to the bit, URLs and their sheet included, as the
    /// pool and the rare group compare them.
    #[test]
    fn values_compare_to_the_bit() {
        let value = |css: &str, inline: &str, property| {
            style(css, inline)
                .get(property)
                .unwrap()
                .try_clone()
                .unwrap()
        };
        let image = |css, inline| value(css, inline, Property::BackgroundImage);
        let a = image("", "background-image: url(a)");
        assert!(a.same(&image("", "background-image: url(a)")));
        assert!(!a.same(&image("", "background-image: url(b)")));
        assert!(!a.same(&image("* { background-image: url(a) }", "")));
        let position = |inline| value("", inline, Property::BackgroundPosition);
        let p = position("background-position: 0px 2px");
        assert!(p.same(&position("background-position: left 0px top 2px")));
        assert!(!p.same(&position("background-position: -0px 2px")));
        assert!(!p.same(&position("background-position: 0px 3px")));
        let size = |inline| value("", inline, Property::BackgroundSize);
        let s = size("background-size: 1px auto");
        assert!(s.same(&size("background-size: 1px")));
        assert!(!s.same(&size("background-size: auto 1px")));
    }

    /// `background` counts its seven longhands toward MAX_DECLARATIONS,
    /// so a set holds 4,681 of them and refuses one more, whole.
    #[test]
    fn the_shorthand_counts_seven_declarations() {
        let most = crate::MAX_DECLARATIONS / 7;
        assert_eq!(most, 4681);
        let sheet = |n: usize| format!("a {{ {} }}", "background: red;".repeat(n));
        assert!(StyleSet::new(&[(Origin::Author, &sheet(most))]).is_ok());
        assert!(matches!(
            StyleSet::new(&[(Origin::Author, &sheet(most + 1))]),
            Err(crate::Error::Limit("MAX_DECLARATIONS"))
        ));
    }
}
