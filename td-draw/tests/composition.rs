use td_draw::{Composition, Draw, Primitive, Rect, Surface};
use td_pixels::{Fitted, Picture};

struct Tile {
    surface: Surface,
    picture: Fitted,
}

impl Composition for Tile {
    fn surface(&self) -> Surface {
        self.surface
    }

    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let rect = self.surface.bounds();
        if let Some(clip) = rect.intersection(damage) {
            sink(Draw {
                clip,
                primitive: Primitive::Image { id: 7, rect },
            });
        }
    }

    fn picture(&self, id: u64, with: &mut dyn FnMut(&Fitted)) {
        if id == 7 {
            with(&self.picture);
        }
    }
}

#[test]
#[allow(clippy::unwrap_used)]
fn headless_scene_streams_damage_and_lends_the_named_picture() {
    let tile = Tile {
        surface: Surface::new(2, 1, Default::default()).unwrap(),
        picture: Picture::new(2, 1, vec![0, 0, 0, 0, 1, 2, 3, 255])
            .unwrap()
            .into_fitted(),
    };
    let scene: &dyn Composition = &tile;
    let damage = Rect {
        x: 1,
        y: 0,
        width: 3,
        height: 1,
    };
    let mut pixels = Vec::new();
    scene.emit(damage, &mut |draw| {
        assert_eq!(draw.clip, Rect { width: 1, ..damage });
        if let Primitive::Image { id, rect } = draw.primitive {
            assert_eq!(rect, scene.surface().bounds());
            scene.picture(id, &mut |picture| pixels.push(picture.pixel(1, 0)));
        }
    });
    assert_eq!(pixels, [Some([3, 2, 1, 255])]);
}

#[test]
#[allow(clippy::unwrap_used)]
fn borrowed_psf_capture_packs_the_painted_frame_in_caller_storage() {
    use td_draw::{GlyphStyle, XrgbBuffer};
    use td_font::cell::CellFont;
    use td_font::psf2::Face;

    struct Letter(Surface);
    impl Composition for Letter {
        fn surface(&self) -> Surface {
            self.0
        }
        fn emit(&self, clip: Rect, sink: &mut dyn FnMut(Draw)) {
            sink(Draw {
                clip,
                primitive: Primitive::Glyph {
                    x: 0,
                    y: 0,
                    scalar: 'A',
                    style: GlyphStyle::regular(0x010203, 0),
                },
            });
        }
    }

    let mut file = vec![0x72, 0xb5, 0x4a, 0x86];
    for word in [0u32, 32, 1, 2, 16, 16, 8] {
        file.extend_from_slice(&word.to_le_bytes());
    }
    file.extend_from_slice(&[0; 16]);
    file.extend_from_slice(&[0x80; 16]);
    file.extend_from_slice(b" \xffA\xff");
    let face = Face::parse(&file).unwrap();
    let mut words = [0; 257];
    let index = face.index_in(&mut words[..]).unwrap();
    let cells = CellFont::new(&index, face.bitmaps().1).unwrap();
    let surface = Surface::new(2, 1, Default::default()).unwrap();
    let mut pixels = [0x78; 16];
    let smaller = Letter(Surface {
        width: 1,
        ..surface
    });
    assert!(XrgbBuffer::new(&mut pixels, surface, 12)
        .unwrap()
        .capture_rgb(&smaller, &cells)
        .is_err());
    assert_eq!(pixels, [0x78; 16]);
    let len = XrgbBuffer::new(&mut pixels, surface, 12)
        .unwrap()
        .capture_rgb(&Letter(surface), &cells)
        .unwrap();
    assert_eq!(len, 6);
    assert_eq!(
        pixels.get(..len),
        Some([1, 2, 3, 0x78, 0x78, 0x78].as_slice())
    );
    assert_eq!(pixels.get(8..), Some([0x78; 8].as_slice()));

    let mut scratch = td_draw::FrameScratch::default();
    let none = td_alloc::Alloc::new(0);
    let bitmap = || CellFont::new(&index, face.bitmaps().1);
    assert_eq!(
        scratch.capture(&none, &Letter(surface), bitmap),
        Err(td_font::prose::GeometryError::Limit)
    );
    let (_, rgb) = scratch
        .capture(&td_alloc::Alloc::new(1), &Letter(surface), bitmap)
        .unwrap();
    assert_eq!(rgb, [1, 2, 3, 0, 0, 0]);
    let ptr = rgb.as_ptr();
    let invalid = Letter(Surface {
        width: 0,
        ..surface
    });
    let mut loaded = false;
    assert_eq!(
        scratch.capture(&none, &invalid, || {
            loaded = true;
            bitmap()
        }),
        Err(td_font::prose::GeometryError::InvalidArgument)
    );
    assert!(!loaded);
    let (_, rgb) = scratch.capture(&none, &smaller, bitmap).unwrap();
    assert_eq!(rgb, [1, 2, 3]);
    let owned = scratch.into_storage();
    assert_eq!(owned.as_ptr(), ptr);
    assert_eq!(owned, [1, 2, 3]);
}
