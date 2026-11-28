//! A `srcset`'s candidates and the one chosen (HTML, "parse a srcset
//! attribute", "update the source set", "select an image source").
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
// Wrapped so the allocation guard reads it as test code.
#[cfg(test)]
mod cases {
    use super::super::*;
    use crate::tree::Source;
    use td_css::conditions::{self, Environment};

    fn tree(markup: &str) -> Tree {
        let page = Budget::new(64 << 20).unwrap();
        Tree::parse(markup, Source::Markup, &page).unwrap()
    }

    fn env(width: f64, dppx: f64) -> Environment {
        Environment {
            width,
            height: 800.0,
            resolution_dppx: dppx,
            ..Environment::default()
        }
    }

    fn memory() -> Budget {
        Budget::new(1 << 20).unwrap()
    }

    /// `sources::select` for one `img`, on a walk of its own.
    fn select(
        tree: &Tree,
        img: NodeId,
        env: &Environment,
        memory: &Budget,
        fetchable: impl Fn(&str) -> bool,
        source_type: impl Fn(&str) -> bool,
    ) -> Option<Chosen> {
        let mut walk = tree.source_walk();
        super::super::select(tree, &mut walk, img, env, memory, fetchable, source_type)
    }

    /// `sources::has_candidates` for one `img`, on a walk of its own.
    fn has_candidates(tree: &Tree, img: NodeId) -> bool {
        super::super::has_candidates(tree, &mut tree.source_walk(), img)
    }

    /// The first `img` of `markup`.
    fn first_img(tree: &Tree) -> NodeId {
        let document = tree.document();
        document
            .nodes()
            .find(|(_, node)| node.element().is_some_and(|e| e.name.as_str() == "img"))
            .map(|(id, _)| id)
            .unwrap()
    }

    /// The URL chosen for the first `img` of `markup` and its density.
    fn chosen(markup: &str, env: &Environment) -> Option<(String, f64)> {
        let tree = tree(markup);
        let img = first_img(&tree);
        let chosen = select(&tree, img, env, &memory(), |_| true, |_| true)?;
        Some((tree.candidate(chosen).unwrap().to_string(), chosen.density))
    }

    fn url(markup: &str, env: &Environment) -> Option<String> {
        chosen(markup, env).map(|(url, _)| url)
    }

    /// WPT's html/semantics/embedded-content/the-img-element/srcset/
    /// parse-a-srcset-attribute.html, each `srcset` with the image
    /// chosen at 1 dppx, no `src`: written as there, character references
    /// and all, the expected URL read from an `alt` the same way; empty
    /// for none.
    const WPT: &[(&str, &str)] = &[
        ("", ""),
        (",", ""),
        (",,,", ""),
        ("  data:,a  1x  ", "data:,a"),
        ("&#x9;&#x9;data:,a&#x9;&#x9;1x&#x9;&#x9;", "data:,a"),
        ("&#xA;&#xA;data:,a&#xA;&#xA;1x&#xA;&#xA;", "data:,a"),
        (
            "&#xB;&#xB;data:,a&#xB;&#xB;1x&#xB;&#xB;",
            "&#xB;&#xB;data:,a&#xB;&#xB;1x&#xB;&#xB;",
        ),
        ("&#xC;&#xC;data:,a&#xC;&#xC;1x&#xC;&#xC;", "data:,a"),
        ("&#xD;&#xD;data:,a&#xD;&#xD;1x&#xD;&#xD;", "data:,a"),
        (
            "&#xE;&#xE;data:,a&#xE;&#xE;1x&#xE;&#xE;",
            "&#xE;&#xE;data:,a&#xE;&#xE;1x&#xE;&#xE;",
        ),
        (
            "&#xF;&#xF;data:,a&#xF;&#xF;1x&#xF;&#xF;",
            "&#xF;&#xF;data:,a&#xF;&#xF;1x&#xF;&#xF;",
        ),
        (
            "&#x10;&#x10;data:,a&#x10;&#x10;1x&#x10;&#x10;",
            "&#x10;&#x10;data:,a&#x10;&#x10;1x&#x10;&#x10;",
        ),
        ("data:,a", "data:,a"),
        ("data:,a ", "data:,a"),
        ("data:,a ,", "data:,a"),
        ("data:,a,", "data:,a"),
        ("data:,a, ", "data:,a"),
        ("data:,a,,,", "data:,a"),
        ("data:,a,, , ", "data:,a"),
        (" data:,a", "data:,a"),
        (",,,data:,a", "data:,a"),
        (" , ,,data:,a", "data:,a"),
        ("&nbsp;data:,a", "&nbsp;data:,a"),
        ("data:,a&nbsp;", "data:,a&nbsp;"),
        ("data:,a 1x", "data:,a"),
        ("data:,a 1x ", "data:,a"),
        ("data:,a 1x,", "data:,a"),
        ("data:,a ( , data:,b 1x, ), data:,c", "data:,c"),
        ("data:,a ((( , data:,b 1x, ), data:,c", "data:,c"),
        ("data:,a [ , data:,b 1x, ], data:,c", "data:,b"),
        ("data:,a { , data:,b 1x, }, data:,c", "data:,b"),
        ("data:,a \" , data:,b 1x, \", data:,c", "data:,b"),
        ("data:,a \\,data:;\\,b, data:,c", "data:;\\,b"),
        ("data:,a, data:,b (", "data:,a"),
        ("data:,a, data:,b (  ", "data:,a"),
        ("data:,a, data:,b (,", "data:,a"),
        ("data:,a, data:,b (x", "data:,a"),
        ("data:,a, data:,b ()", "data:,a"),
        ("data:,a (, data:,b", ""),
        ("data:,a /*, data:,b, data:,c */", "data:,b"),
        ("data:,a //, data:,b", "data:,b"),
        ("data:,a foo", ""),
        ("data:,a foo foo", ""),
        ("data:,a foo 1x", ""),
        ("data:,a foo 1x foo", ""),
        ("data:,a foo 1w", ""),
        ("data:,a foo 1w foo", ""),
        ("data:,a 1x 1x", ""),
        ("data:,a 1w 1w", ""),
        ("data:,a 1w 1x", ""),
        ("data:,a 1x 1w", ""),
        ("data:,a 1w 1h", "data:,a"),
        ("data:,a 1h 1w", "data:,a"),
        ("data:,a 1h 1h", ""),
        ("data:,a 1h 1x", ""),
        ("data:,a 1h 1w 1x", ""),
        ("data:,a 1x 1w 1h", ""),
        ("data:,a 1w", "data:,a"),
        ("data:,a 1h", ""),
        ("data:,a 1h foo", ""),
        ("data:,a foo 1h", ""),
        ("data:,a 0w", ""),
        ("data:,a -1w", ""),
        ("data:,a 1w -1w", ""),
        ("data:,a 1.0w", ""),
        ("data:,a 1w 1.0w", ""),
        ("data:,a 1e0w", ""),
        ("data:,a 1w 1e0w", ""),
        ("data:,a 1www", ""),
        ("data:,a 1w 1www", ""),
        ("data:,a +1w", ""),
        ("data:,a 1w +1w", ""),
        ("data:,a 1W", ""),
        ("data:,a 1w 1W", ""),
        ("data:,a Infinityw", ""),
        ("data:,a 1w Infinityw", ""),
        ("data:,a NaNw", ""),
        ("data:,a 1w NaNw", ""),
        ("data:,a 0x1w", ""),
        ("data:,a 0X1w", ""),
        ("data:,a 1&#x1;w", ""),
        ("data:,a 1&nbsp;w", ""),
        ("data:,a 1&#x1680;w", ""),
        ("data:,a 1&#x2000;w", ""),
        ("data:,a 1&#x2001;w", ""),
        ("data:,a 1&#x2002;w", ""),
        ("data:,a 1&#x2003;w", ""),
        ("data:,a 1&#x2004;w", ""),
        ("data:,a 1&#x2005;w", ""),
        ("data:,a 1&#x2006;w", ""),
        ("data:,a 1&#x2007;w", ""),
        ("data:,a 1&#x2008;w", ""),
        ("data:,a 1&#x2009;w", ""),
        ("data:,a 1&#x200A;w", ""),
        ("data:,a 1&#x200C;w", ""),
        ("data:,a 1&#x200D;w", ""),
        ("data:,a 1&#x202F;w", ""),
        ("data:,a 1&#x205F;w", ""),
        ("data:,a 1&#x3000;w", ""),
        ("data:,a 1&#xFEFF;w", ""),
        ("data:,a &#x1;1w", ""),
        ("data:,a &nbsp;1w", ""),
        ("data:,a &#x1680;1w", ""),
        ("data:,a &#x2000;1w", ""),
        ("data:,a &#x2001;1w", ""),
        ("data:,a &#x2002;1w", ""),
        ("data:,a &#x2003;1w", ""),
        ("data:,a &#x2004;1w", ""),
        ("data:,a &#x2005;1w", ""),
        ("data:,a &#x2006;1w", ""),
        ("data:,a &#x2007;1w", ""),
        ("data:,a &#x2008;1w", ""),
        ("data:,a &#x2009;1w", ""),
        ("data:,a &#x200A;1w", ""),
        ("data:,a &#x200C;1w", ""),
        ("data:,a &#x200D;1w", ""),
        ("data:,a &#x202F;1w", ""),
        ("data:,a &#x205F;1w", ""),
        ("data:,a &#x3000;1w", ""),
        ("data:,a &#xFEFF;1w", ""),
        ("data:,a 0x", "data:,a"),
        ("data:,a -0x", "data:,a"),
        ("data:,a 1x -0x", ""),
        ("data:,a -1x", ""),
        ("data:,a 1x -1x", ""),
        ("data:,a 1e0x", "data:,a"),
        ("data:,a 1E0x", "data:,a"),
        ("data:,a 1e-1x", "data:,a"),
        ("data:,a 1.5e1x", "data:,a"),
        ("data:,a -x", ""),
        ("data:,a .x", ""),
        ("data:,a -.x", ""),
        ("data:,a 1.x", ""),
        ("data:,a .5x", "data:,a"),
        ("data:,a .5e1x", "data:,a"),
        ("data:,a 1x 1.5e1x", ""),
        ("data:,a 1x 1e1.5x", ""),
        ("data:,a 1.0x", "data:,a"),
        ("data:,a 1x 1.0x", ""),
        ("data:,a +1x", ""),
        ("data:,a 1X", ""),
        ("data:,a Infinityx", ""),
        ("data:,a NaNx", ""),
        ("data:,a 0x1x", ""),
        ("data:,a 0X1x", ""),
        ("data:,a 1&#x1;x", ""),
        ("data:,a 1&nbsp;x", ""),
        ("data:,a 1&#x1680;x", ""),
        ("data:,a 1&#x2000;x", ""),
        ("data:,a 1&#x2001;x", ""),
        ("data:,a 1&#x2002;x", ""),
        ("data:,a 1&#x2003;x", ""),
        ("data:,a 1&#x2004;x", ""),
        ("data:,a 1&#x2005;x", ""),
        ("data:,a 1&#x2006;x", ""),
        ("data:,a 1&#x2007;x", ""),
        ("data:,a 1&#x2008;x", ""),
        ("data:,a 1&#x2009;x", ""),
        ("data:,a 1&#x200A;x", ""),
        ("data:,a 1&#x200C;x", ""),
        ("data:,a 1&#x200D;x", ""),
        ("data:,a 1&#x202F;x", ""),
        ("data:,a 1&#x205F;x", ""),
        ("data:,a 1&#x3000;x", ""),
        ("data:,a 1&#xFEFF;x", ""),
        ("data:,a &#x1;1x", ""),
        ("data:,a &nbsp;1x", ""),
        ("data:,a &#x1680;1x", ""),
        ("data:,a &#x2000;1x", ""),
        ("data:,a &#x2001;1x", ""),
        ("data:,a &#x2002;1x", ""),
        ("data:,a &#x2003;1x", ""),
        ("data:,a &#x2004;1x", ""),
        ("data:,a &#x2005;1x", ""),
        ("data:,a &#x2006;1x", ""),
        ("data:,a &#x2007;1x", ""),
        ("data:,a &#x2008;1x", ""),
        ("data:,a &#x2009;1x", ""),
        ("data:,a &#x200A;1x", ""),
        ("data:,a &#x200C;1x", ""),
        ("data:,a &#x200D;1x", ""),
        ("data:,a &#x202F;1x", ""),
        ("data:,a &#x205F;1x", ""),
        ("data:,a &#x3000;1x", ""),
        ("data:,a &#xFEFF;1x", ""),
        ("data:,a 1w 0h", ""),
        ("data:,a 1w -1h", ""),
        ("data:,a 1w 1.0h", ""),
        ("data:,a 1w 1e0h", ""),
        ("data:,a 1w 1hhh", ""),
        ("data:,a 1w +1h", ""),
        ("data:,a 1w 1H", ""),
        ("data:,a 1w Infinityh", ""),
        ("data:,a 1w NaNh", ""),
        ("data:,a 0x1h", ""),
        ("data:,a 0X1h", ""),
        ("data:,a 1w 1&#x1;h", ""),
        ("data:,a 1w 1&nbsp;h", ""),
        ("data:,a 1w 1&#x1680;h", ""),
        ("data:,a 1w 1&#x2000;h", ""),
        ("data:,a 1w 1&#x2001;h", ""),
        ("data:,a 1w 1&#x2002;h", ""),
        ("data:,a 1w 1&#x2003;h", ""),
        ("data:,a 1w 1&#x2004;h", ""),
        ("data:,a 1w 1&#x2005;h", ""),
        ("data:,a 1w 1&#x2006;h", ""),
        ("data:,a 1w 1&#x2007;h", ""),
        ("data:,a 1w 1&#x2008;h", ""),
        ("data:,a 1w 1&#x2009;h", ""),
        ("data:,a 1w 1&#x200A;h", ""),
        ("data:,a 1w 1&#x200C;h", ""),
        ("data:,a 1w 1&#x200D;h", ""),
        ("data:,a 1w 1&#x202F;h", ""),
        ("data:,a 1w 1&#x205F;h", ""),
        ("data:,a 1w 1&#x3000;h", ""),
        ("data:,a 1w 1&#xFEFF;h", ""),
        ("data:,a 1w &#x1;1h", ""),
        ("data:,a 1w &nbsp;1h", ""),
        ("data:,a 1w &#x1680;1h", ""),
        ("data:,a 1w &#x2000;1h", ""),
        ("data:,a 1w &#x2001;1h", ""),
        ("data:,a 1w &#x2002;1h", ""),
        ("data:,a 1w &#x2003;1h", ""),
        ("data:,a 1w &#x2004;1h", ""),
        ("data:,a 1w &#x2005;1h", ""),
        ("data:,a 1w &#x2006;1h", ""),
        ("data:,a 1w &#x2007;1h", ""),
        ("data:,a 1w &#x2008;1h", ""),
        ("data:,a 1w &#x2009;1h", ""),
        ("data:,a 1w &#x200A;1h", ""),
        ("data:,a 1w &#x200C;1h", ""),
        ("data:,a 1w &#x200D;1h", ""),
        ("data:,a 1w &#x202F;1h", ""),
        ("data:,a 1w &#x205F;1h", ""),
        ("data:,a 1w &#x3000;1h", ""),
        ("data:,a 1w &#xFEFF;1h", ""),
    ];

    #[test]
    fn wpt_parse_a_srcset_attribute() {
        let at = env(1280.0, 1.0);
        for &(srcset, expected) in WPT {
            let markup = format!("<img srcset='{srcset}' alt='{expected}'>");
            let tree = tree(&markup);
            let img = first_img(&tree);
            let want = tree.alt(img).unwrap();
            let got = select(&tree, img, &at, &memory(), |_| true, |_| true)
                .map(|chosen| tree.candidate(chosen).unwrap().to_string());
            let want = (!want.is_empty()).then(|| want.to_string());
            assert_eq!(got, want, "srcset {srcset:?}");
        }
    }

    /// Each candidate as the parser gives it: its URL, where it is, and
    /// its descriptor.
    #[test]
    fn candidates_are_read_in_order_with_their_descriptors() {
        // `b,` ends at its comma; `e`'s parenthesised descriptor drops it.
        let all: Vec<_> =
            Candidates::new(" a 1x,b, c 2.5x, d 100w 50h,e (x, y) 3x, a,b 1x,f -0x").collect();
        let want = [
            ("a", 1, Descriptor::Density(1.0)),
            ("b", 6, Descriptor::Density(1.0)),
            ("c", 9, Descriptor::Density(2.5)),
            ("d", 17, Descriptor::Width(100)),
            ("a,b", 41, Descriptor::Density(1.0)),
            ("f", 48, Descriptor::Density(0.0)),
        ];
        assert_eq!(all.len(), want.len(), "{all:?}");
        for (got, (url, at, descriptor)) in all.iter().zip(want) {
            assert_eq!((got.url, got.at, got.descriptor), (url, at, descriptor));
        }
        // -0x is a density of +0.
        assert!(matches!(all[5].descriptor, Descriptor::Density(d) if d.is_sign_positive()));
        // Past u32, a width, and past MAX_DENSITY, a density, drop theirs.
        assert_eq!(Candidates::new("a 4294967296w, b 4294967295w").count(), 1);
        assert_eq!(Candidates::new("a 1000.5x, b 1000x, c 1e999x").count(), 1);
        // A data: URL keeps its commas; a non-ASCII one splits whole.
        let data: Vec<_> = Candidates::new("data:,a,b 2x, \u{e9}t\u{e9}.png 3x").collect();
        assert_eq!(data[0].url, "data:,a,b");
        assert_eq!(data[1].url, "\u{e9}t\u{e9}.png");
    }

    /// HTML's density example, and the Marie Lloyd one: the least
    /// density at least the screen's, else the greatest, `src` at 1x.
    #[test]
    fn x_candidates_and_src_choose_by_the_screens_density() {
        let lloyd = "<img src=/uploads/100-marie-lloyd.jpg \
                     srcset='/uploads/150-marie-lloyd.jpg 1.5x, /uploads/200-marie-lloyd.jpg 2x'>";
        for (dppx, want, density) in [
            (1.0, "/uploads/100-marie-lloyd.jpg", 1.0),
            (2.0, "/uploads/200-marie-lloyd.jpg", 2.0),
            (3.0, "/uploads/200-marie-lloyd.jpg", 2.0),
        ] {
            assert_eq!(
                chosen(lloyd, &env(1280.0, dppx)),
                Some((want.to_string(), density)),
                "at {dppx}"
            );
        }
        let image = "<img src=image-1x.png \
                     srcset='image-2x.png 2x, image-3x.png 3x, image-4x.png 4x'>";
        for (dppx, want) in [
            (1.0, "image-1x.png"),
            (2.0, "image-2x.png"),
            (3.0, "image-3x.png"),
            (4.0, "image-4x.png"),
        ] {
            assert_eq!(url(image, &env(800.0, dppx)).as_deref(), Some(want));
        }
        // A 1x candidate keeps `src` out of the source set; the first of
        // equal densities is chosen.
        let one = "<img src=s.png srcset='a.png 1x, b.png 1x, c.png 2x'>";
        assert_eq!(url(one, &env(800.0, 1.0)).as_deref(), Some("a.png"));
        // With no `srcset`, or a blank one, `src`; with neither, none.
        assert_eq!(
            chosen("<img src=' s.png '>", &env(800.0, 2.0)),
            Some(("s.png".to_string(), 1.0))
        );
        assert_eq!(
            url("<img src=s.png srcset=' '>", &env(800.0, 2.0)).as_deref(),
            Some("s.png")
        );
        assert_eq!(chosen("<img srcset=','>", &env(800.0, 1.0)), None);
        assert_eq!(chosen("<img alt=x>", &env(800.0, 1.0)), None);
    }

    /// HTML's swing example: `w` candidates' densities are their widths
    /// over `sizes`; the image is laid at its width over its density.
    #[test]
    fn w_candidates_choose_by_sizes() {
        let swing = |sizes: &str| {
            format!(
                "<img sizes='{sizes}' srcset='swing-200.jpg 200w, swing-400.jpg 400w, \
                 swing-800.jpg 800w, swing-1600.jpg 1600w' src=swing-400.jpg>"
            )
        };
        let full = swing("100vw");
        // width, dppx, chosen, density, width laid in 1/64 px.
        for (width, dppx, want, density, laid) in [
            (320.0, 1.0, "swing-400.jpg", 1.25, 320 * 64),
            (320.0, 2.0, "swing-800.jpg", 2.5, 320 * 64),
            (320.0, 3.0, "swing-1600.jpg", 5.0, 320 * 64),
            (1280.0, 1.0, "swing-1600.jpg", 1.25, 1280 * 64),
            // None at least 2: the densest.
            (1280.0, 2.0, "swing-1600.jpg", 1.25, 1280 * 64),
        ] {
            let (got, got_density) = chosen(&full, &env(width, dppx)).unwrap();
            assert_eq!(
                (got.as_str(), got_density),
                (want, density),
                "{width} {dppx}"
            );
            let w: f64 = got
                .trim_start_matches("swing-")
                .trim_end_matches(".jpg")
                .parse()
                .unwrap();
            assert_eq!((w * 64.0 / got_density).round() as u32, laid);
        }
        // The spec's own sizes at 1280: calc(33vw - 100px), 322.4 px.
        let spec = swing("(max-width: 30em) 100vw, (max-width: 50em) 50vw, calc(33vw - 100px)");
        let (got, density) = chosen(&spec, &env(1280.0, 1.0)).unwrap();
        assert_eq!(got, "swing-400.jpg");
        assert_eq!((400.0 * 64.0 / density).round() as u32, 20634);
        let (got, _) = chosen(&spec, &env(700.0, 1.0)).unwrap();
        assert_eq!(got, "swing-400.jpg");
        // No `sizes`: 100vw. `src` is not in a set with widths.
        let bare = "<img src=s.png srcset='a.png 100w'>";
        assert_eq!(
            chosen(bare, &env(400.0, 1.0)),
            Some(("a.png".to_string(), 0.25))
        );
        // A size of 0 makes it infinitely dense.
        let (_, zero) = chosen("<img sizes=0 srcset='a.png 100w'>", &env(400.0, 1.0)).unwrap();
        assert!(zero.is_infinite());
    }

    /// Candidates `fetchable` refuses count as absent, `src` among them
    /// once a `srcset` is read; with no `srcset`, `src` is not asked.
    #[test]
    fn unfetchable_candidates_are_left_out() {
        let mixed = tree("<img src=c.png srcset='a.svg 1x, b.png 2x'>");
        let img = first_img(&mixed);
        let png = |url: &str| !url.ends_with(".svg");
        let pick = |dppx| {
            select(&mixed, img, &env(800.0, dppx), &memory(), png, |_| true)
                .and_then(|chosen| mixed.candidate(chosen))
        };
        assert_eq!(pick(1.0), Some("c.png"));
        assert_eq!(pick(2.0), Some("b.png"));
        let svg = tree("<img src=c.svg srcset='a.svg 1x, b.svg 2x'>");
        let img = first_img(&svg);
        assert_eq!(
            select(&svg, img, &env(800.0, 1.0), &memory(), png, |_| true),
            None
        );
        let bare = tree("<img src=c.svg>");
        let img = first_img(&bare);
        assert_eq!(
            select(&bare, img, &env(800.0, 1.0), &memory(), png, |_| true),
            Some(Chosen::src(img))
        );
    }

    /// Past MAX_SRCSET_BYTES a `srcset` is absent; past MAX_CANDIDATES
    /// the rest are not read; a hostile or refused `sizes` is 100vw,
    /// its charge returned.
    #[test]
    fn bounds() {
        let at = env(1000.0, 1.0);
        let pad = " ".repeat(MAX_SRCSET_BYTES - "b.png 2x".len());
        let fits = format!("<img src=a.png srcset='{pad}b.png 2x'>");
        assert_eq!(url(&fits, &env(1000.0, 2.0)).as_deref(), Some("b.png"));
        let long = format!("<img src=a.png srcset=' {pad}b.png 2x'>");
        assert_eq!(url(&long, &env(1000.0, 2.0)).as_deref(), Some("a.png"));
        // Nor is an `img` with only one a picture.
        let only = format!("<img srcset=' {pad}b.png 2x'><img srcset='{pad}b.png 2x'>");
        assert_eq!(tree(&only).pictures().len(), 1);
        let many = |n: usize| {
            let mut srcset = "a.png 9x".to_string();
            for at in 1..n {
                srcset.push_str(&format!(", c{at}.png {}x", 10 + at));
            }
            format!("<img srcset='{srcset}, best.png 5x'>")
        };
        assert_eq!(
            url(&many(MAX_CANDIDATES - 1), &env(1000.0, 5.0)).as_deref(),
            Some("best.png")
        );
        assert_ne!(
            url(&many(MAX_CANDIDATES), &env(1000.0, 5.0)).as_deref(),
            Some("best.png")
        );
        // Sizes refused, as past td-css's bound or nesting, or for room.
        let srcset = "srcset='a.png 500w, b.png 1000w, c.png 2000w'";
        let long_sizes = format!("{}10px", " ".repeat(td_css::conditions::MAX_SIZES_BYTES));
        let deep = format!("{}x{} 10px", "(".repeat(40), ")".repeat(40));
        for sizes in [long_sizes.as_str(), deep.as_str(), "calc(1px +)", "-5px"] {
            let markup = format!("<img sizes='{sizes}' {srcset}>");
            assert_eq!(url(&markup, &at).as_deref(), Some("b.png"), "{sizes:.20}");
        }
        let small = format!("<img sizes='10px' {srcset}>");
        assert_eq!(url(&small, &at).as_deref(), Some("a.png"));
        let tree = tree(&small);
        let img = first_img(&tree);
        let tiny = Budget::new(Budget::metadata_bytes() + 16).unwrap();
        let chosen = select(&tree, img, &at, &tiny, |_| true, |_| true).unwrap();
        assert_eq!(tree.candidate(chosen), Some("b.png"));
        let ample = memory();
        let before = ample.used();
        let chosen = select(&tree, img, &at, &ample, |_| true, |_| true).unwrap();
        assert_eq!(tree.candidate(chosen), Some("a.png"));
        assert_eq!(ample.used(), before);
    }

    /// An `img` is a picture with a `src` or a `srcset`; `src` is its
    /// `src` alone, whatever its `srcset`.
    #[test]
    fn a_srcset_makes_a_picture_and_src_stays_src() {
        // A `srcset` of commas alone is a picture, which shows none.
        let tree = tree(
            "<img srcset='a.png 2x'><img src=' '><img srcset=' , '><img srcset=' \t'>\
             <img src=b.png srcset='c.png 2x'>",
        );
        let pictures = tree.pictures();
        assert_eq!(pictures.len(), 3);
        assert_eq!(tree.src(pictures[0]), None);
        assert_eq!(tree.srcset(pictures[0]), Some("a.png 2x"));
        assert_eq!(tree.src(pictures[2]), Some("b.png"));
    }

    /// The types td-web takes, for these cases.
    fn decoded(essence: &str) -> bool {
        matches!(
            essence,
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        )
    }

    /// The URL chosen for the `index`th `img` of `markup`, with `decoded`
    /// as the type filter, and the element it is in.
    fn pick(markup: &str, index: usize, at: &Environment) -> Option<(String, String)> {
        let tree = tree(markup);
        let img = tree
            .document()
            .nodes()
            .filter(|(_, node)| node.element().is_some_and(|e| e.name.as_str() == "img"))
            .map(|(id, _)| id)
            .nth(index)
            .unwrap();
        let chosen = select(&tree, img, at, &memory(), |_| true, decoded)?;
        let holder = tree
            .document()
            .node(chosen.holder)?
            .element()?
            .name
            .as_str()
            .to_string();
        Some((tree.candidate(chosen)?.to_string(), holder))
    }

    fn url_of(markup: &str, at: &Environment) -> Option<String> {
        pick(markup, 0, at).map(|(url, _)| url)
    }

    /// HTML's `picture` examples: art direction by `media`, with and
    /// without densities, and a format by `type`.
    #[test]
    fn a_pictures_sources_follow_media_and_type() {
        let chef = "<picture><source srcset=pic-large.jpg media='(min-width: 45em)'>\
                    <source srcset=pic-medium.jpg media='(min-width: 32em)'>\
                    <img src=pic-small.jpg alt='Swedish Chef'></picture>";
        for (width, want) in [
            (400.0, "pic-small.jpg"),
            (512.0, "pic-medium.jpg"),
            (719.0, "pic-medium.jpg"),
            (720.0, "pic-large.jpg"),
        ] {
            assert_eq!(
                url_of(chef, &env(width, 1.0)).as_deref(),
                Some(want),
                "{width}"
            );
        }
        let dense = "<picture>\
                     <source srcset='pic-large1x.jpg, pic-large2x.jpg 2x' media='(min-width: 45em)'>\
                     <source srcset='pic-medium1x.jpg, pic-medium2x.jpg 2x' media='(min-width: 32em)'>\
                     <img src=pic-small1x.jpg srcset='pic-small2x.jpg 2x'></picture>";
        for (width, dppx, want) in [
            (800.0, 1.0, "pic-large1x.jpg"),
            (800.0, 2.0, "pic-large2x.jpg"),
            (600.0, 2.0, "pic-medium2x.jpg"),
            (400.0, 1.0, "pic-small1x.jpg"),
            (400.0, 2.0, "pic-small2x.jpg"),
        ] {
            assert_eq!(url_of(dense, &env(width, dppx)).as_deref(), Some(want));
        }
        let pitbull = "<picture><source srcset=pitbull.webp type=image/webp>\
                       <img src=pitbull.jpg></picture>";
        assert_eq!(
            pick(pitbull, 0, &env(800.0, 1.0)),
            Some(("pitbull.webp".to_string(), "source".to_string()))
        );
        // A type td does not take, alone: the `img`.
        let svg = "<picture><source srcset=pitbull.svgz type=image/svg+xml>\
                   <img src=pitbull.jpg></picture>";
        assert_eq!(
            pick(svg, 0, &env(800.0, 1.0)),
            Some(("pitbull.jpg".to_string(), "img".to_string()))
        );
        // A blank `media` is an empty media query list, which matches.
        for media in ["", "  \t "] {
            let markup =
                format!("<picture><source media='{media}' srcset=s.png><img src=i.png></picture>");
            assert_eq!(
                url_of(&markup, &env(800.0, 1.0)).as_deref(),
                Some("s.png"),
                "{media:?}"
            );
        }
    }

    /// The first source whose type is taken: AVIF passed over for WebP,
    /// a JPEG after it unread; a type's parameters and case do not count,
    /// nor does an empty one; one past the essence bound is not taken.
    #[test]
    fn a_sources_type_is_its_essence() {
        let at = env(800.0, 1.0);
        let formats = "<picture><source srcset=a.avif type=image/avif>\
                       <source srcset=w.webp type=image/webp>\
                       <source srcset=j.jpg type=image/jpeg><img src=i.png></picture>";
        assert_eq!(url_of(formats, &at).as_deref(), Some("w.webp"));
        for kind in [
            "image/webp; codecs=x",
            "IMAGE/WebP",
            " image/webp ;q=1",
            "",
            " ",
        ] {
            let markup =
                format!("<picture><source srcset=w.webp type='{kind}'><img src=i.png></picture>");
            assert_eq!(url_of(&markup, &at).as_deref(), Some("w.webp"), "{kind:?}");
        }
        let long = format!("image/{}", "x".repeat(64));
        for kind in ["image/webpx", "webp", "image/svg+xml", long.as_str()] {
            let markup =
                format!("<picture><source srcset=w.webp type='{kind}'><img src=i.png></picture>");
            assert_eq!(url_of(&markup, &at).as_deref(), Some("i.png"), "{kind:?}");
        }
    }

    /// Only the `source`s before the `img`, in its own `picture`, count:
    /// one after it, other children between them and a nested picture's
    /// are not its; a source with no candidate is passed over; the
    /// `img`'s `src` is never a candidate of a source's set.
    #[test]
    fn only_the_sources_before_the_img_in_its_picture_count() {
        let at = env(800.0, 1.0);
        let after = "<picture><img src=i.png><source srcset=s.png></picture>";
        assert_eq!(url_of(after, &at).as_deref(), Some("i.png"));
        let between = "<picture><source media='(max-width: 1px)' srcset=a.png>\
                       <span>x</span> text <!-- c --><source srcset=b.png>\
                       <img src=c.png></picture>";
        assert_eq!(url_of(between, &at).as_deref(), Some("b.png"));
        let nested = "<picture><source srcset=outer.png>\
                      <picture><source srcset=inner.png><img src=i.png></picture>\
                      <img src=o.png></picture>";
        assert_eq!(pick(nested, 0, &at).unwrap().0, "inner.png");
        assert_eq!(pick(nested, 1, &at).unwrap().0, "outer.png");
        let outside = "<div><source srcset=s.png><img src=i.png></div>";
        assert_eq!(url_of(outside, &at).as_deref(), Some("i.png"));
        let empty = "<picture><source><source srcset=' '><source srcset=','>\
                     <source srcset=x.svg><source srcset=ok.png><img src=i.png></picture>";
        let tree = tree(empty);
        let img = first_img(&tree);
        let png = |url: &str| !url.ends_with(".svg");
        let chosen = select(&tree, img, &at, &memory(), png, decoded).unwrap();
        assert_eq!(tree.candidate(chosen), Some("ok.png"));
        let no_src = "<picture><source srcset='a.png 2x'><img src=s.png></picture>";
        assert_eq!(url_of(no_src, &at).as_deref(), Some("a.png"));
    }

    /// A `picture` with sources alone, its `img` with no `src` or
    /// `srcset`, is a picture and chooses a source; one with only a source
    /// after its `img`, or none, is not.
    #[test]
    fn a_picture_with_sources_only_is_a_picture() {
        let at = env(800.0, 1.0);
        let only = "<picture><source srcset=s.png><img alt=x></picture>";
        assert_eq!(tree(only).pictures().len(), 1);
        assert_eq!(url_of(only, &at).as_deref(), Some("s.png"));
        let none = "<picture><source><img alt=x></picture>\
                    <picture><img alt=y><source srcset=s.png></picture><picture><img></picture>";
        assert!(tree(none).pictures().is_empty());
    }

    /// A source's `sizes` sizes its `w` candidates, not the `img`'s; a
    /// source with none takes the `img`'s, and one blank is 100vw.
    #[test]
    fn a_sources_sizes_are_its_own() {
        let markup = "<picture><source sizes=100px srcset='a.png 200w, b.png 400w'>\
                      <img sizes=400px srcset='c.png 200w, d.png 400w'></picture>";
        assert_eq!(url_of(markup, &env(1000.0, 1.0)).as_deref(), Some("a.png"));
        let tree = tree(markup);
        let img = first_img(&tree);
        let chosen = select(&tree, img, &env(1000.0, 1.0), &memory(), |_| true, decoded).unwrap();
        assert_eq!(chosen.density, 2.0);
        let bare = "<picture><source sizes=100px srcset=s.png media=print>\
                    <img sizes=400px srcset='c.png 200w, d.png 400w'></picture>";
        assert_eq!(url_of(bare, &env(1000.0, 1.0)).as_deref(), Some("d.png"));
        let inherited = "<picture><source srcset='a.png 200w, b.png 400w'>\
                         <img sizes=100px src=i.png></picture>";
        assert_eq!(
            url_of(inherited, &env(1000.0, 1.0)).as_deref(),
            Some("a.png")
        );
        let blank = "<picture><source sizes='' srcset='a.png 200w, b.png 400w'>\
                     <img sizes=100px src=i.png></picture>";
        assert_eq!(url_of(blank, &env(1000.0, 1.0)).as_deref(), Some("b.png"));
    }

    /// A candidate's density in another environment is what `select`
    /// would give it there: a `w` one's width over its set's size now,
    /// a source's `sizes` else the `img`'s; an `x` one or `src` as
    /// chosen.
    #[test]
    fn a_candidates_density_follows_its_sizes_in_another_environment() {
        let at = |width: f64| env(width, 1.0);
        for markup in [
            "<img sizes=50vw srcset='a.png 400w, b.png 800w' src=i.png>",
            "<picture><source sizes=50vw srcset='a.png 400w, b.png 800w'>\
             <img sizes=10px src=i.png></picture>",
            "<picture><source srcset='a.png 400w, b.png 800w'>\
             <img sizes=50vw src=i.png></picture>",
        ] {
            let tree = tree(markup);
            let img = first_img(&tree);
            let chosen = select(&tree, img, &at(400.0), &memory(), |_| true, decoded).unwrap();
            assert_eq!(tree.candidate(chosen), Some("a.png"), "{markup}");
            assert_eq!(chosen.density, 2.0);
            for width in [200.0, 400.0, 1000.0, 1600.0] {
                let now = density_in(&tree, img, chosen, &at(width), &memory());
                assert_eq!(now, 400.0 / (width / 2.0), "{markup} at {width}");
            }
            let again = select(&tree, img, &at(1000.0), &memory(), |_| true, decoded).unwrap();
            assert_eq!(tree.candidate(again), Some("b.png"));
            assert_eq!(
                density_in(&tree, img, again, &at(1000.0), &memory()),
                again.density
            );
        }
        let dense = tree("<img src=i.png srcset='a.png 2x'>");
        let img = first_img(&dense);
        let chosen = select(&dense, img, &env(400.0, 2.0), &memory(), |_| true, decoded).unwrap();
        assert_eq!(dense.candidate(chosen), Some("a.png"));
        assert_eq!(density_in(&dense, img, chosen, &at(1600.0), &memory()), 2.0);
        let src = Chosen::src(img);
        assert_eq!(density_in(&dense, img, src, &at(1600.0), &memory()), 1.0);
    }

    /// Below a candidate refused, the one just under it in its holder's
    /// set: an `x` set to its `src` at 1x, a set with a 1x candidate to
    /// the `img`'s `src` past it, a `w` set by its densities in the
    /// environment, a `source`'s set to nothing, what `fetchable` takes
    /// only; another holder chosen takes its own.
    #[test]
    fn below_a_refused_candidate_is_the_one_just_under_it() {
        let down = |markup: &str, at: &Environment, fetchable: fn(&str) -> bool| {
            let tree = tree(markup);
            let img = first_img(&tree);
            let mut walk = tree.source_walk();
            let mut chosen =
                super::super::select(&tree, &mut walk, img, at, &memory(), fetchable, decoded);
            let mut steps = Vec::new();
            while let Some(now) = chosen {
                steps.push(tree.candidate(now).unwrap().to_string());
                assert!(steps.len() < 10, "{markup}: {steps:?}");
                let mut walk = tree.source_walk();
                chosen = select_below(
                    &tree,
                    &mut walk,
                    img,
                    at,
                    &memory(),
                    fetchable,
                    decoded,
                    now,
                )
                .unwrap();
            }
            steps
        };
        let all = |_: &str| true;
        let png = |url: &str| !url.ends_with(".svg");
        assert_eq!(
            down(
                "<img src=i.png srcset='a.png 2x, b.png 3x, h.png 0.5x'>",
                &env(800.0, 3.0),
                all
            ),
            ["b.png", "a.png", "i.png", "h.png"]
        );
        assert_eq!(
            down(
                "<img src=i.png srcset='a.png 1x, b.png 2x'>",
                &env(800.0, 2.0),
                all
            ),
            ["b.png", "a.png", "i.png"]
        );
        let swing = "<img src=i.png srcset='s.png 400w, m.png 800w, l.png 1600w'>";
        assert_eq!(
            down(swing, &env(400.0, 2.0), all),
            ["m.png", "s.png", "i.png"]
        );
        assert_eq!(
            down(swing, &env(400.0, 5.0), all),
            ["l.png", "m.png", "s.png", "i.png"]
        );
        assert_eq!(down("<img src=i.png>", &env(800.0, 1.0), all), ["i.png"]);
        // A `src` or candidate naming a refused one's URL is not asked
        // again, in the set or as its bottom.
        assert_eq!(
            down("<img src=r.png srcset='r.png 2x'>", &env(800.0, 2.0), all),
            ["r.png"]
        );
        assert_eq!(
            down(
                "<img src=r.png srcset='r.png 3x, q.png 2x, h.png 0.5x'>",
                &env(800.0, 3.0),
                all
            ),
            ["r.png", "q.png", "h.png"]
        );
        assert_eq!(
            down(
                "<img srcset='r.png 2x, r.png 1x, q.png 0.5x'>",
                &env(800.0, 2.0),
                all
            ),
            ["r.png", "q.png"]
        );
        // A `src` naming a candidate is that one, not the bottom again.
        assert_eq!(
            down(
                "<img src=a.png srcset='a.png 1x, a2.png 2x'>",
                &env(800.0, 1.0),
                all
            ),
            ["a.png"]
        );
        assert_eq!(
            down(
                "<img src=m.png srcset='m0.png 400w, m.png 800w'>",
                &env(800.0, 1.0),
                all
            ),
            ["m.png", "m0.png"]
        );
        // The `src` past a `w` set is its bottom, the 0.5x below it in
        // density no lower.
        assert_eq!(
            down(swing, &env(800.0, 1.0), all),
            ["m.png", "s.png", "i.png"]
        );
        assert_eq!(
            down(
                "<picture><source srcset='a.png 1x, b.png 2x'><img src=i.png></picture>",
                &env(800.0, 2.0),
                all
            ),
            ["b.png", "a.png"]
        );
        assert_eq!(
            down(
                "<img src=i.svg srcset='a.svg 2x, c.png 1x, b.png 3x'>",
                &env(800.0, 3.0),
                png
            ),
            ["b.png", "c.png"]
        );
        // A ceiling in a `w` set holds in another environment by density.
        let set = tree(swing);
        let img = first_img(&set);
        let mut walk = set.source_walk();
        let m = super::super::select(
            &set,
            &mut walk,
            img,
            &env(400.0, 2.0),
            &memory(),
            all,
            decoded,
        )
        .unwrap();
        let mut walk = set.source_walk();
        let below = select_below(
            &set,
            &mut walk,
            img,
            &env(200.0, 1.0),
            &memory(),
            all,
            decoded,
            m,
        )
        .unwrap()
        .unwrap();
        assert_eq!(set.candidate(below), Some("s.png"));
        // A source's ceiling where the source no longer matches: the
        // `img`'s own choice.
        let media = "<picture><source media='(min-width: 600px)' srcset=w.png>\
                     <img src=i.png srcset='n.png 2x'></picture>";
        let held = tree(media);
        let img = first_img(&held);
        let mut walk = held.source_walk();
        let w = super::super::select(
            &held,
            &mut walk,
            img,
            &env(800.0, 2.0),
            &memory(),
            all,
            decoded,
        )
        .unwrap();
        assert_eq!(held.candidate(w), Some("w.png"));
        let mut walk = held.source_walk();
        let below = select_below(
            &held,
            &mut walk,
            img,
            &env(400.0, 2.0),
            &memory(),
            all,
            decoded,
            w,
        )
        .unwrap()
        .unwrap();
        assert_eq!(held.candidate(below), Some("n.png"));
    }

    /// Refused memory for a `sizes` or `media`, choosing again is short
    /// and a density is as chosen; one refused for a limit keeps its
    /// meaning, 100vw or no match.
    #[test]
    fn a_choice_short_of_memory_is_not_made() {
        let at = env(1000.0, 1.0);
        let tiny = Budget::new(Budget::metadata_bytes() + 16).unwrap();
        let sizes = tree("<img sizes='(min-width: 1px) 50vw' srcset='a.png 600w, b.png 1200w'>");
        let img = first_img(&sizes);
        let chosen = select(&sizes, img, &at, &memory(), |_| true, decoded).unwrap();
        assert_eq!(sizes.candidate(chosen), Some("a.png"));
        let mut walk = sizes.source_walk();
        let again = reselect(&sizes, &mut walk, img, &at, &tiny, |_| true, decoded);
        assert_eq!(again, Err(Short));
        assert_eq!(density_in(&sizes, img, chosen, &at, &tiny), chosen.density);
        let wide = env(2000.0, 1.0);
        assert_eq!(density_in(&sizes, img, chosen, &wide, &memory()), 0.6);
        let media = tree(
            "<picture><source media='(min-width: 1px)' srcset=m.png>\
             <img src=i.png></picture>",
        );
        let img = first_img(&media);
        let mut walk = media.source_walk();
        let again = reselect(&media, &mut walk, img, &at, &tiny, |_| true, decoded);
        assert_eq!(again, Err(Short));
        let long = format!(
            "<img sizes='{}50vw' srcset='a.png 600w, b.png 1200w'>",
            " ".repeat(td_css::conditions::MAX_SIZES_BYTES)
        );
        let long = tree(&long);
        let img = first_img(&long);
        let mut walk = long.source_walk();
        let again = reselect(&long, &mut walk, img, &at, &memory(), |_| true, decoded).unwrap();
        assert_eq!(long.candidate(again.unwrap()), Some("b.png"));
    }

    /// One walk serves a page's `img`s in tree order, as the tree's build
    /// and td-web ask: each takes what a walk of its own would, a source
    /// found kept for the picture's later `img`s, a source between two
    /// only the second's, the children before an earlier `img` counted
    /// toward a later one's bound, and a nested `picture` its own.
    #[test]
    fn one_walk_serves_the_imgs_in_tree_order() {
        let at = env(800.0, 1.0);
        let filler = "<span></span>".repeat(MAX_PICTURE_CHILDREN - 3);
        for markup in [
            "<picture><source srcset=a.png><img src=1.png><img src=2.png></picture>".to_string(),
            "<picture><img src=1.png><source srcset=a.png><img src=2.png>\
             <source srcset=b.png><img src=3.png></picture>"
                .to_string(),
            "<picture><source media=print srcset=p.png><img src=1.png>\
             <span><img src=s.png></span><source srcset=a.png><img src=2.png></picture>"
                .to_string(),
            "<picture><source srcset=outer.png><img src=1.png>\
             <picture><source srcset=inner.png><img src=2.png></picture>\
             <img src=3.png></picture>"
                .to_string(),
            format!(
                "<picture>{filler}<img src=1.png><source media=print srcset=a.png>\
                 <img src=2.png><source srcset=b.png><img src=3.png></picture>"
            ),
        ] {
            let tree = tree(&markup);
            let mut walk = tree.source_walk();
            let mut candidates = tree.source_walk();
            for &img in tree.pictures() {
                let alone = select(&tree, img, &at, &memory(), |_| true, decoded);
                let walked =
                    super::super::select(&tree, &mut walk, img, &at, &memory(), |_| true, decoded);
                assert_eq!(walked, alone, "{markup:.60}");
                assert_eq!(
                    super::super::has_candidates(&tree, &mut candidates, img),
                    has_candidates(&tree, img),
                    "{markup:.60}"
                );
            }
        }
        let urls = |markup: &str| {
            let tree = tree(markup);
            let mut walk = tree.source_walk();
            let pictures = tree.pictures().to_vec();
            pictures
                .into_iter()
                .map(|img| {
                    let chosen = super::super::select(
                        &tree,
                        &mut walk,
                        img,
                        &at,
                        &memory(),
                        |_| true,
                        decoded,
                    )
                    .unwrap();
                    tree.candidate(chosen).unwrap().to_string()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            urls(
                "<picture><img src=1.png><source srcset=a.png><img src=2.png>\
                 <source srcset=b.png><img src=3.png></picture>"
            ),
            ["1.png", "a.png", "a.png"]
        );
        assert_eq!(
            urls(&format!(
                "<picture>{filler}<img src=1.png><source media=print srcset=a.png>\
                 <img src=2.png><source srcset=b.png><img src=3.png></picture>"
            )),
            ["1.png", "2.png", "3.png"]
        );
        assert_eq!(
            urls(
                "<picture><source srcset=outer.png><img src=1.png>\
                 <picture><source srcset=inner.png><img src=2.png></picture>\
                 <img src=3.png></picture>"
            ),
            ["outer.png", "inner.png", "outer.png"]
        );
        // The tree's build walks so too: a bare `img` is a picture only
        // with a source before it, within the bound.
        let bare = format!(
            "<picture><img alt=1><source srcset=a.png><img alt=2><img alt=3></picture>\
             <picture>{filler}<img alt=4><img alt=5><source srcset=b.png><img alt=6></picture>\
             <picture>{filler}<img alt=7><img alt=8><img alt=9><source srcset=c.png>\
             <img alt=10></picture>"
        );
        let tree = tree(&bare);
        let alts: Vec<_> = tree
            .pictures()
            .iter()
            .map(|&img| tree.alt(img).unwrap().to_string())
            .collect();
        assert_eq!(alts, ["2", "3", "6"]);
    }

    /// Past MAX_SOURCES sources, or MAX_PICTURE_CHILDREN children, the
    /// rest are not read; a `media` refused is no match; its charge is
    /// returned.
    #[test]
    fn picture_bounds() {
        let at = env(800.0, 1.0);
        let sources = |misses: usize| {
            format!(
                "<picture>{}<source srcset=hit.png><img src=i.png></picture>",
                "<source media=print srcset=miss.png>".repeat(misses)
            )
        };
        assert_eq!(
            url_of(&sources(MAX_SOURCES - 1), &at).as_deref(),
            Some("hit.png")
        );
        assert_eq!(url_of(&sources(MAX_SOURCES), &at).as_deref(), Some("i.png"));
        let children = |n: usize| {
            format!(
                "<picture>{}<source srcset=hit.png><img src=i.png></picture>",
                "<span></span>".repeat(n)
            )
        };
        assert_eq!(
            url_of(&children(MAX_PICTURE_CHILDREN - 1), &at).as_deref(),
            Some("hit.png")
        );
        assert_eq!(
            url_of(&children(MAX_PICTURE_CHILDREN), &at).as_deref(),
            Some("i.png")
        );
        let long = format!("{}screen", " ".repeat(conditions::MAX_MEDIA_BYTES));
        let deep = format!("{}width{}", "(".repeat(40), ")".repeat(40));
        for media in [long.as_str(), deep.as_str(), "(width >", "screen and"] {
            let markup = format!(
                "<picture><source media='{media}' srcset=m.png>\
                 <source srcset=next.png><img src=i.png></picture>"
            );
            assert_eq!(
                url_of(&markup, &at).as_deref(),
                Some("next.png"),
                "{media:.20}"
            );
        }
        let markup = "<picture><source media='(min-width: 1px)' srcset=m.png>\
                      <img src=i.png></picture>";
        let tree = tree(markup);
        let img = first_img(&tree);
        let tiny = Budget::new(Budget::metadata_bytes() + 16).unwrap();
        let chosen = select(&tree, img, &at, &tiny, |_| true, decoded).unwrap();
        assert_eq!(tree.candidate(chosen), Some("i.png"));
        let ample = memory();
        let before = ample.used();
        let chosen = select(&tree, img, &at, &ample, |_| true, decoded).unwrap();
        assert_eq!(tree.candidate(chosen), Some("m.png"));
        assert_eq!(ample.used(), before);
    }

    /// An `img` in a `picture` with no source chooses as one in none:
    /// its `src`, with nothing else to choose.
    #[test]
    fn a_picture_with_no_source_is_its_img() {
        let at = env(800.0, 2.0);
        for markup in [
            "<picture><img src=i.png></picture>",
            "<picture> <span></span><img src=i.png><source srcset=s.png></picture>",
        ] {
            let tree = tree(markup);
            let img = first_img(&tree);
            assert!(!has_candidates(&tree, img), "{markup}");
            assert_eq!(
                select(&tree, img, &at, &memory(), |_| true, decoded),
                Some(Chosen::src(img))
            );
        }
        let with = tree("<picture><source srcset=s.png><img src=i.png></picture>");
        assert!(has_candidates(&with, first_img(&with)));
    }
}
