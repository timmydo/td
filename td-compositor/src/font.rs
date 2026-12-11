//! The pinned PSF2 face of td-term/DESIGN.md §3. Every header field, every
//! table entry, and every pixel offset is checked once at parse time, so the
//! renderer's inner loop can index a glyph without arithmetic that could fail.

use crate::psf2::Layout;
use std::collections::BTreeMap;

pub use crate::style::stand_in;

/// The committed face, decoded from the generated hex module. Hex text rather
/// than a binary beside the sources because the target recipe stages modules
/// through `Step::WriteFile`, whose content is a `String`; an `include_bytes!`
/// of an unstaged asset compiles on the host and fails in the target build.
pub fn pinned() -> Result<Font, String> {
    Font::parse(&decode_hex(crate::font_data::UNIFONT_HEX)?)
}

fn decode_hex(hex: &str) -> Result<Vec<u8>, String> {
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err("font hex has an odd length".to_string());
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let text = std::str::from_utf8(pair).map_err(|_| "font hex is not ASCII".to_string())?;
        out.push(u8::from_str_radix(text, 16).map_err(|_| format!("font hex '{text}'"))?);
    }
    Ok(out)
}

const SEPARATOR: u8 = 0xff;
const SEQUENCE_START: u8 = 0xfe;

/// Drawn when the model holds a scalar the face has no glyph or stand-in
/// for. U+FFFD if the face carries it, else space: a terminal that
/// silently drew nothing would misreport its own contents.
const REPLACEMENT: char = '\u{fffd}';
const BLANK: char = ' ';

#[derive(Debug)]
pub struct Font {
    layout: Layout,
    glyphs: Vec<u8>,
    map: BTreeMap<char, usize>,
    fallback: usize,
}

impl Font {
    pub fn parse(bytes: &[u8]) -> Result<Font, String> {
        let layout = Layout::read(bytes).map_err(|e| e.to_string())?;
        let (glyphs, table) = layout.split(bytes).map_err(|e| e.to_string())?;
        let map = parse_table(table, layout.glyph_count())?;
        let fallback = map
            .get(&REPLACEMENT)
            .or_else(|| map.get(&BLANK))
            .copied()
            .ok_or_else(|| "psf2 face has neither U+FFFD nor a space".to_string())?;
        Ok(Font {
            layout,
            glyphs: glyphs.to_vec(),
            map,
            fallback,
        })
    }

    pub fn width(&self) -> usize {
        self.layout.width()
    }

    pub fn height(&self) -> usize {
        self.layout.height()
    }

    /// Coverage questions the renderer never asks — it falls back instead —
    /// but the pinned-face and missing-glyph cases do.
    #[allow(dead_code)]
    pub fn glyph_count(&self) -> usize {
        self.layout.glyph_count()
    }

    #[allow(dead_code)]
    pub fn covers(&self, scalar: char) -> bool {
        self.map.contains_key(&scalar)
    }

    /// Glyph index for a scalar, else its stand-in's, falling back rather
    /// than failing so the renderer has no error path in its cell loop.
    pub fn index(&self, scalar: char) -> usize {
        self.map
            .get(&scalar)
            .or_else(|| stand_in(scalar).and_then(|drawn| self.map.get(&drawn)))
            .copied()
            .unwrap_or(self.fallback)
    }

    /// All rows of one glyph, in PSF2 order.
    #[allow(dead_code, reason = "td-ui raster reads whole glyphs")]
    pub fn bitmap(&self, index: usize) -> Option<&[u8]> {
        self.layout.bitmap(&self.glyphs, index)
    }

    /// One row of a glyph's bitmap, already bounded. `row` beyond the cell
    /// yields nothing rather than the next glyph's pixels.
    #[allow(dead_code, reason = "td-ui terminal rendering reads individual rows")]
    pub fn row(&self, index: usize, row: usize) -> Option<&[u8]> {
        self.layout.row(&self.glyphs, index, row)
    }

    /// Whether the pixel at (`column`, `row`) of a glyph is set. Columns are
    /// most-significant-bit first, as PSF2 stores them.
    pub fn pixel(&self, index: usize, column: usize, row: usize) -> bool {
        self.layout.pixel(&self.glyphs, index, column, row)
    }
}

/// PSF2's table is one entry per glyph, each a run of UTF-8 scalars ended by
/// 0xFF. 0xFE introduces a multi-scalar sequence, which this profile does not
/// claim: the sequence is skipped, so a face carrying one still loads and its
/// single scalars still resolve.
fn parse_table(table: &[u8], count: usize) -> Result<BTreeMap<char, usize>, String> {
    let mut map = BTreeMap::new();
    let mut index = 0usize;
    let mut at = 0usize;
    let mut start = 0usize;
    let mut in_sequence = false;
    while at < table.len() {
        let Some(byte) = table.get(at).copied() else {
            break;
        };
        if byte == SEPARATOR || byte == SEQUENCE_START {
            let run = table
                .get(start..at)
                .ok_or_else(|| "psf2 table run is out of bounds".to_string())?;
            if index >= count {
                return Err(format!("psf2 table describes more than {count} glyphs"));
            }
            // Sequence runs are not mapped, but they are still validated: the
            // claim is that every table byte was checked, not merely the bytes
            // this profile happens to use.
            let text = std::str::from_utf8(run)
                .map_err(|_| format!("psf2 table entry {index} is not UTF-8"))?;
            if !in_sequence {
                for scalar in text.chars() {
                    map.entry(scalar).or_insert(index);
                }
            }
            if byte == SEPARATOR {
                index = index.saturating_add(1);
                in_sequence = false;
            } else {
                in_sequence = true;
            }
            start = at.saturating_add(1);
        }
        at = at.saturating_add(1);
    }
    if index != count {
        return Err(format!(
            "psf2 table describes {index} glyphs, header declares {count}"
        ));
    }
    // Bytes after the last separator belong to no entry. Ignoring them would
    // accept a face whose table is longer than the glyphs it describes.
    if start != table.len() {
        return Err(format!(
            "psf2 table has {} bytes after its last entry",
            table.len().saturating_sub(start)
        ));
    }
    if map.is_empty() {
        return Err("psf2 table maps no scalars".to_string());
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::STAND_INS;

    fn unifont() -> Font {
        pinned().unwrap()
    }

    #[test]
    fn the_committed_face_is_the_single_width_unifont_the_asset_record_names() {
        let font = unifont();
        assert_eq!((font.width(), font.height()), (8, 16));
        assert_eq!(font.glyph_count(), 20673);
        let face = decode_hex(crate::font_data::UNIFONT_HEX).unwrap();
        assert_eq!(face.len(), 422_671);
        assert!(decode_hex("0").is_err());
        assert!(decode_hex("zz").is_err());
    }

    #[test]
    fn the_face_covers_what_the_first_profile_renders() {
        let font = unifont();
        for scalar in ' '..='~' {
            assert!(font.covers(scalar), "missing U+{:04X}", scalar as u32);
        }
        // Line drawing and the replacement character the fallback needs.
        for scalar in [
            '─', '│', '┌', '┐', '└', '┘', '├', '┤', '┬', '┴', '┼', '\u{fffd}',
        ] {
            assert!(font.covers(scalar), "missing U+{:04X}", scalar as u32);
        }
        // Double-width scalars are out of profile, so the face omits them and
        // the fallback is what a model holding one would draw.
        assert!(!font.covers('漢'));
        assert_eq!(font.index('漢'), font.index('\u{fffd}'));
    }

    #[test]
    fn a_scalar_with_a_stand_in_draws_it_and_others_draw_the_replacement() {
        let font = unifont();
        let replacement = font.index('\u{fffd}');
        let mut keys: Vec<char> = STAND_INS.iter().map(|&(missing, _)| missing).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), STAND_INS.len(), "a duplicate key is dead");
        for &(missing, drawn) in STAND_INS {
            // A key the face covered would never reach its stand-in, and a
            // stand-in it lacked, or one that is itself a key, would draw the
            // replacement box anyway.
            assert!(!font.covers(missing), "U+{:04X} is covered", missing as u32);
            assert!(font.covers(drawn), "U+{:04X} is missing", drawn as u32);
            assert_eq!(stand_in(drawn), None);
            assert_eq!(font.index(missing), font.index(drawn));
            assert_ne!(font.index(missing), replacement);
        }
        assert_eq!(stand_in('\u{23f5}'), Some('\u{25b8}'));
        assert_eq!(stand_in('A'), None);
        assert_eq!(font.index('\u{23f3}'), replacement, "no stand-in");
    }

    #[test]
    fn glyph_pixels_are_bounded_on_every_axis() {
        let font = unifont();
        let index = font.index('A');
        assert!(font.row(index, 0).is_some());
        assert!(font.row(index, 15).is_some());
        assert!(font.row(index, 16).is_none(), "past the last row");
        assert!(
            font.row(font.glyph_count(), 0).is_none(),
            "past the last glyph"
        );
        assert!(!font.pixel(index, 8, 0), "past the last column");
        assert!(!font.pixel(index, 0, 99), "past the last row");
        // A blank cell is genuinely blank, and a letter is genuinely not.
        let space = font.index(' ');
        assert!((0..16).all(|row| (0..8).all(|col| !font.pixel(space, col, row))));
        assert!((0..16).any(|row| (0..8).any(|col| font.pixel(index, col, row))));
    }

    fn face(header: &[u32; 6], glyphs: &[u8], table: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0x72, 0xb5, 0x4a, 0x86]);
        out.extend_from_slice(&0u32.to_le_bytes());
        for value in header {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(glyphs);
        out.extend_from_slice(table);
        out
    }

    #[test]
    fn every_header_field_is_checked_before_use() {
        let good = [32, 1, 1, 16, 16, 8];
        let glyphs = [0u8; 16];
        let table = b" \xff";
        assert!(Font::parse(&face(&good, &glyphs, table)).is_ok());

        assert!(Font::parse(b"nope").is_err());
        let mut wrong_magic = face(&good, &glyphs, table);
        wrong_magic[0] = 0;
        assert!(Font::parse(&wrong_magic).is_err());

        let no_table = [32, 0, 1, 16, 16, 8];
        assert!(Font::parse(&face(&no_table, &glyphs, table)).is_err());
        let bad_header = [33, 1, 1, 16, 16, 8];
        assert!(Font::parse(&face(&bad_header, &glyphs, table)).is_err());
        let no_glyphs = [32, 1, 0, 16, 16, 8];
        assert!(Font::parse(&face(&no_glyphs, &glyphs, table)).is_err());
        let huge = [32, 1, 1, 16, 16, u32::MAX];
        assert!(Font::parse(&face(&huge, &glyphs, table)).is_err());
        // charsize must be exactly the cell: too small lets a row read run
        // into the next glyph, and too large means the face padded rows that
        // `row()`'s offset arithmetic would then skip past.
        let short = [32, 1, 1, 8, 16, 8];
        assert!(Font::parse(&face(&short, &glyphs, table)).is_err());
        let padded = [32, 1, 1, 32, 16, 8];
        assert!(Font::parse(&face(&padded, &[0u8; 32], table)).is_err());
        // Bitmaps shorter than the header claims.
        assert!(Font::parse(&face(&good, &[0u8; 4], table)).is_err());
        // A table naming fewer or more glyphs than the header.
        assert!(Font::parse(&face(&good, &glyphs, b"")).is_err());
        assert!(Font::parse(&face(&good, &glyphs, b" \xffB\xff")).is_err());
        // A face with no space and no replacement has no fallback to draw.
        assert!(Font::parse(&face(&good, &glyphs, b"B\xff")).is_err());
        // Invalid UTF-8 in the table.
        assert!(Font::parse(&face(&good, &glyphs, b"\xc3\xff")).is_err());
    }

    #[test]
    fn a_table_longer_than_its_entries_is_refused() {
        let header = [32, 1, 1, 16, 16, 8];
        let glyphs = [0u8; 16];
        assert!(Font::parse(&face(&header, &glyphs, b" \xff")).is_ok());
        assert!(Font::parse(&face(&header, &glyphs, b" \xffZ")).is_err());
    }

    #[test]
    fn a_multi_scalar_sequence_is_skipped_without_losing_the_entry() {
        let header = [32, 1, 2, 16, 16, 8];
        let glyphs = [0u8; 32];
        // Glyph 0 is ' ' plus a sequence; glyph 1 is 'B'.
        // PSF2 puts standalone scalars FIRST, then each sequence introduced
        // by 0xFE, through to 0xFF -- so everything after the first 0xFE in an
        // entry is sequence text and must not be mapped as a standalone.
        let table = b" \xfeAB\xfeCD\xffB\xff";
        let font = Font::parse(&face(&header, &glyphs, table)).unwrap();
        assert_eq!(font.glyph_count(), 2);
        assert_eq!(font.index(' '), 0);
        assert_eq!(font.index('B'), 1);
        // 'A', 'C' and 'D' appear only inside sequences, so none is claimed.
        assert!(!font.covers('A'));
        assert!(!font.covers('C'));
        assert!(!font.covers('D'));
        // Skipped does not mean unchecked: invalid UTF-8 inside a sequence is
        // still refused.
        assert!(Font::parse(&face(&header, &glyphs, b" \xfe\xc3\xffB\xff")).is_err());
    }
}
