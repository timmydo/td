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
use td_font::cff::{self, BuiltIn, Cff};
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
    /// What kind the program is, which `glyphs` index.
    pub(crate) kind: Kind,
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

/// What kind an embedded program is, as this reader draws it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    TrueType,
    /// A bare CFF program (`FontFile3` `/Type1C` or `/CIDFontType0C`).
    Cff,
    /// An OpenType program of CFF outlines, drawn by its `CFF ` table.
    OpenTypeCff,
}

/// The bare CFF a program of `kind` holds; none for TrueType.
pub(crate) fn cff_bytes(kind: Kind, bytes: &[u8]) -> Option<&[u8]> {
    match kind {
        Kind::TrueType => None,
        Kind::Cff => Some(bytes),
        Kind::OpenTypeCff => Cff::open_type_table(bytes).ok(),
    }
}

/// The source a program of `kind` draws `glyph` by.
pub(crate) fn program_source(kind: Kind, bytes: &[u8], glyph: u16) -> GlyphSource<'_> {
    match cff_bytes(kind, bytes) {
        Some(program) => GlyphSource::Cff { program, glyph },
        None => GlyphSource::TrueType {
            program: bytes,
            glyph,
        },
    }
}

/// The program a font descriptor embeds that this reader draws, decoded
/// within the context's limit, its kind, and whether the descriptor named
/// a program of a kind it reads at all (`FontFile2`, or `FontFile3` of a
/// subtype `file3_kind` takes for a simple font or, `cid`, a CID font),
/// so that one which does not decode leaves the font approximate.
pub(crate) fn program_of<'a>(
    cx: &mut Context<'_, 'a>,
    descriptor: Option<Dict>,
    cid: bool,
    effort: &mut Effort,
) -> Result<(Option<Decoded<'a>>, Kind, bool), Error> {
    let Some(d) = descriptor else {
        return Ok((None, Kind::TrueType, false));
    };
    let file2 = cx.doc.get(d, b"FontFile2", effort)?;
    if file2 != Value::NULL {
        let program = lenient(cx.doc.stream(file2, cx.limit, cx.budget, effort))?
            .filter(|p| p.image.is_none());
        return Ok((program, Kind::TrueType, true));
    }
    let file = cx.doc.get(d, b"FontFile", effort)?;
    if !cid && file != Value::NULL {
        let Some(dict) = cx.doc.dict(file, effort)? else {
            return Ok((None, Kind::Cff, true));
        };
        let first = cx.doc.get_int(dict, b"Length1", effort)?.unwrap_or(0);
        let second = cx.doc.get_int(dict, b"Length2", effort)?.unwrap_or(0);
        let program = lenient(cx.doc.stream(file, cx.limit, cx.budget, effort))?;
        let converted = match program.filter(|p| p.image.is_none()) {
            Some(p) => lenient(crate::type1::convert(
                p.bytes(),
                first,
                second,
                cx.budget,
                effort,
            ))?,
            None => None,
        };
        return Ok((converted, Kind::Cff, true));
    }
    let file3 = cx.doc.get(d, b"FontFile3", effort)?;
    if file3 == Value::NULL {
        return Ok((None, Kind::TrueType, false));
    }
    let subtype = match cx.doc.dict(file3, effort)? {
        Some(s) => cx.doc.get(s, b"Subtype", effort)?,
        None => Value::NULL,
    };
    // The subtype by value, so the stream can be read after.
    let mut name = [0u8; 16];
    let len = match cx.doc.object(subtype) {
        Object::Name(n) if n.len() <= name.len() => {
            if let Some(slot) = name.get_mut(..n.len()) {
                slot.copy_from_slice(n);
            }
            n.len()
        }
        _ => 0,
    };
    let name = name.get(..len).unwrap_or(&[]);
    if !matches!(name, b"Type1C" | b"CIDFontType0C" | b"OpenType") {
        return Ok((None, Kind::TrueType, true));
    }
    let program =
        lenient(cx.doc.stream(file3, cx.limit, cx.budget, effort))?.filter(|p| p.image.is_none());
    let kind = program
        .as_ref()
        .and_then(|p| file3_kind(name, p.bytes(), cid));
    Ok(match kind {
        Some(kind) => (program, kind, true),
        None => (None, Kind::TrueType, true),
    })
}

/// The kind a `FontFile3` program is by its `/Subtype` and its bytes:
/// CFF, bare or in OpenType, or an OpenType program of TrueType
/// outlines; none for another subtype.
pub(crate) fn file3_kind(subtype: &[u8], bytes: &[u8], cid: bool) -> Option<Kind> {
    match subtype {
        b"Type1C" if !cid => Some(Kind::Cff),
        b"CIDFontType0C" if cid => Some(Kind::Cff),
        b"OpenType" if bytes.starts_with(b"OTTO") => Some(Kind::OpenTypeCff),
        b"OpenType" => Some(Kind::TrueType),
        _ => None,
    }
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
                        Some(program) => program_source(
                            font.kind,
                            program.bytes(),
                            font.glyphs.get(c).copied().unwrap_or(0),
                        ),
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
                    source: font.source(&read, &text, effort)?,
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
    let (face, builtin) = match cx.doc.object(base) {
        Object::Name(name) => face_for(name, flags),
        _ => face_for(b"", flags),
    };
    let mut approximate = false;
    // The program: a TrueType one (`FontFile2`, or an OpenType
    // `FontFile3` of TrueType outlines) or a CFF one (`FontFile3`
    // `/Type1C`, or OpenType of CFF outlines) is read, once; a Type 1
    // one (`FontFile`) is translated to CFF here.
    let (program, kind, named) = program_of(cx, descriptor, false, effort)?;
    approximate |= named;
    let parsed = program
        .as_ref()
        .filter(|_| kind == Kind::TrueType)
        .and_then(|p| sfnt::Font::parse_program(p.bytes()).ok());
    // A CFF program a simple font draws is name-keyed, and its charset
    // names its glyphs: under the Expert ones, whose names td-font does not
    // carry, it is drawn by the face, approximately.
    let cff = program
        .as_ref()
        .and_then(|p| cff_bytes(kind, p.bytes()))
        .and_then(|bytes| Cff::parse(bytes).ok())
        .filter(|c| c.names_glyphs());
    let drawn = parsed.is_some() || cff.is_some();
    // A program drawn is exact.
    approximate = approximate && !drawn;
    let built_in = cff.as_ref().and_then(|c| c.built_in_encoding());
    // The encoding: a base and its differences, each code's glyph name.
    let encoding = cx.doc.get(dict, b"Encoding", effort)?;
    let mut base_table = None;
    let mut differences = None;
    // An encoding this reader does not have (MacExpert, a misspelling)
    // leaves the codes their defaults, approximately, save in a symbolic
    // font drawn by its program, which ignores the encoding (§9.6.5.4),
    // the encoding then naming only the codes' text.
    let ignored = parsed.is_some() && symbolic;
    // Whether a base encoding is named, known or not.
    let mut base_named = false;
    match cx.doc.object(encoding) {
        Object::Name(name) => {
            base_table = encoding_named(name);
            base_named = true;
            approximate |= base_table.is_none() && !ignored;
        }
        Object::Dict(e) => {
            let base = cx.doc.get(e, b"BaseEncoding", effort)?;
            if let Object::Name(name) = cx.doc.object(base) {
                base_table = encoding_named(name);
                base_named = true;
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
    let direct =
        parsed.is_some() && (symbolic || (encoding == Value::NULL && flags & NONSYMBOLIC == 0));
    // A CFF font with no base encoding named maps by its own. Where no
    // encoding this reader has maps its codes (its own Expert or one that
    // does not read, or a named base this reader does not have) and no
    // /Differences names them, StandardEncoding's names would find almost
    // none of its glyphs: the face draws it instead. With /Differences,
    // it is drawn, the codes they leave by StandardEncoding's names;
    // either way approximately.
    let unmapped = match base_named {
        true => base_table.is_none(),
        false => matches!(built_in, Some(BuiltIn::Expert | BuiltIn::Unreadable)),
    };
    if unmapped && cff.is_some() {
        approximate = true;
    }
    let cff = cff.filter(|_| !(unmapped && differences.is_none()));
    let drawn = parsed.is_some() || cff.is_some();
    // A symbolic font's built-in encoding is its program's, which this
    // reader reads only of a TrueType one: its codes are read as
    // StandardEncoding's, approximately.
    // Symbol and ZapfDingbats drawn by a face, with no base encoding,
    // take their built-in encodings (Annex D.5, D.6).
    let builtin = builtin.filter(|_| !drawn && !base_named);
    if base_table.is_none() && differences.is_none() && symbolic && !drawn && builtin.is_none() {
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
        kind,
        face,
        glyphs: [0; 256],
        texts: [Text::EMPTY; 256],
        scalars: [None; 256],
        widths: [0.0; 256],
        approximate,
    };
    // Each code's name is looked up among the names this reader knows,
    // and the Mac Roman names.
    effort.charge_len(256 * (GLYPH_NAMES.len() + SYMBOL.len() + 256))?;
    let length = program.as_ref().map_or(0, |p| p.bytes().len());
    // Finding the maps reads the cmap's records, which the program's
    // length bounds.
    if drawn {
        effort.charge_len(length)?;
    }
    // Each code's glyph in a CFF program takes up to four walks of its
    // charset (an encoding's supplement, the name sought, the glyph's
    // own name), charged a step a glyph each, after the program's parse.
    if let Some(c) = &cff {
        effort.charge_len(cff::READ_WORK as usize + 4 * 256 * usize::from(c.glyph_count()))?;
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
        // for what the base leaves undefined; a program mapped by code, and
        // a built-in encoding, give no default names.
        let named = matches!(
            names.get(code).map(|&v| cx.doc.object(v)),
            Some(Object::Name(_))
        );
        let name: Option<&[u8]> = match names.get(code).map(|&v| cx.doc.object(v)) {
            Some(Object::Name(name)) => Some(name),
            _ => base_table
                .map(|e| name_in(e, code))
                .filter(|n| !n.is_empty())
                .or_else(|| {
                    let standard = name_in(Encoding::Standard, code);
                    (!direct && builtin.is_none() && !standard.is_empty()).then_some(standard)
                })
                .map(|n| n.as_bytes()),
        };
        // A code no /Encoding names, in a CFF program with a custom
        // encoding of its own, is that encoding's (ISO 32000-2 §9.6.5.2):
        // its glyph, or .notdef where the encoding leaves it out, and the
        // glyph's own name, which gives its text.
        let custom = cff
            .as_ref()
            .filter(|c| c.built_in_encoding() == Some(BuiltIn::Custom) && !named && !base_named)
            .map(|c| u8::try_from(code).ok().and_then(|k| c.encoded_glyph(k)));
        let name = match (custom, &cff) {
            (Some(glyph), Some(c)) => glyph.filter(|&g| g != 0).and_then(|g| c.glyph_name(g)),
            _ => name,
        };
        // A code `/Differences` does not name takes a built-in encoding's
        // character.
        let scalar = match builtin {
            Some(Builtin::Symbol) => name
                .and_then(symbol_char)
                .or_else(|| name.and_then(unicode_of)),
            _ => name.and_then(unicode_of),
        }
        .or_else(|| {
            let builtin = builtin.filter(|_| !named)?;
            builtin.char_at(u8::try_from(code).ok()?)
        });
        if let (Some(c), Some(text)) = (scalar, font.texts.get_mut(code)) {
            text.put(c);
        }
        if let Some(slot) = font.scalars.get_mut(code) {
            *slot = scalar;
        }
        if let (Some(maps), Some(slot)) = (&maps, font.glyphs.get_mut(code)) {
            *slot = truetype_glyph(maps, code as u8, name, scalar, direct, effort)?;
        }
        if let (Some(cff), Some(slot)) = (&cff, font.glyphs.get_mut(code)) {
            // A code the program's own custom encoding governs found its
            // glyph above; any other is found by its name.
            *slot = custom
                .unwrap_or_else(|| name.and_then(|n| cff.glyph_by_name(n)))
                .unwrap_or(0);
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
    // them; with none, a TrueType program's advances, else the face's (a
    // CFF program's charstring widths are not read).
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
pub(crate) fn face_for(name: &[u8], flags: i64) -> (Face, Option<Builtin>) {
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
    // The standard Symbol and ZapfDingbats, by their names and the
    // aliases producers give them (a style after a comma or hyphen, MT);
    // other fonts whose names merely hold the words are not them.
    let standard = |base: &[u8], aliases: &[&[u8]]| {
        let stem = name
            .iter()
            .position(|&b| b == b',' || b == b'-')
            .and_then(|at| name.get(..at))
            .unwrap_or(name);
        stem == base || aliases.contains(&stem)
    };
    if standard(
        b"ZapfDingbats",
        &[b"ZapfDingbatsITC", b"ITCZapfDingbats", b"Dingbats"],
    ) {
        return (Face::Sans, Some(Builtin::Dingbats));
    }
    if standard(b"Symbol", &[b"SymbolMT"]) {
        return (Face::Sans, Some(Builtin::Symbol));
    }
    let face = if flags & FIXED_PITCH != 0 || has(b"Courier") || has(b"Mono") {
        Face::Mono
    } else if flags & SERIF != 0 || has(b"Times") || has(b"Serif") || has(b"Roman") {
        Face::Serif
    } else {
        Face::Sans
    };
    (face, None)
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
    effort.charge_len(256 * (GLYPH_NAMES.len() + SYMBOL.len()))?;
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
/// names the standard Latin encodings use, then Symbol's.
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
        .or_else(|| {
            SYMBOL
                .iter()
                .find(|(_, n, _)| n.as_bytes() == base)
                .map(|&(_, _, c)| c)
        })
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

/// The two standard fonts whose built-in encodings are their own (ISO
/// 32000-2 Annex D.5 and D.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Builtin {
    Symbol,
    Dingbats,
}

impl Builtin {
    /// A code's character in the built-in encoding; none where it has
    /// none, or only a private-use one.
    pub(crate) fn char_at(self, code: u8) -> Option<char> {
        match self {
            Builtin::Symbol => SYMBOL
                .iter()
                .find(|&&(c, _, _)| c == code)
                .map(|&(_, _, ch)| ch),
            Builtin::Dingbats => dingbat(code),
        }
    }
}

/// ZapfDingbats' code to its character: the Dingbats block in its order
/// (U+2701 on, then U+2761 on), its holes filled from elsewhere as
/// Unicode places those glyphs.
fn dingbat(code: u8) -> Option<char> {
    let scalar = match code {
        0x20 => 0x20,
        0x25 => 0x260E,
        0x2A => 0x261B,
        0x2B => 0x261E,
        0x48 => 0x2605,
        0x6C => 0x25CF,
        0x6E => 0x25A0,
        0x73 => 0x25B2,
        0x74 => 0x25BC,
        0x75 => 0x25C6,
        0x77 => 0x25D7,
        0x21..=0x7E => 0x2700 + u32::from(code - 0x20),
        0x80..=0x8D => 0x2768 + u32::from(code - 0x80),
        0xA1..=0xA7 => 0x2761 + u32::from(code - 0xA1),
        0xA8 => 0x2663,
        0xA9 => 0x2666,
        0xAA => 0x2665,
        0xAB => 0x2660,
        0xAC..=0xB5 => 0x2460 + u32::from(code - 0xAC),
        0xB6..=0xD4 => 0x2776 + u32::from(code - 0xB6),
        0xD5 => 0x2192,
        0xD6 => 0x2194,
        0xD7 => 0x2195,
        0xD8..=0xEF => 0x2798 + u32::from(code - 0xD8),
        0xF1..=0xFE => 0x27B1 + u32::from(code - 0xF1),
        _ => return None,
    };
    char::from_u32(scalar)
}

/// The Symbol encoding: each code, its glyph name and its character, as
/// Annex D.5 and Adobe's Symbol glyph list give them; the private-use
/// pieces (radicalex, arrowvertex, arrowhorizex) left out, and the serif
/// and sans marks given their common characters.
pub(crate) const SYMBOL: &[(u8, &str, char)] = &[
    (0x20, "space", ' '),
    (0x21, "exclam", '!'),
    (0x22, "universal", '\u{2200}'),
    (0x23, "numbersign", '#'),
    (0x24, "existential", '\u{2203}'),
    (0x25, "percent", '%'),
    (0x26, "ampersand", '&'),
    (0x27, "suchthat", '\u{220b}'),
    (0x28, "parenleft", '('),
    (0x29, "parenright", ')'),
    (0x2A, "asteriskmath", '\u{2217}'),
    (0x2B, "plus", '+'),
    (0x2C, "comma", ','),
    (0x2D, "minus", '\u{2212}'),
    (0x2E, "period", '.'),
    (0x2F, "slash", '/'),
    (0x30, "zero", '0'),
    (0x31, "one", '1'),
    (0x32, "two", '2'),
    (0x33, "three", '3'),
    (0x34, "four", '4'),
    (0x35, "five", '5'),
    (0x36, "six", '6'),
    (0x37, "seven", '7'),
    (0x38, "eight", '8'),
    (0x39, "nine", '9'),
    (0x3A, "colon", ':'),
    (0x3B, "semicolon", ';'),
    (0x3C, "less", '<'),
    (0x3D, "equal", '='),
    (0x3E, "greater", '>'),
    (0x3F, "question", '?'),
    (0x40, "congruent", '\u{2245}'),
    (0x41, "Alpha", '\u{391}'),
    (0x42, "Beta", '\u{392}'),
    (0x43, "Chi", '\u{3a7}'),
    (0x44, "Delta", '\u{394}'),
    (0x45, "Epsilon", '\u{395}'),
    (0x46, "Phi", '\u{3a6}'),
    (0x47, "Gamma", '\u{393}'),
    (0x48, "Eta", '\u{397}'),
    (0x49, "Iota", '\u{399}'),
    (0x4A, "theta1", '\u{3d1}'),
    (0x4B, "Kappa", '\u{39a}'),
    (0x4C, "Lambda", '\u{39b}'),
    (0x4D, "Mu", '\u{39c}'),
    (0x4E, "Nu", '\u{39d}'),
    (0x4F, "Omicron", '\u{39f}'),
    (0x50, "Pi", '\u{3a0}'),
    (0x51, "Theta", '\u{398}'),
    (0x52, "Rho", '\u{3a1}'),
    (0x53, "Sigma", '\u{3a3}'),
    (0x54, "Tau", '\u{3a4}'),
    (0x55, "Upsilon", '\u{3a5}'),
    (0x56, "sigma1", '\u{3c2}'),
    (0x57, "Omega", '\u{3a9}'),
    (0x58, "Xi", '\u{39e}'),
    (0x59, "Psi", '\u{3a8}'),
    (0x5A, "Zeta", '\u{396}'),
    (0x5B, "bracketleft", '['),
    (0x5C, "therefore", '\u{2234}'),
    (0x5D, "bracketright", ']'),
    (0x5E, "perpendicular", '\u{22a5}'),
    (0x5F, "underscore", '_'),
    (0x61, "alpha", '\u{3b1}'),
    (0x62, "beta", '\u{3b2}'),
    (0x63, "chi", '\u{3c7}'),
    (0x64, "delta", '\u{3b4}'),
    (0x65, "epsilon", '\u{3b5}'),
    (0x66, "phi", '\u{3c6}'),
    (0x67, "gamma", '\u{3b3}'),
    (0x68, "eta", '\u{3b7}'),
    (0x69, "iota", '\u{3b9}'),
    (0x6A, "phi1", '\u{3d5}'),
    (0x6B, "kappa", '\u{3ba}'),
    (0x6C, "lambda", '\u{3bb}'),
    (0x6D, "mu", '\u{3bc}'),
    (0x6E, "nu", '\u{3bd}'),
    (0x6F, "omicron", '\u{3bf}'),
    (0x70, "pi", '\u{3c0}'),
    (0x71, "theta", '\u{3b8}'),
    (0x72, "rho", '\u{3c1}'),
    (0x73, "sigma", '\u{3c3}'),
    (0x74, "tau", '\u{3c4}'),
    (0x75, "upsilon", '\u{3c5}'),
    (0x76, "omega1", '\u{3d6}'),
    (0x77, "omega", '\u{3c9}'),
    (0x78, "xi", '\u{3be}'),
    (0x79, "psi", '\u{3c8}'),
    (0x7A, "zeta", '\u{3b6}'),
    (0x7B, "braceleft", '{'),
    (0x7C, "bar", '|'),
    (0x7D, "braceright", '}'),
    (0x7E, "similar", '\u{223c}'),
    (0xA0, "Euro", '\u{20ac}'),
    (0xA1, "Upsilon1", '\u{3d2}'),
    (0xA2, "minute", '\u{2032}'),
    (0xA3, "lessequal", '\u{2264}'),
    (0xA4, "fraction", '\u{2044}'),
    (0xA5, "infinity", '\u{221e}'),
    (0xA6, "florin", '\u{192}'),
    (0xA7, "club", '\u{2663}'),
    (0xA8, "diamond", '\u{2666}'),
    (0xA9, "heart", '\u{2665}'),
    (0xAA, "spade", '\u{2660}'),
    (0xAB, "arrowboth", '\u{2194}'),
    (0xAC, "arrowleft", '\u{2190}'),
    (0xAD, "arrowup", '\u{2191}'),
    (0xAE, "arrowright", '\u{2192}'),
    (0xAF, "arrowdown", '\u{2193}'),
    (0xB0, "degree", '\u{b0}'),
    (0xB1, "plusminus", '\u{b1}'),
    (0xB2, "second", '\u{2033}'),
    (0xB3, "greaterequal", '\u{2265}'),
    (0xB4, "multiply", '\u{d7}'),
    (0xB5, "proportional", '\u{221d}'),
    (0xB6, "partialdiff", '\u{2202}'),
    (0xB7, "bullet", '\u{2022}'),
    (0xB8, "divide", '\u{f7}'),
    (0xB9, "notequal", '\u{2260}'),
    (0xBA, "equivalence", '\u{2261}'),
    (0xBB, "approxequal", '\u{2248}'),
    (0xBC, "ellipsis", '\u{2026}'),
    (0xBF, "carriagereturn", '\u{21b5}'),
    (0xC0, "aleph", '\u{2135}'),
    (0xC1, "Ifraktur", '\u{2111}'),
    (0xC2, "Rfraktur", '\u{211c}'),
    (0xC3, "weierstrass", '\u{2118}'),
    (0xC4, "circlemultiply", '\u{2297}'),
    (0xC5, "circleplus", '\u{2295}'),
    (0xC6, "emptyset", '\u{2205}'),
    (0xC7, "intersection", '\u{2229}'),
    (0xC8, "union", '\u{222a}'),
    (0xC9, "propersuperset", '\u{2283}'),
    (0xCA, "reflexsuperset", '\u{2287}'),
    (0xCB, "notsubset", '\u{2284}'),
    (0xCC, "propersubset", '\u{2282}'),
    (0xCD, "reflexsubset", '\u{2286}'),
    (0xCE, "element", '\u{2208}'),
    (0xCF, "notelement", '\u{2209}'),
    (0xD0, "angle", '\u{2220}'),
    (0xD1, "gradient", '\u{2207}'),
    (0xD2, "registerserif", '\u{ae}'),
    (0xD3, "copyrightserif", '\u{a9}'),
    (0xD4, "trademarkserif", '\u{2122}'),
    (0xD5, "product", '\u{220f}'),
    (0xD6, "radical", '\u{221a}'),
    (0xD7, "dotmath", '\u{22c5}'),
    (0xD8, "logicalnot", '\u{ac}'),
    (0xD9, "logicaland", '\u{2227}'),
    (0xDA, "logicalor", '\u{2228}'),
    (0xDB, "arrowdblboth", '\u{21d4}'),
    (0xDC, "arrowdblleft", '\u{21d0}'),
    (0xDD, "arrowdblup", '\u{21d1}'),
    (0xDE, "arrowdblright", '\u{21d2}'),
    (0xDF, "arrowdbldown", '\u{21d3}'),
    (0xE0, "lozenge", '\u{25ca}'),
    (0xE1, "angleleft", '\u{2329}'),
    (0xE2, "registersans", '\u{ae}'),
    (0xE3, "copyrightsans", '\u{a9}'),
    (0xE4, "trademarksans", '\u{2122}'),
    (0xE5, "summation", '\u{2211}'),
    (0xE6, "parenlefttp", '\u{239b}'),
    (0xE7, "parenleftex", '\u{239c}'),
    (0xE8, "parenleftbt", '\u{239d}'),
    (0xE9, "bracketlefttp", '\u{23a1}'),
    (0xEA, "bracketleftex", '\u{23a2}'),
    (0xEB, "bracketleftbt", '\u{23a3}'),
    (0xEC, "bracelefttp", '\u{23a7}'),
    (0xED, "braceleftmid", '\u{23a8}'),
    (0xEE, "braceleftbt", '\u{23a9}'),
    (0xEF, "braceex", '\u{23aa}'),
    (0xF1, "angleright", '\u{232a}'),
    (0xF2, "integral", '\u{222b}'),
    (0xF3, "integraltp", '\u{2320}'),
    (0xF4, "integralex", '\u{23ae}'),
    (0xF5, "integralbt", '\u{2321}'),
    (0xF6, "parenrighttp", '\u{239e}'),
    (0xF7, "parenrightex", '\u{239f}'),
    (0xF8, "parenrightbt", '\u{23a0}'),
    (0xF9, "bracketrighttp", '\u{23a4}'),
    (0xFA, "bracketrightex", '\u{23a5}'),
    (0xFB, "bracketrightbt", '\u{23a6}'),
    (0xFC, "bracerighttp", '\u{23ab}'),
    (0xFD, "bracerightmid", '\u{23ac}'),
    (0xFE, "bracerightbt", '\u{23ad}'),
];

/// A text string's characters (ISO 32000-2 §7.9.2.2): UTF-16BE after its
/// byte order mark, UTF-8 after its own, else PDFDocEncoding; what does
/// not decode is U+FFFD.
pub(crate) fn text_string(
    bytes: &[u8],
    out: &mut dyn FnMut(char) -> Result<(), Error>,
) -> Result<(), Error> {
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        // A language escape (U+001B, a language and country code,
        // U+001B, §7.9.2.2.2) names no text, and is dropped.
        let (pairs, odd) = rest.as_chunks::<2>();
        let mut escaped = false;
        let units = pairs.iter().map(|&p| u16::from_be_bytes(p)).filter(|&u| {
            if u == 0x1B {
                escaped = !escaped;
                return false;
            }
            !escaped
        });
        for c in char::decode_utf16(units) {
            out(c.unwrap_or('\u{fffd}'))?;
        }
        if !odd.is_empty() {
            out('\u{fffd}')?;
        }
        return Ok(());
    }
    if let Some(mut rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        loop {
            let (good, bad) = match core::str::from_utf8(rest) {
                Ok(all) => (all, None),
                Err(error) => {
                    let at = error.valid_up_to();
                    let good = rest.get(..at).and_then(|g| core::str::from_utf8(g).ok());
                    let skip = error.error_len().unwrap_or(rest.len() - at).max(1);
                    (
                        good.unwrap_or(""),
                        Some(rest.get(at + skip..).unwrap_or(&[])),
                    )
                }
            };
            for c in good.chars() {
                out(c)?;
            }
            match bad {
                None => return Ok(()),
                Some(after) => {
                    out('\u{fffd}')?;
                    rest = after;
                }
            }
        }
    }
    for &b in bytes {
        out(pdf_doc(b).unwrap_or('\u{fffd}'))?;
    }
    Ok(())
}

/// PDFDocEncoding (Annex D.3): Latin-1 but for its own 0x18 to 0x1F and
/// 0x80 to 0xA0, and the codes it leaves undefined.
fn pdf_doc(b: u8) -> Option<char> {
    const LOW: &[char] = &[
        '\u{2d8}', '\u{2c7}', '\u{2c6}', '\u{2d9}', '\u{2dd}', '\u{2db}', '\u{2da}', '\u{2dc}',
    ];
    const HIGH: &[char] = &[
        '\u{2022}', '\u{2020}', '\u{2021}', '\u{2026}', '\u{2014}', '\u{2013}', '\u{192}',
        '\u{2044}', '\u{2039}', '\u{203a}', '\u{2212}', '\u{2030}', '\u{201e}', '\u{201c}',
        '\u{201d}', '\u{2018}', '\u{2019}', '\u{201a}', '\u{2122}', '\u{fb01}', '\u{fb02}',
        '\u{141}', '\u{152}', '\u{160}', '\u{178}', '\u{17d}', '\u{131}', '\u{142}', '\u{153}',
        '\u{161}', '\u{17e}',
    ];
    match b {
        0x18..=0x1F => LOW.get(usize::from(b - 0x18)).copied(),
        0x80..=0x9E => HIGH.get(usize::from(b - 0x80)).copied(),
        0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x17 | 0x7F | 0x9F | 0xAD => None,
        0xA0 => Some('\u{20ac}'),
        _ => Some(char::from(b)),
    }
}

/// A name's character by Symbol's glyph list, whose `Delta` and `mu` are
/// Greek where the Latin list's are not.
fn symbol_char(name: &[u8]) -> Option<char> {
    // A suffix after a period names a variant, as `unicode_of` reads it.
    let head = name.get(..33).unwrap_or(name);
    let base = head.split(|&b| b == b'.').next().unwrap_or(head);
    SYMBOL
        .iter()
        .find(|(_, n, _)| n.as_bytes() == base)
        .map(|&(_, _, c)| c)
}
