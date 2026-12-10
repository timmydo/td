use td_alloc::Budget;
use td_draw::prose::{draw, wrap, Run};
use td_draw::{Draw, GlyphStyle, Primitive, Rect};
use td_font::prose::{Metrics, Scale};

#[test]
#[allow(clippy::unwrap_used)]
fn headless_measurement_hit_testing_and_draw_share_one_line() {
    let budget = Budget::new(64 << 10).unwrap();
    let mut metrics = Metrics::from_data_in(None, Scale::new(1).unwrap(), &budget);
    let style = GlyphStyle::regular(0, 0xffffff);
    let runs = [
        Run {
            text: "é ",
            style,
            tag: 3,
        },
        Run {
            text: "Hi",
            style,
            tag: 7,
        },
    ];
    let lines = wrap(&mut metrics, &runs, 24, &budget).unwrap();
    assert_eq!(lines.len(), 2);
    let first = lines.first().unwrap();
    let second = lines.last().unwrap();
    assert_eq!(
        first.hit(7).map(|p| (p.tag, p.text.clone())),
        Some((3, 0..2))
    );
    assert!(first.hit(8).is_none());
    assert_eq!(second.hit(15).map(|p| p.tag), Some(7));
    assert!(second.hit(16).is_none());

    let bounds = Rect {
        x: 5,
        y: 4,
        width: 16,
        height: 16,
    };
    let damage = Rect {
        x: 13,
        width: 8,
        ..bounds
    };
    let mut glyphs = Vec::new();
    draw(second, (5, 4), bounds, damage, &mut |op| glyphs.push(op));
    let glyph = |x, scalar| Draw {
        clip: damage,
        primitive: Primitive::Glyph {
            x,
            y: 4,
            scalar,
            style,
        },
    };
    assert_eq!(glyphs, [glyph(5, 'H'), glyph(13, 'i')]);
}
