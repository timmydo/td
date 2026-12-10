use td_draw::{Rect, Surface, XrgbBuffer};
use td_pixels::Fitted;

#[test]
#[allow(clippy::unwrap_used)]
fn mutable_rows_exclude_padding_and_excess_storage() {
    let surface = Surface::new(1, 2, Default::default()).unwrap();
    let mut bytes = [0xaa; 20];
    let mut buffer = XrgbBuffer::new(&mut bytes, surface, 8).unwrap();
    assert!(buffer.row_mut(usize::MAX).is_none());
    for y in 0..2 {
        let row = buffer.row_mut(y).unwrap();
        assert_eq!(row.len(), 1);
        row.fill([0; 4]);
    }
    assert_eq!(
        bytes,
        [
            0, 0, 0, 0, 0xaa, 0xaa, 0xaa, 0xaa, 0, 0, 0, 0, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa,
            0xaa, 0xaa
        ]
    );
}

#[test]
#[allow(clippy::unwrap_used)]
fn clipped_fill_and_picture_touch_only_the_visible_span() {
    let surface = Surface::new(2, 2, Default::default()).unwrap();
    let damage = Rect {
        x: 1,
        y: 1,
        width: 20,
        height: 20,
    };
    let sentinel = [0xaa; 4];
    let mut pixels = [sentinel; 7];
    let mut buffer = XrgbBuffer::new(pixels.as_flattened_mut(), surface, 12).unwrap();
    buffer.fill(damage, surface.bounds(), 0x204060);
    let image = Fitted {
        width: 1,
        height: 1,
        bgra: vec![0, 0, 128, 128],
    };
    buffer.image(surface.bounds(), damage, &image);
    assert_eq!(
        pixels,
        [
            sentinel,
            sentinel,
            sentinel,
            sentinel,
            [48, 32, 144, 255],
            sentinel,
            sentinel
        ]
    );
}

#[test]
#[allow(clippy::unwrap_used)]
fn a_missing_source_span_does_not_wrap_into_storage() {
    let surface = Surface::new(1, 1, Default::default()).unwrap();
    let image = Fitted {
        width: usize::MAX,
        height: 3,
        bgra: vec![0xff; 4],
    };
    let mut bytes = [0xaa; 4];
    let mut buffer = XrgbBuffer::new(&mut bytes, surface, 4).unwrap();
    let rect = Rect {
        x: 0,
        y: -2,
        width: 1,
        height: 3,
    };
    buffer.image(surface.bounds(), rect, &image);
    assert_eq!(bytes, [0xaa; 4]);
}
