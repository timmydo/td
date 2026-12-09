//! Inline pictures and their budgeted layout copies.
pub use td_picture::inline::*;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;
    use core::sync::atomic::AtomicBool;
    use td_alloc::{Budget, BudgetShared, BudgetVec, Resident};
    use td_html::document::NodeId;
    use td_layout::block::IntrinsicSize;
    use td_pixels::Fitted;

    /// A set laying an opaque 3x2 picture for `node`, its copies charged
    /// to `term`.
    pub(crate) fn set_of(node: NodeId, term: &Budget) -> Set {
        let bgra = [1, 2, 3, 255].repeat(6);
        let charge = term.charge(bgra.len()).unwrap();
        let capacity = bgra.capacity();
        let fitted = Fitted {
            width: 3,
            height: 2,
            bgra,
        };
        let inline = Inline::new(
            Resident::new(fitted, charge, capacity).unwrap(),
            (3, 2),
            None,
        );
        assert!(inline.opaque());
        let mut shown = BudgetVec::new(term).unwrap();
        shown
            .try_push(Shown::new(node, BudgetShared::new(term, inline).unwrap()))
            .unwrap();
        Set::new(shown, term, 32 << 20).unwrap()
    }

    #[test]
    fn placing_a_painted_svg_keeps_its_charge_blank_state_and_sizing() {
        let term = Budget::new(1024).unwrap();
        let baseline = term.used();
        for (ratio_only, blank, dimensions) in [
            (true, Blank::Measured, (None, None)),
            (false, Blank::Empty, (Some(128), Some(0))),
        ] {
            let fitted = Fitted::transparent(&term, 1, 1).unwrap();
            let bytes = fitted.bgra.capacity();
            let picture = Resident::new(fitted, term.charge(bytes).unwrap(), bytes).unwrap();
            let painted = td_picture::Painted {
                picture,
                natural: if ratio_only { (2.0, 1.0) } else { (2.0, 0.0) },
                ratio_only,
                scale: 1.0,
                short_of_room: false,
                object: None,
                blank: Some(blank),
            };
            let inline = Inline::from_painted(painted, None);
            assert_eq!(inline.blank(), Some(blank));
            let size = inline.intrinsic();
            assert_eq!((size.width, size.height), dimensions);
            assert_eq!(size.ratio, ratio_only.then_some((1 << 24, 1 << 23)));
            assert_eq!(term.used(), baseline + bytes);
            drop(inline);
            assert_eq!(term.used(), baseline);
        }
    }

    /// A set is ordered as it is made, so each picture is found by its
    /// node however the caller gave them.
    #[test]
    fn a_set_finds_each_picture_given_out_of_order() {
        let term = Budget::new(1 << 20).unwrap();
        let inline = |shade: u8| {
            let bgra = [shade, shade, shade, 255].to_vec();
            let charge = term.charge(4).unwrap();
            let fitted = Fitted {
                width: 1,
                height: 1,
                bgra,
            };
            BudgetShared::new(
                &term,
                Inline::new(Resident::new(fitted, charge, 4).unwrap(), (1, 1), None),
            )
            .unwrap()
        };
        let page = Budget::new(64 << 20).unwrap();
        let markup = "<img src=a><p>x<img src=b><p>y<img src=c><img>";
        let tree = crate::tree::Tree::parse(markup, crate::tree::Source::Markup, &page).unwrap();
        let nodes = tree.pictures();
        assert_eq!(nodes.len(), 3);
        let mut shown = BudgetVec::new(&term).unwrap();
        for (at, shade) in [(2, 90), (0, 20), (1, 50)] {
            shown
                .try_push(Shown::new(nodes[at], inline(shade)))
                .unwrap();
        }
        let set = Set::new(shown, &term, 0).unwrap();
        for (at, shade) in [(0, 20), (1, 50), (2, 90)] {
            let found = set.get(nodes[at]).unwrap();
            assert_eq!(found.picture().bgra[0], shade);
        }
        // A node with no picture laid: the document's own.
        let (bare, _) = tree.document().nodes().next().unwrap();
        assert!(set.get(bare).is_none());
    }

    #[test]
    fn fit_admits_and_releases_both_buffers_through_its_term() {
        let backing = Budget::with_reservation_limit(4096, usize::MAX).unwrap();
        let image = Fitted {
            width: 2,
            height: 2,
            bgra: vec![255; 16],
        };
        let inline = Inline::new(
            Resident::new(image, backing.charge(16).unwrap(), 16).unwrap(),
            (2, 2),
            None,
        );
        for attempts in 0..=2 {
            let term = Budget::with_reservation_limit(4096, attempts).unwrap();
            let mut work = u64::MAX;
            {
                let fit = inline.fit(3, 3, &term, &mut work, &AtomicBool::new(false));
                assert_eq!(fit.is_some(), attempts == 2);
            }
            assert_eq!(term.used(), Budget::metadata_bytes());
        }
    }

    /// A witness is told what dropped: the picture and each copy fitted
    /// from it; none is told without one.
    #[test]
    fn a_witness_is_told_each_drop() {
        let term = Budget::new(1 << 20).unwrap();
        let (tell, told) = std::sync::mpsc::channel();
        let witness: Witness = Box::leak(Box::new(move |what| {
            let _ = tell.send(what);
        }));
        let bgra = [9, 9, 9, 255].repeat(4);
        let fitted = Fitted {
            width: 2,
            height: 2,
            bgra,
        };
        let charge = term.charge(16).unwrap();
        let inline = Inline::new(
            Resident::new(fitted, charge, 16).unwrap(),
            (2, 2),
            Some(witness),
        );
        let mut work = u64::MAX;
        let copy = inline
            .fit(4, 4, &term, &mut work, &AtomicBool::new(false))
            .unwrap();
        drop(inline);
        assert_eq!(told.try_recv(), Ok("inline"));
        drop(copy);
        assert_eq!(told.try_recv(), Ok("fit"));
        assert!(told.try_recv().is_err());
        drop(Witnessed::none("page"));
    }

    /// A painted picture may keep the body it was painted from, shared,
    /// charged where it is kept and let go with the last holder; a
    /// decoded one is not painted; each keeps its density.
    #[test]
    fn a_painted_picture_keeps_its_body() {
        let term = Budget::new(1 << 20).unwrap();
        let pixel = || {
            let fitted = Fitted {
                width: 1,
                height: 1,
                bgra: [9, 9, 9, 255].to_vec(),
            };
            Resident::new(fitted, term.charge(4).unwrap(), 4).unwrap()
        };
        let decoded = Inline::new(pixel(), (1, 1), None);
        assert!(!decoded.is_painted());
        assert!(decoded.source().is_none());
        assert_eq!(decoded.density(), 1.0);
        let bodies = Budget::new(4096).unwrap();
        let empty = bodies.used();
        let mut body = BudgetVec::new(&bodies).unwrap();
        body.try_extend_from_slice(b"<svg/>").unwrap();
        let body = BudgetShared::new(&bodies, body).unwrap();
        let kept = bodies.used();
        let painted = Inline::painted(pixel(), (2.0, 1.0), None)
            .with_density(2.0)
            .with_source(body.try_clone().unwrap());
        assert!(painted.is_painted());
        assert!(Inline::ratio(pixel(), (2.0, 1.0), None).is_painted());
        assert_eq!(painted.density(), 2.0);
        assert_eq!(painted.source().unwrap().as_slice(), b"<svg/>");
        drop(body);
        assert_eq!(bodies.used(), kept);
        drop(painted);
        assert_eq!(bodies.used(), empty);
    }

    /// A picture's intrinsic size is its pixels over its density, in
    /// 1/64 CSS px, its ratio its pixels'; at 1, `picture_px`'s.
    #[test]
    fn a_pictures_intrinsic_size_is_its_pixels_over_its_density() {
        let term = Budget::new(1 << 20).unwrap();
        let inline = |natural: (usize, usize), density: f64| {
            let fitted = Fitted {
                width: 1,
                height: 1,
                bgra: [9, 9, 9, 255].to_vec(),
            };
            let charge = term.charge(4).unwrap();
            Inline::new(Resident::new(fitted, charge, 4).unwrap(), natural, None)
                .with_density(density)
        };
        let picture = |w, h, ratio| IntrinsicSize {
            ratio: Some(ratio),
            ..IntrinsicSize::picture(w, h)
        };
        for (natural, density, want) in [
            ((400, 300), 1.0, IntrinsicSize::picture_px(400, 300)),
            ((400, 300), 2.0, picture(200 * 64, 150 * 64, (400, 300))),
            ((400, 300), 1.25, picture(320 * 64, 240 * 64, (400, 300))),
            ((400, 300), 400.0 / 322.4, picture(20634, 15475, (400, 300))),
            (
                (400, 300),
                f64::INFINITY,
                IntrinsicSize {
                    ratio: None,
                    ..IntrinsicSize::picture(0, 0)
                },
            ),
            ((400, 300), 0.0, IntrinsicSize::picture_px(400, 300)),
            ((400, 300), f64::NAN, IntrinsicSize::picture_px(400, 300)),
            ((usize::MAX, 1), 0.5, picture(u32::MAX, 128, (u32::MAX, 1))),
        ] {
            let got = inline(natural, density).intrinsic();
            assert_eq!(
                (got.width, got.height, got.ratio),
                (want.width, want.height, want.ratio),
                "{natural:?} at {density}"
            );
        }
        // Its own size, as stored, whatever its density: what is fitted.
        assert_eq!(inline((400, 300), 2.0).natural(), (400, 300));
        // A set lays it at its own density, or at the one it is given.
        let page = Budget::new(64 << 20).unwrap();
        let tree =
            crate::tree::Tree::parse("<img src=a>", crate::tree::Source::Markup, &page).unwrap();
        let node = tree.pictures()[0];
        let set = |at: Option<f64>| {
            let shared = BudgetShared::new(&term, inline((400, 300), 2.0)).unwrap();
            let shown = Shown::new(node, shared);
            let shown = match at {
                Some(density) => shown.at(density),
                None => shown,
            };
            let mut all = BudgetVec::new(&term).unwrap();
            all.try_push(shown).unwrap();
            Set::new(all, &term, 0).unwrap()
        };
        let own = set(None).intrinsic(node).unwrap();
        assert_eq!((own.width, own.height), (Some(200 * 64), Some(150 * 64)));
        let given = set(Some(4.0)).intrinsic(node).unwrap();
        assert_eq!((given.width, given.height), (Some(100 * 64), Some(75 * 64)));
        // A painted one is laid at its natural size over its density,
        // fractions kept to 1/64, whatever its pixels (one here).
        let painted = |natural: (f64, f64), density: f64| {
            let fitted = Fitted {
                width: 1,
                height: 1,
                bgra: [9, 9, 9, 255].to_vec(),
            };
            let charge = term.charge(4).unwrap();
            Inline::painted(Resident::new(fitted, charge, 4).unwrap(), natural, None)
                .with_density(density)
        };
        let laid = |natural: (f64, f64), density: f64| {
            let got = painted(natural, density).intrinsic();
            (got.width, got.height, got.ratio)
        };
        let sized = |w: u32, h: u32| (Some(w), Some(h), Some((w, h)));
        assert_eq!(laid((7.5, 12.0), 1.0), sized(480, 768));
        assert_eq!(laid((1.5, 100.0), 1.0), sized(96, 6400));
        assert_eq!(laid((0.4, 40.0), 1.0), sized(26, 2560));
        assert_eq!(laid((7.5, 12.0), 0.0), sized(480, 768));
        let (w, h, ratio) = laid((7.5, 12.0), 2.0);
        assert_eq!((w, h, ratio), (Some(240), Some(384), Some((480, 768))));
        // A zero side, or one too small to keep, lays it 0 with no ratio.
        for natural in [(0.0, 40.0), (40.0, 0.0), (1e-40, 5e8), (f64::NAN, 4.0)] {
            let (w, h, ratio) = laid(natural, 1.0);
            assert_eq!(ratio, None, "{natural:?}");
            assert!(w == Some(0) || h == Some(0), "{natural:?}");
        }
        // One past a layout's sizes saturates.
        let (w, _, _) = laid((2.5e57, 5e8), 1.0);
        assert_eq!(w, Some(u32::MAX));
        let shared = BudgetShared::new(&term, painted((10.0, 6.0), 1.0)).unwrap();
        let mut all = BudgetVec::new(&term).unwrap();
        all.try_push(Shown::new(node, shared).at(4.0)).unwrap();
        let given = Set::new(all, &term, 0).unwrap().intrinsic(node).unwrap();
        assert_eq!((given.width, given.height), (Some(160), Some(96)));
        // A ratio alone is laid by it at any density, kept to one part in
        // 2^24, a thin one still a ratio; none that is not one.
        let ratio = |ratio: (f64, f64), density: f64| {
            let fitted = Fitted {
                width: 1,
                height: 1,
                bgra: [9, 9, 9, 255].to_vec(),
            };
            let charge = term.charge(4).unwrap();
            let inline = Inline::ratio(Resident::new(fitted, charge, 4).unwrap(), ratio, None)
                .with_density(density);
            let got = inline.intrinsic();
            (got.width, got.height, got.ratio)
        };
        let side = 1 << 24;
        assert_eq!(ratio((4.0, 1.0), 1.0), (None, None, Some((side, side / 4))));
        assert_eq!(ratio((1.0, 4.0), 2.0), (None, None, Some((side / 4, side))));
        assert_eq!(ratio((1e-9, 1.0), 1.0), (None, None, Some((1, side))));
        for none in [
            (0.0, 1.0),
            (1.0, 0.0),
            (1.0, f64::NAN),
            (f64::INFINITY, 1.0),
            (-1.0, -2.0),
        ] {
            assert_eq!(ratio(none, 1.0), (None, None, None), "{none:?}");
        }
        // No larger than it was without a density, but for the box it
        // was painted for and its serial: 8 bytes each, a KiB each at
        // `MAX_PICTURES`. A `u32` serial would save nothing: the fields
        // beside it leave less than 4 bytes of padding.
        assert!(std::mem::size_of::<Inline>() <= 128);
    }
}
