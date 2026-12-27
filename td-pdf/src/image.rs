//! Images (DESIGN.md §6.3): image XObjects and inline images, their
//! samples or JPEG data coloured by §6.2 and masked into eight-bit RGBA
//! for the device.

use crate::colour::{self, Ranges, Space};
use crate::document::decode_chain;
use crate::filter::{Filter, Limit, Params};
use crate::function::{interpolate, read_bits, Context, MAX_COMPONENTS};
use crate::lex::{Lexer, Token};
use crate::store::{decode_hex, decode_literal, decode_name, Dict, Object, Value};
use crate::{Effort, Error, ImageFilter, MAX_FILTERS, MAX_STREAM};

/// What may follow an image's rows in its data.
const PADDING: usize = 4096;
use td_alloc::{Budget, BudgetError, BudgetVec, Charge};

/// An image's pixels, ready for the device.
pub(crate) struct Pixels {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) rgba: BudgetVec<u8>,
}

/// What reading an image came to.
pub(crate) enum Drawn {
    Pixels(Pixels),
    /// Not drawn: `Missing::IMAGE`.
    Gap,
    /// Drawn as nothing: a paint of `/None` colorants (§6.2).
    Nothing,
}

/// The colour images paint with that have none of their own: an image
/// mask's, the fill colour and its alpha, and whether it marks at all.
#[derive(Clone, Copy)]
pub(crate) struct Fill {
    pub(crate) rgb: [f32; 3],
    pub(crate) alpha: f32,
    pub(crate) visible: bool,
}

/// What an image is read as: a page's image, or another's mask.
#[derive(Clone, Copy, PartialEq)]
enum Role {
    Image,
    /// An `/SMask`: greyscale whatever it names, never itself a mask.
    SoftMask,
    /// A stencil `/Mask`: an image mask, or none.
    Stencil,
}

/// What an image's colour is read through.
#[derive(Clone, Copy)]
enum ImageSpace {
    /// One of §6.2's spaces.
    Space(Space),
    /// An inline image's Indexed space: a base and the spec's table, read
    /// from the content rather than a resource.
    Inline { base: Space, hival: usize },
}

/// An inline Indexed table: at most 256 entries of four components,
/// and the base's component ranges its bytes go onto.
struct Table {
    bytes: [u8; INLINE_TABLE],
    len: usize,
    ranges: Ranges,
}

const EMPTY: Table = Table {
    bytes: [0; INLINE_TABLE],
    len: 0,
    ranges: [0.0; 2 * MAX_COMPONENTS],
};

/// An inline Indexed table's largest.
const INLINE_TABLE: usize = 1024;

/// What an image is, read from its dictionary.
struct Spec {
    width: usize,
    height: usize,
    bits: usize,
    /// None for an image mask, which has no colour of its own.
    space: Option<(ImageSpace, usize)>,
    decode: [f64; 2 * MAX_COMPONENTS],
    /// An inline Indexed space's table; empty for any other.
    table: Table,
}

/// One value of an inline image's dictionary, flat: an array's or a
/// dictionary's entries follow it, its count of them nested ones whole.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Item<'a> {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Name(&'a [u8]),
    Literal(&'a [u8]),
    Hex(&'a [u8]),
    Array(usize),
    Dict(usize),
}

/// The items an inline image's dictionary holds at most.
const INLINE_ITEMS: usize = 256;

/// An inline image's dictionary, between `BI` and `ID`.
pub(crate) struct Inline<'a> {
    items: [Item<'a>; INLINE_ITEMS],
    len: usize,
    /// Something in it could not be read: the image is a gap.
    broken: bool,
}

/// Whether a raw name, `#` escapes decoded, is `expected`.
fn named(raw: &[u8], expected: &[u8]) -> bool {
    let mut buffer = [0u8; 256];
    decoded(raw, &mut buffer) == Some(expected)
}

impl<'a> Inline<'a> {
    /// Reads the dictionary up to `ID`; the lexer is left after it.
    /// Whatever does not read is `broken`, but the lexer still reaches
    /// `ID`, so the data is found whatever the dictionary held. None if
    /// the content ends before `ID`.
    pub(crate) fn read(lexer: &mut Lexer<'a>, effort: &mut Effort) -> Result<Option<Self>, Error> {
        let mut dict = Inline {
            items: [Item::Null; INLINE_ITEMS],
            len: 0,
            broken: false,
        };
        let mut open = [0usize; 8];
        let mut depth = 0usize;
        loop {
            let token = lexer.next(effort)?;
            let item = match token {
                Token::Keyword(b"ID") => break,
                Token::Eof => return Ok(None),
                Token::Int(i) => Item::Int(i),
                Token::Real(r) => Item::Real(r),
                Token::Name(n) => Item::Name(n),
                Token::Literal(s) => Item::Literal(s),
                Token::Hex(s) => Item::Hex(s),
                Token::Keyword(b"true") => Item::Bool(true),
                Token::Keyword(b"false") => Item::Bool(false),
                Token::Keyword(b"null") => Item::Null,
                Token::ArrayOpen | Token::DictOpen => {
                    match open.get_mut(depth) {
                        Some(slot) => *slot = dict.len,
                        None => dict.broken = true,
                    }
                    depth += 1;
                    if token == Token::ArrayOpen {
                        Item::Array(0)
                    } else {
                        Item::Dict(0)
                    }
                }
                Token::ArrayClose | Token::DictClose => {
                    match depth.checked_sub(1) {
                        Some(inner) => {
                            depth = inner;
                            if let Some(&at) = open.get(inner) {
                                let count = dict.len.saturating_sub(at + 1);
                                match dict.items.get_mut(at) {
                                    Some(Item::Array(n)) if token == Token::ArrayClose => {
                                        *n = count
                                    }
                                    Some(Item::Dict(n)) if token == Token::DictClose => *n = count,
                                    _ => dict.broken = true,
                                }
                            }
                        }
                        None => dict.broken = true,
                    }
                    continue;
                }
                _ => {
                    dict.broken = true;
                    continue;
                }
            };
            match dict.items.get_mut(dict.len) {
                Some(slot) => {
                    *slot = item;
                    dict.len += 1;
                }
                None => dict.broken = true,
            }
        }
        if depth != 0 {
            dict.broken = true;
        }
        Ok(Some(dict))
    }

    /// The items `at` and those it holds: one, or an array's or a
    /// dictionary's whole.
    fn span(&self, at: usize) -> usize {
        match self.items.get(at) {
            Some(Item::Array(n) | Item::Dict(n)) => 1 + n,
            _ => 1,
        }
    }

    /// The value at `key` or its abbreviation among the entries of
    /// `start..end`: keys and values in turn, a stray value that is no
    /// key passed over whole. A null value is absent.
    fn find(&self, start: usize, end: usize, key: &[u8], abbreviation: &[u8]) -> Option<usize> {
        let mut at = start;
        while at < end {
            let Some(Item::Name(name)) = self.items.get(at) else {
                at += self.span(at);
                continue;
            };
            let value = at + 1;
            if value >= end {
                return None;
            }
            if named(name, key) || named(name, abbreviation) {
                return match self.items.get(value) {
                    Some(Item::Null) => None,
                    _ => Some(value),
                };
            }
            at = value + self.span(value);
        }
        None
    }

    fn get(&self, key: &[u8], abbreviation: &[u8]) -> Option<usize> {
        self.find(0, self.len, key, abbreviation)
    }

    fn item(&self, at: usize) -> Option<Item<'a>> {
        self.items.get(at).copied()
    }

    fn int(&self, key: &[u8], abbreviation: &[u8]) -> Option<i64> {
        match self.item(self.get(key, abbreviation)?)? {
            Item::Int(i) => Some(i),
            _ => None,
        }
    }

    /// `/L` or `/Length`: where the data ends; none in a dictionary that
    /// did not read.
    pub(crate) fn length(&self) -> Option<usize> {
        if self.broken {
            return None;
        }
        usize::try_from(self.int(b"Length", b"L")?).ok()
    }

    /// The entries of the array at `at`, at their own level.
    fn elements(&self, at: usize) -> impl Iterator<Item = usize> + '_ {
        let count = match self.items.get(at) {
            Some(Item::Array(n)) => *n,
            _ => 0,
        };
        let end = at + 1 + count;
        let mut next = at + 1;
        core::iter::from_fn(move || {
            if next >= end {
                return None;
            }
            let here = next;
            next += self.span(here);
            Some(here)
        })
    }

    /// The integer at `key` inside the dictionary at `at`.
    fn dict_int(&self, at: usize, key: &[u8]) -> Option<i64> {
        let count = match self.items.get(at) {
            Some(Item::Dict(n)) => *n,
            _ => return None,
        };
        match self.item(self.find(at + 1, at + 1 + count, key, key)?)? {
            Item::Int(i) => Some(i),
            _ => None,
        }
    }
}

/// Where an image's samples come from.
enum Samples<'d> {
    /// Packed samples, `bits` each, rows padded to a byte.
    Packed { bytes: &'d [u8], stride: usize },
    /// A JPEG decoded to eight bits a component, three to a pixel, its
    /// bytes charged while they are held.
    Jpeg { rgb: td_jpeg::Rgb8, _held: Charge },
}

impl Samples<'_> {
    /// Component `c` of pixel (x, y) as its integer sample; zero past the
    /// data, as readers pad an image short of its rows, or past what an
    /// index counts.
    fn get(&self, x: usize, y: usize, c: usize, n: usize, bits: usize) -> u64 {
        let sample = || -> Option<u64> {
            match self {
                Samples::Packed { bytes, stride } => {
                    let row = y.checked_mul(*stride)?;
                    let index = x.checked_mul(n)?.checked_add(c)?;
                    match bits {
                        8 => Some(u64::from(*bytes.get(row.checked_add(index)?)?)),
                        16 => {
                            let at = row.checked_add(index.checked_mul(2)?)?;
                            let hi = *bytes.get(at)?;
                            let lo = *bytes.get(at.checked_add(1)?)?;
                            Some(u64::from(hi) << 8 | u64::from(lo))
                        }
                        _ => {
                            let bit = row.checked_mul(8)?.checked_add(index.checked_mul(bits)?)?;
                            read_bits(bytes, bit, bits)
                        }
                    }
                }
                Samples::Jpeg { rgb, .. } => {
                    let at = y
                        .checked_mul(rgb.width)?
                        .checked_add(x)?
                        .checked_mul(3)?
                        .checked_add(c.min(2))?;
                    Some(u64::from(*rgb.data.get(at)?))
                }
            }
        };
        sample().unwrap_or(0)
    }
}

/// An image to draw, by its dictionary and its data's source.
pub(crate) enum Source<'b, 'a> {
    XObject(Value),
    Inline {
        dict: &'b Inline<'a>,
        data: &'b [u8],
    },
}

/// Reads `source` into pixels. Only the caller's bounds and an encrypted
/// document stop the page; any fault of the document's in an image (a
/// filter that does not decode, an object that does not parse) is a gap,
/// and so is one that memory does not suffice for: what it held is given
/// back, so the page goes on, unless no allocation is allowed any more.
/// Within, `Error::Resources` is any want of memory; here it is told apart.
pub(crate) fn read(
    cx: &mut Context<'_, '_>,
    source: Source<'_, '_>,
    resources: Option<Dict>,
    fill: Fill,
    effort: &mut Effort,
) -> Result<Drawn, Error> {
    match read_as(cx, source, resources, fill, Role::Image, effort) {
        Err(error) if passed(cx, error) => Ok(Drawn::Gap),
        other => other,
    }
}

/// Whether the page goes on without the image or the mask that ended in
/// `error`: a fault of the document's, or memory that did not suffice while
/// the page and the document may still allocate.
fn passed(cx: &Context<'_, '_>, error: Error) -> bool {
    match error {
        Error::Resources => !cx.budget.is_spent() && !cx.doc.budget.is_spent(),
        error => !error.stops(),
    }
}

/// What was `read` for a mask, or none where the page goes on without it.
fn unless_passed<T>(cx: &Context<'_, '_>, read: Result<T, Error>) -> Result<Option<T>, Error> {
    match read {
        Ok(read) => Ok(Some(read)),
        Err(error) if passed(cx, error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// A mask's pixels, or none if it cannot be read: a mask that cannot be
/// read, or that memory does not suffice for, leaves its image opaque.
fn read_mask(
    cx: &mut Context<'_, '_>,
    value: Value,
    role: Role,
    effort: &mut Effort,
) -> Result<Option<Pixels>, Error> {
    let paint = Fill {
        rgb: [0.0; 3],
        alpha: 1.0,
        visible: true,
    };
    let drawn = read_as(cx, Source::XObject(value), None, paint, role, effort);
    Ok(match unless_passed(cx, drawn)? {
        Some(Drawn::Pixels(pixels)) => Some(pixels),
        _ => None,
    })
}

fn read_as(
    cx: &mut Context<'_, '_>,
    source: Source<'_, '_>,
    resources: Option<Dict>,
    fill: Fill,
    role: Role,
    effort: &mut Effort,
) -> Result<Drawn, Error> {
    let Some(spec) = spec(cx, &source, resources, role, effort)? else {
        return Ok(Drawn::Gap);
    };
    // A paint of `/None` colorants marks nothing: an image mask in one,
    // or an image whose own space is one.
    match spec.space {
        None if !fill.visible => return Ok(Drawn::Nothing),
        Some((ImageSpace::Space(space), _)) if !colour::paints(cx, space, effort)? => {
            return Ok(Drawn::Nothing)
        }
        Some((ImageSpace::Inline { base, .. }, _)) if !colour::paints_at(cx, base, 1, effort)? => {
            return Ok(Drawn::Nothing)
        }
        _ => {}
    }
    // The pixels' room first, by a charge the budget's parents count too,
    // taken and let go without allocating: an image past it is a gap, and
    // its data is not decoded. Then the pixels are charged as work, so no
    // image that turns out broken has been filled for nothing.
    let Some(size) = spec
        .width
        .checked_mul(spec.height)
        .and_then(|p| p.checked_mul(4))
    else {
        return Ok(Drawn::Gap);
    };
    match cx.budget.charge(size) {
        Ok(_probe) => {}
        Err(BudgetError::Limit | BudgetError::Overflow) => return Ok(Drawn::Gap),
        Err(BudgetError::Allocation) => return Err(Error::Resources),
    }
    effort.charge_len(size / 4)?;
    // The data, through its filters; an image filter is the JPEG reader's
    // or a gap.
    let (decoded, transform) = match &source {
        Source::XObject(value) => {
            if !image_filter_last(cx, *value, effort)? {
                return Ok(Drawn::Gap);
            }
            let limit = stream_limit(cx, &spec, size);
            let Some(decoded) = cx.doc.image_stream(*value, limit, cx.budget, effort)? else {
                return Ok(Drawn::Gap);
            };
            let transform = match decoded.image {
                Some((ImageFilter::Dct, params)) => match cx.doc.dict(params, effort)? {
                    Some(params) => cx.doc.get_int(params, b"ColorTransform", effort)?,
                    None => None,
                },
                _ => None,
            };
            (decoded, transform)
        }
        Source::Inline { dict, data } => {
            let Some((chain, len, image, transform)) = inline_filters(dict) else {
                return Ok(Drawn::Gap);
            };
            let mut decoded = decode_chain(
                data,
                chain.get(..len).unwrap_or(&[]),
                Limit::at_most(cx.limit),
                cx.budget,
                effort,
            )?;
            decoded.image = image.map(|i| (i, Value::NULL));
            (decoded, transform)
        }
    };
    let n = spec.space.map_or(1, |(_, n)| n);
    let samples = match decoded.image {
        None => {
            let Some(stride) = spec
                .width
                .checked_mul(n)
                .and_then(|v| v.checked_mul(spec.bits))
                .map(|bits| bits.div_ceil(8))
            else {
                return Ok(Drawn::Gap);
            };
            Samples::Packed {
                bytes: decoded.bytes(),
                stride,
            }
        }
        // JPEG is eight bits a component, and never an image mask.
        Some((ImageFilter::Dct, _)) if spec.space.is_none() || spec.bits != 8 => {
            return Ok(Drawn::Gap)
        }
        Some((ImageFilter::Dct, _)) => {
            match jpeg(cx.budget, decoded.bytes(), &spec, transform, effort)? {
                Some((rgb, held)) => Samples::Jpeg { rgb, _held: held },
                None => return Ok(Drawn::Gap),
            }
        }
        // JPX, CCITT and JBIG2 are gaps until a decoder for each is admitted.
        Some(_) => return Ok(Drawn::Gap),
    };
    // Past the room (or an overflowing size) is a gap, and so is what the
    // allocator refuses, unless `read` finds the allowance spent.
    let mut rgba = match BudgetVec::filled(cx.budget, size, 0u8) {
        Ok(rgba) => rgba,
        Err(BudgetError::Limit | BudgetError::Overflow) => return Ok(Drawn::Gap),
        Err(BudgetError::Allocation) => return Err(Error::Resources),
    };
    let filled = match spec.space {
        None => mask(&spec, &samples, fill, &mut rgba, effort)?,
        Some((space, n)) => colour(cx, &spec, space, n, &samples, &mut rgba, effort)?,
    };
    if !filled {
        return Ok(Drawn::Gap);
    }
    let mut pixels = Pixels {
        width: spec.width,
        height: spec.height,
        rgba,
    };
    if let (Some((space, n)), Source::XObject(value), Role::Image) = (spec.space, &source, role) {
        apply_masks(cx, *value, &spec, space, n, &samples, &mut pixels, effort)?;
    }
    // The fill's alpha governs images as it does fills.
    if spec.space.is_some() && fill.alpha < 1.0 {
        for px in pixels.rgba.as_chunks_mut::<4>().0 {
            px[3] = (f32::from(px[3]) * fill.alpha + 0.5) as u8;
        }
    }
    Ok(Drawn::Pixels(pixels))
}

/// How far an image's data may decode: to the caller's limit or, past it,
/// to what the image's own size says its rows hold (a predictor's tag each
/// and some padding), where the budget has room for three such buffers, as
/// a chain of filters mostly holds at once, and the `pixels` made of them.
/// One that holds more finds out as it decodes, and is a gap.
fn stream_limit(cx: &Context<'_, '_>, spec: &Spec, pixels: usize) -> Limit {
    let rows = spec
        .width
        .checked_mul(spec.space.map_or(1, |(_, n)| n))
        .and_then(|v| v.checked_mul(spec.bits))
        .and_then(|bits| bits.div_ceil(8).checked_add(1))
        .and_then(|row| row.checked_mul(spec.height))
        .and_then(|rows| rows.checked_add(PADDING))
        .filter(|rows| (cx.limit.saturating_add(1)..=MAX_STREAM).contains(rows));
    let room = |rows: &usize| {
        let held = rows
            .checked_mul(3)
            .and_then(|held| held.checked_add(pixels));
        held.is_some_and(|held| cx.budget.charge(held).is_ok())
    };
    match rows.filter(room) {
        Some(most) => Limit { most, whole: true },
        None => Limit::at_most(cx.limit),
    }
}

/// Whether an XObject's image filter, if it names one, ends its chain:
/// a stage after it would be the image reader's, and none reads one.
fn image_filter_last(
    cx: &mut Context<'_, '_>,
    stream: Value,
    effort: &mut Effort,
) -> Result<bool, Error> {
    let Some(dict) = cx.doc.dict(stream, effort)? else {
        return Ok(false);
    };
    let filters = cx.doc.get(dict, b"Filter", effort)?;
    let Object::Array(filters) = cx.doc.object(filters) else {
        return Ok(true);
    };
    let last = filters.len().saturating_sub(1);
    effort.charge_len(filters.len())?;
    for (i, filter) in filters.iter().enumerate() {
        let filter = cx.doc.resolve(filter, effort)?;
        if let Object::Name(name) = cx.doc.object(filter) {
            if matches!(Filter::by_name(name), Some(Filter::Image(_))) && i != last {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// An image's dictionary read into its spec as `role` reads it; none if
/// it is no image this reader draws.
fn spec(
    cx: &mut Context<'_, '_>,
    source: &Source<'_, '_>,
    resources: Option<Dict>,
    role: Role,
    effort: &mut Effort,
) -> Result<Option<Spec>, Error> {
    let mut decode = [0.0; 2 * MAX_COMPONENTS];
    let mut table = EMPTY;
    let (width, height, bits, mask, space, decode_len) = match source {
        Source::XObject(value) => {
            let Some(dict) = cx.doc.dict(*value, effort)? else {
                return Ok(None);
            };
            let width = cx.doc.get_int(dict, b"Width", effort)?;
            let height = cx.doc.get_int(dict, b"Height", effort)?;
            let mask = cx.doc.get(dict, b"ImageMask", effort)?;
            let mask = cx.doc.object(mask) == Object::Bool(true);
            // A soft mask is no image mask, and a stencil is nothing else.
            match role {
                Role::SoftMask if mask => return Ok(None),
                Role::Stencil if !mask => return Ok(None),
                _ => {}
            }
            let bits = cx.doc.get_int(dict, b"BitsPerComponent", effort)?;
            let space = match (mask, role) {
                (true, _) => None,
                // A soft mask is greyscale whatever it names.
                (false, Role::SoftMask) => Some(ImageSpace::Space(Space::Gray)),
                (false, _) => {
                    let value = cx.doc.get(dict, b"ColorSpace", effort)?;
                    // A name the resources define, copied out, as the lookup
                    // reads the document again.
                    let mut buffer = [0u8; 256];
                    let len = match cx.doc.object(value) {
                        Object::Name(name) => buffer.get_mut(..name.len()).map(|b| {
                            b.copy_from_slice(name);
                            name.len()
                        }),
                        _ => None,
                    };
                    let space = match len {
                        Some(len) => {
                            let name = buffer.get(..len).unwrap_or(&[]);
                            named_space(cx, name, resources, false, effort)?
                        }
                        None => colour::parse_space(cx, value, 0, effort)?.map(|(s, _)| s),
                    };
                    let Some(space) = space else {
                        return Ok(None);
                    };
                    Some(ImageSpace::Space(space))
                }
            };
            let decode_len = cx.numbers(dict, b"Decode", &mut decode, effort)?;
            (width, height, bits, mask, space, decode_len)
        }
        Source::Inline { dict, .. } => {
            if dict.broken {
                return Ok(None);
            }
            let width = dict.int(b"Width", b"W");
            let height = dict.int(b"Height", b"H");
            let mask = matches!(
                dict.get(b"ImageMask", b"IM").and_then(|at| dict.item(at)),
                Some(Item::Bool(true))
            );
            let bits = dict.int(b"BitsPerComponent", b"BPC");
            let space = if mask {
                None
            } else {
                let Some(at) = dict.get(b"ColorSpace", b"CS") else {
                    return Ok(None);
                };
                let Some((space, inline)) = inline_space(cx, dict, at, resources, effort)? else {
                    return Ok(None);
                };
                table = inline;
                Some(space)
            };
            // A decode array that does not read is none, as for an XObject.
            let decode_len = dict.get(b"Decode", b"D").and_then(|at| {
                let mut len = 0;
                for element in dict.elements(at) {
                    let slot = decode.get_mut(len)?;
                    *slot = match dict.item(element)? {
                        Item::Int(i) => i as f64,
                        Item::Real(r) if r.is_finite() => r,
                        _ => return None,
                    };
                    len += 1;
                }
                Some(len)
            });
            (width, height, bits, mask, space, decode_len)
        }
    };
    let (Some(width), Some(height)) = (width, height) else {
        return Ok(None);
    };
    let (Ok(width), Ok(height)) = (usize::try_from(width), usize::try_from(height)) else {
        return Ok(None);
    };
    if width == 0 || height == 0 {
        return Ok(None);
    }
    // An image mask is one bit a sample, whatever it says.
    let bits = if mask { 1 } else { bits.unwrap_or(8) };
    if !matches!(bits, 1 | 2 | 4 | 8 | 16) {
        return Ok(None);
    }
    let bits = bits as usize;
    let space = match space {
        None => None,
        Some(space) => {
            let n = match space {
                ImageSpace::Space(s) => s.components(),
                ImageSpace::Inline { .. } => Some(1),
            };
            let Some(n) = n else {
                return Ok(None);
            };
            Some((space, n))
        }
    };
    let n = space.map_or(1, |(_, n)| n);
    // A decode array gives a pair for each component; one that does not
    // is read as none, as readers do. The default is the index range for
    // an Indexed space, else the space's component ranges (§8.9.5.1).
    if decode_len != Some(2 * n) {
        let max = ((1u64 << bits) - 1) as f64;
        match space {
            Some((ImageSpace::Inline { .. }, _)) => {
                if let Some(pair) = decode.get_mut(..2) {
                    pair.copy_from_slice(&[0.0, max]);
                }
            }
            Some((ImageSpace::Space(s), _)) if colour::is_indexed(cx, s, effort)? => {
                if let Some(pair) = decode.get_mut(..2) {
                    pair.copy_from_slice(&[0.0, max]);
                }
            }
            Some((ImageSpace::Space(s), n)) => decode = colour::component_ranges(cx, s, n, effort)?,
            None => {
                if let Some(pair) = decode.get_mut(..2) {
                    pair.copy_from_slice(&[0.0, 1.0]);
                }
            }
        }
    }
    Ok(Some(Spec {
        width,
        height,
        bits,
        space,
        decode,
        table,
    }))
}

/// A space a name names: a device space's own (and, inline, its
/// abbreviation), else the resources'.
fn named_space(
    cx: &mut Context<'_, '_>,
    name: &[u8],
    resources: Option<Dict>,
    inline: bool,
    effort: &mut Effort,
) -> Result<Option<Space>, Error> {
    match (name, inline) {
        (b"DeviceGray", _) | (b"G", true) => return Ok(Some(Space::Gray)),
        (b"DeviceRGB", _) | (b"RGB", true) => return Ok(Some(Space::Rgb)),
        (b"DeviceCMYK", _) | (b"CMYK", true) => return Ok(Some(Space::Cmyk)),
        _ => {}
    }
    let Some(resources) = resources else {
        return Ok(None);
    };
    let category = cx.doc.get(resources, b"ColorSpace", effort)?;
    let Some(category) = cx.doc.dict(category, effort)? else {
        return Ok(None);
    };
    let value = cx.doc.get(category, name, effort)?;
    if value == Value::NULL {
        return Ok(None);
    }
    Ok(colour::parse_space(cx, value, 0, effort)?.map(|(s, _)| s))
}

/// An inline image's `/CS`: a name, or an Indexed array over a device
/// space or a named one (never itself Indexed), its table in the content.
fn inline_space(
    cx: &mut Context<'_, '_>,
    dict: &Inline<'_>,
    at: usize,
    resources: Option<Dict>,
    effort: &mut Effort,
) -> Result<Option<(ImageSpace, Table)>, Error> {
    let mut buffer = [0u8; 256];
    match dict.item(at) {
        Some(Item::Name(raw)) => {
            let Some(name) = decoded(raw, &mut buffer) else {
                return Ok(None);
            };
            Ok(named_space(cx, name, resources, true, effort)?
                .map(|s| (ImageSpace::Space(s), EMPTY)))
        }
        Some(Item::Array(_)) => {
            let mut elements = dict.elements(at);
            let (Some(family), Some(base), Some(hival), Some(lookup)) = (
                elements.next(),
                elements.next(),
                elements.next(),
                elements.next(),
            ) else {
                return Ok(None);
            };
            match dict.item(family) {
                Some(Item::Name(raw)) if named(raw, b"I") || named(raw, b"Indexed") => {}
                _ => return Ok(None),
            }
            let Some(Item::Name(raw)) = dict.item(base) else {
                return Ok(None);
            };
            let Some(name) = decoded(raw, &mut buffer) else {
                return Ok(None);
            };
            let Some(base) = named_space(cx, name, resources, true, effort)? else {
                return Ok(None);
            };
            if colour::is_indexed(cx, base, effort)? {
                return Ok(None);
            }
            let (Some(Item::Int(hival)), Some(m)) = (dict.item(hival), base.components()) else {
                return Ok(None);
            };
            let Ok(hival) = usize::try_from(hival) else {
                return Ok(None);
            };
            if hival > 255 {
                return Ok(None);
            }
            let mut table = EMPTY;
            let mut len = 0usize;
            let mut put = |b: u8| {
                if let Some(slot) = table.bytes.get_mut(len) {
                    *slot = b;
                    len += 1;
                }
            };
            match dict.item(lookup) {
                Some(Item::Literal(raw)) => decode_literal(raw, &mut put),
                Some(Item::Hex(raw)) => decode_hex(raw, &mut put),
                _ => return Ok(None),
            }
            if len < (hival + 1) * m {
                return Ok(None);
            }
            table.len = len;
            // Each byte onto its base's component range, as §6.2 reads one.
            table.ranges = colour::component_ranges(cx, base, m, effort)?;
            Ok(Some((ImageSpace::Inline { base, hival }, table)))
        }
        _ => Ok(None),
    }
}

/// A name decoded into `buffer`; none past its length.
fn decoded<'b>(raw: &[u8], buffer: &'b mut [u8; 256]) -> Option<&'b [u8]> {
    let mut len = 0;
    let mut fits = true;
    decode_name(raw, &mut |b| match buffer.get_mut(len) {
        Some(slot) => {
            *slot = b;
            len += 1;
        }
        None => fits = false,
    });
    if fits {
        buffer.get(..len)
    } else {
        None
    }
}

type Chain = [(Filter, Params); MAX_FILTERS];

/// An inline image's `/F` and `/DP`: the stages this crate decodes, how
/// many, the image filter that ends them, and a DCT's `ColorTransform`.
fn inline_filters(dict: &Inline<'_>) -> Option<(Chain, usize, Option<ImageFilter>, Option<i64>)> {
    let mut chain = [(Filter::Flate, Params::default()); MAX_FILTERS];
    let mut len = 0usize;
    let Some(filters) = dict.get(b"Filter", b"F") else {
        return Some((chain, 0, None, None));
    };
    let mut names = [None; MAX_FILTERS];
    match dict.item(filters)? {
        Item::Name(_) => *names.first_mut()? = Some(filters),
        Item::Array(_) => {
            for (i, at) in dict.elements(filters).enumerate() {
                *names.get_mut(i)? = Some(at);
            }
        }
        _ => return None,
    }
    let params = dict.get(b"DecodeParms", b"DP");
    let param_at = |i: usize| -> Option<usize> {
        let at = params?;
        match dict.item(at)? {
            Item::Dict(_) if i == 0 => Some(at),
            Item::Array(_) => dict.elements(at).nth(i),
            _ => None,
        }
    };
    let count = names.iter().take_while(|n| n.is_some()).count();
    for (i, name) in names.iter().take(count).enumerate() {
        let Some(Item::Name(raw)) = name.and_then(|at| dict.item(at)) else {
            return None;
        };
        let mut buffer = [0u8; 256];
        let filter = Filter::by_name(decoded(raw, &mut buffer)?)?;
        let p = param_at(i);
        match filter {
            // An image filter must end the chain.
            Filter::Image(image) if i + 1 == count => {
                let transform = p.and_then(|at| dict.dict_int(at, b"ColorTransform"));
                return Some((chain, len, Some(image), transform));
            }
            Filter::Image(_) | Filter::Crypt => return None,
            _ => {}
        }
        let mut stage = Params::default();
        if let Some(at) = p {
            for (key, slot) in [
                (&b"Predictor"[..], &mut stage.predictor),
                (b"Colors", &mut stage.colors),
                (b"BitsPerComponent", &mut stage.bits),
                (b"Columns", &mut stage.columns),
                (b"EarlyChange", &mut stage.early_change),
            ] {
                if let Some(v) = dict.dict_int(at, key) {
                    *slot = v;
                }
            }
        }
        *chain.get_mut(len)? = (filter, stage);
        len += 1;
    }
    Some((chain, len, None, None))
}

/// What td-jpeg holds beside its planes: its tables, which its header
/// reads (up to nine Huffman tables of 128 KiB), and scratch.
const JPEG_TABLES: usize = 2 << 20;

/// A JPEG's pixels and their charge, its colour transform chosen by ISO
/// 32000-2 §7.4.8: the Adobe marker's where it has one, else
/// `/ColorTransform`, else YCbCr for three components. Its tables and its
/// peak, reckoned from its header as td-picture reckons one, are charged
/// to the budget before it is decoded, and its samples to the work: td-jpeg
/// runs whole once started. None if it is not one td-jpeg reads, its
/// size is not the image's, or its charges are past the budget's room.
fn jpeg(
    budget: &Budget,
    bytes: &[u8],
    spec: &Spec,
    transform: Option<i64>,
    effort: &mut Effort,
) -> Result<Option<(td_jpeg::Rgb8, Charge)>, Error> {
    // td-jpeg builds a lookup table of 64 Ki entries for each Huffman
    // table a stream defines, at most 32, once for its header and again to
    // decode: charged first, by its segments, which entropy-coded data
    // cannot hold (a count too high only charges more).
    effort.charge_len(bytes.len())?;
    // Each DHT segment holds as many definitions as its length allows, the
    // least 17 bytes (a class and id, sixteen counts, no symbol).
    let tables: usize = bytes
        .windows(4)
        .filter(|w| w.first() == Some(&0xFF) && w.get(1) == Some(&0xC4))
        .map(|w| {
            usize::from(u16::from_be_bytes([
                w.get(2).copied().unwrap_or(0),
                w.get(3).copied().unwrap_or(0),
            ]))
            .saturating_sub(2)
                / 17
        })
        .fold(0usize, usize::saturating_add);
    let built = tables
        .min(td_jpeg::MAX_TABLE_DEFINITIONS)
        .saturating_mul(2 << 16);
    effort.charge_len(built)?;
    let Ok(_tables) = budget.charge(JPEG_TABLES) else {
        return Ok(None);
    };
    let header = match td_jpeg::header(budget, bytes) {
        Ok(header) => header,
        Err(td_jpeg::Error::Allocation) => return Err(Error::Resources),
        Err(_) => return Ok(None),
    };
    let n = spec.space.map_or(1, |(_, n)| n);
    if header.width != spec.width
        || header.height != spec.height
        || usize::from(header.components) != n
    {
        return Ok(None);
    }
    // A progressive frame's coefficients beside its planes; the planes
    // beside RGB; the RGB, which outlives the decode, is charged apart.
    let up = |v: usize| v.div_ceil(32).saturating_mul(32);
    let components = usize::from(header.components);
    let planes = up(header.width)
        .saturating_mul(up(header.height))
        .saturating_mul(components);
    let coefficients = if header.progressive {
        planes
            .min(td_jpeg::MAX_PROGRESSIVE_COEFFICIENTS)
            .saturating_mul(2)
    } else {
        0
    };
    let rgb = header.width.saturating_mul(header.height).saturating_mul(3);
    let Ok(_peak) = budget.charge(coefficients.saturating_add(planes)) else {
        return Ok(None);
    };
    let Ok(held) = budget.charge(rgb) else {
        return Ok(None);
    };
    // Each sample, and each coefficient a progressive frame visits again.
    let samples = planes.saturating_add(coefficients);
    effort.charge_len(samples)?;
    let ycbcr = match (components, header.adobe_transform, transform) {
        (3, Some(adobe), _) => adobe != 0,
        (3, None, Some(transform)) => transform != 0,
        (3, None, None) => true,
        _ => false,
    };
    let decoded = if ycbcr {
        td_jpeg::decode(budget, bytes, td_jpeg::Scale::Full)
    } else {
        td_jpeg::decode_untransformed(budget, bytes, td_jpeg::Scale::Full)
    };
    match decoded {
        Ok(rgb) => Ok(Some((rgb, held))),
        Err(td_jpeg::Error::Allocation) => Err(Error::Resources),
        Err(_) => Ok(None),
    }
}

/// An image mask's pixels: the fill colour where its samples paint.
fn mask(
    spec: &Spec,
    samples: &Samples<'_>,
    fill: Fill,
    rgba: &mut BudgetVec<u8>,
    effort: &mut Effort,
) -> Result<bool, Error> {
    // Decode [0 1], the default, paints where a sample is 0.
    let paints_at = u64::from(spec.decode.first() > spec.decode.get(1));
    let [r, g, b] = fill.rgb.map(|v| (v * 255.0 + 0.5) as u8);
    let alpha = (fill.alpha * 255.0 + 0.5) as u8;
    let pixels = rgba.as_chunks_mut::<4>().0;
    for y in 0..spec.height {
        effort.charge_len(spec.width)?;
        for x in 0..spec.width {
            if samples.get(x, y, 0, 1, 1) == paints_at {
                if let Some(px) = pixels.get_mut(y * spec.width + x) {
                    *px = [r, g, b, alpha];
                }
            }
        }
    }
    Ok(true)
}

/// A colour image's pixels, opaque, each sample through its decode pair
/// and its space. A space of one component at eight bits or fewer is
/// read through a table of its codes, each converted when first met; any
/// other remembers the last pixel's colour. A colour that cannot be
/// converted makes the image a gap.
fn colour(
    cx: &mut Context<'_, '_>,
    spec: &Spec,
    space: ImageSpace,
    n: usize,
    samples: &Samples<'_>,
    rgba: &mut BudgetVec<u8>,
    effort: &mut Effort,
) -> Result<bool, Error> {
    let bits = match samples {
        Samples::Jpeg { .. } => 8,
        Samples::Packed { .. } => spec.bits,
    };
    let max = ((1u64 << bits) - 1) as f64;
    let decode = |c: usize, s: u64| -> f64 {
        let lo = spec.decode.get(2 * c).copied().unwrap_or(0.0);
        let hi = spec.decode.get(2 * c + 1).copied().unwrap_or(1.0);
        interpolate(s as f64, 0.0, max, lo, hi)
    };
    let tabled = n == 1 && bits <= 8;
    let mut table: [Option<[u8; 3]>; 256] = [None; 256];
    let mut last: Option<([u64; MAX_COMPONENTS], [u8; 3])> = None;
    let pixels = rgba.as_chunks_mut::<4>().0;
    for y in 0..spec.height {
        effort.charge_len(spec.width.saturating_mul(n))?;
        for x in 0..spec.width {
            let rgb = if tabled {
                let code = samples.get(x, y, 0, n, bits) as usize;
                match table.get(code).copied().flatten() {
                    Some(rgb) => rgb,
                    None => {
                        let Some(rgb) =
                            pixel(cx, space, &spec.table, &[decode(0, code as u64)], effort)?
                        else {
                            return Ok(false);
                        };
                        if let Some(slot) = table.get_mut(code) {
                            *slot = Some(rgb);
                        }
                        rgb
                    }
                }
            } else {
                let mut raw = [0u64; MAX_COMPONENTS];
                for (c, slot) in raw.iter_mut().enumerate().take(n) {
                    *slot = samples.get(x, y, c, n, bits);
                }
                match last {
                    Some((seen, rgb)) if seen == raw => rgb,
                    _ => {
                        let mut values = [0.0; MAX_COMPONENTS];
                        for (c, slot) in values.iter_mut().enumerate().take(n) {
                            *slot = decode(c, raw.get(c).copied().unwrap_or(0));
                        }
                        let Some(rgb) = pixel(
                            cx,
                            space,
                            &spec.table,
                            values.get(..n).unwrap_or(&[]),
                            effort,
                        )?
                        else {
                            return Ok(false);
                        };
                        last = Some((raw, rgb));
                        rgb
                    }
                }
            };
            if let Some(px) = pixels.get_mut(y * spec.width + x) {
                *px = [rgb[0], rgb[1], rgb[2], 255];
            }
        }
    }
    Ok(true)
}

/// One colour, decoded, to eight-bit sRGB; none if it cannot be.
fn pixel(
    cx: &mut Context<'_, '_>,
    space: ImageSpace,
    table: &Table,
    values: &[f64],
    effort: &mut Effort,
) -> Result<Option<[u8; 3]>, Error> {
    effort.charge(1)?;
    let rgb = match space {
        ImageSpace::Space(space) => colour::convert(cx, space, values, 0, effort)?,
        ImageSpace::Inline { base, hival } => {
            let Some(&index) = values.first().filter(|v| v.is_finite()) else {
                return Ok(None);
            };
            let index = td_math::f64::round(index).clamp(0.0, hival as f64) as usize;
            let Some(m) = base.components() else {
                return Ok(None);
            };
            let mut entry = [0.0; MAX_COMPONENTS];
            for (i, slot) in entry.iter_mut().enumerate().take(m) {
                let at = index * m + i;
                if at >= table.len {
                    return Ok(None);
                }
                let byte = f64::from(table.bytes.get(at).copied().unwrap_or(0));
                let lo = table.ranges.get(2 * i).copied().unwrap_or(0.0);
                let hi = table.ranges.get(2 * i + 1).copied().unwrap_or(1.0);
                *slot = interpolate(byte, 0.0, 255.0, lo, hi);
            }
            // The base is a level below the Indexed space.
            colour::convert(cx, base, entry.get(..m).unwrap_or(&[]), 1, effort)?
        }
    };
    Ok(rgb.map(|rgb| rgb.map(|v| (v * 255.0 + 0.5) as u8)))
}

/// What an image names as its mask by `key`, null when it cannot be read.
fn mask_named(
    cx: &mut Context<'_, '_>,
    dict: Dict,
    key: &[u8],
    effort: &mut Effort,
) -> Result<Value, Error> {
    let named = cx.doc.get(dict, key, effort);
    Ok(unless_passed(cx, named)?.unwrap_or(Value::NULL))
}

/// An image XObject's masks, as alpha: its `/SMask` (a greyscale image's
/// values, its `/Matte` taken back out of the colours), else its `/Mask`
/// (a stencil image mask's paint, or a colour key's ranges of raw
/// samples that leave a pixel out). A mask that cannot be read leaves
/// the image opaque.
#[allow(clippy::too_many_arguments)]
fn apply_masks(
    cx: &mut Context<'_, '_>,
    image: Value,
    spec: &Spec,
    space: ImageSpace,
    n: usize,
    samples: &Samples<'_>,
    pixels: &mut Pixels,
    effort: &mut Effort,
) -> Result<(), Error> {
    let Some(dict) = cx.doc.dict(image, effort)? else {
        return Ok(());
    };
    let smask = mask_named(cx, dict, b"SMask", effort)?;
    if let Object::Stream(_) = cx.doc.object(smask) {
        // All of the mask is read before any of it is applied.
        let matte = matte(cx, smask, space, n, &spec.table, effort);
        let Some(matte) = unless_passed(cx, matte)? else {
            return Ok(());
        };
        if let Some(alpha) = read_mask(cx, smask, Role::SoftMask, effort)? {
            resample_alpha(&alpha, pixels, |px| px[0], effort)?;
            if let Some(matte) = matte {
                unmatte(matte, pixels, effort)?;
            }
        }
        return Ok(());
    }
    let mask = mask_named(cx, dict, b"Mask", effort)?;
    match cx.doc.object(mask) {
        Object::Stream(_) => {
            if let Some(stencil) = read_mask(cx, mask, Role::Stencil, effort)? {
                resample_alpha(&stencil, pixels, |px| px[3], effort)?;
            }
        }
        Object::Array(_) => {
            let bits = match samples {
                Samples::Jpeg { .. } => 8,
                Samples::Packed { .. } => spec.bits,
            };
            let mut ranges = [0.0; 2 * MAX_COMPONENTS];
            let count = cx.numbers(dict, b"Mask", &mut ranges, effort);
            if unless_passed(cx, count)?.flatten() != Some(2 * n) {
                return Ok(());
            }
            let rows = pixels.rgba.as_chunks_mut::<4>().0;
            for y in 0..spec.height {
                effort.charge_len(spec.width.saturating_mul(n))?;
                for x in 0..spec.width {
                    let keyed = (0..n).all(|c| {
                        let s = samples.get(x, y, c, n, bits) as f64;
                        let lo = ranges.get(2 * c).copied().unwrap_or(0.0);
                        let hi = ranges.get(2 * c + 1).copied().unwrap_or(-1.0);
                        lo <= s && s <= hi
                    });
                    if keyed {
                        if let Some(px) = rows.get_mut(y * spec.width + x) {
                            px[3] = 0;
                        }
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// A soft mask's `/Matte`, if it has one: the colour the image's were
/// blended with by its alpha, in sRGB.
fn matte(
    cx: &mut Context<'_, '_>,
    smask: Value,
    space: ImageSpace,
    n: usize,
    table: &Table,
    effort: &mut Effort,
) -> Result<Option<[f32; 3]>, Error> {
    let Some(dict) = cx.doc.dict(smask, effort)? else {
        return Ok(None);
    };
    let mut matte = [0.0; MAX_COMPONENTS];
    if cx.numbers(dict, b"Matte", &mut matte, effort)? != Some(n) {
        return Ok(None);
    }
    let colour = pixel(cx, space, table, matte.get(..n).unwrap_or(&[]), effort)?;
    Ok(colour.map(|m| m.map(f32::from)))
}

/// Takes the matte `m` back out of the colours (ISO 32000-2 §11.6.5.3),
/// after they are converted, where a pixel with alpha has one.
fn unmatte(m: [f32; 3], pixels: &mut Pixels, effort: &mut Effort) -> Result<(), Error> {
    let rows = pixels.rgba.as_chunks_mut::<4>().0;
    effort.charge_len(rows.len())?;
    for px in rows {
        if px[3] == 0 {
            continue;
        }
        let a = f32::from(px[3]) / 255.0;
        for (c, &mc) in px.iter_mut().take(3).zip(m.iter()) {
            *c = (mc + (f32::from(*c) - mc) / a).clamp(0.0, 255.0) as u8;
        }
    }
    Ok(())
}

/// Multiplies `pixels`' alpha by a mask's, sampled at the nearest of its
/// own pixels: a mask may be of another size than its image.
fn resample_alpha(
    mask: &Pixels,
    pixels: &mut Pixels,
    value: impl Fn(&[u8; 4]) -> u8,
    effort: &mut Effort,
) -> Result<(), Error> {
    let masks = mask.rgba.as_chunks::<4>().0;
    let scale = |i: usize, to: usize, from: usize| -> usize {
        // In u128, so no product of two axes overflows.
        (i as u128 * to as u128 / from.max(1) as u128) as usize
    };
    let width = pixels.width;
    let height = pixels.height;
    let rows = pixels.rgba.as_chunks_mut::<4>().0;
    for y in 0..height {
        effort.charge_len(width)?;
        let my = scale(y, mask.height, height);
        for x in 0..width {
            let mx = scale(x, mask.width, width);
            let m = my
                .checked_mul(mask.width)
                .and_then(|row| row.checked_add(mx))
                .and_then(|at| masks.get(at))
                .map_or(255, &value);
            if let Some(px) = rows.get_mut(y * width + x) {
                px[3] = ((u16::from(px[3]) * u16::from(m) + 127) / 255) as u8;
            }
        }
    }
    Ok(())
}
