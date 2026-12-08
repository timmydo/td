//! Composite fonts (DESIGN.md §6.4): a Type0 font's codes read by its
//! CMap (`Identity-H`, `Identity-V` or an embedded one) into CIDs, each
//! placed by its CID font's `/W` and `/DW` (and `/W2` and `/DW2` when
//! vertical) and drawn by its TrueType program through `/CIDToGIDMap`, or
//! by a face.

use crate::cmap::{self, Code, Codespace, Entry, Ranges, Units};
use crate::device::{Face, GlyphSource};
use crate::function::{lenient, Context};
use crate::store::{Array, Object, Value};
use crate::text::{cff_bytes, face_for, program_of, text_of, Kind, Text, Unusable};
use crate::{Decoded, Effort, Error};
use td_font::cff::{self, Cff};
use td_font::sfnt;

/// A CID as a range key: every CID is one length.
fn cid_key(cid: u32) -> Code {
    Code { len: 4, value: cid }
}

/// Vertical metrics: `w1y` and the position vector (`vx`, `vy`), in
/// thousandths of the font size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Vertical {
    pub(crate) w1y: f64,
    pub(crate) vx: f64,
    pub(crate) vy: f64,
}

pub(crate) struct Composite<'a> {
    /// `Identity-H` or `Identity-V`: two-byte codes, each its own CID.
    identity: bool,
    pub(crate) space: Codespace,
    cids: Ranges<u32>,
    pub(crate) vertical: bool,
    pub(crate) program: Option<Decoded<'a>>,
    /// What kind the program is.
    kind: Kind,
    /// `/CIDToGIDMap` as a stream; none is the identity.
    gids: Option<Decoded<'a>>,
    widths: Ranges<f64>,
    default_width: f64,
    vertical_metrics: Ranges<(f64, f64, f64)>,
    /// `/DW2`: the default position vector's `vy` and `w1y`.
    default_vertical: (f64, f64),
    texts: Ranges<Units>,
    pub(crate) face: Face,
    pub(crate) approximate: bool,
}

/// One code read from a string.
pub(crate) struct Read {
    pub(crate) code: Code,
    /// Whether the codespace holds it; a code it does not is CID 0 and
    /// has no text.
    pub(crate) held: bool,
    pub(crate) cid: u32,
}

impl<'a> Composite<'a> {
    /// The next code in `bytes` (which holds one at least) and its CID; a
    /// code outside the codespace or the CMap's mappings is CID 0.
    pub(crate) fn read(&self, bytes: &[u8], effort: &mut Effort) -> Result<Read, Error> {
        effort.charge_len(self.space.len().saturating_mul(5).saturating_add(1))?;
        let (code, held) = self.space.next(bytes);
        let cid = match (held, self.identity) {
            (false, _) => 0,
            (true, true) => code.value,
            (true, false) => self
                .cids
                .find(code, effort)?
                .map_or(0, |(cid, offset)| cid.saturating_add(offset)),
        };
        Ok(Read { code, held, cid })
    }

    /// The glyph a CID is drawn by: a TrueType program's by
    /// `/CIDToGIDMap`; a CID-keyed CFF program's through its charset, a
    /// walk charged a step a glyph; a name-keyed CFF program's at the CID
    /// itself; else the face's.
    pub(crate) fn source(
        &self,
        read: &Read,
        text: &Text,
        effort: &mut Effort,
    ) -> Result<GlyphSource<'_>, Error> {
        let Some(program) = &self.program else {
            return Ok(GlyphSource::Face {
                face: self.face,
                scalar: text.first(),
            });
        };
        let Some(bytes) = cff_bytes(self.kind, program.bytes()) else {
            return Ok(GlyphSource::TrueType {
                program: program.bytes(),
                glyph: self.gid(read.cid),
            });
        };
        let cid = u16::try_from(read.cid).ok();
        // Parsing the program, at its bound, then for a CID-keyed one the
        // charset's two walks a step a glyph each.
        effort.charge_len(cff::READ_WORK as usize)?;
        let glyph = match Cff::parse(bytes) {
            Ok(font) if font.is_cid() => {
                effort.charge_len(2 * usize::from(font.glyph_count()))?;
                cid.and_then(|cid| font.glyph_for_cid(cid))
            }
            // A CID past the glyphs is .notdef, as a CID-keyed one's is.
            Ok(font) => cid.filter(|&cid| cid < font.glyph_count()),
            Err(_) => None,
        };
        Ok(GlyphSource::Cff {
            program: bytes,
            glyph: glyph.unwrap_or(0),
        })
    }

    /// `/CIDToGIDMap`: the identity, or two bytes a CID; a CID past the
    /// map is glyph 0.
    fn gid(&self, cid: u32) -> u16 {
        match &self.gids {
            None => u16::try_from(cid).unwrap_or(0),
            Some(map) => usize::try_from(cid)
                .ok()
                .and_then(|c| c.checked_mul(2))
                .and_then(|at| map.bytes().get(at..at.checked_add(2)?))
                .and_then(|b| Some(u16::from_be_bytes([*b.first()?, *b.get(1)?])))
                .unwrap_or(0),
        }
    }

    /// The CID's horizontal width, thousandths of the font size.
    pub(crate) fn width(&self, cid: u32, effort: &mut Effort) -> Result<f64, Error> {
        Ok(self
            .widths
            .find(cid_key(cid), effort)?
            .map_or(self.default_width, |(w, _)| w))
    }

    /// The CID's vertical metrics; with none given, `/DW2`'s, its
    /// position vector at half its width across.
    pub(crate) fn vertical_metrics(
        &self,
        cid: u32,
        effort: &mut Effort,
    ) -> Result<Vertical, Error> {
        Ok(match self.vertical_metrics.find(cid_key(cid), effort)? {
            Some(((w1y, vx, vy), _)) => Vertical { w1y, vx, vy },
            None => Vertical {
                w1y: self.default_vertical.1,
                vx: self.width(cid, effort)? / 2.0,
                vy: self.default_vertical.0,
            },
        })
    }

    /// The code's text, by `/ToUnicode`; none for a code the codespace
    /// does not hold.
    pub(crate) fn text(&self, read: &Read, effort: &mut Effort) -> Result<Text, Error> {
        if !read.held {
            return Ok(Text::EMPTY);
        }
        Ok(match self.texts.find(read.code, effort)? {
            Some((units, offset)) => text_of(units.raised(offset)),
            None => Text::EMPTY,
        })
    }
}

/// Reads a Type0 font's dictionary and its CID font; one whose CMap is a
/// predefined one other than the identities, whose CID font is not one,
/// or whose embedded CMap has no codespace is unusable.
pub(crate) fn load<'a>(
    cx: &mut Context<'_, 'a>,
    dict: crate::store::Dict,
    effort: &mut Effort,
) -> Result<Result<Composite<'a>, Unusable>, Error> {
    let budget = cx.budget;
    let mut font = Composite {
        identity: false,
        space: Codespace::new(budget)?,
        cids: Ranges::new(budget)?,
        vertical: false,
        program: None,
        kind: Kind::TrueType,
        gids: None,
        widths: Ranges::new(budget)?,
        default_width: 1000.0,
        vertical_metrics: Ranges::new(budget)?,
        default_vertical: (880.0, -1000.0),
        texts: Ranges::new(budget)?,
        face: Face::Sans,
        approximate: false,
    };
    // The CMap: an identity, or an embedded stream.
    let encoding = cx.doc.get(dict, b"Encoding", effort)?;
    match cx.doc.object(encoding) {
        Object::Name(b"Identity-H") => font.identity = true,
        Object::Name(b"Identity-V") => {
            font.identity = true;
            font.vertical = true;
        }
        Object::Stream(stream) => {
            let wmode = cx.doc.get_int(stream.dict(), b"WMode", effort)?;
            font.vertical = wmode == Some(1);
            // A CMap built on another is read for what it holds itself.
            if cx.doc.get(stream.dict(), b"UseCMap", effort)? != Value::NULL {
                font.approximate = true;
            }
            let decoded = lenient(cx.doc.stream(encoding, cx.limit, cx.budget, effort))?;
            let Some(decoded) = decoded.filter(|d| d.image.is_none()) else {
                return Ok(Err(Unusable::Kind));
            };
            let mut uses = false;
            cmap::read(decoded.bytes(), effort, &mut |entry, _| match entry {
                Entry::Space(lo, hi) => font.space.put(lo, hi),
                Entry::Cid(lo, hi, cid) => font.cids.put(lo, hi.value, cid),
                Entry::Text(..) => Ok(()),
                Entry::Uses => {
                    uses = true;
                    Ok(())
                }
            })?;
            font.approximate |= uses;
            font.cids.order(effort)?;
            if font.space.len() == 0 {
                return Ok(Err(Unusable::Kind));
            }
        }
        // A predefined CMap needs Adobe's data, which td does not pin.
        _ => return Ok(Err(Unusable::Kind)),
    }
    if font.identity {
        font.space.put(
            Code { len: 2, value: 0 },
            Code {
                len: 2,
                value: 0xFFFF,
            },
        )?;
    }
    // The CID font.
    let descendants = cx.doc.get(dict, b"DescendantFonts", effort)?;
    let first = match cx.doc.object(descendants) {
        Object::Array(array) => array.get(0),
        _ => None,
    };
    let Some(cid_font) = first else {
        return Ok(Err(Unusable::Kind));
    };
    let Some(cid_dict) = cx.doc.dict(cid_font, effort)? else {
        return Ok(Err(Unusable::Kind));
    };
    let subtype = cx.doc.get(cid_dict, b"Subtype", effort)?;
    let truetype = match cx.doc.object(subtype) {
        Object::Name(b"CIDFontType2") => true,
        Object::Name(b"CIDFontType0") => false,
        _ => return Ok(Err(Unusable::Kind)),
    };
    let descriptor = cx.doc.get(cid_dict, b"FontDescriptor", effort)?;
    let descriptor = cx.doc.dict(descriptor, effort)?;
    let flags = match descriptor {
        Some(d) => cx.doc.get_int(d, b"Flags", effort)?.unwrap_or(0),
        None => 0,
    };
    let base = cx.doc.get(cid_dict, b"BaseFont", effort)?;
    font.face = match cx.doc.object(base) {
        Object::Name(name) => face_for(name, flags).0,
        _ => face_for(b"", flags).0,
    };
    // The program: a CIDFontType2's TrueType one, or a CIDFontType0's CFF
    // one (`FontFile3` `/CIDFontType0C`, or OpenType of CFF outlines), is
    // read; any other, or none, is drawn by the face, approximately, its
    // CIDs having no characters this reader knows but `/ToUnicode`'s.
    let (program, kind, _) = program_of(cx, descriptor, true, effort)?;
    let reads = |p: &Decoded<'_>| match cff_bytes(kind, p.bytes()) {
        Some(bytes) => Cff::parse(bytes).is_ok(),
        None => sfnt::Font::parse_program(p.bytes()).is_ok(),
    };
    font.program = program
        .filter(|_| truetype == (kind == Kind::TrueType))
        .filter(reads);
    font.kind = kind;
    font.approximate |= font.program.is_none();
    if font.program.is_some() && kind == Kind::TrueType {
        let map = cx.doc.get(cid_dict, b"CIDToGIDMap", effort)?;
        // The identity, absent or by name; a stream; anything else, or a
        // stream that cannot be read, leaves the program's glyphs unknown:
        // the font is drawn by the face, approximately.
        let readable = match cx.doc.object(map) {
            Object::Null | Object::Name(b"Identity") => true,
            Object::Stream(_) => {
                font.gids = lenient(cx.doc.stream(map, cx.limit, cx.budget, effort))?
                    .filter(|m| m.image.is_none());
                font.gids.is_some()
            }
            _ => false,
        };
        if !readable {
            font.program = None;
            font.approximate = true;
        }
    }
    // Widths.
    if let Some(w) = cx.doc.get_number(cid_dict, b"DW", effort)? {
        if w.is_finite() {
            font.default_width = w;
        }
    }
    let w = cx.doc.get(cid_dict, b"W", effort)?;
    if let Object::Array(w) = cx.doc.object(w) {
        read_metrics(cx, w, 1, effort, &mut |lo, hi, m| {
            font.widths
                .put(cid_key(lo), hi, m.first().copied().unwrap_or(0.0))
        })?;
        font.widths.order(effort)?;
    }
    if font.vertical {
        let dw2 = cx.doc.get(cid_dict, b"DW2", effort)?;
        if let Object::Array(dw2) = cx.doc.object(dw2) {
            let (vy, w1y) = (dw2.get(0), dw2.get(1));
            if let (Some(vy), Some(w1y)) = (vy, w1y) {
                let vy = cx.doc.resolve(vy, effort)?;
                let w1y = cx.doc.resolve(w1y, effort)?;
                if let (Some(vy), Some(w1y)) = (cx.doc.number(vy), cx.doc.number(w1y)) {
                    if vy.is_finite() && w1y.is_finite() {
                        font.default_vertical = (vy, w1y);
                    }
                }
            }
        }
        let w2 = cx.doc.get(cid_dict, b"W2", effort)?;
        if let Object::Array(w2) = cx.doc.object(w2) {
            read_metrics(cx, w2, 3, effort, &mut |lo, hi, m| {
                let at = |i: usize| m.get(i).copied().unwrap_or(0.0);
                font.vertical_metrics
                    .put(cid_key(lo), hi, (at(0), at(1), at(2)))
            })?;
            font.vertical_metrics.order(effort)?;
        }
    }
    // Text.
    let to_unicode = cx.doc.get(dict, b"ToUnicode", effort)?;
    if to_unicode != Value::NULL {
        let decoded = lenient(cx.doc.stream(to_unicode, cx.limit, cx.budget, effort))?;
        if let Some(decoded) = decoded.filter(|d| d.image.is_none()) {
            cmap::read(decoded.bytes(), effort, &mut |entry, _| match entry {
                Entry::Text(lo, hi, units, _) => font.texts.put(lo, hi.value, units),
                _ => Ok(()),
            })?;
            font.texts.order(effort)?;
        }
    }
    Ok(Ok(font))
}

/// `/W` (`n` 1) or `/W2` (`n` 3): `c [m ...]`, each `n` numbers a CID
/// from `c` on, or `c_first c_last m...`, `n` numbers for the range. An
/// entry that is neither ends the array; a CID's numbers that are not
/// all finite are passed over.
fn read_metrics(
    cx: &mut Context<'_, '_>,
    array: Array,
    n: usize,
    effort: &mut Effort,
    put: &mut PutMetrics<'_>,
) -> Result<(), Error> {
    effort.charge_len(array.len())?;
    let mut numbers = [0.0f64; 3];
    let mut i = 0usize;
    while let Some(first) = array.get(i) {
        let first = cx.doc.resolve(first, effort)?;
        let Some(first) = cid_of(cx.doc.object(first)) else {
            return Ok(());
        };
        let Some(second) = array.get(i + 1) else {
            return Ok(());
        };
        let second = cx.doc.resolve(second, effort)?;
        match cx.doc.object(second) {
            Object::Array(list) => {
                effort.charge_len(list.len())?;
                let mut cid = first;
                let mut k = 0usize;
                while k + n <= list.len() {
                    let mut finite = true;
                    for (j, slot) in numbers.iter_mut().take(n).enumerate() {
                        let v = match list.get(k + j) {
                            Some(v) => cx.doc.resolve(v, effort)?,
                            None => Value::NULL,
                        };
                        match cx.doc.number(v).filter(|v| v.is_finite()) {
                            Some(v) => *slot = v,
                            None => finite = false,
                        }
                    }
                    if finite {
                        put(cid, cid, numbers.get(..n).unwrap_or(&[]))?;
                    }
                    let Some(following) = cid.checked_add(1) else {
                        break;
                    };
                    cid = following;
                    k += n;
                }
                i += 2;
            }
            object => {
                let Some(last) = cid_of(object) else {
                    return Ok(());
                };
                let mut finite = true;
                for (j, slot) in numbers.iter_mut().take(n).enumerate() {
                    let v = match array.get(i + 2 + j) {
                        Some(v) => cx.doc.resolve(v, effort)?,
                        None => Value::NULL,
                    };
                    match cx.doc.number(v).filter(|v| v.is_finite()) {
                        Some(v) => *slot = v,
                        None => finite = false,
                    }
                }
                if finite && first <= last {
                    put(first, last, numbers.get(..n).unwrap_or(&[]))?;
                }
                i += 2 + n;
            }
        }
    }
    Ok(())
}

/// What `read_metrics` hands each CID or range: its first and last CID
/// and its numbers.
type PutMetrics<'p> = dyn FnMut(u32, u32, &[f64]) -> Result<(), Error> + 'p;

fn cid_of(object: Object<'_>) -> Option<u32> {
    match object {
        Object::Int(i) => u32::try_from(i).ok(),
        _ => None,
    }
}
