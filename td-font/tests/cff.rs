#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! CFF programs built byte by byte: their INDEXes and DICTs, each Type 2
//! operator's outline, subroutines and their bounds, CID-keyed fonts,
//! and the refusals.

use td_font::cff::{BuiltIn, Cff, Sink};
use td_font::sfnt::Error;
mod fonts;

#[test]
fn a_large_cid_page_face_can_draw_the_last_glyph() {
    use td_font::{prose::PageFaces, sfnt};
    let count = 7000;
    let mut programs = vec![vec![14]; count];
    programs[count - 1] = fonts::ARCH.to_vec();
    let cff = Font {
        glyphs: programs,
        cid: Some((vec![vec![]], vec![0; count], (1..count as u16).collect())),
        ..Font::default()
    }
    .build();
    assert!(Cff::parse(&cff).unwrap().is_cid());
    let mut builder = fonts::Builder::new(vec![fonts::Glyph::Empty; count]);
    builder.omit = vec![b"loca", b"glyf"];
    builder.short_offsets = true;
    builder.extra.push((*b"CFF ", cff));
    let ideograph = '文' as u16;
    builder.format4 = vec![fonts::Segment::Array(ideograph, vec![(count - 1) as u16])];
    let mut bytes = builder.build();
    bytes[..4].copy_from_slice(b"OTTO");
    let font = sfnt::Font::page_metrics(&bytes).unwrap();
    let id = font.glyph('文').unwrap();
    assert_eq!(id, (count - 1) as u16);
    let mut out = sfnt::Outline::default();
    PageFaces::cff_outline(&font, id, 0.02, &mut out, &mut 0, 11).unwrap();
    assert!(!out.is_empty());
    PageFaces::validate(&bytes).unwrap();
}

#[derive(Clone, Debug, PartialEq)]
enum Seg {
    Move(f32, f32),
    Line(f32, f32),
    Curve(f32, f32, f32, f32, f32, f32),
    Close,
}

#[derive(Default)]
struct Record {
    segs: Vec<Seg>,
    /// Refuse once this many are held.
    room: Option<usize>,
}

impl Record {
    fn put(&mut self, seg: Seg) -> bool {
        if self.room.is_some_and(|room| self.segs.len() >= room) {
            return false;
        }
        self.segs.push(seg);
        true
    }
}

impl Sink for Record {
    fn move_to(&mut self, x: f32, y: f32) -> bool {
        self.put(Seg::Move(x, y))
    }
    fn line_to(&mut self, x: f32, y: f32) -> bool {
        self.put(Seg::Line(x, y))
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) -> bool {
        self.put(Seg::Curve(x1, y1, x2, y2, x, y))
    }
    fn close(&mut self) -> bool {
        self.put(Seg::Close)
    }
}

/// An INDEX of `items`, its offsets four bytes each.
fn index(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = (items.len() as u16).to_be_bytes().to_vec();
    if items.is_empty() {
        return out;
    }
    out.push(4);
    let mut offset = 1u32;
    out.extend_from_slice(&offset.to_be_bytes());
    for item in items {
        offset += item.len() as u32;
        out.extend_from_slice(&offset.to_be_bytes());
    }
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

/// A DICT integer, always five bytes, so a DICT's size does not depend
/// on the offsets it holds.
fn int(v: i32) -> Vec<u8> {
    let mut out = vec![29];
    out.extend_from_slice(&v.to_be_bytes());
    out
}

/// A DICT real written as text: digits, `.`, `E`, `E-` and a leading `-`.
fn real(text: &str) -> Vec<u8> {
    let mut nibbles = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        nibbles.push(match c {
            '0'..='9' => c as u8 - b'0',
            '.' => 0xa,
            '-' => 0xe,
            'E' if chars.peek() == Some(&'-') => {
                chars.next();
                0xc
            }
            'E' => 0xb,
            _ => panic!("{c}"),
        });
    }
    nibbles.push(0xf);
    if nibbles.len() % 2 == 1 {
        nibbles.push(0xf);
    }
    let mut out = vec![30];
    for pair in nibbles.chunks(2) {
        out.push(pair[0] << 4 | pair[1]);
    }
    out
}

/// A charstring operand, as a shortint.
fn n(v: i16) -> Vec<u8> {
    let mut out = vec![28];
    out.extend_from_slice(&v.to_be_bytes());
    out
}

/// A charstring: each word an operand (a number, `f:` before a fixed
/// one, `0x` before a raw byte) or an operator by
/// name.
fn cs(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for word in text.split_whitespace() {
        if let Ok(v) = word.parse::<i16>() {
            out.extend(n(v));
            continue;
        }
        if let Some(fixed) = word.strip_prefix("f:") {
            let v: f64 = fixed.parse().unwrap();
            out.push(255);
            out.extend_from_slice(&((v * 65536.0) as i32).to_be_bytes());
            continue;
        }
        if let Some(raw) = word.strip_prefix("0x") {
            out.push(u8::from_str_radix(raw, 16).unwrap());
            continue;
        }
        let op: &[u8] = match word {
            "hstem" => &[1],
            "vstem" => &[3],
            "vmoveto" => &[4],
            "rlineto" => &[5],
            "hlineto" => &[6],
            "vlineto" => &[7],
            "rrcurveto" => &[8],
            "callsubr" => &[10],
            "return" => &[11],
            "endchar" => &[14],
            "hstemhm" => &[18],
            "hintmask" => &[19],
            "cntrmask" => &[20],
            "rmoveto" => &[21],
            "hmoveto" => &[22],
            "vstemhm" => &[23],
            "rcurveline" => &[24],
            "rlinecurve" => &[25],
            "vvcurveto" => &[26],
            "hhcurveto" => &[27],
            "callgsubr" => &[29],
            "vhcurveto" => &[30],
            "hvcurveto" => &[31],
            "hflex" => &[12, 34],
            "flex" => &[12, 35],
            "hflex1" => &[12, 36],
            "flex1" => &[12, 37],
            "and" => &[12, 3],
            "dotsection" => &[12, 0],
            _ => panic!("{word}"),
        };
        out.extend_from_slice(op);
    }
    out
}

/// A font to build: its glyphs' charstrings, its subroutines, and
/// CID-keyed, its Font DICTs' local subroutines, FDSelect and charset.
/// Each Font DICT's local subroutines, each glyph's FD, and each glyph's
/// CID but glyph 0's.
type Cid = (Vec<Vec<Vec<u8>>>, Vec<u8>, Vec<u16>);

#[derive(Default)]
struct Font {
    glyphs: Vec<Vec<u8>>,
    global: Vec<Vec<u8>>,
    local: Vec<Vec<u8>>,
    matrix: Option<Vec<u8>>,
    /// CID-keyed: each Font DICT's local subroutines, each glyph's FD,
    /// and each glyph's CID (glyph 0's left out, as charsets do).
    cid: Option<Cid>,
    /// A charset table written as given, in place of the CIDs' format 0.
    charset: Option<Vec<u8>>,
    /// FDSelect as format 0, a byte a glyph, not ranges.
    select_bytes: bool,
    /// A `FontMatrix` every Font DICT carries.
    fd_matrix: Option<Vec<u8>>,
    /// A CID-keyed Top DICT naming no charset.
    no_charset: bool,
    /// The String INDEX's own strings, SIDs from 391.
    strings: Vec<Vec<u8>>,
    /// A custom encoding written as given, or a predefined one's number.
    encoding: Option<Vec<u8>>,
    encoding_id: Option<i32>,
    /// A predefined charset's number (a name-keyed font's).
    charset_id: Option<i32>,
}

impl Font {
    /// Laid out twice: every offset a DICT holds is five bytes, so the
    /// second pass writes the places the first found.
    fn build(&self) -> Vec<u8> {
        self.build_at().0
    }

    /// The font, and where its parts landed (as `layout` fills them).
    fn build_at(&self) -> (Vec<u8>, [i32; 6]) {
        let mut at = [0i32; 6];
        self.layout(&mut at);
        let out = self.layout(&mut at);
        (out, at)
    }

    /// Writes the font with `at` as its offsets, filling `at` with where
    /// each part landed: charstrings, private, charset, fd array, fd
    /// select.
    fn layout(&self, at: &mut [i32; 6]) -> Vec<u8> {
        let mut top = Vec::new();
        if let Some((_, _, _)) = &self.cid {
            top.extend(int(0));
            top.extend(int(0));
            top.extend(int(0));
            top.extend_from_slice(&[12, 30]);
        }
        if let Some(matrix) = &self.matrix {
            top.extend_from_slice(matrix);
            top.extend_from_slice(&[12, 7]);
        }
        top.extend(int(at[0]));
        top.push(17);
        let private = self.private(&self.local);
        if self.cid.is_some() {
            if !self.no_charset {
                top.extend(int(at[2]));
                top.push(15);
            }
            top.extend(int(at[3]));
            top.extend_from_slice(&[12, 36]);
            top.extend(int(at[4]));
            top.extend_from_slice(&[12, 37]);
            if let Some(id) = self.encoding_id {
                top.extend(int(id));
                top.push(16);
            }
        } else {
            top.extend(int(dict_size(&self.local)));
            top.extend(int(at[1]));
            top.push(18);
            if self.charset.is_some() {
                top.extend(int(at[2]));
                top.push(15);
            }
            if let Some(id) = self.charset_id {
                top.extend(int(id));
                top.push(15);
            }
            if self.encoding.is_some() {
                top.extend(int(at[5]));
                top.push(16);
            } else if let Some(id) = self.encoding_id {
                top.extend(int(id));
                top.push(16);
            }
        }
        let mut out = vec![1, 0, 4, 4];
        out.extend(index(&[b"Test".to_vec()]));
        out.extend(index(&[top]));
        out.extend(index(&self.strings));
        out.extend(index(&self.global));
        at[0] = out.len() as i32;
        out.extend(index(&self.glyphs));
        match &self.cid {
            None => {
                at[1] = out.len() as i32;
                out.extend(private);
                if let Some(charset) = &self.charset {
                    at[2] = out.len() as i32;
                    out.extend_from_slice(charset);
                }
                if let Some(encoding) = &self.encoding {
                    at[5] = out.len() as i32;
                    out.extend_from_slice(encoding);
                }
            }
            Some((fds, select, cids)) => {
                // Each FD's Private DICT and subroutines, then the FD
                // array naming them.
                let mut dicts = Vec::new();
                for subrs in fds {
                    let private = self.private(subrs);
                    let place = out.len() as i32;
                    out.extend(private.iter());
                    let mut fd = self.fd_matrix.clone().unwrap_or_default();
                    if self.fd_matrix.is_some() {
                        fd.extend_from_slice(&[12, 7]);
                    }
                    fd.extend(int(dict_size(subrs)));
                    fd.extend(int(place));
                    fd.push(18);
                    dicts.push(fd);
                }
                at[3] = out.len() as i32;
                out.extend(index(&dicts));
                at[4] = out.len() as i32;
                if self.select_bytes {
                    out.push(0);
                    out.extend_from_slice(select);
                } else {
                    // Format 3: a range per run of one FD.
                    let mut ranges = Vec::new();
                    for (g, &fd) in select.iter().enumerate() {
                        if g == 0 || select[g - 1] != fd {
                            ranges.push((g as u16, fd));
                        }
                    }
                    out.push(3);
                    out.extend_from_slice(&(ranges.len() as u16).to_be_bytes());
                    for (first, fd) in ranges {
                        out.extend_from_slice(&first.to_be_bytes());
                        out.push(fd);
                    }
                    out.extend_from_slice(&(select.len() as u16).to_be_bytes());
                }
                at[2] = out.len() as i32;
                match &self.charset {
                    Some(charset) => out.extend_from_slice(charset),
                    None => {
                        out.push(0);
                        for cid in cids {
                            out.extend_from_slice(&cid.to_be_bytes());
                        }
                    }
                }
            }
        }
        out
    }

    /// A Private DICT whose subroutines follow it at once.
    fn private(&self, subrs: &[Vec<u8>]) -> Vec<u8> {
        if subrs.is_empty() {
            return Vec::new();
        }
        // Subrs is relative to the Private DICT: its own six bytes on.
        let mut out = int(6);
        out.push(19);
        out.extend(index(subrs));
        out
    }
}

/// The Private DICT's own size, its subroutines left out: `Subrs` and
/// its operand, six bytes, where there are any.
fn dict_size(subrs: &[Vec<u8>]) -> i32 {
    if subrs.is_empty() {
        0
    } else {
        6
    }
}

fn font(glyphs: &[&str]) -> Font {
    Font {
        glyphs: glyphs.iter().map(|g| cs(g)).collect(),
        ..Font::default()
    }
}

fn outline(bytes: &[u8], glyph: u16) -> Result<Vec<Seg>, Error> {
    let cff = Cff::parse(bytes)?;
    let mut record = Record::default();
    cff.outline(glyph, &mut record)?;
    Ok(record.segs)
}

fn drawn(glyph: &str) -> Vec<Seg> {
    outline(&font(&["endchar", glyph]).build(), 1).unwrap()
}

/// The pen's last place.
fn end(segs: &[Seg]) -> (f32, f32) {
    segs.iter()
        .rev()
        .find_map(|s| match *s {
            Seg::Move(x, y) | Seg::Line(x, y) | Seg::Curve(_, _, _, _, x, y) => Some((x, y)),
            Seg::Close => None,
        })
        .unwrap()
}

#[test]
fn a_square_is_moved_lined_and_closed() {
    use Seg::*;
    assert_eq!(
        drawn("10 20 rmoveto 100 0 rlineto 0 100 rlineto -100 0 rlineto endchar"),
        [
            Move(10.0, 20.0),
            Line(110.0, 20.0),
            Line(110.0, 120.0),
            Line(10.0, 120.0),
            Close
        ]
    );
    // hlineto and vlineto alternate, each from its own axis.
    assert_eq!(
        drawn("0 0 rmoveto 100 50 -100 hlineto endchar"),
        [
            Move(0.0, 0.0),
            Line(100.0, 0.0),
            Line(100.0, 50.0),
            Line(0.0, 50.0),
            Close
        ]
    );
    assert_eq!(
        drawn("0 0 rmoveto 50 100 vlineto endchar"),
        [Move(0.0, 0.0), Line(0.0, 50.0), Line(100.0, 50.0), Close]
    );
    // A second move closes the first contour.
    assert_eq!(
        drawn("10 hmoveto 5 vlineto 20 vmoveto 5 hlineto endchar"),
        [
            Move(10.0, 0.0),
            Line(10.0, 5.0),
            Close,
            Move(10.0, 25.0),
            Line(15.0, 25.0),
            Close
        ]
    );
}

#[test]
fn a_width_comes_off_the_first_operator_that_clears() {
    use Seg::*;
    let square = [Move(10.0, 20.0), Line(20.0, 20.0), Close];
    assert_eq!(drawn("500 10 20 rmoveto 10 0 rlineto endchar"), square);
    assert_eq!(
        drawn("500 0 50 hstem 10 20 rmoveto 10 0 rlineto endchar"),
        square
    );
    assert_eq!(drawn("500 10 hmoveto endchar"), [Move(10.0, 0.0), Close]);
    assert_eq!(drawn("500 endchar"), []);
    // Only the first: an odd stem list after it is malformed.
    assert_eq!(
        outline(
            &font(&["endchar", "0 10 hstem 1 2 3 vstem endchar"]).build(),
            1
        ),
        Err(Error::Malformed("charstring"))
    );
}

#[test]
fn each_curve_operator_lands_where_it_should() {
    use Seg::*;
    assert_eq!(
        drawn("0 0 rmoveto 10 0 20 10 0 20 rrcurveto endchar"),
        [
            Move(0.0, 0.0),
            Curve(10.0, 0.0, 30.0, 10.0, 30.0, 30.0),
            Close
        ]
    );
    // hhcurveto with a leading dy1.
    assert_eq!(
        drawn("0 0 rmoveto 5 10 20 10 30 hhcurveto endchar"),
        [
            Move(0.0, 0.0),
            Curve(10.0, 5.0, 30.0, 15.0, 60.0, 15.0),
            Close
        ]
    );
    // vvcurveto with a leading dx1.
    assert_eq!(
        drawn("0 0 rmoveto 5 10 20 10 30 vvcurveto endchar"),
        [
            Move(0.0, 0.0),
            Curve(5.0, 10.0, 25.0, 20.0, 25.0, 50.0),
            Close
        ]
    );
    // hvcurveto: horizontal then vertical, the last with its odd delta.
    assert_eq!(
        drawn("0 0 rmoveto 10 10 10 10 10 10 10 10 5 hvcurveto endchar"),
        [
            Move(0.0, 0.0),
            Curve(10.0, 0.0, 20.0, 10.0, 20.0, 20.0),
            Curve(20.0, 30.0, 30.0, 40.0, 40.0, 45.0),
            Close
        ]
    );
    assert_eq!(
        drawn("0 0 rmoveto 10 10 10 10 vhcurveto endchar"),
        [
            Move(0.0, 0.0),
            Curve(0.0, 10.0, 10.0, 20.0, 20.0, 20.0),
            Close
        ]
    );
    // rcurveline: curves then a line; rlinecurve: lines then a curve.
    let segs = drawn("0 0 rmoveto 1 1 1 1 1 1 5 0 rcurveline endchar");
    assert_eq!(segs[2], Line(8.0, 3.0));
    let segs = drawn("0 0 rmoveto 5 0 0 5 1 1 1 1 1 1 rlinecurve endchar");
    assert_eq!(segs[3], Curve(6.0, 6.0, 7.0, 7.0, 8.0, 8.0));
    // A fixed-point operand.
    assert_eq!(
        drawn("f:0.5 f:1.25 rmoveto endchar"),
        [Move(0.5, 1.25), Close]
    );
}

#[test]
fn flex_draws_its_two_curves() {
    assert_eq!(
        end(&drawn(
            "0 0 rmoveto 10 0 10 0 10 0 10 0 10 0 10 0 50 flex endchar"
        )),
        (60.0, 0.0)
    );
    // hflex returns to its starting height.
    let segs = drawn("0 0 rmoveto 10 10 5 10 10 10 10 hflex endchar");
    assert_eq!(end(&segs), (60.0, 0.0));
    assert_eq!(segs.len(), 4);
    // hflex1 too, whatever its two dy.
    assert_eq!(
        end(&drawn("0 0 rmoveto 10 3 10 4 10 10 10 5 10 hflex1 endchar")),
        (60.0, 0.0)
    );
    // flex1 whose run is wider than tall: its last is a dx, the y back.
    assert_eq!(
        end(&drawn(
            "0 0 rmoveto 10 1 10 1 10 1 10 1 10 1 7 flex1 endchar"
        )),
        (57.0, 0.0)
    );
    // Taller: its last is a dy, the x back.
    assert_eq!(
        end(&drawn(
            "0 0 rmoveto 1 10 1 10 1 10 1 10 1 10 7 flex1 endchar"
        )),
        (0.0, 57.0)
    );
}

#[test]
fn a_hint_mask_skips_its_bytes() {
    use Seg::*;
    // Three stems: one mask byte, here 0x0e, endchar's own code, which
    // read as an operator would end the glyph.
    assert_eq!(
        drawn("0 10 20 30 hstemhm 0 10 hintmask 0x0e 5 5 rmoveto 5 hlineto endchar"),
        [Move(5.0, 5.0), Line(10.0, 5.0), Close]
    );
    // Nine stems: two bytes.
    assert_eq!(
        drawn(
            "0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 hstem 0 1 hintmask 0x0e 0x0e \
             5 hmoveto endchar"
        ),
        [Move(5.0, 0.0), Close]
    );
}

#[test]
fn subroutines_are_called_by_their_bias() {
    use Seg::*;
    let mut f = font(&[
        "endchar",
        "0 0 rmoveto -107 callsubr -107 callgsubr endchar",
    ]);
    f.local = vec![cs("10 0 rlineto return")];
    f.global = vec![cs("0 10 rlineto return")];
    assert_eq!(
        outline(&f.build(), 1).unwrap(),
        [Move(0.0, 0.0), Line(10.0, 0.0), Line(10.0, 10.0), Close]
    );
    // A subroutine may end the glyph.
    let mut f = font(&["endchar", "0 0 rmoveto -107 callsubr 99 99 rlineto endchar"]);
    f.local = vec![cs("10 0 rlineto endchar")];
    assert_eq!(
        outline(&f.build(), 1).unwrap(),
        [Move(0.0, 0.0), Line(10.0, 0.0), Close]
    );
    // One not there.
    let mut f = font(&["endchar", "0 0 rmoveto -106 callsubr endchar"]);
    f.local = vec![cs("return")];
    assert_eq!(outline(&f.build(), 1), Err(Error::Missing("subroutine")));
}

#[test]
fn calls_are_bounded_in_depth_and_in_work() {
    // Calling itself.
    let mut f = font(&["endchar", "-107 callsubr endchar"]);
    f.local = vec![cs("-107 callsubr return")];
    assert_eq!(
        outline(&f.build(), 1),
        Err(Error::Limit("subroutine depth"))
    );
    // Each of nine calling the next twenty times: 20⁹ calls, past the
    // operations allowed long before.
    let mut local = Vec::new();
    for i in 0..9i16 {
        let call = format!("{} callsubr ", i + 1 - 107);
        local.push(cs(&format!("{}return", call.repeat(20))));
    }
    local.push(cs("return"));
    let mut f = font(&["endchar", "-107 callsubr endchar"]);
    f.local = local;
    assert_eq!(
        outline(&f.build(), 1),
        Err(Error::Limit("charstring operations"))
    );
    // Forty-nine operands.
    let many = "1 ".repeat(49) + "rlineto endchar";
    assert_eq!(
        outline(&font(&["endchar", &many]).build(), 1),
        Err(Error::Limit("charstring stack"))
    );
}

#[test]
fn a_cid_keyed_font_draws_each_glyph_under_its_font_dict() {
    use Seg::*;
    let f = Font {
        glyphs: vec![
            cs("endchar"),
            cs("0 0 rmoveto -107 callsubr endchar"),
            cs("0 0 rmoveto -107 callsubr endchar"),
        ],
        cid: Some((
            vec![
                vec![cs("10 0 rlineto return")],
                vec![cs("0 20 rlineto return")],
            ],
            vec![0, 0, 1],
            vec![500, 7],
        )),
        ..Font::default()
    };
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    assert!(cff.is_cid());
    assert_eq!(
        outline(&bytes, 1).unwrap(),
        [Move(0.0, 0.0), Line(10.0, 0.0), Close]
    );
    assert_eq!(
        outline(&bytes, 2).unwrap(),
        [Move(0.0, 0.0), Line(0.0, 20.0), Close]
    );
    // Its charset maps CIDs to glyphs, whichever order they are in.
    assert_eq!(cff.charset_entry(1), Some(500));
    assert_eq!(cff.glyph_for_cid(500), Some(1));
    assert_eq!(cff.glyph_for_cid(7), Some(2));
    assert_eq!(cff.glyph_for_cid(0), Some(0));
    assert_eq!(cff.glyph_for_cid(8), None);
}

#[test]
fn a_name_keyed_font_has_its_matrix_and_no_cids() {
    let mut f = font(&["endchar"]);
    f.matrix = Some(
        [
            real("0.0005"),
            real("0"),
            real("0"),
            real("5E-4"),
            real("-1.5"),
            real("0"),
        ]
        .concat(),
    );
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    assert!(!cff.is_cid());
    assert_eq!(cff.glyph_count(), 1);
    let m = cff.font_matrix();
    assert!(
        (m[0] - 0.0005).abs() < 1e-12 && (m[3] - 0.0005).abs() < 1e-12,
        "{m:?}"
    );
    assert_eq!(m[4], -1.5);
    assert_eq!(cff.glyph_for_cid(0), None);
    // ISOAdobe: each glyph its own SID.
    assert_eq!(cff.charset_entry(0), Some(0));
    // By default a thousand units to the em.
    let cff_bytes = font(&["endchar"]).build();
    assert_eq!(
        Cff::parse(&cff_bytes).unwrap().font_matrix(),
        [0.001, 0.0, 0.0, 0.001, 0.0, 0.0]
    );
}

#[test]
fn what_does_not_read_is_refused_by_name() {
    let good = font(&["endchar"]).build();
    assert_eq!(
        Cff::parse(&good[..2]).err(),
        Some(Error::Truncated("header"))
    );
    let mut two = good.clone();
    two[0] = 2;
    assert_eq!(
        Cff::parse(&two).err(),
        Some(Error::Unsupported("cff version"))
    );
    assert_eq!(
        outline(
            &font(&["endchar", "0 0 rmoveto 1 2 3 4 endchar"]).build(),
            1
        ),
        Err(Error::Unsupported("seac"))
    );
    assert_eq!(
        outline(&font(&["endchar", "0 0 rmoveto"]).build(), 1),
        Err(Error::Malformed("charstring end"))
    );
    assert_eq!(
        outline(&font(&["endchar", "1 2 3 and endchar"]).build(), 1),
        Err(Error::Unsupported("charstring operator"))
    );
    assert_eq!(outline(&good, 1), Err(Error::Missing("glyph")));
    // A sink that refuses.
    let bytes = font(&["endchar", "0 0 rmoveto 1 0 rlineto endchar"]).build();
    let cff = Cff::parse(&bytes).unwrap();
    let mut full = Record {
        room: Some(1),
        ..Record::default()
    };
    assert_eq!(cff.outline(1, &mut full), Err(Error::Refused("outline")));
}

#[test]
fn mutations_read_or_refuse_without_a_panic() {
    let mut f = font(&[
        "endchar",
        "0 0 rmoveto -107 callsubr 10 10 10 10 hvcurveto 0 1 2 3 hstemhm hintmask 0x80 endchar",
    ]);
    f.local = vec![cs("10 0 rlineto return")];
    f.global = vec![cs("0 10 rlineto return")];
    let good = f.build();
    let mut seed = 0x2545_f491_u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for _ in 0..2000 {
        let mut bytes = good.clone();
        for _ in 0..1 + next() % 4 {
            let at = next() as usize % bytes.len();
            bytes[at] = next() as u8;
        }
        if let Ok(cff) = Cff::parse(&bytes) {
            for glyph in 0..cff.glyph_count() {
                let _ = cff.outline(glyph, &mut Record::default());
                let _ = cff.glyph_for_cid(glyph);
            }
        }
    }
}

/// A CID-keyed font of glyph 0 and four more, each drawing a line, its
/// charset `charset`.
fn ranged(charset: Vec<u8>) -> Font {
    Font {
        glyphs: [
            vec![cs("endchar")],
            vec![cs("0 0 rmoveto 1 hlineto endchar"); 4],
        ]
        .concat(),
        cid: Some((vec![vec![]], vec![0; 5], vec![])),
        charset: Some(charset),
        ..Font::default()
    }
}

#[test]
fn ranged_charsets_map_cids_in_one_walk() {
    // Glyphs 1 and 2 are CIDs 100 and 101; 3 and 4, 300 and 301.
    let format1 = vec![1, 0, 100, 1, 1, 44, 1];
    let format2 = vec![2, 0, 100, 0, 1, 1, 44, 0, 1];
    for charset in [format1, format2] {
        let bytes = ranged(charset).build();
        let cff = Cff::parse(&bytes).unwrap();
        assert_eq!(cff.charset_entry(1), Some(100));
        assert_eq!(cff.charset_entry(3), Some(300));
        assert_eq!(cff.charset_entry(4), Some(301));
        assert_eq!(cff.glyph_for_cid(101), Some(2));
        assert_eq!(cff.glyph_for_cid(301), Some(4));
        // Neither its own glyph nor in a range.
        assert_eq!(cff.glyph_for_cid(2), None);
        assert_eq!(cff.glyph_for_cid(102), None);
        assert_eq!(cff.glyph_for_cid(302), None);
    }
    // A range running past the glyphs names none past them.
    let bytes = ranged(vec![2, 0, 100, 0, 9]).build();
    let cff = Cff::parse(&bytes).unwrap();
    assert_eq!(cff.glyph_for_cid(103), Some(4));
    assert_eq!(cff.glyph_for_cid(104), None);
}

#[test]
fn a_name_keyed_font_may_carry_its_own_charset() {
    let mut f = font(&["endchar", "endchar", "endchar"]);
    f.charset = Some(vec![0, 0, 5, 0, 9]);
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    assert_eq!(cff.charset_entry(1), Some(5));
    assert_eq!(cff.charset_entry(2), Some(9));
    assert_eq!(cff.charset_entry(3), None);
    assert_eq!(cff.glyph_for_cid(5), None, "not CID-keyed");
}

#[test]
fn a_font_dicts_matrix_is_its_glyphs() {
    use Seg::*;
    let thousandth = [
        real("0.001"),
        real("0"),
        real("0"),
        real("0.001"),
        real("0"),
        real("0"),
    ]
    .concat();
    let identity = [int(1), int(0), int(0), int(1), int(0), int(0)].concat();
    let mut f = Font {
        glyphs: vec![
            cs("endchar"),
            cs("0 0 rmoveto -107 callsubr endchar"),
            cs("0 0 rmoveto -107 callsubr endchar"),
        ],
        cid: Some((
            vec![
                vec![cs("10 0 rlineto return")],
                vec![cs("0 20 rlineto return")],
            ],
            vec![0, 0, 1],
            vec![1, 2],
        )),
        select_bytes: true,
        fd_matrix: Some(thousandth),
        ..Font::default()
    };
    let near = |m: [f64; 6], s: f64| {
        (m[0] - s).abs() < 1e-12 && (m[3] - s).abs() < 1e-12 && m[1] == 0.0 && m[2] == 0.0
    };
    // The Font DICT's alone, the Top DICT giving none.
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    assert!(near(cff.glyph_matrix(1).unwrap(), 0.001));
    // Then the Top DICT's identity: the same.
    f.matrix = Some(identity);
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    assert!(near(cff.glyph_matrix(2).unwrap(), 0.001));
    assert_eq!(cff.font_matrix(), [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    // Each glyph under its Font DICT, chosen a byte a glyph (format 0).
    assert_eq!(
        outline(&bytes, 2).unwrap(),
        [Move(0.0, 0.0), Line(0.0, 20.0), Close]
    );
    // A name-keyed font's glyphs are drawn by its one matrix.
    let bytes = font(&["endchar"]).build();
    let cff = Cff::parse(&bytes).unwrap();
    assert_eq!(cff.glyph_matrix(0).unwrap(), cff.font_matrix());
}

#[test]
fn dotsection_is_read_as_nothing() {
    use Seg::*;
    assert_eq!(
        drawn("0 0 rmoveto dotsection 5 hlineto dotsection endchar"),
        [Move(0.0, 0.0), Line(5.0, 0.0), Close]
    );
}

#[test]
fn reals_and_offsets_that_do_not_hold_are_refused() {
    // A second point, and a minus after an exponent.
    for bad in [vec![30, 0x1a, 0xa2, 0xff], vec![30, 0x1b, 0xe2, 0xff]] {
        let mut f = font(&["endchar"]);
        f.matrix = Some([bad.clone(), int(0), int(0), int(1), int(0), int(0)].concat());
        assert_eq!(
            Cff::parse(&f.build()).err(),
            Some(Error::Malformed("top dict"))
        );
    }
    // Leading zeros hold no digits.
    let mut f = font(&["endchar"]);
    f.matrix = Some(
        [
            real("0.000000000000000000012"),
            int(0),
            int(0),
            int(1),
            int(0),
            int(0),
        ]
        .concat(),
    );
    let m = Cff::parse(&f.build()).unwrap().font_matrix();
    assert!((m[0] - 1.2e-20).abs() < 1e-33, "{}", m[0]);
    // CharStrings offsets out of order: each glyph reads as none.
    let (mut bytes, at) = font(&["endchar", "endchar"]).build_at();
    let offsets = at[0] as usize + 3;
    bytes[offsets + 4..offsets + 8].copy_from_slice(&9u32.to_be_bytes());
    let cff = Cff::parse(&bytes).unwrap();
    assert_eq!(
        cff.outline(1, &mut Record::default()),
        Err(Error::Missing("glyph"))
    );
    // A last offset of none ends the INDEX before its data.
    let (mut bytes, at) = font(&["endchar", "endchar"]).build_at();
    let offsets = at[0] as usize + 3;
    bytes[offsets + 8..offsets + 12].copy_from_slice(&0u32.to_be_bytes());
    assert_eq!(
        Cff::parse(&bytes).err(),
        Some(Error::Truncated("charstrings"))
    );
}

#[test]
fn cid_keyed_mutations_read_or_refuse_without_a_panic() {
    let mut f = ranged(vec![2, 0, 100, 0, 1, 1, 44, 0, 1]);
    f.cid = Some((
        vec![
            vec![cs("1 0 rlineto return")],
            vec![cs("0 1 rlineto return")],
        ],
        vec![0, 0, 1, 1, 0],
        vec![],
    ));
    f.select_bytes = true;
    let good = f.build();
    let mut seed = 0x9e37_79b9_u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for _ in 0..2000 {
        let mut bytes = good.clone();
        for _ in 0..1 + next() % 4 {
            let at = next() as usize % bytes.len();
            bytes[at] = next() as u8;
        }
        if let Ok(cff) = Cff::parse(&bytes) {
            for glyph in 0..cff.glyph_count() {
                let _ = cff.outline(glyph, &mut Record::default());
                let _ = cff.glyph_matrix(glyph);
            }
            for cid in [0, 100, 101, 300, 301, 9999] {
                let _ = cff.glyph_for_cid(cid);
            }
        }
    }
}

#[test]
fn a_cid_keyed_font_naming_no_charset_keeps_cids_at_their_glyphs() {
    let mut f = ranged(Vec::new());
    f.charset = None;
    f.no_charset = true;
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    assert_eq!(cff.charset_entry(3), Some(3));
    assert_eq!(cff.glyph_for_cid(4), Some(4));
    assert_eq!(cff.glyph_for_cid(5), None);
    // And a glyph past the font has no matrix.
    assert_eq!(cff.glyph_matrix(5), Err(Error::Missing("glyph")));
    assert!(cff.glyph_matrix(4).is_ok());
}

#[test]
fn masks_and_biases_past_the_first() {
    use Seg::*;
    // A mask first: its operands a width and one implied vstem, so one
    // mask byte; a counter mask likewise.
    assert_eq!(
        drawn("500 0 10 hintmask 0x0e 5 hmoveto endchar"),
        [Move(5.0, 0.0), Close]
    );
    assert_eq!(
        drawn("0 10 hstem cntrmask 0x0e 5 hmoveto endchar"),
        [Move(5.0, 0.0), Close]
    );
    // From 1240 subroutines the bias is 1131.
    let mut f = font(&["endchar", "0 0 rmoveto -1131 callsubr 1 callsubr endchar"]);
    f.local = vec![cs("return"); 1240];
    f.local[0] = cs("10 0 rlineto return");
    f.local[1132] = cs("0 10 rlineto return");
    assert_eq!(
        outline(&f.build(), 1).unwrap(),
        [Move(0.0, 0.0), Line(10.0, 0.0), Line(10.0, 10.0), Close]
    );
}

#[test]
fn glyphs_are_named_by_standard_and_own_strings() {
    let mut f = font(&["endchar", "endchar", "endchar"]);
    // Glyph 1 is SID 34, "A"; glyph 2 SID 391, the font's own first.
    f.charset = Some(vec![0, 0, 34, 1, 135]);
    f.strings = vec![b"A.alt".to_vec()];
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    assert_eq!(cff.glyph_name(0), Some(b".notdef".as_slice()));
    assert_eq!(cff.glyph_name(1), Some(b"A".as_slice()));
    assert_eq!(cff.glyph_name(2), Some(b"A.alt".as_slice()));
    assert_eq!(cff.glyph_name(3), None);
    assert_eq!(cff.glyph_by_name(b"A"), Some(1));
    assert_eq!(cff.glyph_by_name(b"A.alt"), Some(2));
    assert_eq!(cff.glyph_by_name(b".notdef"), Some(0));
    assert_eq!(cff.glyph_by_name(b"B"), None);
    assert_eq!(cff.glyph_by_name(b"nonesuch"), None);
    assert_eq!(cff.sid_name(390), Some(b"Semibold".as_slice()));
    assert_eq!(cff.sid_name(392), None);
    // ISOAdobe: each glyph its SID's name.
    let bytes = font(&["endchar", "endchar", "endchar"]).build();
    let cff = Cff::parse(&bytes).unwrap();
    assert_eq!(cff.glyph_name(2), Some(b"exclam".as_slice()));
    assert_eq!(cff.glyph_by_name(b"exclam"), Some(2));
    assert_eq!(cff.glyph_by_name(b"zcaron"), None, "past the glyphs");
    // A CID-keyed font names none.
    let cid = ranged(vec![0, 0, 1, 0, 2, 0, 3, 0, 4]).build();
    let cff = Cff::parse(&cid).unwrap();
    assert_eq!(cff.glyph_name(1), None);
    assert_eq!(cff.glyph_by_name(b"space"), None);
    assert_eq!(cff.built_in_encoding(), None);
}

#[test]
fn a_built_in_encoding_maps_codes_to_glyphs() {
    let glyphs = ["endchar", "endchar", "endchar"];
    // Standard by default, Expert by its number: a caller maps by name.
    let cff_bytes = font(&glyphs).build();
    let cff = Cff::parse(&cff_bytes).unwrap();
    assert_eq!(cff.built_in_encoding(), Some(BuiltIn::Standard));
    assert_eq!(cff.encoded_glyph(65), None);
    let mut f = font(&glyphs);
    f.encoding_id = Some(1);
    let bytes = f.build();
    assert_eq!(
        Cff::parse(&bytes).unwrap().built_in_encoding(),
        Some(BuiltIn::Expert)
    );
    // Format 0: a code a glyph from glyph 1.
    let mut f = font(&glyphs);
    f.encoding = Some(vec![0, 2, 66, 65]);
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    assert_eq!(cff.built_in_encoding(), Some(BuiltIn::Custom));
    assert_eq!(cff.encoded_glyph(66), Some(1));
    assert_eq!(cff.encoded_glyph(65), Some(2));
    assert_eq!(cff.encoded_glyph(67), None);
    // Format 1, a range of two codes, and a supplement naming code 200
    // by SID 35 ("B"), glyph 2 in this charset.
    let mut f = font(&glyphs);
    f.charset = Some(vec![0, 0, 34, 0, 35]);
    f.encoding = Some(vec![0x81, 1, 97, 1, 1, 200, 0, 35]);
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    assert_eq!(cff.encoded_glyph(97), Some(1));
    assert_eq!(cff.encoded_glyph(98), Some(2));
    assert_eq!(cff.encoded_glyph(99), None);
    assert_eq!(cff.encoded_glyph(200), Some(2));
    assert_eq!(cff.encoded_glyph(201), None);
    // A range past the glyphs gives none past them.
    let mut f = font(&glyphs);
    f.encoding = Some(vec![1, 1, 97, 5]);
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    assert_eq!(cff.encoded_glyph(98), Some(2));
    assert_eq!(cff.encoded_glyph(99), None);
}

/// `cff` in an OpenType program: a `head` table beside its `CFF `.
fn open_type(tag: &[u8; 4], cff: &[u8]) -> Vec<u8> {
    let mut out = tag.to_vec();
    out.extend_from_slice(&2u16.to_be_bytes());
    out.extend_from_slice(&[0; 6]);
    let head = vec![0u8; 54];
    let start = 12 + 2 * 16;
    for (name, offset, len) in [
        (b"CFF ", start + head.len(), cff.len()),
        (b"head", start, head.len()),
    ] {
        out.extend_from_slice(name);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
    out.extend_from_slice(&head);
    out.extend_from_slice(cff);
    out
}

#[test]
fn an_open_type_programs_cff_table_is_read() {
    let cff = font(&["endchar", "10 20 rmoveto endchar"]).build();
    let program = open_type(b"OTTO", &cff);
    let wrapped = Cff::parse_open_type(&program).unwrap();
    let mut record = Record::default();
    wrapped.outline(1, &mut record).unwrap();
    assert_eq!(record.segs, [Seg::Move(10.0, 20.0), Seg::Close]);
    // TrueType outlines are sfnt's.
    assert_eq!(
        Cff::parse_open_type(&open_type(&[0, 1, 0, 0], &cff)).err(),
        Some(Error::Unsupported("open type outlines"))
    );
    // No CFF table, or one past the bytes.
    let mut none = program.clone();
    none[12..16].copy_from_slice(b"glyf");
    assert_eq!(
        Cff::parse_open_type(&none).err(),
        Some(Error::Missing("CFF table"))
    );
    let short = &program[..program.len() - 1];
    assert_eq!(
        Cff::parse_open_type(short).err(),
        Some(Error::Truncated("table record"))
    );
    assert_eq!(
        Cff::parse_open_type(&program[..20]).err(),
        Some(Error::Truncated("table directory"))
    );
}

#[test]
fn named_and_encoded_mutations_read_or_refuse_without_a_panic() {
    let mut f = font(&["endchar", "0 0 rmoveto 5 hlineto endchar", "endchar"]);
    f.charset = Some(vec![0, 0, 34, 1, 135]);
    f.strings = vec![b"A.alt".to_vec()];
    f.encoding = Some(vec![0x81, 1, 97, 1, 1, 200, 0, 34]);
    let good = open_type(b"OTTO", &f.build());
    let mut seed = 0x6a09_e667_u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for _ in 0..2000 {
        let mut bytes = good.clone();
        for _ in 0..1 + next() % 4 {
            let at = next() as usize % bytes.len();
            bytes[at] = next() as u8;
        }
        if let Ok(cff) = Cff::parse_open_type(&bytes) {
            for glyph in 0..cff.glyph_count() {
                let _ = cff.outline(glyph, &mut Record::default());
                let _ = cff.glyph_name(glyph);
            }
            for code in 0..=255u8 {
                let _ = cff.encoded_glyph(code);
            }
            for name in [b"A".as_slice(), b"A.alt", b".notdef", b"zz"] {
                let _ = cff.glyph_by_name(name);
            }
        }
    }
}

#[test]
fn an_open_type_directory_is_read_as_sfnt_reads_one() {
    let cff = font(&["endchar"]).build();
    for (version, error) in [
        (*b"ttcf", Error::Unsupported("font collection")),
        (*b"true", Error::Unsupported("open type outlines")),
        (*b"wOFF", Error::Malformed("sfnt version")),
    ] {
        assert_eq!(
            Cff::parse_open_type(&open_type(&version, &cff)).err(),
            Some(error)
        );
    }
    // Two CFF tables.
    let mut twice = open_type(b"OTTO", &cff);
    twice[28..32].copy_from_slice(b"CFF ");
    assert_eq!(
        Cff::parse_open_type(&twice).err(),
        Some(Error::Malformed("duplicate table"))
    );
    // A record after the CFF table's, past the bytes.
    let mut past = open_type(b"OTTO", &cff);
    past[40..44].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(
        Cff::parse_open_type(&past).err(),
        Some(Error::Truncated("table record"))
    );
}

#[test]
fn names_and_encodings_past_the_simple_cases() {
    // A glyph named by the font's own copy of a standard name.
    let mut f = font(&["endchar", "endchar"]);
    f.charset = Some(vec![0, 1, 135]);
    f.strings = vec![b"A".to_vec()];
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    assert_eq!(cff.glyph_name(1), Some(b"A".as_slice()));
    assert_eq!(cff.glyph_by_name(b"A"), Some(1));
    // A ranged charset in a name-keyed font: glyphs 1 to 3 are SIDs 34
    // to 36, A to C.
    let mut f = font(&["endchar"; 4]);
    f.charset = Some(vec![2, 0, 34, 0, 2]);
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    assert_eq!(cff.glyph_by_name(b"C"), Some(3));
    assert_eq!(cff.glyph_name(2), Some(b"B".as_slice()));
    // The Expert charsets are not carried: their glyphs are unnamed.
    for id in [1, 2] {
        let mut f = font(&["endchar"; 3]);
        f.charset_id = Some(id);
        f.encoding_id = Some(1);
        let bytes = f.build();
        let cff = Cff::parse(&bytes).unwrap();
        assert_eq!(cff.built_in_encoding(), Some(BuiltIn::Expert));
        assert_eq!(cff.glyph_name(1), None);
        assert_eq!(cff.glyph_by_name(b"exclamsmall"), None);
        assert_eq!(cff.glyph_by_name(b".notdef"), Some(0));
    }
    // Format 0 with a supplement: code 66 by the table, 200 by SID 34.
    let mut f = font(&["endchar"; 3]);
    f.charset = Some(vec![0, 0, 34, 0, 35]);
    f.encoding = Some(vec![0x80, 1, 66, 1, 200, 0, 35]);
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    assert_eq!(cff.encoded_glyph(66), Some(1));
    assert_eq!(cff.encoded_glyph(200), Some(2));
    // An encoding of another format, past the bytes, or whose operand
    // does not read leaves the font's glyphs, the encoding unreadable.
    for (encoding, id) in [
        (Some(vec![2, 0]), None),
        (Some(vec![0, 9, 65]), None),
        (None, Some(-1)),
    ] {
        let mut f = font(&["endchar", "0 0 rmoveto endchar"]);
        f.encoding = encoding;
        f.encoding_id = id;
        let bytes = f.build();
        let cff = Cff::parse(&bytes).unwrap();
        assert_eq!(cff.built_in_encoding(), Some(BuiltIn::Unreadable));
        assert_eq!(cff.encoded_glyph(65), None);
        assert!(cff.outline(1, &mut Record::default()).is_ok());
    }
    // Names are one walk of the charset, however many own strings spell
    // the name: a font of thirty thousand "X", none a glyph's.
    let mut f = font(&["endchar"; 3]);
    f.strings = vec![b"X".to_vec(); 30_000];
    let bytes = f.build();
    let cff = Cff::parse(&bytes).unwrap();
    for _ in 0..256 {
        assert_eq!(cff.glyph_by_name(b"X"), None);
    }
    // A CID-keyed font's Encoding is never used, so one that does not
    // read refuses nothing.
    let mut f = ranged(vec![0, 0, 1, 0, 2, 0, 3, 0, 4]);
    f.encoding_id = Some(-1);
    let bytes = f.build();
    assert!(Cff::parse(&bytes).is_ok());
}

#[test]
fn a_run_reports_its_operations_read_or_not() {
    let bytes = font(&[
        "endchar",
        "0 0 rmoveto 5 hlineto endchar",
        "1 2 3 and endchar",
    ])
    .build();
    let cff = Cff::parse(&bytes).unwrap();
    let mut operations = 0;
    cff.outline_counted(1, &mut Record::default(), &mut operations)
        .unwrap();
    // Two operands and rmoveto, one and hlineto, endchar.
    assert_eq!(operations, 6);
    // A glyph refused partway reports what it ran, added on.
    assert!(cff
        .outline_counted(2, &mut Record::default(), &mut operations)
        .is_err());
    assert_eq!(operations, 6 + 4);
    // Whether the charset names glyphs.
    assert!(cff.names_glyphs());
    for id in [1, 2] {
        let mut f = font(&["endchar"]);
        f.charset_id = Some(id);
        assert!(!Cff::parse(&f.build()).unwrap().names_glyphs());
    }
}

#[test]
fn dicts_are_held_to_their_bound_and_ranges_found_by_halves() {
    // A Top DICT past MAX_DICT_BYTES, of operands an operator would take.
    let mut f = font(&["endchar"]);
    f.matrix = Some([vec![139; 1100], vec![12, 7]].concat());
    assert_eq!(Cff::parse(&f.build()).err(), Some(Error::Limit("top dict")));
    // Forty glyphs, their Font DICTs alternating by twos: twenty
    // FDSelect ranges, each glyph under its own.
    let mut select = vec![0u8];
    let mut glyphs = vec![cs("endchar")];
    for g in 1..40u8 {
        select.push((g / 2) % 2);
        glyphs.push(cs("0 0 rmoveto -107 callsubr endchar"));
    }
    let f = Font {
        glyphs,
        cid: Some((
            vec![
                vec![cs("10 0 rlineto return")],
                vec![cs("0 20 rlineto return")],
            ],
            select.clone(),
            (1..40).collect(),
        )),
        ..Font::default()
    };
    let bytes = f.build();
    for g in 1..40u16 {
        let line = if select[usize::from(g)] == 0 {
            Seg::Line(10.0, 0.0)
        } else {
            Seg::Line(0.0, 20.0)
        };
        assert_eq!(outline(&bytes, g).unwrap()[1], line, "glyph {g}");
    }
}
