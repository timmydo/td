use super::*;

fn request() -> Request {
    let surface = Surface::new(1920, 1200, Scale::new(2).unwrap()).unwrap();
    let pane = Rect {
        x: 20,
        y: 40,
        width: 900,
        height: 600,
    };
    Request {
        ticket: u64::MAX - 3,
        surface,
        pane,
        damage: Rect {
            x: 42,
            y: 56,
            width: 200,
            height: 140,
        },
    }
}

fn fill() -> Draw {
    let req = request();
    Draw {
        clip: req.damage,
        primitive: Primitive::Fill {
            rect: req.damage,
            color: 0x18abcdef,
        },
    }
}

fn glyph(style: GlyphStyle) -> Draw {
    Draw {
        clip: request().damage,
        primitive: Primitive::Glyph {
            x: -30,
            y: 71,
            scalar: '🦀',
            style,
        },
    }
}

fn picture() -> Draw {
    Draw {
        clip: request().damage,
        primitive: Primitive::Image {
            id: u64::MAX,
            rect: request().pane,
        },
    }
}

fn write<'a>(buf: &'a mut [u8], draws: &[Draw]) -> Result<&'a [u8], Error> {
    let mut encoder = Encoder::new(buf, request().ticket)?;
    for &draw in draws {
        encoder.draw(draw)
    }
    encoder.finish()
}

fn reject(bytes: &[u8], req: Request) -> Error {
    replay(bytes, req, |_| false, |_| panic!("partial reply")).unwrap_err()
}

#[test]
fn draw_order_values_and_grants_survive_the_wire() {
    let a = GlyphStyle::regular(123, 456);
    let b = GlyphStyle::medium(0xfe012345, 0xab298312).with_size(Size::new(192).unwrap());
    let draws = [
        fill(),
        glyph(a),
        glyph(b.bold().with_family(TextFamily::Serif)),
        glyph(a.italic().with_family(TextFamily::Sans)),
        picture(),
        glyph(b.italic().bold().with_family(TextFamily::Page(15))),
        glyph(b.with_family(TextFamily::Mono)),
        fill(),
    ];
    let mut buf = [0; 512];
    let bytes = write(&mut buf, &draws).unwrap();
    assert_eq!(bytes.len(), HEADER + 2 * 13 + 5 * 32 + 33);
    let mut expected = draws.iter();
    let admitted = |r| match r {
        Resource::Face(i) => i == 15,
        Resource::Picture(id, rect) => id == u64::MAX && rect == request().pane,
    };
    assert_eq!(
        replay(bytes, request(), admitted, |d| assert_eq!(
            Some(&d),
            expected.next()
        )),
        Ok(draws.len())
    );
    assert!(expected.next().is_none());
    assert_eq!(reject(bytes, request()), Error::Resource);
    assert_eq!(
        replay(
            bytes,
            request(),
            |r| matches!(r, Resource::Picture(..)),
            |_| panic!()
        ),
        Err(Error::Resource)
    );
    let empty = write(&mut buf, &[]).unwrap();
    assert_eq!(replay(empty, request(), |_| false, |_| panic!()), Ok(0));
}

#[test]
fn storage_failure_or_invalid_command_never_finishes_a_prefix() {
    assert!(matches!(Encoder::new(&mut [0; 15], 7), Err(Error::Storage)));
    assert_eq!(
        write(&mut [0; HEADER + 13], &[fill(), fill()]),
        Err(Error::Storage)
    );
    let mut buf = [0; 256];
    let mut bad = fill();
    bad.clip.x = -1;
    assert_eq!(write(&mut buf, &[bad, fill()]), Err(Error::Bounds));
    bad.primitive = Primitive::Mark {
        x: 1,
        y: 2,
        scalar: 'A',
        ink: 1,
    };
    bad.clip = request().damage;
    assert_eq!(write(&mut buf, &[fill(), bad, fill()]), Err(Error::Format));
    for place in [16, 251, 252, 255] {
        let draw = glyph(GlyphStyle::regular(0, 0).with_family(TextFamily::Page(place)));
        let frame = write(&mut buf, &[draw]).unwrap();
        assert_eq!(reject(frame, request()), Error::Resource);
        assert_eq!(
            replay(
                frame,
                request(),
                |r| matches!(r,Resource::Face(n) if n==place),
                |d| assert_eq!(d, draw)
            ),
            Ok(1)
        );
    }
    let mut bad = glyph(GlyphStyle::regular(0, 0));
    if let Primitive::Glyph { x, .. } = &mut bad.primitive {
        *x = i64::MAX;
    }
    assert_eq!(write(&mut buf, &[bad]), Err(Error::Bounds));
}

#[test]
fn malformed_late_commands_and_stale_frames_never_dispatch() {
    let mut buf = [0; 128];
    let len = write(&mut buf, &[fill(), glyph(GlyphStyle::regular(0, 0))])
        .unwrap()
        .len();
    for n in 0..len {
        reject(&buf[..n], request());
    }
    assert_eq!(reject(&buf[..len + 1], request()), Error::Format);
    assert_eq!(
        reject(
            &buf[..len],
            Request {
                ticket: 42,
                ..request()
            }
        ),
        Error::Stale
    );
    for (i, value, err) in [
        (0, 0, Error::Format),
        (12, 1, Error::Format),
        (15, 1, Error::Work),
        (29, 40, Error::Bounds),
        (33, 0, Error::Bounds),
        (37, 3, Error::Format),
        (49, 255, Error::Format),
        (58, 16, Error::Format),
        (59, 255, Error::Resource),
        (60, 5, Error::Format),
    ] {
        let mut bad = buf;
        bad[i] = value;
        assert_eq!(reject(&bad[..len], request()), err, "offset {i}");
    }
    for i in 0..len {
        for bit in 0..8 {
            let mut changed = buf;
            changed[i] ^= 1 << bit;
            let mut count = 0;
            let result = replay(&changed[..len], request(), |_| false, |_| count += 1);
            assert_eq!(count, result.unwrap_or(0));
        }
    }
}

#[test]
fn window_supplies_the_limits_even_for_valid_commands() {
    let mut buf = [0; 512];
    let req = request();
    let bytes = write(&mut buf, &[fill()]).unwrap();
    let mut invalid = req;
    invalid.surface.width = 0;
    assert_eq!(reject(bytes, invalid), Error::Bounds);
    invalid = req;
    invalid.pane.x = -1;
    assert_eq!(reject(bytes, invalid), Error::Bounds);
    invalid = req;
    invalid.damage.x += 1;
    assert_eq!(reject(bytes, invalid), Error::Bounds);
    let mut shifted = fill();
    if let Primitive::Fill { rect, .. } = &mut shifted.primitive {
        rect.x = 77
    }
    assert_eq!(write(&mut buf, &[shifted]), Err(Error::Bounds));
    let mut deep = fill();
    if let Primitive::Fill { rect, .. } = &mut deep.primitive {
        rect.y = -3_000_000_000;
        rect.height = u32::MAX;
    }
    assert_eq!(
        replay(
            write(&mut buf, &[deep]).unwrap(),
            req,
            |_| false,
            |d| assert_eq!(d, fill())
        ),
        Ok(1)
    );
    let mut shifted = picture();
    if let Primitive::Image { rect, .. } = &mut shifted.primitive {
        rect.x = 120
    }
    assert_eq!(
        reject(write(&mut buf, &[shifted]).unwrap(), req),
        Error::Bounds
    );
    let tight = Request {
        pane: req.damage,
        ..req
    };
    let bytes = write(&mut buf, &[fill(); 9]).unwrap();
    assert_eq!(reject(bytes, tight), Error::Work);
    let bytes = write(&mut buf, &[picture(); 2]).unwrap();
    assert_eq!(
        replay(bytes, tight, |_| true, |_| panic!()),
        Err(Error::Work)
    );
    let small = Rect {
        width: 8,
        height: 8,
        ..req.damage
    };
    for family in [TextFamily::Cell, TextFamily::Sans] {
        let mut cell = glyph(
            GlyphStyle::regular(0, 0)
                .with_family(family)
                .with_size(Size::new(6).unwrap()),
        );
        cell.clip = small;
        let bytes = write(&mut buf, &[cell]).unwrap();
        assert_eq!(
            reject(
                bytes,
                Request {
                    pane: small,
                    damage: small,
                    ..req
                }
            ),
            Error::Work
        );
    }
}

#[test]
fn scrolled_paint_replays_in_original_order() {
    use crate::page::tests::{laid, WANT};
    use crate::paint::{paint, Frame, Marks, Scratch};
    use crate::pipeline::tests::measure;
    let page=laid("<body style='background:#ddd'><div style='background:red;padding:10px;height:400px'>A<br>B<br>C<br>D<br>E<br>F</div>");
    let root = td_alloc::Budget::new(32 << 20).unwrap();
    let mut scratch = Scratch::new(&root);
    let mut storage = [0; 4096];
    let mut expected = td_alloc::BudgetVec::new(&root).unwrap();
    let mut req = request();
    req.surface.scale = Scale::default();
    let frame = Frame {
        pane: req.pane,
        x: 0,
        y: 16,
        scale: 1,
        zoom: Default::default(),
        fixed: (0, 0),
    };
    let mut encoder = Encoder::new(&mut storage, req.ticket).unwrap();
    let painted = paint(
        &page,
        &mut measure(WANT),
        &frame,
        req.damage,
        &Marks::default(),
        &mut scratch,
        &mut |draw| {
            encoder.draw(draw);
            let mut effective = draw;
            if let Primitive::Fill { rect, .. } = &mut effective.primitive {
                *rect = draw.clip;
            }
            expected.try_push(effective).unwrap();
        },
    );
    assert!(!painted.cut && painted.drawn > 1);
    let mut iter = expected.iter();
    assert_eq!(
        replay(
            encoder.finish().unwrap(),
            req,
            |_| false,
            |draw| assert_eq!(iter.next(), Some(&draw))
        ),
        Ok(painted.drawn)
    );
    assert!(iter.next().is_none());
}

#[test]
fn alternating_faces_are_bounded_independently_of_area() {
    let b = td_alloc::Budget::new(16 << 20).unwrap();
    let mut buf = td_alloc::BudgetVec::filled(&b, MAX_BYTES + 1, 0u8).unwrap();
    assert_eq!(reject(&buf, request()), Error::Work);
    let mut encoder = Encoder::new(&mut buf, request().ticket).unwrap();
    for n in 0..=MAX_RUNS {
        let family = if n % 2 == 0 {
            TextFamily::Sans
        } else {
            TextFamily::Mono
        };
        encoder.draw(glyph(
            GlyphStyle::regular(0, 0)
                .with_family(family)
                .with_size(Size::new(6).unwrap()),
        ));
    }
    assert_eq!(reject(encoder.finish().unwrap(), request()), Error::Work);
    let mut encoder = Encoder::new(&mut buf, request().ticket).unwrap();
    for _ in 0..=MAX_PAINT {
        encoder.draw(fill())
    }
    assert_eq!(encoder.finish(), Err(Error::Work));
}
