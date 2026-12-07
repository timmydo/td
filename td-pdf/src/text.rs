//! Simple fonts (DESIGN.md §6.4): each of a font's 256 codes read once
//! into its glyph, its Unicode and its width, from the font's encoding,
//! its embedded TrueType program through td-font, its `/ToUnicode` CMap
//! and its `/Widths`, or a substitute face.

use crate::cmap::{self, Entry};
use crate::composite::{self, Composite};
use crate::device::{Device, Face};
use crate::device::{GlyphSource, Matrix};
use crate::function::{lenient, Context};
use crate::store::{Dict, Object, Value};
use crate::{Decoded, Effort, Error};
use td_font::sfnt;

/// A code's text: at most sixteen bytes of UTF-8.
#[derive(Clone, Copy)]
pub(crate) struct Text {
    bytes: [u8; 16],
    len: u8,
}

impl Text {
    pub(crate) const EMPTY: Text = Text {
        bytes: [0; 16],
        len: 0,
    };

    pub(crate) fn put(&mut self, c: char) -> bool {
        let mut buffer = [0u8; 4];
        let encoded = c.encode_utf8(&mut buffer).as_bytes();
        let at = usize::from(self.len);
        match self.bytes.get_mut(at..at + encoded.len()) {
            Some(slot) => {
                slot.copy_from_slice(encoded);
                self.len += encoded.len() as u8;
                true
            }
            None => false,
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        let bytes = self.bytes.get(..usize::from(self.len)).unwrap_or(&[]);
        core::str::from_utf8(bytes).unwrap_or("")
    }

    pub(crate) fn first(&self) -> Option<char> {
        self.as_str().chars().next()
    }
}

/// A simple font, read once a page: its program, if it has one this
/// reader draws, else the face that stands in for it, and each code's
/// glyph, text and width.
pub(crate) struct Font<'a> {
    pub(crate) program: Option<Decoded<'a>>,
    pub(crate) face: Face,
    pub(crate) glyphs: [u16; 256],
    pub(crate) texts: [Text; 256],
    /// Each code's character by its encoding's name, which a face draws.
    pub(crate) scalars: [Option<char>; 256],
    /// Each code's width in glyph space, thousandths of the font size.
    pub(crate) widths: [f64; 256],
    /// A font this reader draws only approximately: an embedded program
    /// it does not read (drawn by the face), or an encoding it does not
    /// have. Its text is shown, and reported `Missing::TEXT`.
    pub(crate) approximate: bool,
}

/// Why a font cannot be shown at all.
pub(crate) enum Unusable {
    /// Type3 fonts without a six-number matrix, Type0 fonts whose CMap
    /// or CID font this reader cannot read, and fonts that are not
    /// fonts.
    Kind,
}

/// The font descriptor's flags (ISO 32000-2 Table 121).
const FIXED_PITCH: i64 = 1;
const SERIF: i64 = 1 << 1;
const SYMBOLIC: i64 = 1 << 2;
const NONSYMBOLIC: i64 = 1 << 5;

/// A font as a page reads it. A simple font's tables are its largest
/// part; each font is held once, in the page's budgeted list of them, and
/// boxing it would allocate outside that budget.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Loaded<'a> {
    Simple(Font<'a>),
    Composite(Composite<'a>),
    Type3(Type3),
}

/// One glyph a string's next code shows.
pub(crate) struct Next<'f> {
    /// The bytes its code took.
    pub(crate) len: usize,
    pub(crate) source: GlyphSource<'f>,
    pub(crate) text: Text,
    /// Its width, thousandths of the font size.
    pub(crate) width: f64,
    /// Its vertical metrics, in a vertical font.
    pub(crate) vertical: Option<composite::Vertical>,
    /// Whether it is the single-byte code 32, which word spacing follows.
    pub(crate) space: bool,
}

impl Loaded<'_> {
    pub(crate) fn approximate(&self) -> bool {
        match self {
            Loaded::Simple(font) => font.approximate,
            Loaded::Composite(font) => font.approximate,
            Loaded::Type3(font) => font.approximate,
        }
    }

    pub(crate) fn vertical(&self) -> bool {
        matches!(self, Loaded::Composite(font) if font.vertical)
    }

    /// The glyph the next code in `bytes` (which holds one at least)
    /// shows, its reading charged as work.
    pub(crate) fn next(&self, bytes: &[u8], effort: &mut Effort) -> Result<Next<'_>, Error> {
        Ok(match self {
            Loaded::Simple(font) => {
                effort.charge(1)?;
                let code = bytes.first().copied().unwrap_or(0);
                let c = usize::from(code);
                Next {
                    len: 1,
                    source: match &font.program {
                        Some(program) => GlyphSource::TrueType {
                            program: program.bytes(),
                            glyph: font.glyphs.get(c).copied().unwrap_or(0),
                        },
                        None => GlyphSource::Face {
                            face: font.face,
                            scalar: font.scalars.get(c).copied().flatten(),
                        },
                    },
                    text: font.texts.get(c).copied().unwrap_or(Text::EMPTY),
                    width: font.widths.get(c).copied().unwrap_or(0.0),
                    vertical: None,
                    space: code == b' ',
                }
            }
            Loaded::Type3(font) => {
                effort.charge(1)?;
                let code = bytes.first().copied().unwrap_or(0);
                let c = usize::from(code);
                Next {
                    len: 1,
                    source: GlyphSource::Played,
                    text: font.texts.get(c).copied().unwrap_or(Text::EMPTY),
                    // Thousandths, as `Next` counts.
                    width: font.widths.get(c).copied().unwrap_or(0.0) * 1000.0,
                    vertical: None,
                    space: code == b' ',
                }
            }
            Loaded::Composite(font) => {
                let read = font.read(bytes, effort)?;
                let text = font.text(&read, effort)?;
                // A vertical font's width is wanted only for its default
                // position vector.
                let (width, vertical) = match font.vertical {
                    true => (0.0, Some(font.vertical_metrics(read.cid, effort)?)),
                    false => (font.width(read.cid, effort)?, None),
                };
                Next {
                    len: usize::from(read.code.len).max(1),
                    source: font.source(&read, &text),
                    text,
                    width,
                    vertical,
                    space: read.held && read.code.len == 1 && read.code.value == 32,
                }
            }
        })
    }
}

/// Reads a font's dictionary: a simple font here, a Type0 font in
/// `composite`. A program that does not read is drawn by the face; a
/// font of another kind is unusable.
pub(crate) fn load<'a>(
    cx: &mut Context<'_, 'a>,
    device: &mut dyn Device,
    font: Value,
    effort: &mut Effort,
) -> Result<Result<Loaded<'a>, Unusable>, Error> {
    let Some(dict) = cx.doc.dict(font, effort)? else {
        return Ok(Err(Unusable::Kind));
    };
    let subtype = cx.doc.get(dict, b"Subtype", effort)?;
    match cx.doc.object(subtype) {
        Object::Name(b"Type1" | b"MMType1" | b"TrueType") => {}
        Object::Name(b"Type3") => return type3(cx, dict, effort),
        Object::Name(b"Type0") => {
            return Ok(composite::load(cx, dict, effort)?.map(Loaded::Composite));
        }
        _ => return Ok(Err(Unusable::Kind)),
    }
    let descriptor = cx.doc.get(dict, b"FontDescriptor", effort)?;
    let descriptor = cx.doc.dict(descriptor, effort)?;
    let flags = match descriptor {
        Some(d) => cx.doc.get_int(d, b"Flags", effort)?.unwrap_or(0),
        None => 0,
    };
    let symbolic = flags & SYMBOLIC != 0;
    let base = cx.doc.get(dict, b"BaseFont", effort)?;
    let (face, standard_symbol) = match cx.doc.object(base) {
        Object::Name(name) => face_for(name, flags),
        _ => face_for(b"", flags),
    };
    let mut approximate = false;
    // The program: a TrueType one is read, once; any other kind is drawn
    // by the face.
    let mut program = None;
    if let Some(d) = descriptor {
        let file2 = cx.doc.get(d, b"FontFile2", effort)?;
        if file2 != Value::NULL {
            program = lenient(cx.doc.stream(file2, cx.limit, cx.budget, effort))?
                .filter(|p| p.image.is_none());
            approximate = true;
        } else {
            for key in [&b"FontFile"[..], b"FontFile3"] {
                if cx.doc.get(d, key, effort)? != Value::NULL {
                    approximate = true;
                }
            }
        }
    }
    let parsed = program
        .as_ref()
        .and_then(|p| sfnt::Font::parse_program(p.bytes()).ok());
    let drawn = parsed.is_some();
    // A program drawn is exact; Symbol and ZapfDingbats drawn by a face
    // are not.
    approximate = (approximate && !drawn) || (standard_symbol && !drawn);
    // The encoding: a base and its differences, each code's glyph name.
    let encoding = cx.doc.get(dict, b"Encoding", effort)?;
    let mut base_table = None;
    let mut differences = None;
    // An encoding this reader does not have (MacExpert, a misspelling)
    // leaves the codes their defaults, approximately, save in a symbolic
    // font drawn by its program, which ignores the encoding (§9.6.5.4),
    // the encoding then naming only the codes' text.
    let ignored = drawn && symbolic;
    match cx.doc.object(encoding) {
        Object::Name(name) => {
            base_table = encoding_named(name);
            approximate |= base_table.is_none() && !ignored;
        }
        Object::Dict(e) => {
            let base = cx.doc.get(e, b"BaseEncoding", effort)?;
            if let Object::Name(name) = cx.doc.object(base) {
                base_table = encoding_named(name);
                approximate |= base_table.is_none() && !ignored;
            }
            let d = cx.doc.get(e, b"Differences", effort)?;
            if let Object::Array(d) = cx.doc.object(d) {
                differences = Some(d);
            }
        }
        _ => {}
    }
    // A TrueType program maps a symbolic font's codes, and those of a font
    // with neither an encoding nor the Nonsymbolic flag, itself, by code;
    // any other's by the codes' names (ISO 32000-2 §9.6.5.4).
    let direct = drawn && (symbolic || (encoding == Value::NULL && flags & NONSYMBOLIC == 0));
    // A symbolic font's built-in encoding is its program's, which this
    // reader reads only of a TrueType one: its codes are read as
    // StandardEncoding's, approximately.
    if base_table.is_none() && differences.is_none() && symbolic && !drawn {
        approximate = true;
    }
    let mut names = [Value::NULL; 256];
    if let Some(d) = differences {
        let mut code = 0usize;
        effort.charge_len(d.len())?;
        for item in d.iter() {
            let item = cx.doc.resolve(item, effort)?;
            match cx.doc.object(item) {
                Object::Int(i) => code = usize::try_from(i).unwrap_or(256),
                Object::Name(_) => {
                    if let Some(slot) = names.get_mut(code) {
                        *slot = item;
                    }
                    code = code.saturating_add(1);
                }
                _ => {}
            }
        }
    }
    let mut font = Font {
        program: None,
        face,
        glyphs: [0; 256],
        texts: [Text::EMPTY; 256],
        scalars: [None; 256],
        widths: [0.0; 256],
        approximate,
    };
    // Each code's name is looked up among the names this reader knows,
    // and the Mac Roman names.
    effort.charge_len(256 * (GLYPH_NAMES.len() + 256))?;
    let length = program.as_ref().map_or(0, |p| p.bytes().len());
    // Finding the maps reads the cmap's records, which the program's
    // length bounds.
    if drawn {
        effort.charge_len(length)?;
    }
    let maps = parsed.as_ref().map(|p| Maps {
        program: p,
        length,
        symbol: p.code_map(3, 0),
        unicode: p.code_map(3, 1),
        mac: p.code_map(1, 0),
        post: p.names_glyphs(),
    });
    for code in 0..256usize {
        // `/Differences`, then the base encoding, then StandardEncoding's
        // for what the base leaves undefined; a program mapped by code has
        // no default names.
        let name: Option<&[u8]> = match names.get(code).map(|&v| cx.doc.object(v)) {
            Some(Object::Name(name)) => Some(name),
            _ => base_table
                .map(|e| name_in(e, code))
                .filter(|n| !n.is_empty())
                .or_else(|| {
                    let standard = name_in(Encoding::Standard, code);
                    (!direct && !standard.is_empty()).then_some(standard)
                })
                .map(|n| n.as_bytes()),
        };
        let scalar = name.and_then(unicode_of);
        if let (Some(c), Some(text)) = (scalar, font.texts.get_mut(code)) {
            text.put(c);
        }
        if let Some(slot) = font.scalars.get_mut(code) {
            *slot = scalar;
        }
        if let (Some(maps), Some(slot)) = (&maps, font.glyphs.get_mut(code)) {
            *slot = truetype_glyph(maps, code as u8, name, scalar, direct, effort)?;
        }
    }
    // /ToUnicode, where it is, says each code's text first; it is text
    // for find and copy, not what a face draws.
    let to_unicode = cx.doc.get(dict, b"ToUnicode", effort)?;
    if to_unicode != Value::NULL {
        let cmap = lenient(cx.doc.stream(to_unicode, cx.limit, cx.budget, effort))?;
        if let Some(cmap) = cmap.filter(|c| c.image.is_none()) {
            read_to_unicode(cmap.bytes(), &mut font.texts, effort)?;
        }
    }
    // Widths: /Widths from /FirstChar to /LastChar, /MissingWidth beside
    // them; with none, the program's advances, else the face's.
    let first = cx.doc.get_int(dict, b"FirstChar", effort)?.unwrap_or(0);
    let last = cx.doc.get_int(dict, b"LastChar", effort)?;
    let widths = cx.doc.get(dict, b"Widths", effort)?;
    let missing = match descriptor {
        Some(d) => cx
            .doc
            .get_number(d, b"MissingWidth", effort)?
            .filter(|w| w.is_finite())
            .unwrap_or(0.0),
        None => 0.0,
    };
    if let Object::Array(widths) = cx.doc.object(widths) {
        for slot in font.widths.iter_mut() {
            *slot = missing;
        }
        effort.charge_len(widths.len())?;
        for (i, w) in widths.iter().enumerate() {
            let Some(code) = usize::try_from(first).ok().and_then(|f| f.checked_add(i)) else {
                break;
            };
            if code > 255 || last.is_some_and(|l| i64::try_from(code).is_ok_and(|c| c > l)) {
                break;
            }
            let w = cx.doc.resolve(w, effort)?;
            if let (Some(w), Some(slot)) = (cx.doc.number(w), font.widths.get_mut(code)) {
                if w.is_finite() {
                    *slot = w;
                }
            }
        }
    } else {
        for code in 0..256usize {
            let advance = match &parsed {
                Some(p) if p.units_per_em() > 0 => {
                    let glyph = font.glyphs.get(code).copied().unwrap_or(0);
                    p.advance(glyph)
                        .map(|a| f64::from(a) * 1000.0 / f64::from(p.units_per_em()))
                }
                _ => None,
            };
            let advance = advance.or_else(|| {
                let c = font.scalars.get(code).copied().flatten()?;
                let width = device.advance(face, c) * 1000.0;
                width.is_finite().then_some(width)
            });
            if let Some(slot) = font.widths.get_mut(code) {
                *slot = advance.unwrap_or(missing);
            }
        }
    }
    font.program = program.filter(|_| drawn);
    Ok(Ok(Loaded::Simple(font)))
}

/// The face that stands in for a font by its name and its flags, and
/// whether it is Symbol or ZapfDingbats, whose characters the substitutes
/// do not have in their places.
pub(crate) fn face_for(name: &[u8], flags: i64) -> (Face, bool) {
    // A font's name is read to its first 64 bytes, which hold any part
    // a face is chosen by. A subset's name begins with six capitals and
    // a plus.
    let name = name.get(..64).unwrap_or(name);
    let tagged = name
        .get(..6)
        .is_some_and(|t| t.iter().all(u8::is_ascii_uppercase))
        && name.get(6) == Some(&b'+');
    let name = match tagged {
        true => name.get(7..).unwrap_or(name),
        false => name,
    };
    let has = |part: &[u8]| name.windows(part.len()).any(|w| w == part);
    if has(b"Symbol") || has(b"Dingbats") {
        return (Face::Sans, true);
    }
    let face = if flags & FIXED_PITCH != 0 || has(b"Courier") || has(b"Mono") {
        Face::Mono
    } else if flags & SERIF != 0 || has(b"Times") || has(b"Serif") || has(b"Roman") {
        Face::Serif
    } else {
        Face::Sans
    };
    (face, false)
}

fn encoding_named(name: &[u8]) -> Option<Encoding> {
    match name {
        b"StandardEncoding" => Some(Encoding::Standard),
        b"WinAnsiEncoding" => Some(Encoding::WinAnsi),
        b"MacRomanEncoding" => Some(Encoding::MacRoman),
        _ => None,
    }
}

/// A program's code maps, each found once: its table's records are read
/// to find each, and then each code's lookup is a search within it.
struct Maps<'p> {
    program: &'p sfnt::Font<'p>,
    /// The program's length, which bounds a read of any one table.
    length: usize,
    symbol: Option<sfnt::CodeMap<'p>>,
    unicode: Option<sfnt::CodeMap<'p>>,
    mac: Option<sfnt::CodeMap<'p>>,
    /// Whether its `post` table names glyphs.
    post: bool,
}

/// A TrueType program's glyph for a code (ISO 32000-2 §9.6.5.4). Mapped
/// by code: through (3,0) at 0xF000, 0xF100 or 0xF200 plus the code or
/// at the code, else (1,0) at the code, and a program with neither
/// through (3,1) at the code, as readers do. Mapped by name: through
/// (3,1) by the name's character, else (1,0) by its Mac Roman code, else
/// the `post` table's names, each `post` lookup charged the program's
/// length, which bounds that table read whole; a program with neither
/// map through (3,0) as by code, as readers do. An empty name is none. A
/// code found nowhere is glyph 0, `.notdef`.
fn truetype_glyph(
    maps: &Maps<'_>,
    code: u8,
    name: Option<&[u8]>,
    unicode: Option<char>,
    direct: bool,
    effort: &mut Effort,
) -> Result<u16, Error> {
    let code = u32::from(code);
    let symbol = || {
        maps.symbol.and_then(|m| {
            [0xF000, 0xF100, 0xF200, 0]
                .iter()
                .find_map(|&base| m.glyph(base + code))
        })
    };
    if direct {
        let found = symbol().or_else(|| maps.mac.and_then(|m| m.glyph(code)));
        let found = match (found, maps.symbol.is_none() && maps.mac.is_none()) {
            (None, true) => maps.unicode.and_then(|m| m.glyph(code)),
            (found, _) => found,
        };
        return Ok(found.unwrap_or(0));
    }
    if let Some(glyph) = unicode.and_then(|c| maps.unicode?.glyph(u32::from(c))) {
        return Ok(glyph);
    }
    // An empty name is none.
    let name = name.filter(|n| !n.is_empty());
    if let (Some(name), Some(mac)) = (name, maps.mac) {
        let found = (0..256u32)
            .find(|&c| name_in(Encoding::MacRoman, c as usize).as_bytes() == name)
            .and_then(|c| mac.glyph(c));
        if let Some(glyph) = found {
            return Ok(glyph);
        }
    }
    if let (Some(name), true) = (name, maps.post) {
        effort.charge_len(maps.length)?;
        if let Some(glyph) = maps.program.glyph_by_name(name) {
            return Ok(glyph);
        }
    }
    if maps.unicode.is_none() && maps.mac.is_none() {
        return Ok(symbol().unwrap_or(0));
    }
    Ok(0)
}

/// A Type 3 font: each code's glyph a content stream the interpreter
/// plays, in glyph space, which `matrix` maps to text space.
pub(crate) struct Type3 {
    pub(crate) matrix: Matrix,
    /// Each code's glyph procedure; null for none.
    pub(crate) procs: [Value; 256],
    /// The font's `/Resources`; without, those the text is shown with.
    pub(crate) resources: Option<Dict>,
    pub(crate) texts: [Text; 256],
    /// Each code's width in text space: its `/Widths` entry through the
    /// font matrix's first column, as readers place a horizontal glyph.
    pub(crate) widths: [f64; 256],
    /// A base encoding this reader does not have named its codes.
    pub(crate) approximate: bool,
}

/// Reads a Type 3 font: its `/FontMatrix` (six finite numbers, else the
/// font is unusable), its `/Encoding`'s names to `/CharProcs` streams,
/// each name's text unless `/ToUnicode` says it, and its `/Widths`
/// through the matrix.
fn type3<'a>(
    cx: &mut Context<'_, 'a>,
    dict: Dict,
    effort: &mut Effort,
) -> Result<Result<Loaded<'a>, Unusable>, Error> {
    let matrix = cx.doc.get(dict, b"FontMatrix", effort)?;
    let Object::Array(matrix) = cx.doc.object(matrix) else {
        return Ok(Err(Unusable::Kind));
    };
    if matrix.len() != 6 {
        return Ok(Err(Unusable::Kind));
    }
    let mut m = [0.0f64; 6];
    for (i, slot) in m.iter_mut().enumerate() {
        let v = match matrix.get(i) {
            Some(v) => cx.doc.resolve(v, effort)?,
            None => return Ok(Err(Unusable::Kind)),
        };
        match cx.doc.number(v).filter(|v| v.is_finite()) {
            Some(v) => *slot = v,
            None => return Ok(Err(Unusable::Kind)),
        }
    }
    let [a, b, c, d, e, f] = m;
    let mut font = Type3 {
        matrix: Matrix { a, b, c, d, e, f },
        procs: [Value::NULL; 256],
        approximate: false,
        resources: None,
        texts: [Text::EMPTY; 256],
        widths: [0.0; 256],
    };
    let resources = cx.doc.get(dict, b"Resources", effort)?;
    font.resources = cx.doc.dict(resources, effort)?;
    let procs = cx.doc.get(dict, b"CharProcs", effort)?;
    let procs = cx.doc.dict(procs, effort)?;
    // Each code's name: `/Differences`, else the base encoding (named, or
    // the dictionary's `/BaseEncoding`); then each code's text and
    // procedure in one pass, so a later name replaces both.
    let encoding = cx.doc.get(dict, b"Encoding", effort)?;
    let mut base = None;
    let mut names = [Value::NULL; 256];
    match cx.doc.object(encoding) {
        Object::Name(name) => {
            base = encoding_named(name);
            font.approximate = base.is_none();
        }
        Object::Dict(encoding) => {
            let named = cx.doc.get(encoding, b"BaseEncoding", effort)?;
            if let Object::Name(name) = cx.doc.object(named) {
                base = encoding_named(name);
                font.approximate = base.is_none();
            }
            let differences = cx.doc.get(encoding, b"Differences", effort)?;
            if let Object::Array(differences) = cx.doc.object(differences) {
                effort.charge_len(differences.len())?;
                let mut code = 0usize;
                for item in differences.iter() {
                    let item = cx.doc.resolve(item, effort)?;
                    match cx.doc.object(item) {
                        Object::Int(i) => code = usize::try_from(i).unwrap_or(256),
                        Object::Name(_) => {
                            if let Some(slot) = names.get_mut(code) {
                                *slot = item;
                            }
                            code = code.saturating_add(1);
                        }
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }
    effort.charge_len(256 * GLYPH_NAMES.len())?;
    for code in 0..256usize {
        // The name, copied from the store to look it up there; a name
        // past 128 bytes names no procedure.
        let mut buffer = [0u8; 128];
        let name: Option<&[u8]> = match names.get(code).map(|&v| cx.doc.object(v)) {
            Some(Object::Name(name)) => buffer.get_mut(..name.len()).map(|b| {
                b.copy_from_slice(name);
                &*b
            }),
            _ => base
                .map(|e| name_in(e, code))
                .filter(|n| !n.is_empty())
                .map(|n| n.as_bytes()),
        };
        let Some(name) = name else {
            continue;
        };
        if let (Some(c), Some(text)) = (unicode_of(name), font.texts.get_mut(code)) {
            text.put(c);
        }
        if let Some(procs) = procs {
            let proc = cx.doc.get(procs, name, effort)?;
            if let Some(slot) = font.procs.get_mut(code) {
                *slot = proc;
            }
        }
    }
    let to_unicode = cx.doc.get(dict, b"ToUnicode", effort)?;
    if to_unicode != Value::NULL {
        let cmap = lenient(cx.doc.stream(to_unicode, cx.limit, cx.budget, effort))?;
        if let Some(cmap) = cmap.filter(|c| c.image.is_none()) {
            read_to_unicode(cmap.bytes(), &mut font.texts, effort)?;
        }
    }
    // Widths in glyph space, through the matrix to text space;
    // `/MissingWidth` for the codes they do not give.
    let descriptor = cx.doc.get(dict, b"FontDescriptor", effort)?;
    if let Some(descriptor) = cx.doc.dict(descriptor, effort)? {
        let missing = cx.doc.get_number(descriptor, b"MissingWidth", effort)?;
        if let Some(missing) = missing.map(|w| w * a).filter(|w| w.is_finite()) {
            for slot in font.widths.iter_mut() {
                *slot = missing;
            }
        }
    }
    let first = cx.doc.get_int(dict, b"FirstChar", effort)?.unwrap_or(0);
    let last = cx.doc.get_int(dict, b"LastChar", effort)?;
    let widths = cx.doc.get(dict, b"Widths", effort)?;
    if let Object::Array(widths) = cx.doc.object(widths) {
        effort.charge_len(widths.len())?;
        for (i, w) in widths.iter().enumerate() {
            let Some(code) = usize::try_from(first).ok().and_then(|f| f.checked_add(i)) else {
                break;
            };
            if code > 255 || last.is_some_and(|l| i64::try_from(code).is_ok_and(|c| c > l)) {
                break;
            }
            let w = cx.doc.resolve(w, effort)?;
            let width = cx.doc.number(w).map(|w| w * a);
            if let (Some(width), Some(slot)) = (width, font.widths.get_mut(code)) {
                if width.is_finite() {
                    *slot = width;
                }
            }
        }
    }
    Ok(Ok(Loaded::Type3(font)))
}

/// Reads a `/ToUnicode` CMap's text for one-byte codes (written as one
/// byte, or two below 256) into `texts`, each code of a range charged.
fn read_to_unicode(
    bytes: &[u8],
    texts: &mut [Text; 256],
    effort: &mut Effort,
) -> Result<(), Error> {
    cmap::read(bytes, effort, &mut |entry, effort| {
        let Entry::Text(lo, hi, units, reach) = entry else {
            return Ok(());
        };
        // A range reaching past one byte is of wider codes, and passed over.
        if lo.len > 2 || hi.value > 255 || reach > 255 {
            return Ok(());
        }
        let hi = hi.value;
        effort.charge_len(usize::try_from((hi + 1).saturating_sub(lo.value)).unwrap_or(256))?;
        for code in lo.value..=hi {
            if let Some(text) = usize::try_from(code).ok().and_then(|c| texts.get_mut(c)) {
                *text = text_of(units.raised(code - lo.value));
            }
        }
        Ok(())
    })
}

/// UTF-16 units as text, cut at sixteen bytes of UTF-8.
pub(crate) fn text_of(units: impl Iterator<Item = u16>) -> Text {
    let mut text = Text::EMPTY;
    for c in char::decode_utf16(units) {
        if !text.put(c.unwrap_or('\u{fffd}')) {
            break;
        }
    }
    text
}

/// A glyph name's character: `uniXXXX`, `uXXXX` to `uXXXXXX`, or the
/// names the standard Latin encodings use.
pub(crate) fn unicode_of(name: &[u8]) -> Option<char> {
    // A suffix after a period names a variant of the same character. No
    // name this reader knows is longer than 32 bytes before its period,
    // so no more is read: a name's length costs nothing.
    let head = name.get(..33).unwrap_or(name);
    let base = match head.iter().position(|&b| b == b'.') {
        Some(dot) => head.get(..dot).unwrap_or(head),
        None if name.len() > 32 => return None,
        None => head,
    };
    let hex = |digits: &[u8]| -> Option<char> {
        let s = core::str::from_utf8(digits).ok()?;
        if !s
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase())
        {
            return None;
        }
        char::from_u32(u32::from_str_radix(s, 16).ok()?)
    };
    if let Some(digits) = base.strip_prefix(b"uni") {
        if digits.len() == 4 {
            return hex(digits);
        }
    }
    if let Some(digits) = base.strip_prefix(b"u") {
        if (4..=6).contains(&digits.len()) {
            if let Some(c) = hex(digits) {
                return Some(c);
            }
        }
    }
    GLYPH_NAMES
        .iter()
        .find(|(n, _)| n.as_bytes() == base)
        .map(|&(_, c)| c)
}

/// The characters of the glyph names the three Latin encodings use, as
/// the Adobe Glyph List gives them.
const GLYPH_NAMES: &[(&str, char)] = &[
    ("space", ' '),
    ("exclam", '!'),
    ("quotedbl", '"'),
    ("numbersign", '#'),
    ("dollar", '$'),
    ("percent", '%'),
    ("ampersand", '&'),
    ("quotesingle", '\''),
    ("quoteright", '\u{2019}'),
    ("parenleft", '('),
    ("parenright", ')'),
    ("asterisk", '*'),
    ("plus", '+'),
    ("comma", ','),
    ("hyphen", '-'),
    ("period", '.'),
    ("slash", '/'),
    ("zero", '0'),
    ("one", '1'),
    ("two", '2'),
    ("three", '3'),
    ("four", '4'),
    ("five", '5'),
    ("six", '6'),
    ("seven", '7'),
    ("eight", '8'),
    ("nine", '9'),
    ("colon", ':'),
    ("semicolon", ';'),
    ("less", '<'),
    ("equal", '='),
    ("greater", '>'),
    ("question", '?'),
    ("at", '@'),
    ("A", 'A'),
    ("B", 'B'),
    ("C", 'C'),
    ("D", 'D'),
    ("E", 'E'),
    ("F", 'F'),
    ("G", 'G'),
    ("H", 'H'),
    ("I", 'I'),
    ("J", 'J'),
    ("K", 'K'),
    ("L", 'L'),
    ("M", 'M'),
    ("N", 'N'),
    ("O", 'O'),
    ("P", 'P'),
    ("Q", 'Q'),
    ("R", 'R'),
    ("S", 'S'),
    ("T", 'T'),
    ("U", 'U'),
    ("V", 'V'),
    ("W", 'W'),
    ("X", 'X'),
    ("Y", 'Y'),
    ("Z", 'Z'),
    ("bracketleft", '['),
    ("backslash", '\\'),
    ("bracketright", ']'),
    ("asciicircum", '^'),
    ("underscore", '_'),
    ("grave", '`'),
    ("quoteleft", '\u{2018}'),
    ("a", 'a'),
    ("b", 'b'),
    ("c", 'c'),
    ("d", 'd'),
    ("e", 'e'),
    ("f", 'f'),
    ("g", 'g'),
    ("h", 'h'),
    ("i", 'i'),
    ("j", 'j'),
    ("k", 'k'),
    ("l", 'l'),
    ("m", 'm'),
    ("n", 'n'),
    ("o", 'o'),
    ("p", 'p'),
    ("q", 'q'),
    ("r", 'r'),
    ("s", 's'),
    ("t", 't'),
    ("u", 'u'),
    ("v", 'v'),
    ("w", 'w'),
    ("x", 'x'),
    ("y", 'y'),
    ("z", 'z'),
    ("braceleft", '{'),
    ("bar", '|'),
    ("braceright", '}'),
    ("asciitilde", '~'),
    ("exclamdown", '\u{a1}'),
    ("cent", '\u{a2}'),
    ("sterling", '\u{a3}'),
    ("currency", '\u{a4}'),
    ("yen", '\u{a5}'),
    ("brokenbar", '\u{a6}'),
    ("section", '\u{a7}'),
    ("dieresis", '\u{a8}'),
    ("copyright", '\u{a9}'),
    ("ordfeminine", '\u{aa}'),
    ("guillemotleft", '\u{ab}'),
    ("logicalnot", '\u{ac}'),
    ("registered", '\u{ae}'),
    ("macron", '\u{af}'),
    ("degree", '\u{b0}'),
    ("plusminus", '\u{b1}'),
    ("twosuperior", '\u{b2}'),
    ("threesuperior", '\u{b3}'),
    ("acute", '\u{b4}'),
    ("mu", '\u{b5}'),
    ("paragraph", '\u{b6}'),
    ("periodcentered", '\u{b7}'),
    ("cedilla", '\u{b8}'),
    ("onesuperior", '\u{b9}'),
    ("ordmasculine", '\u{ba}'),
    ("guillemotright", '\u{bb}'),
    ("onequarter", '\u{bc}'),
    ("onehalf", '\u{bd}'),
    ("threequarters", '\u{be}'),
    ("questiondown", '\u{bf}'),
    ("Agrave", '\u{c0}'),
    ("Aacute", '\u{c1}'),
    ("Acircumflex", '\u{c2}'),
    ("Atilde", '\u{c3}'),
    ("Adieresis", '\u{c4}'),
    ("Aring", '\u{c5}'),
    ("AE", '\u{c6}'),
    ("Ccedilla", '\u{c7}'),
    ("Egrave", '\u{c8}'),
    ("Eacute", '\u{c9}'),
    ("Ecircumflex", '\u{ca}'),
    ("Edieresis", '\u{cb}'),
    ("Igrave", '\u{cc}'),
    ("Iacute", '\u{cd}'),
    ("Icircumflex", '\u{ce}'),
    ("Idieresis", '\u{cf}'),
    ("Eth", '\u{d0}'),
    ("Ntilde", '\u{d1}'),
    ("Ograve", '\u{d2}'),
    ("Oacute", '\u{d3}'),
    ("Ocircumflex", '\u{d4}'),
    ("Otilde", '\u{d5}'),
    ("Odieresis", '\u{d6}'),
    ("multiply", '\u{d7}'),
    ("Oslash", '\u{d8}'),
    ("Ugrave", '\u{d9}'),
    ("Uacute", '\u{da}'),
    ("Ucircumflex", '\u{db}'),
    ("Udieresis", '\u{dc}'),
    ("Yacute", '\u{dd}'),
    ("Thorn", '\u{de}'),
    ("germandbls", '\u{df}'),
    ("agrave", '\u{e0}'),
    ("aacute", '\u{e1}'),
    ("acircumflex", '\u{e2}'),
    ("atilde", '\u{e3}'),
    ("adieresis", '\u{e4}'),
    ("aring", '\u{e5}'),
    ("ae", '\u{e6}'),
    ("ccedilla", '\u{e7}'),
    ("egrave", '\u{e8}'),
    ("eacute", '\u{e9}'),
    ("ecircumflex", '\u{ea}'),
    ("edieresis", '\u{eb}'),
    ("igrave", '\u{ec}'),
    ("iacute", '\u{ed}'),
    ("icircumflex", '\u{ee}'),
    ("idieresis", '\u{ef}'),
    ("eth", '\u{f0}'),
    ("ntilde", '\u{f1}'),
    ("ograve", '\u{f2}'),
    ("oacute", '\u{f3}'),
    ("ocircumflex", '\u{f4}'),
    ("otilde", '\u{f5}'),
    ("odieresis", '\u{f6}'),
    ("divide", '\u{f7}'),
    ("oslash", '\u{f8}'),
    ("ugrave", '\u{f9}'),
    ("uacute", '\u{fa}'),
    ("ucircumflex", '\u{fb}'),
    ("udieresis", '\u{fc}'),
    ("yacute", '\u{fd}'),
    ("thorn", '\u{fe}'),
    ("ydieresis", '\u{ff}'),
    ("dotlessi", '\u{131}'),
    ("Lslash", '\u{141}'),
    ("lslash", '\u{142}'),
    ("OE", '\u{152}'),
    ("oe", '\u{153}'),
    ("Scaron", '\u{160}'),
    ("scaron", '\u{161}'),
    ("Ydieresis", '\u{178}'),
    ("Zcaron", '\u{17d}'),
    ("zcaron", '\u{17e}'),
    ("florin", '\u{192}'),
    ("circumflex", '\u{2c6}'),
    ("caron", '\u{2c7}'),
    ("breve", '\u{2d8}'),
    ("dotaccent", '\u{2d9}'),
    ("ring", '\u{2da}'),
    ("ogonek", '\u{2db}'),
    ("tilde", '\u{2dc}'),
    ("hungarumlaut", '\u{2dd}'),
    ("pi", '\u{3c0}'),
    ("endash", '\u{2013}'),
    ("emdash", '\u{2014}'),
    ("quotesinglbase", '\u{201a}'),
    ("quotedblleft", '\u{201c}'),
    ("quotedblright", '\u{201d}'),
    ("quotedblbase", '\u{201e}'),
    ("dagger", '\u{2020}'),
    ("daggerdbl", '\u{2021}'),
    ("bullet", '\u{2022}'),
    ("ellipsis", '\u{2026}'),
    ("perthousand", '\u{2030}'),
    ("guilsinglleft", '\u{2039}'),
    ("guilsinglright", '\u{203a}'),
    ("fraction", '\u{2044}'),
    ("Euro", '\u{20ac}'),
    ("trademark", '\u{2122}'),
    ("Omega", '\u{3a9}'),
    ("partialdiff", '\u{2202}'),
    ("Delta", '\u{2206}'),
    ("product", '\u{220f}'),
    ("summation", '\u{2211}'),
    ("radical", '\u{221a}'),
    ("infinity", '\u{221e}'),
    ("integral", '\u{222b}'),
    ("approxequal", '\u{2248}'),
    ("notequal", '\u{2260}'),
    ("lessequal", '\u{2264}'),
    ("greaterequal", '\u{2265}'),
    ("lozenge", '\u{25ca}'),
    ("fi", '\u{fb01}'),
    ("fl", '\u{fb02}'),
];

/// The three Latin encodings a font may name (ISO 32000-2 Annex D).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Encoding {
    Standard,
    WinAnsi,
    MacRoman,
}

/// A code's glyph name in `encoding`; empty where it has none.
pub(crate) fn name_in(encoding: Encoding, code: usize) -> &'static str {
    let from = |table: &'static [&'static str], start: usize| {
        code.checked_sub(start)
            .and_then(|i| table.get(i))
            .copied()
            .unwrap_or("")
    };
    match (encoding, code) {
        (Encoding::Standard, 0x27) => "quoteright",
        (Encoding::Standard, 0x60) => "quoteleft",
        (_, 0x20..=0x7E) => from(ASCII, 0x20),
        (Encoding::Standard, _) => from(STANDARD_UPPER, 0x80),
        (Encoding::WinAnsi, 0x80..=0x9F) => from(WIN_ANSI_CONTROL, 0x80),
        (Encoding::WinAnsi, _) => from(LATIN1_UPPER, 0xA0),
        (Encoding::MacRoman, _) => from(MAC_ROMAN_UPPER, 0x80),
    }
}

/// ASCII's printable names from 0x20, which the three share but for
/// StandardEncoding's quotes.
pub(crate) const ASCII: &[&str] = &[
    "space",
    "exclam",
    "quotedbl",
    "numbersign",
    "dollar",
    "percent",
    "ampersand",
    "quotesingle",
    "parenleft",
    "parenright",
    "asterisk",
    "plus",
    "comma",
    "hyphen",
    "period",
    "slash",
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "colon",
    "semicolon",
    "less",
    "equal",
    "greater",
    "question",
    "at",
    "A",
    "B",
    "C",
    "D",
    "E",
    "F",
    "G",
    "H",
    "I",
    "J",
    "K",
    "L",
    "M",
    "N",
    "O",
    "P",
    "Q",
    "R",
    "S",
    "T",
    "U",
    "V",
    "W",
    "X",
    "Y",
    "Z",
    "bracketleft",
    "backslash",
    "bracketright",
    "asciicircum",
    "underscore",
    "grave",
    "a",
    "b",
    "c",
    "d",
    "e",
    "f",
    "g",
    "h",
    "i",
    "j",
    "k",
    "l",
    "m",
    "n",
    "o",
    "p",
    "q",
    "r",
    "s",
    "t",
    "u",
    "v",
    "w",
    "x",
    "y",
    "z",
    "braceleft",
    "bar",
    "braceright",
    "asciitilde",
];

/// StandardEncoding from 0x80.
pub(crate) const STANDARD_UPPER: &[&str] = &[
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "", // 0x80
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "", // 0x90
    "",
    "exclamdown",
    "cent",
    "sterling",
    "fraction",
    "yen",
    "florin",
    "section", // 0xA0
    "currency",
    "quotesingle",
    "quotedblleft",
    "guillemotleft",
    "guilsinglleft",
    "guilsinglright",
    "fi",
    "fl", //
    "",
    "endash",
    "dagger",
    "daggerdbl",
    "periodcentered",
    "",
    "paragraph",
    "bullet", // 0xB0
    "quotesinglbase",
    "quotedblbase",
    "quotedblright",
    "guillemotright",
    "ellipsis",
    "perthousand",
    "",
    "questiondown", //
    "",
    "grave",
    "acute",
    "circumflex",
    "tilde",
    "macron",
    "breve",
    "dotaccent", // 0xC0
    "dieresis",
    "",
    "ring",
    "cedilla",
    "",
    "hungarumlaut",
    "ogonek",
    "caron", //
    "emdash",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "", // 0xD0
    "",
    "AE",
    "",
    "ordfeminine",
    "",
    "",
    "",
    "",
    "Lslash",
    "Oslash",
    "OE",
    "ordmasculine",
    "",
    "",
    "",
    "", // 0xE0
    "",
    "ae",
    "",
    "",
    "",
    "dotlessi",
    "",
    "",
    "lslash",
    "oslash",
    "oe",
    "germandbls",
    "",
    "",
    "",
    "", // 0xF0
];

/// WinAnsiEncoding's 0x80 to 0x9F.
pub(crate) const WIN_ANSI_CONTROL: &[&str] = &[
    "Euro",
    "",
    "quotesinglbase",
    "florin",
    "quotedblbase",
    "ellipsis",
    "dagger",
    "daggerdbl",
    "circumflex",
    "perthousand",
    "Scaron",
    "guilsinglleft",
    "OE",
    "",
    "Zcaron",
    "",
    "",
    "quoteleft",
    "quoteright",
    "quotedblleft",
    "quotedblright",
    "bullet",
    "endash",
    "emdash",
    "tilde",
    "trademark",
    "scaron",
    "guilsinglright",
    "oe",
    "",
    "zcaron",
    "Ydieresis",
];

/// ISO 8859-1's upper half, which WinAnsi's 0xA0 to 0xFF are (its
/// no-break space and soft hyphen named `space` and `hyphen`).
pub(crate) const LATIN1_UPPER: &[&str] = &[
    "space",
    "exclamdown",
    "cent",
    "sterling",
    "currency",
    "yen",
    "brokenbar",
    "section",
    "dieresis",
    "copyright",
    "ordfeminine",
    "guillemotleft",
    "logicalnot",
    "hyphen",
    "registered",
    "macron",
    "degree",
    "plusminus",
    "twosuperior",
    "threesuperior",
    "acute",
    "mu",
    "paragraph",
    "periodcentered",
    "cedilla",
    "onesuperior",
    "ordmasculine",
    "guillemotright",
    "onequarter",
    "onehalf",
    "threequarters",
    "questiondown",
    "Agrave",
    "Aacute",
    "Acircumflex",
    "Atilde",
    "Adieresis",
    "Aring",
    "AE",
    "Ccedilla",
    "Egrave",
    "Eacute",
    "Ecircumflex",
    "Edieresis",
    "Igrave",
    "Iacute",
    "Icircumflex",
    "Idieresis",
    "Eth",
    "Ntilde",
    "Ograve",
    "Oacute",
    "Ocircumflex",
    "Otilde",
    "Odieresis",
    "multiply",
    "Oslash",
    "Ugrave",
    "Uacute",
    "Ucircumflex",
    "Udieresis",
    "Yacute",
    "Thorn",
    "germandbls",
    "agrave",
    "aacute",
    "acircumflex",
    "atilde",
    "adieresis",
    "aring",
    "ae",
    "ccedilla",
    "egrave",
    "eacute",
    "ecircumflex",
    "edieresis",
    "igrave",
    "iacute",
    "icircumflex",
    "idieresis",
    "eth",
    "ntilde",
    "ograve",
    "oacute",
    "ocircumflex",
    "otilde",
    "odieresis",
    "divide",
    "oslash",
    "ugrave",
    "uacute",
    "ucircumflex",
    "udieresis",
    "yacute",
    "thorn",
    "ydieresis",
];

/// MacRomanEncoding from 0x80.
pub(crate) const MAC_ROMAN_UPPER: &[&str] = &[
    "Adieresis",
    "Aring",
    "Ccedilla",
    "Eacute",
    "Ntilde",
    "Odieresis",
    "Udieresis",
    "aacute",
    "agrave",
    "acircumflex",
    "adieresis",
    "atilde",
    "aring",
    "ccedilla",
    "eacute",
    "egrave",
    "ecircumflex",
    "edieresis",
    "iacute",
    "igrave",
    "icircumflex",
    "idieresis",
    "ntilde",
    "oacute",
    "ograve",
    "ocircumflex",
    "odieresis",
    "otilde",
    "uacute",
    "ugrave",
    "ucircumflex",
    "udieresis",
    "dagger",
    "degree",
    "cent",
    "sterling",
    "section",
    "bullet",
    "paragraph",
    "germandbls",
    "registered",
    "copyright",
    "trademark",
    "acute",
    "dieresis",
    "notequal",
    "AE",
    "Oslash",
    "infinity",
    "plusminus",
    "lessequal",
    "greaterequal",
    "yen",
    "mu",
    "partialdiff",
    "summation",
    "product",
    "pi",
    "integral",
    "ordfeminine",
    "ordmasculine",
    "Omega",
    "ae",
    "oslash",
    "questiondown",
    "exclamdown",
    "logicalnot",
    "radical",
    "florin",
    "approxequal",
    "Delta",
    "guillemotleft",
    "guillemotright",
    "ellipsis",
    "space",
    "Agrave",
    "Atilde",
    "Otilde",
    "OE",
    "oe",
    "endash",
    "emdash",
    "quotedblleft",
    "quotedblright",
    "quoteleft",
    "quoteright",
    "divide",
    "lozenge",
    "ydieresis",
    "Ydieresis",
    "fraction",
    "currency",
    "guilsinglleft",
    "guilsinglright",
    "fi",
    "fl",
    "daggerdbl",
    "periodcentered",
    "quotesinglbase",
    "quotedblbase",
    "perthousand",
    "Acircumflex",
    "Ecircumflex",
    "Aacute",
    "Edieresis",
    "Egrave",
    "Iacute",
    "Icircumflex",
    "Idieresis",
    "Igrave",
    "Oacute",
    "Ocircumflex",
    "",
    "Ograve",
    "Uacute",
    "Ucircumflex",
    "Ugrave",
    "dotlessi",
    "circumflex",
    "tilde",
    "macron",
    "breve",
    "dotaccent",
    "ring",
    "cedilla",
    "hungarumlaut",
    "ogonek",
    "caron",
];
