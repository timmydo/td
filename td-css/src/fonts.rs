//! `@font-face` rules (CSS Fonts 4 §4) read into a style set's bounded
//! list of faces; td-css fetches none of their sources (DESIGN.md,
//! "Font faces").
use crate::syntax::{self, Component, Text, Token};
use crate::values;
use crate::Error;
use td_alloc::{Budget, BudgetVec};

/// Faces a style set lists; the rules past it are not read.
pub const MAX_FONT_FACES: usize = 256;
/// Sources a face keeps, in order; later ones are passed over.
pub const MAX_FACE_SOURCES: usize = 8;
/// Ranges a face's `unicode-range` keeps, in order; later ones are passed
/// over.
pub const MAX_UNICODE_RANGES: usize = 256;
/// The greatest scalar value a range reaches.
const MAX_SCALAR: u32 = 0x10_FFFF;
/// Bytes of one `<urange>`'s tokens written out: `U+` and two six-digit
/// ends with their dash take 16.
const URANGE_BYTES: usize = 32;

/// A source's `format()` hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Woff2,
    Woff,
    TrueType,
    OpenType,
    Collection,
    EmbeddedOpenType,
    Svg,
}

/// A face's `font-style`; an oblique angle is not kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaceStyle {
    Normal,
    Italic,
    Oblique,
}

/// One `url()` of a face's `src`, as written, unjoined.
#[derive(Debug, PartialEq, Eq)]
pub struct Source {
    url: Text,
    format: Option<Format>,
}

impl Source {
    pub fn url(&self) -> &str {
        self.url.as_str()
    }
    /// The `format()` hint, none when the source gave none.
    pub fn format(&self) -> Option<Format> {
        self.format
    }
    fn try_clone(&self) -> Result<Self, Error> {
        Ok(Self {
            url: self.url.try_clone()?,
            format: self.format,
        })
    }
}

/// One `@font-face` rule with a family and at least one source.
#[derive(Debug, PartialEq, Eq)]
pub struct FontFace {
    family: Text,
    sources: BudgetVec<Source>,
    weight: (u16, u16),
    style: FaceStyle,
    ranges: BudgetVec<(u32, u32)>,
    sheet: Option<u16>,
}

impl FontFace {
    /// The family name the face is for, as written.
    pub fn family(&self) -> &str {
        self.family.as_str()
    }
    pub fn sources(&self) -> &[Source] {
        &self.sources
    }
    /// The least and greatest weight, `normal` and `auto` 400.
    pub fn weight(&self) -> (u16, u16) {
        self.weight
    }
    pub fn style(&self) -> FaceStyle {
        self.style
    }
    /// Inclusive scalar ranges in the order written; U+0 to U+10FFFF
    /// where the rule gave none or none valid.
    pub fn ranges(&self) -> &[(u32, u32)] {
        &self.ranges
    }
    /// The sheet it came from: its index in the list a set was compiled
    /// from (`StyleSet::from_sheets`), whose URL its sources are resolved
    /// against, as a background image's are (`Images::sheet`, the same
    /// index the compiler keeps); none past an index a `u16` holds.
    pub fn sheet(&self) -> Option<usize> {
        self.sheet.map(usize::from)
    }
    /// Whether `scalar` is in one of the face's ranges.
    pub fn covers(&self, scalar: char) -> bool {
        let scalar = u32::from(scalar);
        self.ranges
            .iter()
            .any(|&(first, last)| (first..=last).contains(&scalar))
    }
    pub fn try_clone(&self) -> Result<Self, Error> {
        let memory = self.sources.budget();
        let mut sources = td_alloc::BudgetVec::with_capacity(memory, self.sources.len())?;
        for source in self.sources.iter() {
            sources.try_push(source.try_clone()?)?;
        }
        let mut ranges = td_alloc::BudgetVec::with_capacity(memory, self.ranges.len())?;
        ranges.try_extend_from_slice(&self.ranges)?;
        Ok(Self {
            family: self.family.try_clone()?,
            sources,
            weight: self.weight,
            style: self.style,
            ranges,
            sheet: self.sheet,
        })
    }
}

/// A `@font-face` rule's prelude and block read as a face: None when its
/// prelude is not empty, or it has no family or no source td-css keeps.
/// A descriptor whose value does not parse is ignored, the last valid one
/// of a name winning; `!important` makes a descriptor invalid. `sheet` is
/// the index of the sheet it came from.
pub(crate) fn face(
    prelude: &[Component],
    block: &[Component],
    sheet: Option<u16>,
    memory: &Budget,
) -> Result<Option<FontFace>, Error> {
    if !syntax::trim(prelude).is_empty() {
        return Ok(None);
    }
    let mut family = None;
    let mut sources = None;
    let mut weight = (400, 400);
    let mut style = FaceStyle::Normal;
    let mut ranges = None;
    for declaration in syntax::declarations(block, memory)?.value() {
        if declaration.important() {
            continue;
        }
        let value = syntax::trim(declaration.value());
        let name = declaration.name();
        if name.eq_ignore_ascii_case("font-family") {
            if let Some(name) = family_name(value, memory)? {
                family = Some(name);
            }
        } else if name.eq_ignore_ascii_case("src") {
            let list = source_list(value, memory)?;
            if !list.is_empty() {
                sources = Some(list);
            }
        } else if name.eq_ignore_ascii_case("font-weight") {
            if let Some(range) = weight_range(value) {
                weight = range;
            }
        } else if name.eq_ignore_ascii_case("font-style") {
            if let Some(read) = face_style(value) {
                style = read;
            }
        } else if name.eq_ignore_ascii_case("unicode-range") {
            if let Some(list) = range_list(value, memory)? {
                ranges = Some(list);
            }
        }
    }
    let (Some(family), Some(sources)) = (family, sources) else {
        return Ok(None);
    };
    let ranges = match ranges {
        Some(ranges) => ranges,
        None => {
            let mut all = td_alloc::BudgetVec::with_capacity(memory, 1)?;
            all.try_push((0, MAX_SCALAR))?;
            all
        }
    };
    Ok(Some(FontFace {
        family,
        sources,
        weight,
        style,
        ranges,
        sheet,
    }))
}

/// `<family-name>`: one string, not empty, or one sequence of identifiers,
/// never a generic family.
fn family_name(value: &[Component], memory: &Budget) -> Result<Option<Text>, Error> {
    if value.iter().any(|part| part.delim(',')) {
        return Ok(None);
    }
    let Some(list) = values::parse_families(value, memory)? else {
        return Ok(None);
    };
    match list.as_slice() {
        [values::Family::Named(name)] if !name.is_empty() => Ok(Some(name.try_clone()?)),
        _ => Ok(None),
    }
}

/// The sources of `src` td-css keeps: each comma-separated part that is a
/// URL with an optional known `format()` and `tech()` td can draw, at most
/// `MAX_FACE_SOURCES`; `local()` and any part that does not parse are
/// passed over, as CSS Fonts 4 §4.3.1 has it.
fn source_list(value: &[Component], memory: &Budget) -> Result<BudgetVec<Source>, Error> {
    let mut list = BudgetVec::new(memory)?;
    for part in value.split(|part| part.delim(',')) {
        if list.len() == MAX_FACE_SOURCES {
            break;
        }
        if let Some(source) = source(syntax::trim(part))? {
            list.try_push(source)?;
        }
    }
    Ok(list)
}

fn source(part: &[Component]) -> Result<Option<Source>, Error> {
    let mut items = part.iter().filter(|item| !item.whitespace());
    let url = match items.next() {
        Some(Component::Token(Token::Url(url))) => url,
        Some(Component::Function { name, values }) if name.eq_ignore_ascii_case("url") => {
            match syntax::trim(values) {
                [Component::Token(Token::String(url))] => url,
                _ => return Ok(None),
            }
        }
        _ => return Ok(None),
    };
    if url.trim_matches(is_ascii_space).is_empty() {
        return Ok(None);
    }
    let mut format = None;
    let mut next = items.next();
    if let Some(Component::Function { name, values }) = next {
        if name.eq_ignore_ascii_case("format") {
            let Some(read) = format_hint(values) else {
                return Ok(None);
            };
            format = Some(read);
            next = items.next();
        }
    }
    if let Some(Component::Function { name, values }) = next {
        if name.eq_ignore_ascii_case("tech") {
            if !techs(values) {
                return Ok(None);
            }
            next = items.next();
        }
    }
    if next.is_some() {
        return Ok(None);
    }
    Ok(Some(Source {
        url: url.try_clone()?,
        format,
    }))
}

fn is_ascii_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0c')
}

/// A `format()` argument: a string or an identifier naming a format, or
/// one of the legacy strings naming a variable font, which is its format
/// with `tech(variations)`.
fn format_hint(values: &[Component]) -> Option<Format> {
    let name: &str = match syntax::trim(values) {
        [Component::Token(Token::String(name) | Token::Ident(name))] => name,
        _ => return None,
    };
    const FORMATS: &[(&str, Format)] = &[
        ("woff2", Format::Woff2),
        ("woff", Format::Woff),
        ("truetype", Format::TrueType),
        ("opentype", Format::OpenType),
        ("collection", Format::Collection),
        ("embedded-opentype", Format::EmbeddedOpenType),
        ("svg", Format::Svg),
        ("woff2-variations", Format::Woff2),
        ("woff-variations", Format::Woff),
        ("truetype-variations", Format::TrueType),
        ("opentype-variations", Format::OpenType),
    ];
    FORMATS
        .iter()
        .find(|(known, _)| name.eq_ignore_ascii_case(known))
        .map(|&(_, format)| format)
}

/// The technologies td draws a font using: OpenType layout features,
/// which it does not apply, and variations, at their default instance.
/// A source naming any other, CSS Fonts 4's colour, palette, AAT,
/// Graphite and incremental ones or one unknown, is passed over.
const DRAWN: &[&str] = &["features-opentype", "variations"];

/// Whether `tech()` lists one or more technologies, every one of them
/// drawn.
fn techs(values: &[Component]) -> bool {
    let mut any = false;
    for part in values.split(|part| part.delim(',')) {
        let drawn = match syntax::trim(part) {
            [item] => item
                .ident()
                .is_some_and(|name| syntax::keyword(name, DRAWN).is_some()),
            _ => false,
        };
        if !drawn {
            return false;
        }
        any = true;
    }
    any
}

/// `auto` or one or two absolute weights, `normal` 400 and `bold` 700,
/// numbers 1 to 1000; two are put in order.
fn weight_range(value: &[Component]) -> Option<(u16, u16)> {
    let mut items = value.iter().filter(|item| !item.whitespace());
    let first = items.next()?;
    if first
        .ident()
        .is_some_and(|name| name.eq_ignore_ascii_case("auto"))
    {
        return items.next().is_none().then_some((400, 400));
    }
    let low = absolute_weight(first)?;
    let high = match items.next() {
        Some(item) => absolute_weight(item)?,
        None => low,
    };
    if items.next().is_some() {
        return None;
    }
    Some((low.min(high), low.max(high)))
}

pub(crate) fn absolute_weight(item: &Component) -> Option<u16> {
    match item {
        Component::Token(Token::Ident(name)) => match syntax::keyword(name, &["normal", "bold"])? {
            "bold" => Some(700),
            _ => Some(400),
        },
        Component::Token(Token::Number(number)) => {
            let value = number.representation.parse::<f64>().ok()?;
            if !(1.0..=1000.0).contains(&value) {
                return None;
            }
            // Positive and in range, so adding a half and truncating rounds
            // it, halves up, into a u16.
            Some((value + 0.5) as u16)
        }
        _ => None,
    }
}

/// `auto`, `normal`, `italic` or `oblique` with up to two angles, which
/// are checked but not kept.
fn face_style(value: &[Component]) -> Option<FaceStyle> {
    let mut items = value.iter().filter(|item| !item.whitespace());
    let name = items.next()?.ident()?;
    let style = match syntax::keyword(name, &["auto", "normal", "italic", "oblique"])? {
        "italic" => FaceStyle::Italic,
        "oblique" => FaceStyle::Oblique,
        _ => FaceStyle::Normal,
    };
    for (angles, item) in items.enumerate() {
        if style != FaceStyle::Oblique || angles == 2 || !angle(item) {
            return None;
        }
    }
    Some(style)
}

/// An oblique angle: a finite `deg`, `grad`, `rad` or `turn` from -90 to
/// 90 degrees, as CSS Fonts 4's `font-style` takes it.
fn angle(item: &Component) -> bool {
    let Component::Token(Token::Dimension(number, unit)) = item else {
        return false;
    };
    let Ok(value) = number.representation.parse::<f64>() else {
        return false;
    };
    let degrees = match syntax::keyword(unit, &["deg", "grad", "rad", "turn"]) {
        Some("deg") => value,
        Some("grad") => value * 0.9,
        Some("rad") => value * (180.0 / core::f64::consts::PI),
        Some("turn") => value * 360.0,
        _ => return false,
    };
    degrees.is_finite() && (-90.0..=90.0).contains(&degrees)
}

/// `unicode-range`, CSS Fonts 4's descriptor: comma-separated `<urange>`s
/// read as CSS Syntax 3 §7.1 reads them. None, so the descriptor is
/// ignored, when one does not parse, ends past U+10FFFF or ends before it
/// starts. Past `MAX_UNICODE_RANGES` the rest are passed over.
fn range_list(
    value: &[Component],
    memory: &Budget,
) -> Result<Option<BudgetVec<(u32, u32)>>, Error> {
    let mut list = BudgetVec::new(memory)?;
    for part in value.split(|part| part.delim(',')) {
        let Some((first, last)) = urange(syntax::trim(part)) else {
            return Ok(None);
        };
        if last > MAX_SCALAR || first > last {
            return Ok(None);
        }
        if list.len() < MAX_UNICODE_RANGES {
            list.try_push((first, last))?;
        }
    }
    Ok(Some(list))
}

/// One `<urange>`: its tokens written out as CSS Syntax 3 §7.1 has it,
/// then read as `U+` and hex digits, with trailing `?`s or a `-` and an
/// end.
fn urange(part: &[Component]) -> Option<(u32, u32)> {
    let mut text = [0u8; URANGE_BYTES];
    let mut len = 0;
    let mut write = |piece: &str| -> Option<()> {
        let end = len + piece.len();
        text.get_mut(len..end)?.copy_from_slice(piece.as_bytes());
        len = end;
        Some(())
    };
    for item in part {
        let mut scratch = [0u8; 4];
        match item {
            Component::Token(Token::Ident(name)) => write(name)?,
            Component::Token(Token::Delim(ch @ ('+' | '?'))) => {
                write(ch.encode_utf8(&mut scratch))?
            }
            Component::Token(Token::Number(number)) => write(&number.representation)?,
            Component::Token(Token::Dimension(number, unit)) => {
                write(&number.representation)?;
                write(unit)?;
            }
            _ => return None,
        }
    }
    let text = text.get(..len)?;
    let rest = match text {
        [b'u' | b'U', b'+', rest @ ..] => rest,
        _ => return None,
    };
    let digits = rest.iter().take_while(|b| b.is_ascii_hexdigit()).count();
    let (start, rest) = rest.split_at(digits);
    let marks = rest.iter().take_while(|&&b| b == b'?').count();
    if marks > 0 {
        let (_, after) = rest.split_at(marks);
        if !after.is_empty() || digits + marks > 6 {
            return None;
        }
        let base = hex(start)?;
        let shift = 4 * u32::try_from(marks).ok()?;
        let first = base << shift;
        return Some((first, first | ((1 << shift) - 1)));
    }
    if digits == 0 || digits > 6 {
        return None;
    }
    let first = hex(start)?;
    match rest {
        [] => Some((first, first)),
        [b'-', end @ ..] if (1..=6).contains(&end.len()) => Some((first, hex(end)?)),
        _ => None,
    }
}

/// Up to six hex digits; none is zero.
fn hex(digits: &[u8]) -> Option<u32> {
    if digits.len() > 6 {
        return None;
    }
    let mut value = 0u32;
    for &digit in digits {
        value = value * 16 + char::from(digit).to_digit(16)?;
    }
    Some(value)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;
    use crate::conditions::Environment;
    use crate::{Origin, Sheet, StyleSet};

    fn faces(css: &str) -> StyleSet {
        StyleSet::new(&[(Origin::Author, css)]).unwrap()
    }

    fn one(css: &str) -> Option<FontFace> {
        let set = faces(css);
        set.font_faces()
            .first()
            .map(|face| face.try_clone().unwrap())
    }

    fn urls(face: &FontFace) -> Vec<(&str, Option<Format>)> {
        face.sources()
            .iter()
            .map(|source| (source.url(), source.format()))
            .collect()
    }

    #[test]
    fn a_face_reads_every_descriptor() {
        let face = one(
            "@font-face{font-family:\"Fira Sans\";src:url(a.woff2) format(\"woff2\"),\
             url('b.woff') format(woff);font-weight:300 700;font-style:italic;\
             unicode-range:U+0000-00FF,U+0131;font-display:swap}",
        )
        .unwrap();
        assert_eq!(face.family(), "Fira Sans");
        assert_eq!(
            urls(&face),
            [
                ("a.woff2", Some(Format::Woff2)),
                ("b.woff", Some(Format::Woff))
            ]
        );
        assert_eq!(face.weight(), (300, 700));
        assert_eq!(face.style(), FaceStyle::Italic);
        assert_eq!(face.ranges(), [(0, 0xFF), (0x131, 0x131)]);
        assert!(face.covers('a'));
        assert!(face.covers('\u{131}'));
        assert!(!face.covers('\u{130}'));
        assert!(!face.covers('\u{132}'));
    }

    #[test]
    fn a_face_without_descriptors_takes_the_initial_values() {
        let face = one("@font-face{font-family:Icons;src:url(i.ttf)}").unwrap();
        assert_eq!(face.family(), "Icons");
        assert_eq!(urls(&face), [("i.ttf", None)]);
        assert_eq!(face.weight(), (400, 400));
        assert_eq!(face.style(), FaceStyle::Normal);
        assert_eq!(face.ranges(), [(0, 0x10FFFF)]);
        assert!(face.covers('\u{10FFFF}'));
    }

    #[test]
    fn a_family_is_one_name_never_a_generic_or_a_list() {
        for (css, want) in [
            ("font-family:Font  Awesome Free", Some("Font Awesome Free")),
            (
                "font-family:\"Font Awesome 5 Free\"",
                Some("Font Awesome 5 Free"),
            ),
            ("font-family:Font Awesome 5 Free", None),
            ("font-family:\"\"", None),
            ("font-family:'serif'", Some("serif")),
            ("font-family:serif", None),
            ("font-family:a, b", None),
            ("font-family:inherit", None),
            ("font-family:3px", None),
            ("", None),
        ] {
            let face = one(&format!("@font-face{{{css};src:url(x)}}"));
            assert_eq!(face.as_ref().map(FontFace::family), want, "{css}");
        }
    }

    #[test]
    fn sources_keep_urls_with_formats_td_knows_and_pass_over_the_rest() {
        let face = one(
            "@font-face{font-family:F;src:local(\"F\"), local(F Regular),\
             url(a.eot?#iefix) format('embedded-opentype'),\
             url(b) format(\"nonsense\"), url(c) format(\"woff2-variations\"),\
             url(d) tech(color-colrv1), url(e) format(opentype) tech(variations, features-opentype),\
             url(f) tech(bogus), url(g) tech(), url(h) junk, url(\"\"), url(i) format(\"svg\"),\
             \"j\", url(k) format(\"collection\") , url(l) format(truetype)}",
        )
        .unwrap();
        assert_eq!(
            urls(&face),
            [
                ("a.eot?#iefix", Some(Format::EmbeddedOpenType)),
                ("c", Some(Format::Woff2)),
                ("e", Some(Format::OpenType)),
                ("i", Some(Format::Svg)),
                ("k", Some(Format::Collection)),
                ("l", Some(Format::TrueType)),
            ]
        );
    }

    #[test]
    fn a_face_whose_every_source_is_passed_over_is_none() {
        assert!(one("@font-face{font-family:F;src:local(F)}").is_none());
        assert!(one("@font-face{font-family:F;src:url(a) format(x)}").is_none());
        assert!(one("@font-face{font-family:F}").is_none());
        // A later src that keeps nothing leaves the earlier one.
        let face = one("@font-face{font-family:F;src:url(a);src:local(F)}").unwrap();
        assert_eq!(urls(&face), [("a", None)]);
        let face = one("@font-face{font-family:F;src:url(a);src:url(b)}").unwrap();
        assert_eq!(urls(&face), [("b", None)]);
    }

    #[test]
    fn a_face_keeps_at_most_eight_sources() {
        let list: Vec<String> = (0..12).map(|n| format!("url(s{n})")).collect();
        let face = one(&format!(
            "@font-face{{font-family:F;src:{}}}",
            list.join(",")
        ))
        .unwrap();
        assert_eq!(face.sources().len(), MAX_FACE_SOURCES);
        assert_eq!(face.sources()[7].url(), "s7");
    }

    #[test]
    fn a_prelude_or_an_important_descriptor_is_refused() {
        assert!(one("@font-face x{font-family:F;src:url(a)}").is_none());
        assert!(one("@font-face{font-family:F !important;src:url(a)}").is_none());
        let face = one("@font-face{font-family:F;src:url(a);font-weight:bold!important}").unwrap();
        assert_eq!(face.weight(), (400, 400));
    }

    #[test]
    fn weights_are_absolute_and_put_in_order() {
        for (value, want) in [
            ("bold", (700, 700)),
            ("normal", (400, 400)),
            ("auto", (400, 400)),
            ("100 900", (100, 900)),
            ("900 100", (100, 900)),
            ("1", (1, 1)),
            ("1000", (1000, 1000)),
            ("bold normal", (400, 700)),
            ("450.6", (451, 451)),
            ("0", (400, 400)),
            ("1001", (400, 400)),
            ("bolder", (400, 400)),
            ("100 200 300", (400, 400)),
            ("auto 300", (400, 400)),
            ("10px", (400, 400)),
        ] {
            let face = one(&format!(
                "@font-face{{font-family:F;src:url(a);font-weight:{value}}}"
            ))
            .unwrap();
            assert_eq!(face.weight(), want, "{value}");
        }
    }

    #[test]
    fn styles_read_oblique_angles_without_keeping_them() {
        for (value, want) in [
            ("italic", FaceStyle::Italic),
            ("oblique", FaceStyle::Oblique),
            ("oblique 10deg", FaceStyle::Oblique),
            ("oblique 0deg 20deg", FaceStyle::Oblique),
            ("normal", FaceStyle::Normal),
            ("auto", FaceStyle::Normal),
            ("oblique 1deg 2deg 3deg", FaceStyle::Normal),
            ("italic 10deg", FaceStyle::Normal),
            ("oblique 10px", FaceStyle::Normal),
            ("oblique 90deg", FaceStyle::Oblique),
            ("oblique -100grad 0.25turn", FaceStyle::Oblique),
            ("oblique 91deg", FaceStyle::Normal),
            ("oblique 2rad", FaceStyle::Normal),
            ("oblique -0.3turn", FaceStyle::Normal),
            ("slanted", FaceStyle::Normal),
        ] {
            let face = one(&format!(
                "@font-face{{font-family:F;src:url(a);font-style:{value}}}"
            ))
            .unwrap();
            assert_eq!(face.style(), want, "{value}");
        }
        let face = one("@font-face{font-family:F;src:url(a);font-style:italic;font-style:x}");
        assert_eq!(
            face.unwrap().style(),
            FaceStyle::Italic,
            "the last valid wins"
        );
    }

    #[test]
    fn unicode_ranges_read_every_token_form() {
        for (value, want) in [
            ("U+0025-00FF", vec![(0x25, 0xFF)]),
            ("u+4??", vec![(0x400, 0x4FF)]),
            ("U+?????", vec![(0, 0xFFFFF)]),
            ("U+10????", vec![(0x100000, 0x10FFFF)]),
            ("U+1F600", vec![(0x1F600, 0x1F600)]),
            ("U+1e3", vec![(0x1E3, 0x1E3)]),
            ("U+0-7F, U+A0", vec![(0, 0x7F), (0xA0, 0xA0)]),
            ("U+AB-CD", vec![(0xAB, 0xCD)]),
            ("U+12-AB", vec![(0x12, 0xAB)]),
            ("U+F0000-10FFFF", vec![(0xF0000, 0x10FFFF)]),
            ("U+41-41", vec![(0x41, 0x41)]),
        ] {
            let face = one(&format!(
                "@font-face{{font-family:F;src:url(a);unicode-range:{value}}}"
            ))
            .unwrap();
            assert_eq!(face.ranges(), want.as_slice(), "{value}");
        }
    }

    #[test]
    fn a_unicode_range_that_does_not_parse_is_ignored_whole() {
        for value in [
            "U+",
            "U+1234567",
            "U+12?4",
            "U+12-",
            "U+1-1234567",
            "U+4??-5",
            "V+41",
            "U+41 U+42",
            "U + 41",
            "U+41,",
            "U+0???????",
            "U+1.5",
            "U+41-",
            "\"U+41\"",
            "U+1e-3x",
            // CSS Fonts 4: one past U+10FFFF, or ending before it starts,
            // makes the whole descriptor invalid, the others with it.
            "U+0-7F, U+110000",
            "U+110000",
            "U+F0000-FFFFFF",
            "U+??????",
            "U+11????",
            "U+42-41, U+41",
        ] {
            let face = one(&format!(
                "@font-face{{font-family:F;src:url(a);unicode-range:U+30;unicode-range:{value}}}"
            ))
            .unwrap();
            assert_eq!(face.ranges(), [(0x30, 0x30)], "{value}");
        }
    }

    #[test]
    fn a_face_keeps_its_first_ranges() {
        let list: Vec<String> = (0..300).map(|n| format!("U+{n:X}")).collect();
        let face = one(&format!(
            "@font-face{{font-family:F;src:url(a);unicode-range:{}}}",
            list.join(",")
        ))
        .unwrap();
        assert_eq!(face.ranges().len(), MAX_UNICODE_RANGES);
        assert_eq!(face.ranges()[255], (255, 255));
    }

    #[test]
    fn faces_follow_their_groups_and_sheets_in_order() {
        let environment = Environment::default();
        let memory = crate::memory().unwrap();
        let (set, refused) = StyleSet::from_sheets(
            &[
                Sheet::new(Origin::Author, "@font-face{font-family:A;src:url(a)}"),
                Sheet::new(
                    Origin::Author,
                    "@media print{@font-face{font-family:P;src:url(p)}}\
                     @media screen{@supports (display:block){@font-face{font-family:S;src:url(s)}}}\
                     p{color:red}@font-face{font-family:B;src:url(b)}",
                ),
                Sheet::new(Origin::Author, "@font-face{font-family:M;src:url(m)}")
                    .with_media(&["print"]),
                Sheet::new(Origin::Author, "@font-face{font-family:C;src:url(c)}"),
            ],
            &environment,
            &memory,
        )
        .unwrap();
        assert!(refused.is_empty());
        let families: Vec<&str> = set.font_faces().iter().map(FontFace::family).collect();
        assert_eq!(families, ["A", "S", "B", "C"]);
        let sheets: Vec<Option<usize>> = set.font_faces().iter().map(FontFace::sheet).collect();
        assert_eq!(
            sheets,
            [Some(0), Some(1), Some(1), Some(3)],
            "each face its sheet's index"
        );
    }

    #[test]
    fn a_refused_sheet_takes_its_faces_with_it() {
        let deep = "@media all{".repeat(17) + &"}".repeat(17);
        let memory = crate::memory().unwrap();
        let refused_sheet = format!("@font-face{{font-family:R;src:url(r)}}{deep}");
        let (set, refused) = StyleSet::from_sheets(
            &[
                Sheet::new(Origin::Author, "@font-face{font-family:A;src:url(a)}"),
                Sheet::new(Origin::Author, &refused_sheet),
                Sheet::new(Origin::Author, "@font-face{font-family:C;src:url(c)}"),
            ],
            &Environment::default(),
            &memory,
        )
        .unwrap();
        assert_eq!(refused.len(), 1);
        let families: Vec<&str> = set.font_faces().iter().map(FontFace::family).collect();
        assert_eq!(families, ["A", "C"]);
    }

    #[test]
    fn refused_sheets_never_contribute_to_omission_notices() {
        let deep = "@media all{".repeat(17) + &"}".repeat(17);
        let bad = format!("@font-face{{font-family:Bad;src:url(r)}}{deep}");
        for extra in [false, true] {
            let mut full = "@font-face{font-family:F;src:url(a)}".repeat(MAX_FONT_FACES);
            if extra {
                full.push_str("@font-face{font-family:Before;src:url(b)}");
            }
            let memory = crate::memory().unwrap();
            let (set, refused) = StyleSet::from_sheets(
                &[
                    Sheet::new(Origin::Author, &full),
                    Sheet::new(Origin::Author, &bad),
                    Sheet::new(Origin::Author, "@font-face{font-family:After;src:url(a)}"),
                ],
                &Environment::default(),
                &memory,
            )
            .unwrap();
            assert_eq!(refused.len(), 1);
            assert_eq!(
                set.omitted_fonts(),
                if extra {
                    (2, Some("Before"))
                } else {
                    (1, Some("After"))
                }
            );
        }
    }

    #[test]
    fn faces_past_the_bound_are_reported() {
        let css = "@font-face{font-family:F;src:url(a)}".repeat(MAX_FONT_FACES)
            + &"@font-face{font-family:G;src:url(g)}".repeat(3);
        let set = faces(&css);
        assert_eq!(set.font_faces().len(), MAX_FONT_FACES);
        assert_eq!(set.omitted_fonts(), (3, Some("G")));
        assert!(set.font_faces().iter().all(|face| face.family() == "F"));
    }

    #[test]
    fn a_face_is_charged_to_the_sets_budget_and_refused_with_it() {
        let named = "@font-face{font-family:\"A family name longer than sixty-two bytes, kept on the heap\";\
                     src:url(a.woff2) format(woff2);unicode-range:U+0-FF,U+100-17F}";
        let unnamed = "@font-face{src:url(a.woff2) format(woff2);unicode-range:U+0-FF,U+100-17F}";
        let held = |css: &str| {
            let memory = crate::memory().unwrap();
            let set = StyleSet::new_with_budget(&[(Origin::Author, css)], &memory).unwrap();
            let used = memory.used();
            drop(set);
            (used, memory.used())
        };
        let (with, after) = held(named);
        let (without, _) = held(unnamed);
        assert!(with > without, "{with} {without}");
        assert_eq!(after, held("").1, "dropping the set returns the face");
        let mut refusals = 0;
        for limit in (0..64 * 1024).step_by(256) {
            let Ok(memory) = Budget::with_reservation_limit(limit, usize::MAX) else {
                continue;
            };
            match StyleSet::new_with_budget(&[(Origin::Author, named)], &memory) {
                Ok(set) => {
                    assert_eq!(set.font_faces().len(), 1);
                    assert!(refusals > 0);
                    return;
                }
                Err(Error::Memory(_)) => refusals += 1,
                Err(error) => panic!("{error:?}"),
            }
        }
        panic!("never compiled");
    }

    #[test]
    fn generated_font_face_rules_never_panic() {
        const PIECES: &[&str] = &[
            "@font-face{",
            "}",
            "font-family:",
            "src:",
            "url(",
            ")",
            "format(",
            "tech(",
            "local(",
            "unicode-range:",
            "U+",
            "4??",
            "-",
            "1F",
            "?",
            ",",
            ";",
            "font-weight:",
            "font-style:",
            "oblique",
            "10deg",
            "\"",
            "'",
            "woff2",
            "variations",
            "!important",
            " ",
            "1e3",
            "bold",
            "\\",
            "font-display:",
            "{",
        ];
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..4000 {
            let mut css = String::new();
            for _ in 0..(state % 40) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                css.push_str(PIECES[(state % PIECES.len() as u64) as usize]);
            }
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            if let Ok(set) = StyleSet::new(&[(Origin::Author, &css)]) {
                for face in set.font_faces() {
                    assert!(!face.sources().is_empty(), "{css}");
                    assert!(!face.family().is_empty(), "{css}");
                    assert!(face.weight().0 <= face.weight().1, "{css}");
                    for &(first, last) in face.ranges() {
                        assert!(first <= last && last <= MAX_SCALAR, "{css}");
                    }
                }
            }
        }
    }
}
