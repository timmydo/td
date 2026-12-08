//! The view: pages stacked with their gaps, fitted across, scrolled and
//! zoomed within the document, and the tiles of what it shows.

#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use td_alloc::Budget;
use td_pdf_paint::view::{Layout, Placed, View, GAP, TILE};

fn layout(pages: &[(f64, f64)]) -> Layout {
    let budget = Budget::new(1 << 20).unwrap();
    let mut layout = Layout::new(&budget).unwrap();
    for &(w, h) in pages {
        layout.add(w, h).unwrap();
    }
    layout
}

fn tiles(view: &View, layout: &Layout) -> Vec<Placed> {
    let mut all = Vec::new();
    view.tiles(layout, &mut |placed| all.push(placed));
    all
}

#[test]
fn pages_stack_with_their_gaps_and_fit_the_width() {
    let layout = layout(&[(600.0, 800.0), (600.0, 800.0), (300.0, 400.0)]);
    let view = View::new(&layout, 624, 500, 1.0);
    // 600 points across 624 pixels less two gaps: one pixel a point.
    assert_eq!(view.zoom, 1.0);
    assert_eq!(view.page(&layout, 0), Some((GAP, GAP, 600, 800)));
    assert_eq!(
        view.page(&layout, 1),
        Some((GAP, 800.0 + 2.0 * GAP, 600, 800))
    );
    // A narrower page is centred.
    assert_eq!(
        view.page(&layout, 2),
        Some((162.0, 1600.0 + 3.0 * GAP, 300, 400))
    );
    assert_eq!(view.extent(&layout), (624.0, 2000.0 + 4.0 * GAP));
    assert_eq!(view.current(&layout), 0);
}

#[test]
fn scrolling_stays_within_the_document() {
    let layout = layout(&[(600.0, 800.0), (600.0, 800.0)]);
    let mut view = View::new(&layout, 624, 500, 1.0);
    view.scroll(&layout, -50.0, -50.0);
    assert_eq!((view.x, view.y), (0.0, 0.0));
    view.scroll(&layout, 0.0, 1e9);
    let (_, height) = view.extent(&layout);
    assert_eq!(view.y, height - 500.0);
    assert_eq!(view.current(&layout), 1);
    view.go_to(&layout, 0);
    assert_eq!(view.y, 0.0);
    view.scroll(&layout, 0.0, f64::NAN);
    assert_eq!(view.y, 0.0);
}

#[test]
fn zooming_keeps_the_point_under_the_anchor() {
    let layout = layout(&[(600.0, 800.0), (600.0, 800.0)]);
    let mut view = View::new(&layout, 624, 500, 1.0);
    view.scroll(&layout, 0.0, 900.0);
    let page = view.page(&layout, 1).unwrap();
    // The point 100 points down page 2, at the viewport's middle.
    let (ax, ay) = (312.0, page.1 + 100.0 - view.y);
    view.zoom_to(&layout, 2.0, (ax, ay));
    assert_eq!(view.zoom, 2.0);
    let page = view.page(&layout, 1).unwrap();
    assert!((view.y + ay - (page.1 + 200.0)).abs() < 1.5, "{view:?}");
    // Bounded, and fitted again.
    view.zoom_to(&layout, 1e9, (0.0, 0.0));
    assert_eq!(view.zoom, td_pdf_paint::MAX_SCALE);
    view.zoom_to(&layout, 0.0, (0.0, 0.0));
    assert_eq!(view.zoom, 0.1);
    view.fit_width(&layout);
    assert_eq!(view.zoom, 1.0);
}

#[test]
fn a_scaled_surface_and_a_resize_refit_the_width() {
    let layout = layout(&[(600.0, 800.0)]);
    let mut view = View::new(&layout, 624, 500, 1.0);
    view.fit_to(&layout, 1248, 1000, 2.0);
    assert_eq!(view.zoom, 2.0);
    assert_eq!(view.page(&layout, 0), Some((24.0, 24.0, 1200, 1600)));
    view.step(&layout, true);
    assert!(!view.fit);
    let zoom = view.zoom;
    view.fit_to(&layout, 1000, 1000, 2.0);
    assert_eq!(view.zoom, zoom);
}

#[test]
fn the_tiles_shown_cover_the_viewport_and_no_more() {
    let layout = layout(&[(1200.0, 1600.0), (1200.0, 1600.0)]);
    let mut view = View::new(&layout, 1224, 700, 1.0);
    let shown = tiles(&view, &layout);
    // Page 1's first two rows of three columns: 1200 = 512 + 512 + 176.
    assert_eq!(shown.len(), 6);
    assert!(shown.iter().all(|p| p.key.page == 0));
    assert_eq!(shown[2].tile.width, 1200 - 2 * TILE);
    assert_eq!((shown[3].tile.left, shown[3].tile.top), (0, TILE as i32));
    // Each tile's place is the page's place plus its offset.
    for placed in &shown {
        assert_eq!(placed.x, GAP as i64 + i64::from(placed.tile.left));
        assert_eq!(placed.y, GAP as i64 + i64::from(placed.tile.top));
    }
    // Across the gap: the end of page 1 and the start of page 2.
    view.scroll(&layout, 0.0, 1400.0);
    let shown = tiles(&view, &layout);
    let pages: Vec<usize> = shown.iter().map(|p| p.key.page).collect();
    assert!(pages.contains(&0) && pages.contains(&1), "{pages:?}");
    for placed in &shown {
        let (x, y) = (placed.x, placed.y);
        let (w, h) = (placed.tile.width as i64, placed.tile.height as i64);
        assert!(x < 1224 && y < 700 && x + w > 0 && y + h > 0, "{placed:?}");
    }
    // Another zoom is another tile.
    let before = shown[0].key;
    view.step(&layout, false);
    assert!(tiles(&view, &layout)
        .iter()
        .all(|p| p.key.zoom != before.zoom));
}

#[test]
fn many_pages_are_found_by_search() {
    let sizes: Vec<(f64, f64)> = (0..10_000)
        .map(|i| (600.0, 400.0 + (i % 7) as f64))
        .collect();
    let layout = layout(&sizes);
    let mut view = View::new(&layout, 624, 500, 1.0);
    view.go_to(&layout, 7_777);
    assert_eq!(view.current(&layout), 7_777);
    let shown = tiles(&view, &layout);
    assert_eq!(shown.first().unwrap().key.page, 7_777);
    // A page of no size is a point square.
    let odd = layout_with_nothing();
    assert_eq!(odd.size(0), Some((1.0, 1.0)));
}

fn layout_with_nothing() -> Layout {
    layout(&[(0.0, f64::NAN)])
}

#[test]
fn a_scale_change_keeps_the_zoom_within_its_bound() {
    let layout = layout(&[(600.0, 800.0)]);
    let mut view = View::new(&layout, 624, 500, 1.0);
    view.zoom_to(&layout, 12.0, (0.0, 0.0));
    view.fit = false;
    view.fit_to(&layout, 1248, 1000, 2.0);
    assert_eq!(view.zoom, td_pdf_paint::MAX_SCALE);
    assert_eq!(view.scale, 2.0);
    view.fit_to(&layout, 624, 500, 1.0);
    assert_eq!(view.zoom, 8.0);
}

#[test]
fn a_page_past_any_drawn_is_held_to_its_bound() {
    let huge = 1e300;
    let layout = layout(&[(huge, huge), (huge, huge), (600.0, 800.0)]);
    assert_eq!(
        layout.size(0),
        Some((td_pdf_paint::view::MAX_SIDE, td_pdf_paint::view::MAX_SIDE))
    );
    let mut view = View::new(&layout, 624, 500, 1.0);
    // At the least zoom, every tile shown lies in the viewport.
    view.scroll(&layout, 1e18, 1e18);
    let (width, height) = view.extent(&layout);
    assert!(width.is_finite() && height.is_finite());
    assert!(view.current(&layout) >= 1);
    let shown = tiles(&view, &layout);
    assert!(!shown.is_empty());
    for placed in &shown {
        assert!(placed.x < 624 && placed.y < 500, "{placed:?}");
    }
    view.zoom_to(&layout, td_pdf_paint::MAX_SCALE, (0.0, 0.0));
    view.go_to(&layout, 1);
    assert!(!tiles(&view, &layout).is_empty());
}

#[test]
fn a_page_refused_its_storage_leaves_the_layout_whole() {
    for limit in (256..4096).step_by(16) {
        let Ok(budget) = Budget::new(limit) else {
            continue;
        };
        let Ok(mut layout) = Layout::new(&budget) else {
            continue;
        };
        while layout.add(100.0, 100.0).is_ok() {}
        let view = View::new(&layout, 124, 124, 1.0);
        for page in 0..layout.pages() {
            assert!(view.page(&layout, page).is_some(), "{limit}: {page}");
        }
        assert!(view.page(&layout, layout.pages()).is_none(), "{limit}");
    }
}

#[test]
fn turning_a_page_moves_from_the_page_at_the_top() {
    // Pages much shorter than the viewport: the page at the middle is
    // pages past the one at the top.
    let layout = layout(&[(600.0, 100.0); 20]);
    let mut view = View::new(&layout, 624, 600, 1.0);
    view.go_to(&layout, 5);
    assert_eq!(view.top(&layout), 5);
    assert!(view.current(&layout) > 5);
    let y = view.y;
    view.go_to(&layout, view.top(&layout) - 1);
    assert_eq!(view.top(&layout), 4);
    assert!(view.y < y);
    view.go_to(&layout, view.top(&layout) + 1);
    assert_eq!(view.top(&layout), 5);
    assert_eq!(view.y, y);
}

#[test]
fn fitting_the_width_at_the_top_stays_at_the_top() {
    // A page wider than the viewport: its zoom is below one.
    let layout = layout(&[(1200.0, 1600.0), (1200.0, 1600.0)]);
    let mut view = View::new(&layout, 624, 500, 1.0);
    assert_eq!(view.zoom, 0.5);
    assert_eq!(view.y, 0.0);
    // Narrowed while at the top, it refits and stays there.
    view.fit_to(&layout, 500, 500, 1.0);
    assert!(view.zoom < 0.5);
    assert_eq!(view.y, 0.0);
}
