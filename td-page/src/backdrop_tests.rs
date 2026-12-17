#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
// Wrapped so the allocation guard reads it as test code.
#[cfg(test)]
mod cases {
    use super::super::*;
    use crate::inline::{Backdrop, Inline, Set};
    use crate::memory::Resident;
    use crate::page::tests::{laid_with, WANT};
    use crate::page::{Laid, Want};
    use crate::paint::{paint, Frame, Marks, Scratch};
    use crate::pipeline::tests::measure;
    use crate::tree::Source;
    use td_alloc::{Budget, BudgetShared, BudgetString, BudgetVec};
    use td_draw::{Draw, Primitive, Rect};
    use td_pixels::Fitted;

    /// A `width` by `height` picture, each pixel `pixel`, charged to
    /// `term`.
    fn picture(term: &Budget, width: usize, height: usize, pixel: [u8; 4]) -> Inline {
        let bgra = pixel.repeat(width * height);
        let charge = term.charge(bgra.len()).unwrap();
        let capacity = bgra.capacity();
        let fitted = Fitted {
            width,
            height,
            bgra,
        };
        Inline::new(
            Resident::new(fitted, charge, capacity).unwrap(),
            (width, height),
            None,
        )
    }

    /// A set laying each of `pictures` for the URL a `style` attribute
    /// names it by.
    fn set(term: &Budget, pictures: Vec<(&str, Inline)>) -> Set {
        set_in(term, None, pictures)
    }

    /// A set laying each of `pictures` for the URL sheet `sheet` names it
    /// by.
    fn set_in(term: &Budget, sheet: Option<u16>, pictures: Vec<(&str, Inline)>) -> Set {
        let mut list = BudgetVec::new(term).unwrap();
        for (url, inline) in pictures {
            list.try_push(Backdrop::new(
                sheet,
                BudgetString::copy(term, url).unwrap(),
                BudgetShared::new(term, inline).unwrap(),
            ))
            .unwrap();
        }
        Set::new(BudgetVec::new(term).unwrap(), term, 32 << 20)
            .unwrap()
            .with_backdrops(list)
    }

    /// The tiles each box lays, in tree order.
    fn tiles(laid: &Laid) -> Vec<&Tile> {
        (0..laid.layout.boxes.len())
            .flat_map(|at| laid.tiles_of(at as u32).1)
            .collect()
    }

    /// `style` on a 100 by 50 box at the page's origin, a 20 by 10
    /// picture for `a.png`, at `scale`.
    fn one(style: &str, scale: u8) -> Laid {
        let term = Budget::new(16 << 20).unwrap();
        let set = set(
            &term,
            vec![("a.png", picture(&term, 20, 10, [0, 0, 255, 255]))],
        );
        let markup = format!(
            "<body style=margin:0><div style='width:100px;height:50px;\
             background:url(a.png);{style}'></div>"
        );
        let want = Want { scale, ..WANT };
        laid_with(&markup, Source::Markup, want, Some(&set), None)
    }

    /// Unit 0's place, the steps, and a unit's size.
    type Laid1 = (f64, f64, Option<f64>, Option<f64>, u32, u32);

    fn laid_one(style: &str, scale: u8) -> Laid1 {
        let laid = one(style, scale);
        let tiles = tiles(&laid);
        assert_eq!(tiles.len(), 1, "{style}");
        let t = tiles[0];
        (t.x, t.y, t.step_x, t.step_y, t.width, t.height)
    }

    /// Each layer is sized, positioned and repeated as Backgrounds 3
    /// §2.4–§2.9 say, in device pixels.
    #[test]
    fn layers_are_sized_positioned_and_repeated() {
        // Positioned from the far edges, not repeated: at its own size.
        assert_eq!(
            laid_one(
                "background-repeat:no-repeat;background-position:right 10px bottom",
                1
            ),
            (70.0, 40.0, None, None, 20, 10)
        );
        // Repeated: a 20 by 10 tile laid four across and seven down into
        // a unit of 80 by 70, stepping by it.
        assert_eq!(laid_one("", 1), (0.0, 0.0, Some(80.0), Some(70.0), 80, 70));
        // At scale two, twice the pixels.
        assert_eq!(
            laid_one("background-repeat:no-repeat", 2),
            (0.0, 0.0, None, None, 40, 20)
        );
        // A width sizes the height by the picture's ratio; percentages
        // are of the area, positions of the area less the tile.
        assert_eq!(
            laid_one(
                "background-repeat:no-repeat;background-size:50% auto;background-position:50% 50%",
                1
            ),
            (25.0, 13.0, None, None, 50, 25)
        );
        // Cover fills the area, contain fits it, both keeping the ratio.
        assert_eq!(
            laid_one("background-repeat:no-repeat;background-size:cover", 1),
            (0.0, 0.0, None, None, 100, 50)
        );
        assert_eq!(
            laid_one(
                "background-repeat:no-repeat;background-size:cover;width:200px",
                1
            ),
            (0.0, 0.0, None, None, 200, 100)
        );
        assert_eq!(
            laid_one(
                "background-repeat:no-repeat;background-size:contain;background-position:center",
                1
            ),
            (0.0, 0.0, None, None, 100, 50)
        );
        assert_eq!(
            laid_one(
                "background-repeat:no-repeat;background-size:contain;background-position:center;\
                 width:200px",
                1
            ),
            (50.0, 0.0, None, None, 100, 50)
        );
        // Space: as many whole tiles as fit, the first and last at the
        // area's edges, the gap between them spread: three of 30 px 35
        // apart, laid two to a unit of 65 with their gap, stepping 70.
        assert_eq!(
            laid_one(
                "background-repeat:space no-repeat;background-size:30px 10px",
                1
            ),
            (0.0, 0.0, Some(70.0), None, 65, 10)
        );
        // Round: a whole number of tiles across, three of 33 1/3 px, laid
        // two to a unit; the height scaled with the width where it is
        // auto, 16 2/3.
        assert_eq!(
            laid_one(
                "background-repeat:round no-repeat;background-size:30px auto",
                1
            ),
            (0.0, 0.0, Some(66.0), None, 66, 17)
        );
        // The origin box places it: content-box inside the padding.
        assert_eq!(
            laid_one(
                "background-repeat:no-repeat;background-origin:content-box;padding:5px",
                1
            ),
            (5.0, 5.0, None, None, 20, 10)
        );
    }

    /// A tile at the picture's own size, or a whole multiple of it, draws
    /// the picture with no copy; another size takes one copy, shared by
    /// the boxes laying it and by a later layout.
    #[test]
    fn copies_are_fitted_once_and_shared() {
        let laid = one("background-repeat:no-repeat", 1);
        assert_eq!(laid.tile_copies(), 0);
        let laid = one("background-repeat:no-repeat", 3);
        assert_eq!(laid.tile_copies(), 0);
        let term = Budget::new(16 << 20).unwrap();
        let set = set(
            &term,
            vec![("a.png", picture(&term, 20, 10, [0, 0, 255, 255]))],
        );
        let markup = "<body style=margin:0>\
             <div style='width:100px;height:50px;background:url(a.png) 0 0/33px no-repeat'></div>\
             <div style='width:100px;height:50px;background:url(a.png) 0 0/33px no-repeat'></div>";
        let first = laid_with(markup, Source::Markup, WANT, Some(&set), None);
        assert_eq!((tiles(&first).len(), first.tile_copies()), (2, 1));
        let held = term.used();
        let again = laid_with(markup, Source::Markup, WANT, Some(&set), Some(&first));
        assert_eq!(again.tile_copies(), 1);
        // Shared, not made again.
        assert_eq!(term.used(), held);
    }

    /// A repeating tile finer than `UNIT` is laid side by side into one
    /// copy, each pixel the picture's.
    #[test]
    fn fine_tiles_are_laid_into_units() {
        let term = Budget::new(16 << 20).unwrap();
        let set = set(&term, vec![("a.png", picture(&term, 1, 1, [1, 2, 3, 255]))]);
        let markup = "<body style=margin:0><div style='width:300px;height:200px;\
                      background:url(a.png)'></div>";
        let laid = laid_with(markup, Source::Markup, WANT, Some(&set), None);
        let tiles = tiles(&laid);
        assert_eq!((tiles[0].width, tiles[0].height), (64, 64));
        let (fitted, factor) = tiles[0].drawn.fitted();
        assert_eq!((fitted.width, fitted.height, factor), (64, 64, 1));
        assert!(fitted.bgra.chunks(4).all(|p| p == [1, 2, 3, 255]));
    }

    /// A box with no URL its set holds lays no tile; nor does a page
    /// laid with no pictures.
    #[test]
    fn only_pictures_come_are_laid() {
        let term = Budget::new(16 << 20).unwrap();
        let set = set(&term, vec![("b.png", picture(&term, 2, 2, [0, 0, 0, 255]))]);
        let markup = "<div style='width:9px;height:9px;background:url(a.png)'></div>";
        let laid = laid_with(markup, Source::Markup, WANT, Some(&set), None);
        assert!(tiles(&laid).is_empty());
        let laid = laid_with(markup, Source::Markup, WANT, None, None);
        assert_eq!(laid.tile_count(), 0);
    }

    fn frame() -> Frame {
        Frame {
            pane: Rect {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            },
            x: 0,
            y: 0,
            scale: 1,
            zoom: Default::default(),
            fixed: (0, 0),
        }
    }

    /// The images a paint draws, in order: each id and rect, and its clip.
    fn images(laid: &Laid) -> Vec<(u64, Rect, Rect)> {
        images_in(laid, &frame())
    }

    /// `images` in `frame`.
    fn images_in(laid: &Laid, frame: &Frame) -> Vec<(u64, Rect, Rect)> {
        let mut out = Vec::new();
        let memory = Budget::new(64 << 20).unwrap();
        paint(
            laid,
            &mut measure(WANT),
            frame,
            frame.pane,
            &Marks::default(),
            &mut Scratch::new(&memory),
            &mut |d: Draw| {
                if let Primitive::Image { id, rect } = d.primitive {
                    out.push((id, rect, d.clip));
                }
            },
        );
        out
    }

    /// A fixed box's background pictures are drawn where the page lies
    /// unscrolled, with the box; an absolute one's scroll away with it.
    #[test]
    fn a_fixed_boxs_pictures_stay_put_as_the_page_scrolls() {
        let term = Budget::new(16 << 20).unwrap();
        let set = set(
            &term,
            vec![("a.png", picture(&term, 20, 10, [0, 0, 255, 255]))],
        );
        let page = |position: &str| {
            let markup = format!(
                "<body style=margin:0><div style='position:{position};top:0;left:0;\
                 width:40px;height:20px;background:url(a.png) no-repeat'></div>\
                 <p style='margin:0;height:3000px'>x</p>"
            );
            laid_with(&markup, Source::Markup, WANT, Some(&set), None)
        };
        let scrolled = Frame { y: -600, ..frame() };
        let fixed = images_in(&page("fixed"), &scrolled);
        assert_eq!(fixed.len(), 1, "{fixed:?}");
        assert_eq!(fixed[0].1, rect(0, 0, 20, 10));
        assert_eq!(fixed[0].2.y, 0);
        assert!(images_in(&page("absolute"), &scrolled).is_empty());
    }

    fn rect(x: i64, y: i64, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    /// Layers are drawn the last listed first, each unit within its clip
    /// box, which stops at the padding edge on a side whose border is
    /// drawn.
    #[test]
    fn units_are_drawn_bottom_layer_first_within_their_clip() {
        let term = Budget::new(16 << 20).unwrap();
        let set = set(
            &term,
            vec![
                ("a.png", picture(&term, 20, 10, [0, 0, 255, 255])),
                ("b.png", picture(&term, 30, 30, [0, 255, 0, 128])),
            ],
        );
        let markup = "<body style=margin:0><div style='width:100px;height:50px;\
                      border-left:5px solid red;\
                      background:url(a.png) 0 0 no-repeat, url(b.png) -10px 0 no-repeat'></div>";
        let laid = laid_with(markup, Source::Markup, WANT, Some(&set), None);
        let drawn = images(&laid);
        assert_eq!(drawn.len(), 2, "{drawn:?}");
        // b, listed last, first; positioned from the padding edge, drawn
        // within it: the border is drawn over it.
        assert_eq!(
            (drawn[0].1, drawn[0].2),
            (rect(-5, 0, 30, 30), rect(5, 0, 20, 30))
        );
        assert_eq!(
            (drawn[1].1, drawn[1].2),
            (rect(5, 0, 20, 10), rect(5, 0, 20, 10))
        );
        // No border drawn: the clip is the border box.
        let markup = "<body style=margin:0><div style='width:100px;height:50px;\
                      border-left:5px solid transparent;\
                      background:url(a.png) -10px 0 no-repeat'></div>";
        let laid = laid_with(markup, Source::Markup, WANT, Some(&set), None);
        assert_eq!(images(&laid)[0].2, rect(0, 0, 15, 10));
    }

    /// A repeated tile's units cover the box, each a draw within it.
    #[test]
    fn repeated_units_cover_their_box() {
        let laid = one("background-position:-10px -5px", 1);
        let drawn = images(&laid);
        // Units of 80 by 70 from (-10, -5): two across, one down.
        let rects: Vec<Rect> = drawn.iter().map(|d| d.1).collect();
        assert_eq!(rects, [rect(-10, -5, 80, 70), rect(70, -5, 80, 70)]);
        let clips: Vec<Rect> = drawn.iter().map(|d| d.2).collect();
        assert_eq!(clips, [rect(0, 0, 70, 50), rect(70, 0, 30, 50)]);
    }

    /// The body's background pictures, the canvas's (Backgrounds 3
    /// §2.11.2), show over the whole pane, positioned in the root's box,
    /// not the body's, and are not drawn again in the body's box; a body
    /// of no height gives them all the same. A root with a background
    /// keeps the body's to its own box.
    #[test]
    fn the_bodys_pictures_cover_the_canvas() {
        let term = Budget::new(16 << 20).unwrap();
        let set = set(
            &term,
            vec![("a.png", picture(&term, 100, 100, [9, 9, 9, 255]))],
        );
        let below = |d: &(u64, Rect, Rect)| d.2.y + i64::from(d.2.height);
        for body in ["margin:8px;height:50px", "margin:0;height:0"] {
            let markup = format!("<body style='{body};background:url(a.png)'>");
            let laid = laid_with(&markup, Source::Markup, WANT, Some(&set), None);
            let mut urls = Vec::new();
            laid.background_urls(|_, _, url| {
                urls.push(url.to_owned());
                true
            });
            assert_eq!(urls, ["a.png"], "{body}");
            let drawn = images(&laid);
            // The pane's 400 by 300 once, in units of 100 from the root's
            // top left, each whole within the pane.
            assert_eq!(drawn.len(), 12, "{body}: {drawn:?}");
            assert_eq!((drawn[0].1.x, drawn[0].1.y), (0, 0), "{body}");
            assert!(drawn.iter().all(|d| d.1 == d.2), "{body}");
            assert_eq!(drawn.iter().map(below).max(), Some(300));
        }
        // A root with a background colour keeps the body's to its box.
        let markup = "<html style=background:white><body style='margin:0;height:50px;\
                      background:url(a.png)'>";
        let laid = laid_with(markup, Source::Markup, WANT, Some(&set), None);
        let drawn = images(&laid);
        assert_eq!(drawn.len(), 4);
        assert!(drawn.iter().all(|d| below(d) == 50));
        // As does one whose picture has not come: the computed value
        // decides, not what has arrived.
        let markup = "<html style=background-image:url(c.png)><body style='margin:0;\
                      height:50px;background:url(a.png)'>";
        let laid = laid_with(markup, Source::Markup, WANT, Some(&set), None);
        let drawn = images(&laid);
        assert_eq!(drawn.len(), 4);
        assert!(drawn.iter().all(|d| below(d) == 50));
    }

    /// The canvas's box's colour and gradients are the canvas's, painted
    /// beneath its pictures: nothing is filled over them in its own box,
    /// a body's or a root's, square or rounded.
    #[test]
    fn the_canvas_box_fills_nothing_over_its_pictures() {
        let term = Budget::new(16 << 20).unwrap();
        let set = set(
            &term,
            vec![("a.png", picture(&term, 100, 100, [9, 9, 9, 255]))],
        );
        for markup in [
            "<body style='height:50px;background:#ffffff url(a.png)'>",
            "<body style='height:50px;border-radius:4px;background:#ffffff url(a.png)'>",
            "<html style='background:#eeeeee url(a.png)'><body style='height:50px'>",
            "<body style='height:50px;background:url(a.png),linear-gradient(#ff0000,#0000ff)'>",
        ] {
            let laid = laid_with(markup, Source::Markup, WANT, Some(&set), None);
            let memory = Budget::new(64 << 20).unwrap();
            // Whether the last draw over (50, 20), in the body's box, is the
            // picture, and how many fills lie beneath it there.
            let covers = |r: Rect| {
                r.x <= 50
                    && 50 < r.x + i64::from(r.width)
                    && r.y <= 20
                    && 20 < r.y + i64::from(r.height)
            };
            let (mut last, mut fills) = (None, 0);
            paint(
                &laid,
                &mut measure(WANT),
                &frame(),
                frame().pane,
                &Marks::default(),
                &mut Scratch::new(&memory),
                &mut |d: Draw| match d.primitive {
                    Primitive::Fill { rect, .. } if covers(rect) && covers(d.clip) => {
                        last = Some(false);
                        fills += 1;
                    }
                    Primitive::Image { rect, .. } if covers(rect) && covers(d.clip) => {
                        last = Some(true)
                    }
                    _ => {}
                },
            );
            assert_eq!(last, Some(true), "{markup}");
            // The gradient beneath, over the canvas colour.
            let least = if markup.contains("gradient") { 2 } else { 1 };
            assert!(fills >= least, "{markup}: {fills}");
        }
    }

    /// A form control draws itself over its border box, and a box laid
    /// but not shown draws nothing: their background pictures are
    /// neither named for fetching nor laid.
    #[test]
    fn controls_and_hidden_boxes_name_and_lay_no_pictures() {
        let term = Budget::new(16 << 20).unwrap();
        let set = set(&term, vec![("a.png", picture(&term, 4, 4, [1, 2, 3, 255]))]);
        for markup in [
            "<body style=margin:0><select style='display:block;width:50px;\
             height:20px;background:url(a.png)'></select>",
            "<body style=margin:0><div style='visibility:hidden;width:50px;\
             height:20px;background:url(a.png)'></div>",
        ] {
            let laid = laid_with(markup, Source::Markup, WANT, Some(&set), None);
            assert_eq!(laid.tile_count(), 0, "{markup}");
            let mut named = 0;
            laid.background_urls(|_, _, _| {
                named += 1;
                true
            });
            assert_eq!(named, 0, "{markup}");
        }
    }

    /// Every draw a paint makes, in order: an image as `None`, a fill as
    /// its colour.
    fn draws(laid: &Laid) -> Vec<Option<u32>> {
        let mut out = Vec::new();
        let memory = Budget::new(64 << 20).unwrap();
        paint(
            laid,
            &mut measure(WANT),
            &frame(),
            frame().pane,
            &Marks::default(),
            &mut Scratch::new(&memory),
            &mut |d: Draw| match d.primitive {
                Primitive::Image { .. } => out.push(None),
                Primitive::Fill { color, .. } => out.push(Some(color)),
                _ => {}
            },
        );
        out
    }

    /// The canvas's gradients and pictures lie beneath the root
    /// context's negative layers, and a negative layer's pictures
    /// beneath the in-flow boxes over them.
    #[test]
    fn background_pictures_are_painted_in_their_layers() {
        let term = Budget::new(16 << 20).unwrap();
        let set = set(
            &term,
            vec![("a.png", picture(&term, 10, 10, [9, 9, 9, 255]))],
        );
        let laid = laid_with(
            "<body style='margin:0;height:100px;\
             background:linear-gradient(#ff0000, #ff0000), url(a.png)'>\
             <div style='position:absolute;z-index:-1;top:0;left:0;width:50px;\
             height:50px;background:#00ff00'></div>",
            Source::Markup,
            WANT,
            Some(&set),
            None,
        );
        let out = draws(&laid);
        let at = |want: Option<u32>| out.iter().position(|&d| d == want).unwrap();
        let green = at(Some(0x00ff00));
        // The canvas colour, the gradient's middle, then the gradient:
        // every red fill before the negative layer's.
        let red = out.iter().filter(|&&d| d == Some(0xff0000)).count();
        let last_red = out.iter().rposition(|&d| d == Some(0xff0000)).unwrap();
        assert!(red >= 2 && last_red < green, "{out:?}");
        assert!(at(None) < green, "{out:?}");
        let laid = laid_with(
            "<body style=margin:0><div style='position:absolute;z-index:-1;top:0;\
             left:0;width:50px;height:50px;background:url(a.png)'></div>\
             <div style='height:50px;background:#0000ff'></div>",
            Source::Markup,
            WANT,
            Some(&set),
            None,
        );
        let out = draws(&laid);
        let at = |want: Option<u32>| out.iter().position(|&d| d == want).unwrap();
        assert!(at(None) < at(Some(0x0000ff)), "{out:?}");
    }

    /// The canvas's box gives the canvas its pictures though it is laid
    /// but not shown: they are the canvas's, not its own box's
    /// (Backgrounds 3 §2.11.2).
    #[test]
    fn a_hidden_canvas_box_lays_its_pictures() {
        let term = Budget::new(16 << 20).unwrap();
        let set = set(
            &term,
            vec![("a.png", picture(&term, 100, 100, [9, 9, 9, 255]))],
        );
        let markup = "<body style='visibility:hidden;margin:0;height:50px;background:url(a.png)'>";
        let laid = laid_with(markup, Source::Markup, WANT, Some(&set), None);
        assert_eq!(laid.tile_count(), 1);
        let mut named = 0;
        laid.background_urls(|_, _, _| {
            named += 1;
            true
        });
        assert_eq!(named, 1);
        // Over the whole 400 by 300 pane.
        assert_eq!(images(&laid).len(), 12);
    }

    /// Boxes sharing one computed value are read once for their pictures,
    /// however many and however long their URL: neither named for
    /// fetching again nor looked up again.
    #[test]
    fn a_shared_value_is_read_once() {
        let term = Budget::new(64 << 20).unwrap();
        let long = format!("{}a.png", "x".repeat(15 << 10));
        // Keys sharing the URL's long prefix, the URL's among them.
        let mut pictures = vec![(long.as_str(), picture(&term, 1, 1, [1, 2, 3, 255]))];
        let others: Vec<String> = (0..255).map(|n| format!("{long}{n}")).collect();
        for other in &others {
            pictures.push((other.as_str(), picture(&term, 1, 1, [1, 2, 3, 255])));
        }
        let markup = format!(
            "<style>p{{width:1px;height:1px;margin:0;background:url({long})}}</style>{}",
            "<p>".repeat(2000)
        );
        // The style element's sheet, as its URL is named in.
        let mut sheet = None;
        laid_with(&markup, Source::Markup, WANT, None, None).background_urls(|at, _, _| {
            sheet = at;
            false
        });
        let sheet = sheet.map(|at| u16::try_from(at).unwrap());
        assert!(sheet.is_some());
        let set = set_in(&term, sheet, pictures);
        let laid = crate::backdrop::FINDS.with(|finds| {
            finds.set(0);
            let laid = laid_with(&markup, Source::Markup, WANT, Some(&set), None);
            assert_eq!(finds.get(), 1);
            laid
        });
        assert_eq!(laid.tile_count(), 2000);
        let mut named = 0;
        laid.background_urls(|_, _, _| {
            named += 1;
            true
        });
        assert_eq!(named, 1);
    }

    /// A background picture is found by its key, each lookup charged its
    /// URL's bytes and `URL_READ`, a unit for each entry of its key, and
    /// its bytes again for the text it compares; none once the work is
    /// spent.
    #[test]
    fn finding_a_picture_is_charged() {
        use crate::inline::{MAX_URL_WORK, URL_READ};
        let term = Budget::new(64 << 20).unwrap();
        let long = "y".repeat(16 << 10);
        let set = set(
            &term,
            vec![
                (long.as_str(), picture(&term, 1, 1, [1, 2, 3, 255])),
                ("b.png", picture(&term, 1, 1, [1, 2, 3, 255])),
            ],
        );
        let mut work = MAX_URL_WORK;
        assert!(set.find_backdrop(None, &long, &mut work).is_some());
        assert_eq!(MAX_URL_WORK - work, 2 * long.len() + URL_READ + 1);
        // Another sheet's, or a text of no key held: no text compared.
        let mut work = MAX_URL_WORK;
        assert!(set.find_backdrop(Some(0), &long, &mut work).is_none());
        assert!(set.find_backdrop(None, "c.png", &mut work).is_none());
        assert_eq!(MAX_URL_WORK - work, long.len() + 5 + 2 * URL_READ);
        // Spent: none found, though held.
        let mut work = long.len();
        assert!(set.find_backdrop(None, &long, &mut work).is_none());
        assert_eq!(work, 0);
        let mut work = MAX_URL_WORK;
        let mut found = 0;
        while set.find_backdrop(None, &long, &mut work).is_some() {
            found += 1;
        }
        assert_eq!(found, MAX_URL_WORK / (2 * long.len() + URL_READ + 1));
    }

    /// A `space` layer is laid into units as a repeated one is, its
    /// tiles with their gaps; a tile past td-ui's bounds on its other
    /// side is drawn one a unit from its soft copy.
    #[test]
    fn spaced_and_huge_tiles_are_grouped_within_bounds() {
        let term = Budget::new(64 << 20).unwrap();
        let set = set(&term, vec![("a.png", picture(&term, 2, 2, [1, 2, 3, 255]))]);
        // Five tiles of 20 across 110 px, 22.5 apart: three to a unit of
        // 65, at 0, 23 and 45, clear between, stepping 67.5.
        let markup = "<body style=margin:0><div style='width:110px;height:20px;\
                      background:url(a.png) 0 0/20px space no-repeat'></div>";
        let laid = laid_with(markup, Source::Markup, WANT, Some(&set), None);
        let spaced = tiles(&laid);
        let (fitted, factor) = spaced[0].drawn.fitted();
        assert_eq!((fitted.width, fitted.height, factor), (65, 20, 1));
        assert_eq!(spaced[0].step_x, Some(67.5));
        let shown = |x: usize| fitted.bgra[x * 4 + 3] > 0;
        let row: Vec<bool> = [0, 19, 20, 22, 23, 42, 43, 44, 45, 64]
            .into_iter()
            .map(shown)
            .collect();
        assert_eq!(
            row,
            [true, true, false, false, true, true, false, false, true, true]
        );
        assert!(!laid.opaque(laid.tile_id(0)));
        // A 1 by 9,000 px tile repeated across is no unit of 64 by 9,000,
        // past td-ui's axis: one a unit, from a copy at a factor.
        let markup = "<body style=margin:0><div style='width:10px;height:9000px;\
                      background:url(a.png) 0 0/1px 9000px repeat-x'></div>";
        let laid = laid_with(markup, Source::Markup, WANT, Some(&set), None);
        let huge = tiles(&laid);
        assert_eq!(huge.len(), 1);
        assert_eq!((huge[0].width, huge[0].height), (1, 9000));
        let (fitted, factor) = huge[0].drawn.fitted();
        assert_eq!((fitted.width, fitted.height, factor), (1, 4500, 2));
    }

    /// In a box with rounded corners, a layer's corners show what the box
    /// drew outside its curve: the ground at the top left pixel, not the
    /// picture.
    #[test]
    fn rounded_corners_cut_the_units() {
        let laid = one(
            "border-radius:20px;background-repeat:no-repeat;background-size:cover",
            1,
        );
        let memory = Budget::new(64 << 20).unwrap();
        let mut draws = Vec::new();
        paint(
            &laid,
            &mut measure(WANT),
            &frame(),
            frame().pane,
            &Marks::default(),
            &mut Scratch::new(&memory),
            &mut |d: Draw| draws.push(d),
        );
        let image = draws
            .iter()
            .position(|d| matches!(d.primitive, Primitive::Image { .. }))
            .unwrap();
        // A fill laid over the corner's top left pixel after the picture.
        let corner = draws[image + 1..].iter().any(|d| match d.primitive {
            Primitive::Fill { rect, .. } => {
                rect.x <= 0 && rect.y <= 0 && d.clip.x <= 0 && d.clip.y <= 0
            }
            _ => false,
        });
        assert!(corner, "{draws:?}");
    }
}
