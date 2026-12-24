//! Cold conversion of the pinned decompressed GNU Unifont hex release.
#![forbid(unsafe_code)]
#[allow(dead_code)]
#[path = "../../engine/src/sha256.rs"]
mod sha256;
use std::io::{self, Write};

fn main() -> io::Result<()> {
    const SIZE: usize = 8_295_620;
    const DIGEST: &str = "730472c02a75c8c7dd6e6a089d8d10f32c32b99f465f43d9992d8b12c4af640b";
    let invalid = || io::Error::other("expected GNU Unifont 16.0.04");
    let input = include_str!(env!("TD_UNIFONT"));
    if input.len() != SIZE || sha256::hex_digest(input.as_bytes()) != DIGEST {
        return Err(invalid());
    }
    let mut out = io::BufWriter::new(io::stdout().lock());
    let mut last = 0;
    for line in input.lines() {
        let (point, rows) = line.split_once(':').ok_or_else(invalid)?;
        let code = u32::from_str_radix(point, 16).map_err(|_| invalid())?;
        if rows.len() != 64
            || !matches!(code,
                0x1100..=0x11ff | 0x2300..=0x27ff | 0x2e80..=0xa4cf | 0xa960..=0xa97f |
                0xac00..=0xd7ff | 0xf900..=0xfaff | 0xfe10..=0xfe1f |
                0xfe30..=0xfe6f | 0xff01..=0xffee | 0x1b000..=0x1b2ff |
                0x1f000..=0x1faff | 0x20000..=0x323af
            )
        {
            continue;
        }
        if code <= last {
            return Err(invalid());
        }
        last = code;
        let mut mask = [0; 32];
        for (byte, pair) in mask.iter_mut().zip(rows.as_bytes().chunks_exact(2)) {
            let hex = std::str::from_utf8(pair).map_err(|_| invalid())?;
            *byte = u8::from_str_radix(hex, 16).map_err(|_| invalid())?;
        }
        out.write_all(&code.to_be_bytes())?;
        out.write_all(&mask)?;
    }
    out.flush()
}
