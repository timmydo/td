use td_draw::{Surface, XrgbBuffer};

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
