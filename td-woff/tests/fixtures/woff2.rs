//! WOFF2 test fonts with uncompressed Brotli meta-blocks.
pub type Entry = ([u8; 4], Vec<u8>, u8, usize);
pub fn wrap(flavor: u32, tables: &[Entry]) -> Vec<u8> {
    let mut bytes = vec![0; 48];
    bytes[0..4].copy_from_slice(b"wOF2");
    bytes[4..8].copy_from_slice(&flavor.to_be_bytes());
    bytes[12..14].copy_from_slice(&(tables.len() as u16).to_be_bytes());
    bytes[24..28].copy_from_slice(&[0, 1, 0, 2]);
    let mut stream = Vec::new();
    for (tag, data, version, length) in tables {
        let known = match tag {
            b"glyf" => 10,
            b"loca" => 11,
            b"hmtx" => 3,
            b"cmap" => 0,
            _ => 63,
        };
        bytes.push(known | (version << 6));
        if known == 63 {
            bytes.extend_from_slice(tag);
        }
        base128(&mut bytes, *length as u32);
        if *version
            != if matches!(tag, b"glyf" | b"loca") {
                3
            } else {
                0
            }
        {
            base128(&mut bytes, data.len() as u32);
        }
        stream.extend_from_slice(data);
    }
    assert!((1..=65536).contains(&stream.len()));
    let head = (1 << 20) | ((stream.len() as u32 - 1) << 4);
    bytes.extend_from_slice(&head.to_le_bytes()[..3]);
    bytes.extend_from_slice(&stream);
    bytes.push(3);
    let len = bytes.len() as u32;
    bytes[8..12].copy_from_slice(&len.to_be_bytes());
    bytes[20..24].copy_from_slice(&(stream.len() as u32 + 4).to_be_bytes());
    bytes
}
fn base128(out: &mut Vec<u8>, value: u32) {
    for i in (0..5).rev() {
        if i != 0 && value >> (7 * i) == 0 {
            continue;
        }
        out.push(((value >> (7 * i)) & 127) as u8 | if i > 0 { 128 } else { 0 });
    }
}
