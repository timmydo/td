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
