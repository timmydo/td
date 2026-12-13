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

#[test]
#[allow(clippy::unwrap_used)]
fn magnified_damage_matches_the_same_crop_of_an_exact_fit() {
    let surface = Surface::new(7, 4, Default::default()).unwrap();
    let image = Fitted {
        width: 3,
        height: 2,
        bgra: vec![
            1, 2, 3, 255, 10, 20, 30, 100, 0, 0, 0, 0, 0, 0, 0, 0, 4, 5, 6, 255, 32, 32, 32, 64,
        ],
    };
    let rect = Rect {
        x: -1,
        y: -1,
        width: 20,
        height: 8,
    };
    let clip = Rect {
        x: 1,
        y: 0,
        width: 5,
        height: 3,
    };
    let allocation = td_alloc::Alloc::UNLIMITED;
    for factor in [0usize, 1, 2, 3] {
        let scale = factor.max(1);
        let fitted = image.fit_exact(&allocation, 3 * scale, 2 * scale).unwrap();
        let mut expected = [0x77; 136];
        let mut actual = expected;
        XrgbBuffer::new(&mut expected, surface, 32)
            .unwrap()
            .image(clip, rect, &fitted);
        XrgbBuffer::new(&mut actual, surface, 32)
            .unwrap()
            .image_scaled(clip, rect, &image, factor);
        assert_ne!(expected, [0x77; 136], "empty reference at factor {factor}");
        assert_eq!(actual, expected, "factor {factor}");
    }
}

#[test]
#[allow(clippy::unwrap_used)]
fn packed_rgb_overlaps_its_source_and_skips_padding_and_tail() {
    let surface = Surface::new(3, 2, Default::default()).unwrap();
    for stride in [12, 16, 32] {
        let mut bytes = [0xaa; 71];
        let expected: Vec<u8> = (1..=18).collect();
        let mut buffer = XrgbBuffer::new(&mut bytes, surface, stride).unwrap();
        for y in 0..2 {
            for (x, out) in buffer.row_mut(y).unwrap().iter_mut().enumerate() {
                let red = (y * 3 + x) as u8 * 3 + 1;
                *out = [red + 2, red + 1, red, 0xfe];
            }
        }
        let before = bytes;
        let len = XrgbBuffer::new(&mut bytes, surface, stride)
            .unwrap()
            .pack_rgb();
        assert_eq!(bytes.get(..len), Some(expected.as_slice()));
        assert_eq!(bytes.get(len..), before.get(len..));
    }
}

#[test]
#[allow(clippy::unwrap_used)]
fn ppm_parts_check_header_space_before_packing_the_pixels() {
    let surface = Surface::new(1, 2, Default::default()).unwrap();
    let mut pixels = [3, 2, 1, 0, 9, 9, 9, 9, 6, 5, 4, 0, 8, 8, 8, 8];
    let original = pixels;
    let mut short = [0; 10];
    assert!(XrgbBuffer::new(&mut pixels, surface, 8)
        .unwrap()
        .ppm_parts(&mut short)
        .is_err());
    assert_eq!(pixels, original);
    let mut scratch = [0; 11];
    let base = pixels.as_ptr();
    let (header, rgb) = XrgbBuffer::new(&mut pixels, surface, 8)
        .unwrap()
        .ppm_parts(&mut scratch)
        .unwrap();
    assert_eq!(header, b"P6\n1 2\n255\n");
    assert_eq!(rgb, [1, 2, 3, 4, 5, 6]);
    assert_eq!(rgb.as_ptr(), base);
    assert_eq!(pixels.get(6..), original.get(6..));
}

#[test]
#[allow(clippy::unwrap_used)]
fn ppm_growth_is_fallible_and_preserves_rgb_for_retry() {
    use td_font::prose::GeometryError::{InvalidArgument, Limit};

    let surface = Surface::new(1, 1, Default::default()).unwrap();
    let none = td_alloc::Alloc::new(0);
    let one = td_alloc::Alloc::new(1);
    for mut malformed in [vec![1, 2], vec![1, 2, 3, 4]] {
        let original = malformed.clone();
        assert_eq!(
            surface.prepend_ppm_header_in(&one, &mut malformed),
            Err(InvalidArgument)
        );
        assert_eq!(malformed, original);
    }
    let mut rgb = vec![1, 2, 3];
    let invalid = Surface {
        width: usize::MAX,
        ..surface
    };
    assert_eq!(
        invalid.prepend_ppm_header_in(&one, &mut rgb),
        Err(InvalidArgument)
    );
    assert_eq!(surface.prepend_ppm_header_in(&none, &mut rgb), Err(Limit));
    assert_eq!(rgb, [1, 2, 3]);
    surface.prepend_ppm_header_in(&one, &mut rgb).unwrap();
    assert_eq!(rgb, b"P6\n1 1\n255\n\x01\x02\x03");
    let base = rgb.as_ptr();
    rgb.clear();
    rgb.extend_from_slice(&[4, 5, 6]);
    surface.prepend_ppm_header_in(&none, &mut rgb).unwrap();
    assert_eq!(rgb, b"P6\n1 1\n255\n\x04\x05\x06");
    assert_eq!(rgb.as_ptr(), base);
}
