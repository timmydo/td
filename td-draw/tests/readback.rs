#![allow(clippy::unwrap_used)]

use td_draw::readback::Grid;
use td_draw::Surface;

#[test]
fn trimmed_rows_encode_into_exact_caller_storage() {
    let grid = Grid::new(Surface::new(16, 64, Default::default()).unwrap()).unwrap();
    assert_eq!((grid.rows(), grid.columns(), grid.slots()), (4, 2, 16));
    let mut cells = [' '; 18];
    cells[4..8].copy_from_slice(&['雪', '\u{2003}', 'x', '\t']);
    cells[12] = 'é';
    cells[16] = 'Z';
    assert!(grid.text(&cells[..15]).is_err());
    let text = grid.text(&cells).unwrap();
    let expected = "\n雪\u{2003}x\n\né";
    assert_eq!(text.utf8_len(), expected.len());
    let mut bytes = [0xaa; 20];
    assert!(text
        .encode_into(bytes.get_mut(..expected.len() - 1).unwrap())
        .is_err());
    assert_eq!(bytes, [0xaa; 20]);
    assert_eq!(
        text.encode_into(bytes.get_mut(..expected.len()).unwrap())
            .unwrap(),
        expected
    );
    assert_eq!(text.encode_into(&mut bytes).unwrap(), expected);
    assert!(bytes
        .get(expected.len()..)
        .unwrap()
        .iter()
        .all(|&b| b == 0xaa));
    let narrow = Grid::new(Surface::new(4, 32, Default::default()).unwrap()).unwrap();
    assert_eq!((narrow.rows(), narrow.columns()), (2, 0));
    assert_eq!(
        narrow.text(&cells).unwrap().encode_into(&mut []).unwrap(),
        ""
    );
}

#[test]
fn proportional_runs_use_stream_order_and_skip_later_cell_paint() {
    let layout = Grid::new(Surface::new(32, 32, Default::default()).unwrap()).unwrap();
    let mut glyphs = [
        layout.prose_glyph(4, 0, 16, 2, 'β').unwrap(),
        layout.prose_glyph(0, 0, 16, 1, 'A').unwrap(),
        layout.prose_glyph(0, 16, 16, 4, '雪').unwrap(),
    ];
    assert!(layout.prose_glyph(-1, 0, 16, 5, 'X').is_none());
    assert!(layout.prose_glyph(0, 32, 16, 5, 'X').is_none());
    let mut cells = [' '; 17];
    cells[1] = 'T';
    cells[16] = 'Z';
    let mut paint = [(0, false); 16];
    paint[1] = (3, true);
    let original = cells;
    assert!(layout
        .place_prose(&mut glyphs, &mut cells, &paint[..15])
        .is_err());
    assert_eq!(cells, original);
    let text = layout.place_prose(&mut glyphs, &mut cells, &paint).unwrap();
    assert_eq!(text.encode_into(&mut [0; 16]).unwrap(), "ATβ\n雪");
    assert_eq!(cells[16], 'Z');
}
