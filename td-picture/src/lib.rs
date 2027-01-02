#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
//! The bounded picture path td's page readers share: a body's format, read
//! from its type or its bytes; its header read before any pixel, refused
//! for a size td-pixels cannot hold at any scale; the working peak its decoder
//! reaches, reckoned before decoding so a caller charges it first; and its
//! pixels, as a td-pixels picture kept at its capacity. An SVG picture is
//! read by td-svg and painted by td-svg-paint instead (`paint_inline`).
//! td-web shows a page's pictures through it, td-mail a message's own.
//! Each caller states its own `Limits`: the largest body it reads and the
//! most one decoding may hold. The memory rules this reckons with are
//! td-web/DESIGN.md §10's.

pub mod inline;

use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

use td_alloc::Resident;
use td_math::f64::{ceil, floor, round, sqrt};
use td_pixels::{Fitted, Picture, MAX_PICTURE_AXIS, MAX_PICTURE_PIXELS};
use td_std::vec::Vec;

/// MIME label for an outgoing file's final extension, without its dot.
/// Incoming picture selection uses the declared MIME type or body bytes.
pub fn media_for_extension(extension: &str) -> Option<&'static str> {
    const TYPES: &[(&str, &str)] = &[
        ("avif", "image/avif"),
        ("gif", "image/gif"),
        ("jpeg", "image/jpeg"),
        ("jpg", "image/jpeg"),
        ("png", "image/png"),
        ("svg", "image/svg+xml"),
        ("webp", "image/webp"),
    ];
    TYPES
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(extension))
        .map(|(_, media)| *media)
}

/// What a picture's body is, sniffed as browsers sniff an image (MIME
/// Sniffing, "Sniffing in an image context"): by its signature, whatever
/// its type says, unless that type is XML's. SVG is never sniffed, only
/// declared: `image/svg+xml` is an SVG whatever its bytes, and markup
/// under any other type is no picture. Each reader of a typed body,
/// td-web's fetched pictures and td-mail's message parts, takes this.
pub fn declared_format(content_type: Option<&str>, body: &[u8]) -> Option<Format> {
    let essence = content_type
        .and_then(|kind| kind.split(';').next())
        .map(|kind| kind.trim_matches(|c: char| c.is_ascii_whitespace()))
        .unwrap_or("");
    if essence.eq_ignore_ascii_case("image/svg+xml") {
        return Some(Format::Svg);
    }
    let xml = essence.len() >= 4
        && essence
            .get(essence.len() - 4..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case("+xml"))
        || essence.eq_ignore_ascii_case("text/xml")
        || essence.eq_ignore_ascii_case("application/xml");
    if xml {
        return None;
    }
    Format::sniff(body)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Png,
    Jpeg,
    Gif,
    Webp,
    Avif,
    /// Painted, not decoded (`paint_inline`): known only by its declared
    /// type, never sniffed.
    Svg,
}

impl Format {
    pub fn from_mime(mime: &str) -> Option<Self> {
        match mime {
            "image/png" => Some(Self::Png),
            "image/jpeg" | "image/pjpeg" => Some(Self::Jpeg),
            "image/gif" => Some(Self::Gif),
            "image/webp" => Some(Self::Webp),
            "image/avif" => Some(Self::Avif),
            "image/svg+xml" => Some(Self::Svg),
            _ => None,
        }
    }

    /// A raster picture by its signature. Never SVG: MIME Sniffing's
    /// image patterns have none, and a browser takes an SVG picture only
    /// by its declared `image/svg+xml`, so markup served as anything else
    /// is never read as a drawing.
    pub fn sniff(body: &[u8]) -> Option<Self> {
        if body.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if body.starts_with(&[0xff, 0xd8, 0xff]) {
            Some(Self::Jpeg)
        } else if body.starts_with(b"GIF87a") || body.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else if body.starts_with(b"RIFF") && body.get(8..12) == Some(b"WEBP") {
            Some(Self::Webp)
        } else if td_avif::is_avif(body) {
            Some(Self::Avif)
        } else {
            None
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::Gif => "GIF",
            Self::Webp => "WebP",
            Self::Avif => "AVIF",
            Self::Svg => "SVG",
        }
    }
}

fn fits(width: usize, height: usize) -> bool {
    width != 0
        && height != 0
        && width <= MAX_PICTURE_AXIS
        && height <= MAX_PICTURE_AXIS
        && width
            .checked_mul(height)
            .is_some_and(|pixels| pixels <= MAX_PICTURE_PIXELS)
}

/// What a caller admits: the largest body read as a picture, and the most
/// one decoding may hold at its peak. A JPEG, or a PNG that is not
/// interlaced, past it at its own size is
/// planned at a smaller td-jpeg scale within it; a picture whose
/// reckoned peak (`work()`) passes `Limits::work` at every scale it may
/// be decoded at is refused at its plan, before any pixel, so a
/// caller that charges `work` first has admitted all the decoder holds;
/// the reckoning is an upper bound measured against each decoder
/// (td-web/DESIGN.md §10, "Memory").
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub body: u64,
    pub work: usize,
}

#[derive(Debug)]
pub enum Error {
    Resources,
    /// The page root refused the decoder's working charge: room another
    /// page holds may free it.
    Room,
    Input(Format),
    Size(Format, usize, usize),
    /// The least of its reckoned peaks at the scales it may be decoded at,
    /// each more than the caller's `Limits::work`.
    Work(Format, usize),
    Read(Format, Cause),
    Decode(Format, Cause),
    Picture(td_pixels::Error),
    /// An SVG asked of a raster path: it is painted (`paint_inline`).
    Vector,
    /// An SVG that is not UTF-8.
    Text,
    /// td-svg did not read it.
    Svg(td_svg::Error),
    /// td-svg-paint refused it: its work spent, its edges, its
    /// room, cancelled.
    Paint(td_svg_paint::Error),
}
#[derive(Debug)]
pub enum Cause {
    Png(td_png::Error),
    Jpeg(td_jpeg::Error),
    Gif(td_gif::Error),
    Webp(td_webp::Error),
    Avif(td_avif::Error),
}
impl Cause {
    fn resources(&self) -> bool {
        matches!(
            self,
            Self::Png(
                td_png::Error::Allocation
                    | td_png::Error::Inflate(td_png::InflateError::Allocation)
            ) | Self::Jpeg(td_jpeg::Error::Allocation)
                | Self::Gif(td_gif::Error::Allocation)
                | Self::Webp(td_webp::Error::Allocation)
                | Self::Avif(td_avif::Error::Allocation)
        )
    }
}
impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Png(e) => e.fmt(f),
            Self::Jpeg(e) => e.fmt(f),
            Self::Gif(e) => e.fmt(f),
            Self::Webp(e) => e.fmt(f),
            Self::Avif(e) => e.fmt(f),
        }
    }
}
impl Error {
    pub fn resources(&self) -> bool {
        match self {
            Self::Resources | Self::Room => true,
            Self::Read(_, c) | Self::Decode(_, c) => c.resources(),
            Self::Svg(td_svg::Error::Memory) | Self::Paint(td_svg_paint::Error::Memory) => true,
            _ => false,
        }
    }

    /// Refused for the td-svg work its reading was lent (`Paint::reading`).
    pub fn reading_work(&self) -> bool {
        matches!(self, Self::Svg(td_svg::Error::Limit(td_svg::Limit::Work)))
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Resources | Self::Room => {
                f.write_str("There is not the memory to show this picture.")
            }
            Self::Input(format) => write!(f, "The {} is too large to read.", format.name()),
            Self::Size(format, w, h) => write!(
                f,
                "The {} is {w} by {h} pixels, too large to show.",
                format.name()
            ),
            Self::Work(format, bytes) => write!(
                f,
                "The {} would take {} MiB to decode, more than a picture may.",
                format.name(),
                bytes.div_ceil(MIB)
            ),
            Self::Read(format, cause) => {
                write!(f, "The {} could not be read: {cause}", format.name())
            }
            Self::Decode(format, cause) => {
                write!(f, "The {} could not be decoded: {cause}", format.name())
            }
            Self::Picture(cause) => write!(f, "The picture cannot be shown: {cause}"),
            Self::Vector => f.write_str("An SVG is painted, not decoded."),
            Self::Text => f.write_str("The SVG is not UTF-8 text."),
            Self::Svg(cause) => write!(f, "The SVG could not be read: {cause}"),
            Self::Paint(cause) => write!(f, "The SVG could not be painted: {cause}"),
        }
    }
}

#[cfg(test)]
fn decode(format: Format, body: &[u8]) -> Result<Picture, Error> {
    decoded(&tests::UNLIMITED, format, body, tests::LIMITS).map(|(picture, _)| picture)
}

pub fn decode_with_budget(
    format: Format,
    body: &[u8],
    memory: &td_alloc::Budget,
    limits: Limits,
) -> Result<Resident<Picture>, Error> {
    let charge = memory.charge(limits.work).map_err(|_| Error::Room)?;
    let (picture, capacity) = decoded(memory, format, body, limits)?;
    resident(picture, charge, capacity)
}

/// A decoded picture kept at its capacity within `charge`: refused, it
/// is out of resources, not room another page could give.
fn resident(
    picture: Picture,
    charge: td_alloc::Charge,
    capacity: usize,
) -> Result<Resident<Picture>, Error> {
    Resident::new(picture, charge, capacity).map_err(|_| Error::Resources)
}

/// What a picture is decoded as, read from its header before any of its
/// pixels: its size as stored, and the scale it is decoded at, the
/// largest of td-jpeg's within td-pixels' bounds and the caller's
/// `Limits::work` (a JPEG's, or a PNG's that is not interlaced), else
/// whole.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    format: Format,
    width: usize,
    height: usize,
    scale: td_jpeg::Scale,
    /// What a format's working storage is reckoned from (`work`).
    shape: Shape,
    /// The caller's, whose `work` bounds the estimate.
    limits: Limits,
}

impl Plan {
    /// Source dimensions before any reduced decoding.
    pub fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }
}

/// What a format's working storage is reckoned from, beside its size.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// A PNG's bits a pixel, and whether it is interlaced.
    Png {
        bits: usize,
        interlaced: bool,
    },
    /// A JPEG's components, and whether it is progressive.
    Jpeg {
        components: usize,
        progressive: bool,
    },
    Gif,
    Webp,
    Avif {
        coded: usize,
    },
}

/// `body` read as `format` up to its pixels: refused past
/// `limits.body`, for a header that does not read, for a size td-pixels
/// cannot hold at any scale, or for a reckoned peak past `limits.work`
/// at every scale td-pixels holds. A JPEG, or a PNG that is not interlaced,
/// is planned at the largest of
/// td-jpeg's scales within both.
pub fn plan(
    admission: &impl td_alloc::Reservations,
    format: Format,
    body: &[u8],
    limits: Limits,
) -> Result<Plan, Error> {
    if body.len() as u64 > limits.body {
        return Err(Error::Input(format));
    }
    let read_error = |why| Error::Read(format, why);
    let (width, height, shape) = match format {
        Format::Png => {
            let h = td_png::header(body).map_err(|e| read_error(Cause::Png(e)))?;
            let channels = match h.colour {
                td_png::Colour::Grey | td_png::Colour::Palette => 1,
                td_png::Colour::GreyAlpha => 2,
                td_png::Colour::Rgb => 3,
                td_png::Colour::Rgba => 4,
            };
            let shape = Shape::Png {
                bits: channels * usize::from(h.depth),
                interlaced: h.interlaced,
            };
            (h.width, h.height, shape)
        }
        Format::Jpeg => {
            let h = td_jpeg::header(admission, body).map_err(|e| match e {
                td_jpeg::Error::Allocation => Error::Resources,
                other => read_error(Cause::Jpeg(other)),
            })?;
            let shape = Shape::Jpeg {
                components: usize::from(h.components),
                progressive: h.progressive,
            };
            (h.width, h.height, shape)
        }
        Format::Webp => td_webp::header(body)
            .map(|h| (h.width, h.height, Shape::Webp))
            .map_err(|e| read_error(Cause::Webp(e)))?,
        Format::Avif => td_avif::header_with_coded_len(admission, body)
            .map(|(h, coded)| (h.width, h.height, Shape::Avif { coded }))
            .map_err(|e| match e {
                td_avif::Error::Allocation => Error::Resources,
                other => read_error(Cause::Avif(other)),
            })?,
        Format::Gif => td_gif::header(body)
            .map(|h| (h.width, h.height, Shape::Gif))
            .map_err(|e| read_error(Cause::Gif(e)))?,
        Format::Svg => return Err(Error::Vector),
    };
    // A JPEG is decoded smaller by td-jpeg, a PNG whose rows come in
    // order by td-png's reduced decode; another only whole.
    let reducible = match shape {
        Shape::Jpeg { .. } => true,
        Shape::Png { interlaced, .. } => !interlaced,
        _ => false,
    };
    let scales: &[td_jpeg::Scale] = if reducible {
        &[
            td_jpeg::Scale::Full,
            td_jpeg::Scale::Half,
            td_jpeg::Scale::Quarter,
            td_jpeg::Scale::Eighth,
        ]
    } else {
        &[td_jpeg::Scale::Full]
    };
    // The largest scale td-pixels holds whose reckoned peak is within the
    // caller's cap; past it at every such scale, the least peak.
    let mut least = None;
    for &scale in scales {
        let sized = (
            decoded_axis(format, width, scale),
            decoded_axis(format, height, scale),
        );
        if !fits(sized.0, sized.1) {
            continue;
        }
        let plan = Plan {
            format,
            width,
            height,
            scale,
            shape,
            limits,
        };
        let peak = reckoned(&plan, body.len());
        if peak <= limits.work {
            return Ok(plan);
        }
        // A reduced PNG keeps its window and sums, so a small one's peak
        // may grow as its scale falls: the least of them is reported.
        least = Some(least.map_or(peak, |best: usize| best.min(peak)));
    }
    Err(match least {
        Some(peak) => Error::Work(format, peak),
        None => Error::Size(format, width, height),
    })
}

/// The factor a scale divides each axis by: 1, 2, 4 or 8.
fn reduction(scale: td_jpeg::Scale) -> usize {
    8 / scale.n()
}

/// `axis` as `format` is decoded at `scale`: td-jpeg's own reduction for
/// a JPEG (bounded by td-jpeg's axis), td-png's box reduction by the same
/// factor for a PNG; any other whole.
fn decoded_axis(format: Format, axis: usize, scale: td_jpeg::Scale) -> usize {
    match format {
        Format::Jpeg => td_jpeg::scaled(axis, scale),
        Format::Png => axis.div_ceil(reduction(scale)),
        _ => axis,
    }
}

/// td-inflate's window, which td-png's reduced decode inflates through.
const DEFLATE_WINDOW: usize = 32 << 10;

/// What td-png's reduced decode keeps for each output pixel of a row:
/// eight `u64` sums.
const PNG_SUMS: usize = 64;

const MIB: usize = 1 << 20;

/// What a JPEG decoder keeps whatever its size: nine Huffman tables of
/// 128 KiB, one more than a frame's eight so a stream redefining one
/// mid-scan stays within it, and 4 KiB of the rest.
const JPEG_TABLES: usize = 9 * (128 << 10) + (4 << 10);

/// Bytes the AV1 codec keeps a padded pixel while it decodes a frame.
const AVIF_FRAME: usize = 8;

/// `n` rounded up to a multiple of `step`, saturating.
fn up(n: usize, step: usize) -> usize {
    n.div_ceil(step).saturating_mul(step)
}

/// What decoding `plan` from a body of `body` bytes holds at its peak, at
/// most the caller's `Limits::work`, which `plan` refused a picture past:
/// reckoned up from each decoder's stated layout (td-web/DESIGN.md §10,
/// "Memory"), the pixels it keeps, the scratch beside them and the tables
/// a decoder keeps whatever the size. An inline picture's decoding is
/// charged this to the pictures term before it begins.
pub fn work(plan: &Plan, body: usize) -> usize {
    reckoned(plan, body).min(plan.limits.work)
}

/// `work`'s reckoning, before the caller's cap.
fn reckoned(plan: &Plan, body: usize) -> usize {
    let (width, height) = (
        decoded_axis(plan.format, plan.width, plan.scale),
        decoded_axis(plan.format, plan.height, plan.scale),
    );
    let pixels = width.saturating_mul(height);
    let rgba = pixels.saturating_mul(4);
    // Each decoder's phases in turn, what one holds let go before the
    // next grows: its peak is the largest phase's, not their sum.
    match plan.shape {
        // Reduced, the compressed stream, gathered into storage reserved
        // once at its length (at most the body's), beside the window, two
        // whole rows, a row of sums and the reduced RGBA, the inflated
        // rows never held.
        Shape::Png { bits, .. } if reduction(plan.scale) > 1 => {
            let row = 1 + plan.width.saturating_mul(bits).div_ceil(8);
            body.saturating_add(DEFLATE_WINDOW)
                .saturating_add(row.saturating_mul(2))
                .saturating_add(width.saturating_mul(PNG_SUMS))
                .saturating_add(rgba)
                .saturating_add(MIB)
        }
        // The compressed stream, gathered into storage reserved once at
        // its length (at most the body's), beside the inflated rows,
        // reserved once and rounded up to a power of two up to 16 MiB;
        // then those rows, RGBA and two rows of scratch.
        Shape::Png { bits, interlaced } => {
            let row = 1 + plan.width.saturating_mul(bits).div_ceil(8);
            let mut inflated = plan.height.saturating_mul(row);
            if interlaced {
                // Each pass's rows start with a filter byte and round up.
                inflated = inflated.saturating_add(plan.height.saturating_mul(4) + 14);
            }
            if inflated <= 16 * MIB {
                inflated = inflated.next_power_of_two();
            }
            let inflating = body.saturating_add(inflated);
            let expanding = inflated
                .saturating_add(rgba)
                .saturating_add(row.saturating_mul(2));
            inflating.max(expanding).saturating_add(MIB)
        }
        // A progressive frame's coefficients at the whole size, two bytes
        // each, every component at most whole and its blocks padded to
        // the largest MCU, beside the sample planes at the scale; the
        // planes beside RGB; then RGB beside td-web's RGBA. A baseline
        // frame holds no coefficients.
        Shape::Jpeg {
            components,
            progressive,
        } => {
            let planes = up(width, 32)
                .saturating_mul(up(height, 32))
                .saturating_mul(components);
            let coefficients = if progressive {
                up(plan.width, 32)
                    .saturating_mul(up(plan.height, 32))
                    .saturating_mul(components)
                    .min(td_jpeg::MAX_PROGRESSIVE_COEFFICIENTS)
                    .saturating_mul(2)
            } else {
                0
            };
            let rgb = pixels.saturating_mul(3);
            let scanning = coefficients.saturating_add(planes);
            let rendering = planes.saturating_add(rgb);
            let converting = rgb.saturating_add(rgba);
            scanning
                .max(rendering)
                .max(converting)
                .saturating_add(JPEG_TABLES)
        }
        // Only the canvas, and the code tables.
        Shape::Gif => rgba.saturating_add(MIB),
        // Two whole images in 32-bit pixels, or a lossy frame's
        // planes in macroblocks beside RGBA; the quarter-size maps
        // and the prefix tables.
        Shape::Webp => {
            let blocks = up(width, 16).saturating_mul(up(height, 16));
            pixels
                .saturating_mul(8)
                .max(blocks.saturating_mul(2).saturating_add(rgba))
                .saturating_add(pixels.saturating_mul(2))
                .saturating_add(3 * MIB)
        }
        // The coded copy beside the codec's frames, in 64-pixel
        // superblocks; then its planes beside RGBA.
        Shape::Avif { coded } => {
            let blocks = up(width, 64).saturating_mul(up(height, 64));
            // td-av1/DESIGN.md bounds all simultaneously live codec buffers.
            let frames = blocks.saturating_mul(AVIF_FRAME).min(80 * MIB);
            body.max(coded)
                .saturating_add(frames)
                .max(blocks.saturating_mul(3).saturating_add(rgba))
                .saturating_add(4 * MIB)
        }
    }
}

fn decoded(
    admission: &impl td_alloc::Reservations,
    format: Format,
    body: &[u8],
    limits: Limits,
) -> Result<(Picture, usize), Error> {
    decode_plan(admission, plan(admission, format, body, limits)?, body)
}

/// An inline picture (td-web/DESIGN.md §10, "Subresources"): `body` decoded as
/// `format` with its working peak (`work`) charged to `term` first, then
/// made its own fit in place, premultiplied in the raster's order, and
/// kept at its capacity; refused for room when the term has not the
/// peak.
pub fn decode_inline(
    format: Format,
    body: &[u8],
    term: &td_alloc::Budget,
    limits: Limits,
) -> Result<(Resident<Fitted>, (usize, usize)), Error> {
    let plan = plan(term, format, body, limits)?;
    let natural = (plan.width, plan.height);
    let charge = term
        .charge(work(&plan, body.len()))
        .map_err(|_| Error::Room)?;
    let (picture, capacity) = decode_plan(term, plan, body)?;
    let kept =
        Resident::new(picture.into_fitted(), charge, capacity).map_err(|_| Error::Resources)?;
    Ok((kept, natural))
}

fn decode_plan(
    admission: &impl td_alloc::Reservations,
    plan: Plan,
    body: &[u8],
) -> Result<(Picture, usize), Error> {
    let Plan { format, scale, .. } = plan;
    let decode_error = |why| Error::Decode(format, why);
    let (width, height, rgba) = match format {
        Format::Png => {
            let image = match reduction(scale) {
                1 => td_png::decode(admission, body),
                factor => td_png::decode_reduced(admission, body, factor),
            };
            let image = image.map_err(|e| match e {
                td_png::Error::Allocation
                | td_png::Error::Inflate(td_png::InflateError::Allocation) => Error::Resources,
                other => decode_error(Cause::Png(other)),
            })?;
            (image.width, image.height, image.data)
        }
        Format::Webp => {
            let image = td_webp::decode(admission, body).map_err(|e| match e {
                td_webp::Error::Allocation => Error::Resources,
                other => decode_error(Cause::Webp(other)),
            })?;
            (image.width, image.height, image.data)
        }
        Format::Avif => {
            let image = td_avif::decode_planes(admission, body).map_err(|e| match e {
                td_avif::Error::Allocation => Error::Resources,
                other => decode_error(Cause::Avif(other)),
            })?;
            let header = image.header();
            let mut rgba = td_alloc::filled_vec(admission, image.rgba_len(), 0)
                .map_err(|_| Error::Resources)?;
            image
                .write_rgba(&mut rgba)
                .map_err(|e| decode_error(Cause::Avif(e)))?;
            (header.width, header.height, rgba)
        }
        Format::Gif => {
            let image = td_gif::decode(admission, body).map_err(|e| match e {
                td_gif::Error::Allocation => Error::Resources,
                other => decode_error(Cause::Gif(other)),
            })?;
            (image.width, image.height, image.data)
        }
        Format::Svg => return Err(Error::Vector),
        Format::Jpeg => {
            let image = td_jpeg::decode(admission, body, scale).map_err(|e| match e {
                td_jpeg::Error::Allocation => Error::Resources,
                other => decode_error(Cause::Jpeg(other)),
            })?;
            let mut rgba = Vec::new();
            td_alloc::reserve_vec_exact(admission, &mut rgba, image.data.len() / 3 * 4)
                .map_err(|_| Error::Resources)?;
            for pixel in image.data.as_chunks::<3>().0 {
                rgba.extend_from_slice(pixel);
                rgba.push(255);
            }
            (image.width, image.height, rgba)
        }
    };
    let capacity = rgba.capacity();
    Picture::new(width, height, rgba)
        .map(|picture| (picture, capacity))
        .map_err(Error::Picture)
}

/// What painting an SVG picture may take: its device pixels to a CSS px
/// (the window's scale), the most one attempt may spend, the work all its
/// attempts spend from (what is left of it is left there), the flag that
/// stops it (its page left), the most all its attempts spend, the box it
/// is painted for, and how low its attempts may go.
pub struct Paint<'a> {
    pub scale: f64,
    /// The least share of `scale` an attempt is painted at: `LEAST_SHARE`
    /// for a picture's first painting, higher for one painted again at a
    /// new box, which goes no lower than the pixels it has; held within
    /// `LEAST_SHARE` and 1, one not a number 1.
    pub least: f64,
    /// The box in CSS px it is painted for, the one a layout laid it in,
    /// whose sides its missing or percentage ones are (td-svg's
    /// `Options::object`); none for its natural size.
    pub object: Option<(f64, f64)>,
    /// The `color` property's value it is painted with, red, green, blue
    /// and alpha, which its `currentColor` is (`td_svg::Options::color`):
    /// `BLACK` for a picture, its box's color for an inline drawing.
    pub color: [u8; 4],
    /// Drawn inline, an `<svg>` in a page, not as an image: a root with
    /// no viewBox is at its own size in its box's corner, not fitted to
    /// it (`td_svg::Options::image` false).
    pub inline: bool,
    pub each: u64,
    pub work: &'a mut u64,
    /// td-svg's work left to read it with, in `td_svg::Options::max_work`'s
    /// units: it is read within the least of this and `td_svg::MAX_WORK`,
    /// and is charged what the reading spent, read or refused
    /// (`td_svg::parse_spent`); with none left it is refused unread.
    pub reading: &'a mut u64,
    pub cancel: &'a AtomicBool,
    /// The most all its attempts spend together.
    pub total: u64,
    /// The body bytes left to read it again, its length each reading
    /// after the first, which the caller charged: an inline drawing laid
    /// with one zero side whose reading read its box is read again at
    /// the box its ratio gives (`paint_inline`); none, never.
    pub bytes: Option<&'a mut u64>,
    /// The device pixels at `scale` of the box the caller draws it in, a
    /// layout's box over its copy's factor: each attempt at `scale` over
    /// a power of two is painted in those over that power, rounded up,
    /// which a layout draws with no copy, whatever `object`'s CSS size
    /// would round to. None, or with no `object`, as that size rounds.
    pub pixels: Option<(usize, usize)>,
}

/// The largest SVG body td-svg reads (`td_svg::MAX_INPUT`): a larger one
/// is refused unread, so a caller that knows a body's size before it
/// fetches it need not fetch it.
pub const MAX_SVG_BODY: usize = td_svg::MAX_INPUT;

/// Opaque black, a picture's `color` (`Paint::color`).
pub const BLACK: [u8; 4] = [0, 0, 0, 255];

/// The most td-svg work one SVG's reading is lent (`td_svg::MAX_WORK`),
/// however much `Paint::reading` has.
pub const MAX_SVG_WORK: u64 = td_svg::MAX_WORK;

/// The least share of its asked scale an SVG picture is painted at: one
/// refused for its work or room is painted again at half the scale, and
/// past three halvings is refused.
pub const LEAST_SHARE: f64 = 1.0 / 8.0;

/// The divisor of its asked scale a picture painted for a box makes its
/// last attempt at, `least` held as `Paint::least` is: the last halving
/// at or above it, 1, 2, 4 or 8. Its pixels are the box's over this, each
/// side rounded up, so a caller reckons the work that attempt takes.
pub fn last_halving(least: f64) -> usize {
    let least = if least.is_nan() {
        1.0
    } else {
        least.clamp(LEAST_SHARE, 1.0)
    };
    let mut halving = 1;
    while 1.0 / (2 * halving) as f64 >= least {
        halving *= 2;
    }
    halving
}

/// Why the painted result holds one clear pixel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Blank {
    /// Measured only: an inline drawing not yet painted at the box it is
    /// laid in, its box of no area, or its painting refused; painted
    /// there next.
    Measured,
    /// Empty at any box: an image of a zero natural side, which draws
    /// nothing whatever box it is laid in; never painted again.
    Empty,
}

/// An SVG picture painted: its pixels, its natural size in CSS px, which
/// it is laid at whatever its pixels, whether that is its ratio alone,
/// and the device pixels to a CSS px it was painted at.
pub struct Painted {
    pub picture: Resident<Fitted>,
    pub natural: (f64, f64),
    /// It has a natural ratio and no natural width or height (a viewBox
    /// alone): `natural` is the default object size's box of that ratio,
    /// and a layout lays it by the ratio alone, filling the width.
    pub ratio_only: bool,
    pub scale: f64,
    /// An attempt at a higher scale was refused for its room: painted
    /// again once room is let go, it may come out higher.
    pub short_of_room: bool,
    /// The box in CSS px it was read and painted for, if one: the one
    /// asked, or, inline with one zero side, that box with the side its
    /// ratio gives (`td_layout::block::painted_box_by_ratio`).
    pub object: Option<(f64, f64)>,
    /// The reason for a clear pixel beside the natural dimensions.
    pub blank: Option<Blank>,
}

/// An SVG image's natural size in CSS px (CSS Images 3 §4.3, the default
/// sizing algorithm, with no size specified): its width and height; one
/// of them and its ratio, the other from them; its ratio alone, the
/// largest box of it within the default object size; else each missing
/// one the default object size's. A zero one is kept. True for a ratio
/// alone.
fn natural(intrinsic: td_svg::Intrinsic) -> ((f64, f64), bool) {
    let (default_width, default_height) = td_svg::DEFAULT_OBJECT_SIZE;
    let (default_width, default_height) = (f64::from(default_width), f64::from(default_height));
    let given = |v: Option<f32>| v.map(f64::from).filter(|v| *v >= 0.0);
    let (width, height) = (given(intrinsic.width), given(intrinsic.height));
    let ratio = intrinsic
        .ratio
        .map(|(w, h)| (f64::from(w), f64::from(h)))
        .filter(|(w, h)| *w > 0.0 && *h > 0.0)
        .map(|(w, h)| w / h);
    match (width, height, ratio) {
        (Some(w), Some(h), _) => ((w, h), false),
        (Some(w), None, Some(r)) => ((w, w / r), false),
        (None, Some(h), Some(r)) => ((h * r, h), false),
        (None, None, Some(r)) => {
            let contained = if r >= default_width / default_height {
                (default_width, default_width / r)
            } else {
                (default_height * r, default_height)
            };
            (contained, true)
        }
        (w, h, _) => (
            (w.unwrap_or(default_width), h.unwrap_or(default_height)),
            false,
        ),
    }
}

/// `css` CSS px at `scale` pixels each: the box they make in device
/// pixels, scaled down as one to td-pixels' axis and pixel bounds, and the
/// whole pixels it is painted in, each side rounded up so the box is all
/// painted, or down where that passes the bounds. With `snap`, a side
/// within a millionth of a pixel of a whole one is that one, so a box
/// given as device pixels over the scale is painted in those pixels,
/// not one more for the division's rounding.
fn device((width, height): (f64, f64), scale: f64, snap: bool) -> ((usize, usize), (f64, f64)) {
    let axis = MAX_PICTURE_AXIS as f64;
    let whole = |v: f64| {
        if snap && (v - round(v)).abs() < 1e-6 {
            round(v)
        } else {
            v
        }
    };
    let (w, h) = (whole(width * scale), whole(height * scale));
    let shrink = 1f64
        .min(axis / w.max(1.0))
        .min(axis / h.max(1.0))
        .min(sqrt(MAX_PICTURE_PIXELS as f64 / (w.max(1.0) * h.max(1.0))));
    let (w, h) = (w * shrink, h * shrink);
    // `as` saturates; each is within the axis bound but for rounding.
    let up = (ceil(w) as usize, ceil(h) as usize);
    let pixels = if fits(up.0, up.1) {
        up
    } else {
        // Reached only where rounding up passes the bounds, which a side
        // under a pixel never makes the other do: it is then at most the
        // axis, and the two within the pixel bound.
        (floor(w) as usize, floor(h) as usize)
    };
    (pixels, (w, h))
}

/// A picture of nothing: an SVG of a zero side, which draws nothing and
/// is laid at its zero side.
fn empty(term: &td_alloc::Budget) -> Result<Resident<Fitted>, Error> {
    let charge = term.charge(4).map_err(|_| Error::Room)?;
    let picture = Fitted::transparent(term, 1, 1).ok_or(Error::Resources)?;
    let capacity = picture.bgra.capacity();
    Resident::new(picture, charge, capacity).map_err(|_| Error::Room)
}

/// An SVG picture (td-web/DESIGN.md §10, "SVG pictures"): `body` read by
/// td-svg as an image, or as an inline drawing for `paint.inline`
/// (`Paint::inline`), into `paint.object`, its drawing and scratch
/// charged to `term`, and painted by td-svg-paint at that box, else
/// its natural size (`natural`), times `paint.scale`, into pixels kept
/// under `term`; the drawing let go
/// before it returns. Each attempt spends at most `paint.each` from
/// `paint.work`, and all of them `paint.total`; one that may be followed
/// spends at most half of what is left, and each at first no more pixels
/// than its share pays to clear, held lower by sixteenths but for a box,
/// which is painted at its halvings alone. One refused for its work or
/// room is painted again at half the scale, down to `paint.least` of it. It reads
/// no other document: td-svg resolves no URL but `#id` within this one,
/// so a picture's `<image>`, `<use>` or `url()` naming another fetches
/// nothing and draws nothing (td-svg/DESIGN.md §6).
pub fn paint_inline(
    body: &[u8],
    term: &td_alloc::Budget,
    limits: Limits,
    paint: Paint<'_>,
) -> Result<Painted, Error> {
    paint_inline_with_context(body, term, limits, paint, None, None)
}

/// Paint inline SVG with the embedding box's custom properties and label face.
pub fn paint_inline_with_context(
    body: &[u8],
    term: &td_alloc::Budget,
    limits: Limits,
    paint: Paint<'_>,
    properties: Option<&td_svg::CustomProperties>,
    labels: Option<&'static td_svg::LabelFace>,
) -> Result<Painted, Error> {
    if body.len() as u64 > limits.body {
        return Err(Error::Input(Format::Svg));
    }
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    let markup = core::str::from_utf8(body).map_err(|_| Error::Text)?;
    let Paint {
        scale: asked,
        least,
        object,
        color: [red, green, blue, alpha],
        inline,
        each,
        work,
        reading,
        cancel,
        total,
        bytes,
        pixels,
    } = paint;
    // A box not finite, or negative, is none: painted at its natural
    // size. One past td-svg's bound is held to it here, so the box
    // painted is the one td-svg reads, not one `as f32` made infinite.
    let most = f64::from(td_svg::MAX_VALUE / 2.0);
    let object = object
        .filter(|(w, h)| w.is_finite() && h.is_finite() && *w >= 0.0 && *h >= 0.0)
        .map(|(w, h)| (w.min(most), h.min(most)));
    let asked_object = object;
    let asked = if asked.is_finite() && asked > 0.0 {
        asked
    } else {
        1.0
    };
    // All its readings are lent one `MAX_SVG_WORK` together. A reading
    // again takes its bytes from `bytes` only when it has them and the
    // work td-svg first charges, the markup's length; else none, `None`.
    let length = u64::try_from(markup.len()).unwrap_or(u64::MAX);
    let mut lend = MAX_SVG_WORK;
    let mut read = |object: Option<(f64, f64)>, bytes: Option<&mut u64>| {
        // With none, td-svg refuses it at its first charge, unread.
        let lent = (*reading).min(lend);
        if let Some(bytes) = bytes {
            if *bytes < length || lent < length {
                return None;
            }
            *bytes -= length;
        }
        let options = td_svg::Options {
            color: td_svg::Rgba {
                red,
                green,
                blue,
                alpha,
            },
            image: !inline,
            labels: labels.filter(|_| inline),
            object: object.map(|(w, h)| (w as f32, h as f32)),
            max_work: lent,
            ..td_svg::Options::default()
        };
        let (read, spent) = td_svg::parse_spent_with_properties(markup, term, options, properties);
        let spent = spent.min(lent);
        *reading = reading.saturating_sub(spent);
        lend = lend.saturating_sub(spent);
        Some(read.map_err(Error::Svg))
    };
    let drawing =
        read(object, None).ok_or(Error::Svg(td_svg::Error::Limit(td_svg::Limit::Work)))??;
    let (natural, ratio_only) = self::natural(drawing.intrinsic());
    // Inline in a box with one zero side, a width alone before its ratio
    // came: painted at the box its ratio gives, which a layout lays it in
    // once that comes, so it is not painted again then. Its intrinsic
    // size is given whatever comes of that painting, so the layout can
    // lay it at its own box, painted again for it.
    let resized = object
        .filter(|_| inline)
        .and_then(|object| td_layout::block::painted_box_by_ratio(natural, ratio_only, object))
        .map(|(w, h)| (w.min(most), h.min(most)));
    let measured = |natural: (f64, f64), ratio_only: bool| -> Result<Painted, Error> {
        // Stopped, it is stopped, not measured.
        if cancel.load(Ordering::SeqCst) {
            return Err(Error::Paint(td_svg_paint::Error::Cancelled));
        }
        Ok(Painted {
            picture: empty(term)?,
            natural,
            ratio_only,
            scale: asked,
            short_of_room: false,
            object: asked_object,
            blank: Some(Blank::Measured),
        })
    };
    let (drawing, natural, ratio_only, object) = match resized {
        None => (drawing, natural, ratio_only, object),
        // Read at no box but through `fit`: drawn at that one as read.
        Some(resized) if !drawing.read_box() => (drawing, natural, ratio_only, Some(resized)),
        // Its viewport or media are of the box: read again at that one,
        // its bytes and work charged again, within what is left.
        Some(resized) => {
            let Some(bytes) = bytes else {
                return measured(natural, ratio_only);
            };
            drop(drawing);
            match read(Some(resized), Some(bytes)) {
                Some(Ok(again)) => {
                    let (natural, ratio_only) = self::natural(again.intrinsic());
                    (again, natural, ratio_only, Some(resized))
                }
                Some(Err(_)) | None => return measured(natural, ratio_only),
            }
        }
    };
    // Stopped before its painting, it is stopped: neither a clear pixel
    // nor attempts with no work, which reach no painter to see it.
    if cancel.load(Ordering::SeqCst) {
        return Err(Error::Paint(td_svg_paint::Error::Cancelled));
    }
    let at = object.unwrap_or(natural);
    // Inline into a box, the box alone decides: its root's own size
    // only fed the layout (td-svg/DESIGN.md §2).
    let sized = (inline && object.is_some()) || (natural.0 > 0.0 && natural.1 > 0.0);
    if !(sized && at.0 > 0.0 && at.1 > 0.0) {
        return Ok(Painted {
            picture: empty(term)?,
            natural,
            ratio_only,
            scale: asked,
            short_of_room: false,
            object,
            // An image of a zero natural side is clear at any box; one
            // whose box is yet to have an area, measured for it.
            blank: Some(match !inline && !sized {
                true => Blank::Empty,
                false => Blank::Measured,
            }),
        });
    }
    let least = asked
        * if least.is_nan() {
            1.0
        } else {
            least.clamp(LEAST_SHARE, 1.0)
        };
    let snap = object.is_some();
    // The caller's pixels for the box it asked, not one its ratio gave.
    let target = pixels.filter(|&(w, h)| snap && resized.is_none() && fits(w, h));
    // Its pixels at `scale`, the target's over `halving`, and the box's
    // size there, stretched onto them.
    let place = |scale: f64, halving: usize| {
        let (pixels, onto) = device(at, scale, snap);
        match target {
            Some((w, h)) => ((w.div_ceil(halving), h.div_ceil(halving)), onto),
            None => (pixels, onto),
        }
    };
    // Each attempt's scale, halved from the one asked to its least.
    let mut scale = asked;
    let mut halving = 1usize;
    // What this picture may yet spend, of `total`.
    let mut mine = total;
    let mut short_of_room = false;
    loop {
        // One that may be halved after is lent half of what is left at
        // most, so the halving has the rest; the last, all of it.
        let last = scale / 2.0 < least;
        let have = (*work).min(mine);
        let given = if last { have } else { have / 2 }.min(each);
        // No more pixels than its share pays to clear, down to where the
        // next attempt, or its least, begins.
        let clear = given / td_svg_paint::PIXEL_WORK;
        let cleared = |scale: f64| {
            let ((w, h), _) = place(scale, halving);
            (w as u64).saturating_mul(h as u64) <= clear
        };
        let lowest = if last { least } else { scale / 2.0 };
        let mut held = scale;
        // For a box, only at its halvings: in the box's pixels over a
        // power of two, which a layout draws with no copy.
        while !snap && !cleared(held) && held * (15.0 / 16.0) >= lowest {
            held *= 15.0 / 16.0;
        }
        let outcome = if cleared(held) {
            let (pixels, onto) = place(held, halving);
            // Fitted in the box's device pixels as an image, so a root
            // with no viewBox fills it; inline, in its CSS px, so such a
            // root is a user unit to a CSS px at any scale. The fitted box
            // is stretched onto the pixels either way.
            let fitted = if inline { at } else { onto };
            let mut left = given;
            let painted = td_svg_paint::paint_onto(
                &drawing,
                pixels,
                (fitted.0 as f32, fitted.1 as f32),
                term,
                &mut left,
                cancel,
            );
            let spent = given.saturating_sub(left);
            *work = work.saturating_sub(spent);
            mine = mine.saturating_sub(spent);
            painted.map(|picture| Painted {
                picture,
                natural,
                ratio_only,
                scale: onto.0 / at.0,
                short_of_room,
                object,
                blank: None,
            })
        } else {
            Err(td_svg_paint::Error::Work)
        };
        match outcome {
            Ok(painted) => return Ok(painted),
            Err(td_svg_paint::Error::Memory) if !last => {
                short_of_room = true;
                scale /= 2.0;
                halving = halving.saturating_mul(2);
            }
            Err(td_svg_paint::Error::Work) if !last => {
                scale /= 2.0;
                halving = halving.saturating_mul(2);
            }
            Err(refused) => {
                let ratio = resized.is_some();
                let stopped = ratio && cancel.load(Ordering::SeqCst);
                return match last_refusal(refused, stopped, ratio) {
                    Some(refused) => Err(Error::Paint(refused)),
                    // The box its ratio gave refused: its intrinsic size
                    // given, for its layout's own box.
                    None => Ok(Painted {
                        picture: empty(term)?,
                        natural,
                        ratio_only,
                        scale: asked,
                        short_of_room,
                        object: asked_object,
                        blank: Some(Blank::Measured),
                    }),
                };
            }
        }
    }
}

/// What a painting refused at its last attempt comes to: the painter's
/// own refusal, or, at the box its ratio gave, measured (`None`), unless
/// `stopped` since, as one stopped is never measured.
fn last_refusal(
    refused: td_svg_paint::Error,
    stopped: bool,
    ratio: bool,
) -> Option<td_svg_paint::Error> {
    match refused {
        td_svg_paint::Error::Cancelled => Some(refused),
        _ if ratio && stopped => Some(td_svg_paint::Error::Cancelled),
        _ if ratio => None,
        refused => Some(refused),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    pub(super) static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

    /// Limits as td-web's were written (its `fetch::MAX_DOCUMENT` and
    /// `memory::PICTURE_WORK`), which these tests need only be generous.
    pub(super) const LIMITS: Limits = Limits {
        body: 16 << 20,
        work: 200 << 20,
    };

    const AVIF: &[u8] = include_bytes!("../../td-avif/tests/fixtures/libaom-reduced.avif");

    const WEBP: &[u8] = include_bytes!("../../td-webp/tests/fixtures/palette.webp");

    /// A grey baseline JPEG 16384 pixels wide and 16 tall, every block
    /// flat: one-symbol Huffman tables, each block two zero bits.
    fn wide_jpeg() -> Vec<u8> {
        let mut out = vec![0xff, 0xd8];
        out.extend_from_slice(&[0xff, 0xdb, 0, 67, 0]);
        out.extend_from_slice(&[1; 64]);
        out.extend_from_slice(&[0xff, 0xc0, 0, 11, 8, 0, 16, 0x40, 0, 1, 1, 0x11, 0]);
        for class in [0x00, 0x10] {
            out.extend_from_slice(&[0xff, 0xc4, 0, 20, class, 1]);
            out.extend_from_slice(&[0; 15]);
            out.push(0);
        }
        out.extend_from_slice(&[0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0]);
        out.extend_from_slice(&[0; 1024]);
        out.extend_from_slice(&[0xff, 0xd9]);
        out
    }

    /// A JPEG too wide for td-pixels at its own size is decoded at a reduced
    /// scale and keeps its frame's size as its intrinsic size.
    #[test]
    fn a_reduced_jpeg_keeps_its_frames_size() {
        let body = wide_jpeg();
        let term = td_alloc::Budget::new(64 << 20).unwrap();
        let (picture, natural) = decode_inline(Format::Jpeg, &body, &term, LIMITS).unwrap();
        assert_eq!((picture.width, picture.height), (8192, 8));
        assert_eq!(natural, (16384, 16));
    }

    /// A JPEG past the caller's cap at its own size is planned at the
    /// largest of td-jpeg's scales within it, keeping its frame's size
    /// as its intrinsic size; past it at every scale, it is refused with
    /// the least scale's peak.
    #[test]
    fn a_jpeg_past_the_cap_is_planned_at_a_scale_within_it() {
        let body = include_bytes!("../../td-jpeg/tests/fixtures/progressive/420-base.jpg");
        let whole = plan(&UNLIMITED, Format::Jpeg, body, LIMITS).unwrap();
        assert!(matches!(whole.scale, td_jpeg::Scale::Full));
        let peak = work(&whole, body.len());
        let under = Limits {
            body: LIMITS.body,
            work: peak - 1,
        };
        let reduced = plan(&UNLIMITED, Format::Jpeg, body, under).unwrap();
        assert!(matches!(reduced.scale, td_jpeg::Scale::Half));
        assert!(work(&reduced, body.len()) < peak);
        let term = td_alloc::Budget::new(64 << 20).unwrap();
        let (picture, natural) = decode_inline(Format::Jpeg, body, &term, under).unwrap();
        assert_eq!(natural, (whole.width, whole.height));
        assert_eq!(
            (picture.width, picture.height),
            (
                td_jpeg::scaled(whole.width, td_jpeg::Scale::Half),
                td_jpeg::scaled(whole.height, td_jpeg::Scale::Half)
            )
        );
        let eighth = plan(
            &UNLIMITED,
            Format::Jpeg,
            body,
            Limits {
                body: LIMITS.body,
                work: usize::MAX,
            },
        )
        .map(|mut eighth| {
            eighth.scale = td_jpeg::Scale::Eighth;
            work(&eighth, body.len())
        })
        .unwrap();
        let least = Limits {
            body: LIMITS.body,
            work: eighth,
        };
        let at_least = plan(&UNLIMITED, Format::Jpeg, body, least).unwrap();
        assert!(matches!(at_least.scale, td_jpeg::Scale::Eighth));
        let none = Limits {
            body: LIMITS.body,
            work: eighth - 1,
        };
        assert!(matches!(
            plan(&UNLIMITED, Format::Jpeg, body, none),
            Err(Error::Work(Format::Jpeg, n)) if n == eighth
        ));

        // Past td-pixels' bounds at its own size and the cap at half, a JPEG
        // is planned at a quarter.
        let wide = wide_jpeg();
        let unbounded = Limits {
            body: LIMITS.body,
            work: usize::MAX,
        };
        let half = plan(&UNLIMITED, Format::Jpeg, &wide, unbounded).unwrap();
        assert!(matches!(half.scale, td_jpeg::Scale::Half));
        let below = Limits {
            body: LIMITS.body,
            work: work(&half, wide.len()) - 1,
        };
        let quarter = plan(&UNLIMITED, Format::Jpeg, &wide, below).unwrap();
        assert!(matches!(quarter.scale, td_jpeg::Scale::Quarter));
    }

    /// A non-interlaced PNG past the caller's cap whole is planned at the
    /// largest scale within it and decoded so, by td-png's reduced
    /// decode, keeping its frame's size as its intrinsic size; past it at
    /// every scale, refused with the least of its peaks. A screenshot of
    /// 2560x1440 within td-mail's 24 MiB is planned at half, where whole
    /// it is refused.
    #[test]
    fn a_png_past_the_cap_is_planned_at_a_scale_within_it() {
        let (w, h) = (600, 400);
        let mut x = 0x2545_f491u32;
        let rgb: Vec<u8> = (0..w * h * 3)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x & 0xff) as u8
            })
            .collect();
        let body = td_png::encode_rgb8(w, h, &rgb).unwrap();
        let unbounded = Limits {
            body: usize::MAX as u64,
            work: usize::MAX,
        };
        let whole = plan(&UNLIMITED, Format::Png, &body, unbounded).unwrap();
        assert!(matches!(whole.scale, td_jpeg::Scale::Full));
        let peak = work(&whole, body.len());
        let under = Limits {
            body: unbounded.body,
            work: peak - 1,
        };
        let reduced = plan(&UNLIMITED, Format::Png, &body, under).unwrap();
        assert!(matches!(reduced.scale, td_jpeg::Scale::Half));
        let term = td_alloc::Budget::new(64 << 20).unwrap();
        let (picture, natural) = decode_inline(Format::Png, &body, &term, under).unwrap();
        assert_eq!(natural, (w, h));
        assert_eq!((picture.width, picture.height), (w / 2, h / 2));

        let mut eighth = whole;
        eighth.scale = td_jpeg::Scale::Eighth;
        let least = work(&eighth, body.len());
        let none = Limits {
            body: unbounded.body,
            work: least - 1,
        };
        assert!(matches!(
            plan(&UNLIMITED, Format::Png, &body, none),
            Err(Error::Work(Format::Png, n)) if n == least
        ));

        let screen = td_png::encode_rgb8(2560, 1440, &[30, 30, 40].repeat(2560 * 1440)).unwrap();
        let mail = Limits {
            body: 8 << 20,
            work: 24 << 20,
        };
        let shot = plan(&UNLIMITED, Format::Png, &screen, mail).unwrap();
        assert!(matches!(shot.scale, td_jpeg::Scale::Half));
        let mut whole = shot;
        whole.scale = td_jpeg::Scale::Full;
        assert!(reckoned(&whole, screen.len()) > mail.work);

        // A PNG that hardly compresses, past a third of the term, which
        // three times its body (its stream once grown by doubling) passed
        // at every scale, is planned whole within it and decoded so.
        let (w, h) = (1600, 1700);
        let mut x = 0x9e37_79b9u32;
        let noise: Vec<u8> = (0..w * h * 3)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x & 0xff) as u8
            })
            .collect();
        let big = td_png::encode_rgb8(w, h, &noise).unwrap();
        assert!(3 * big.len() + MIB > mail.work && big.len() as u64 <= mail.body);
        let planned = plan(&UNLIMITED, Format::Png, &big, mail).unwrap();
        assert!(matches!(planned.scale, td_jpeg::Scale::Full));
        let term = td_alloc::Budget::new(24 << 20).unwrap();
        let (picture, natural) = decode_inline(Format::Png, &big, &term, mail).unwrap();
        assert_eq!(natural, (w, h));
        assert_eq!((picture.width, picture.height), (w, h));
    }

    /// A PNG whose header names `width` by `height`, interlaced or not,
    /// its body one pixel's: enough for a plan, which reads no further.
    fn png_claiming(width: u32, height: u32, interlaced: bool) -> Vec<u8> {
        let mut bytes = td_png::encode_rgb8(1, 1, &[0, 0, 0]).unwrap();
        bytes[16..20].copy_from_slice(&width.to_be_bytes());
        bytes[20..24].copy_from_slice(&height.to_be_bytes());
        bytes[28] = u8::from(interlaced);
        let crc = bytes[12..29].iter().fold(!0u32, |crc, &byte| {
            (0..8).fold(crc ^ u32::from(byte), |crc, _| {
                if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                }
            })
        });
        bytes[29..33].copy_from_slice(&(!crc).to_be_bytes());
        bytes
    }

    /// A PNG past td-pixels' axis is planned at the largest scale td-pixels
    /// holds, its size reduced by td-png's factor, not clamped by
    /// td-jpeg's axis bound; interlaced, it has no smaller size and is
    /// refused by its size.
    #[test]
    fn a_png_past_the_pixel_bounds_is_planned_smaller() {
        let unbounded = Limits {
            body: u64::MAX,
            work: usize::MAX,
        };
        let wide = png_claiming(20_000, 10, false);
        let planned = plan(&UNLIMITED, Format::Png, &wide, unbounded).unwrap();
        assert!(matches!(planned.scale, td_jpeg::Scale::Quarter));
        assert_eq!(decoded_axis(Format::Png, 20_000, planned.scale), 5000);
        assert!(td_jpeg::scaled(20_000, planned.scale) < 5000);
        let interlaced = png_claiming(9000, 10, true);
        assert!(matches!(
            plan(&UNLIMITED, Format::Png, &interlaced, unbounded),
            Err(Error::Size(Format::Png, 9000, 10))
        ));
    }

    /// The cap chooses among a PNG's reduced scales: between the half's
    /// peak and the quarter's, a quarter. Refused at every scale, the
    /// least peak is reported, though a small PNG's grows as its scale
    /// falls.
    #[test]
    fn a_pngs_scale_and_refusal_follow_its_peaks() {
        let flat = td_png::encode_rgb8(2000, 2000, &[5, 6, 7].repeat(2000 * 2000)).unwrap();
        let unbounded = Limits {
            body: u64::MAX,
            work: usize::MAX,
        };
        let whole = plan(&UNLIMITED, Format::Png, &flat, unbounded).unwrap();
        let at = |scale| {
            let mut plan = whole;
            plan.scale = scale;
            reckoned(&plan, flat.len())
        };
        let (half, quarter) = (at(td_jpeg::Scale::Half), at(td_jpeg::Scale::Quarter));
        assert!(quarter < half);
        let between = Limits {
            body: u64::MAX,
            work: half - 1,
        };
        let planned = plan(&UNLIMITED, Format::Png, &flat, between).unwrap();
        assert!(matches!(planned.scale, td_jpeg::Scale::Quarter));

        let small = td_png::encode_rgb8(100, 1, &[1; 300]).unwrap();
        let tight = Limits {
            body: u64::MAX,
            work: 1,
        };
        let whole = plan(&UNLIMITED, Format::Png, &small, unbounded).unwrap();
        let full = reckoned(&whole, small.len());
        let mut eighth = whole;
        eighth.scale = td_jpeg::Scale::Eighth;
        assert!(reckoned(&eighth, small.len()) > full);
        assert!(matches!(
            plan(&UNLIMITED, Format::Png, &small, tight),
            Err(Error::Work(Format::Png, n)) if n == full
        ));
    }

    const GIF: &[u8] = b"GIF89a\x02\0\x01\0\x80\0\0\0\0\0\xff\0\0\x21\xf9\x04\x01\0\0\0\0\x2c\0\0\0\0\x02\0\x01\0\0\x02\x02\x44\x0a\0\x3b";

    /// A picture with no smaller size, a GIF or an interlaced PNG, whose
    /// reckoned peak passes the caller's cap is refused at its plan,
    /// before any pixel; under the cap it is admitted, and its charge
    /// never passes the cap.
    #[test]
    fn a_picture_costlier_than_the_callers_cap_is_refused() {
        let png = include_bytes!("../../td-png/tests/fixtures/suite/rgb8-i.png").as_slice();
        for (format, body) in [(Format::Gif, GIF), (Format::Png, png)] {
            let peak = work(&plan(&UNLIMITED, format, body, LIMITS).unwrap(), body.len());
            let under = Limits {
                body: LIMITS.body,
                work: peak - 1,
            };
            let refused = plan(&UNLIMITED, format, body, under).unwrap_err();
            assert!(matches!(refused, Error::Work(f, n) if f == format && n == peak));
            // A cap refusal is the picture's, not a want of room a retry
            // or another page's freeing relieves.
            assert!(!refused.resources());
            assert!(matches!(
                decode_inline(
                    format,
                    body,
                    &td_alloc::Budget::new(64 << 20).unwrap(),
                    under
                ),
                Err(Error::Work(..))
            ));
            let at = Limits {
                body: LIMITS.body,
                work: peak,
            };
            let admitted = plan(&UNLIMITED, format, body, at).unwrap();
            assert_eq!(work(&admitted, body.len()), peak);
            assert!(work(&admitted, usize::MAX) <= peak);
        }
    }

    /// Only the root's refusal of the working charge is a want of room;
    /// a picture that cannot then be kept is out of resources.
    #[test]
    fn a_picture_not_kept_within_its_charge_is_out_of_resources() {
        let root = td_alloc::Budget::new(4096).unwrap();
        let (picture, _) = decoded(&UNLIMITED, Format::Gif, GIF, LIMITS).unwrap();
        let charge = root.charge(16).unwrap();
        let _full = root.charge(root.limit() - root.used()).unwrap();
        assert!(matches!(
            resident(picture, charge, 1024),
            Err(Error::Resources)
        ));
        assert!(matches!(
            decode_with_budget(Format::Gif, GIF, &root, LIMITS),
            Err(Error::Room)
        ));
    }

    #[test]
    fn decoded_pixels_keep_credit_and_all_refusals_return_scratch() {
        for (format, bytes) in [
            (
                Format::Png,
                include_bytes!("../../td-png/tests/fixtures/suite/rgb8.png").as_slice(),
            ),
            (
                Format::Jpeg,
                include_bytes!("../../td-jpeg/tests/fixtures/progressive/420-prog.jpg").as_slice(),
            ),
            (Format::Gif, GIF),
            (Format::Webp, WEBP),
            (Format::Avif, AVIF),
        ] {
            let mut succeeded = false;
            for after in 0..1024 {
                let root = td_alloc::Budget::with_reservation_limit(512 << 20, after).unwrap();
                let base = root.used();
                let result = decode_with_budget(format, bytes, &root, LIMITS);
                match result {
                    Ok(image) => {
                        assert!(root.used() >= base + image.bytes());
                        assert!(root.used() < base + LIMITS.work);
                        let blocked = root.charge(root.limit() - root.used()).unwrap();
                        assert!(matches!(
                            decode_with_budget(format, bytes, &root, LIMITS),
                            Err(Error::Room)
                        ));
                        drop(blocked);
                        assert!(image.fit(&UNLIMITED, 11, 9).is_some());
                        drop(image);
                        succeeded = true;
                    }
                    Err(error) => assert!(error.resources()),
                }
                assert_eq!(root.used(), base, "{format:?}, reservation {after}");
                if succeeded {
                    break;
                }
            }
            assert!(succeeded);
        }
    }

    #[test]
    fn reservations_follow_the_page_budget() {
        check_page_reservations(Format::Avif, AVIF);
        check_page_reservations(
            Format::Jpeg,
            include_bytes!("../../td-jpeg/tests/fixtures/progressive/420-prog.jpg"),
        );
        check_page_reservations(
            Format::Jpeg,
            include_bytes!("../../td-jpeg/tests/fixtures/progressive/420-base.jpg"),
        );
        check_page_reservations(Format::Gif, GIF);
        check_page_reservations(Format::Webp, WEBP);
        check_page_reservations(
            Format::Webp,
            include_bytes!("../../td-webp/tests/fixtures/gradient-alpha.webp"),
        );
        check_page_reservations(
            Format::Png,
            include_bytes!("../../td-png/tests/fixtures/suite/p4-i.png"),
        );
    }

    fn check_page_reservations(format: Format, bytes: &[u8]) {
        let expected = decode(format, bytes).unwrap().into_fitted();
        for inline in [false, true] {
            let mut succeeded = false;
            for after in 0..1024 {
                let term = td_alloc::Budget::with_reservation_limit(512 * MIB, after).unwrap();
                let base = term.used();
                let result = if inline {
                    decode_inline(format, bytes, &term, LIMITS).map(|(kept, _)| {
                        assert_eq!(*kept, expected);
                        assert!(kept.budget().ptr_eq(&term));
                        assert_eq!(term.used() - base, kept.bgra.capacity());
                    })
                } else {
                    decode_with_budget(format, bytes, &term, LIMITS).map(|kept| {
                        assert_eq!(
                            kept.fit(&UNLIMITED, kept.width(), kept.height()).as_ref(),
                            Some(&expected)
                        );
                        assert!(kept.budget().ptr_eq(&term));
                        assert!(term.used() - base >= kept.bytes());
                    })
                };
                assert_eq!(term.used(), base);
                if result.is_ok() {
                    assert!(after > 0);
                    succeeded = true;
                    break;
                }
                assert!(
                    matches!(result, Err(Error::Resources)),
                    "reservation {after}: {result:?}"
                );
            }
            assert!(succeeded);
        }
    }

    #[test]
    fn jpeg_marker_limit_keeps_its_read_error() {
        let mut bytes = vec![0xff, 0xd8];
        for _ in 0..=td_jpeg::MAX_SEGMENTS {
            bytes.extend_from_slice(&[0xff, 0xfe, 0, 2]);
        }
        let error = plan(&UNLIMITED, Format::Jpeg, &bytes, LIMITS).unwrap_err();
        assert!(matches!(
            error,
            Error::Read(Format::Jpeg, Cause::Jpeg(td_jpeg::Error::Limit))
        ));
        assert!(!error.resources());
    }

    #[test]
    fn avif_stream_limits_keep_the_read_error() {
        let mut boxes = AVIF.to_vec();
        for _ in 0..=td_avif::MAX_BOXES {
            boxes.extend_from_slice(b"\0\0\0\x08free");
        }
        let err = plan(&UNLIMITED, Format::Avif, &boxes, LIMITS).unwrap_err();
        assert!(matches!(
            err,
            Error::Read(Format::Avif, Cause::Avif(td_avif::Error::Limit))
        ));
        assert!(!err.resources());
    }

    #[test]
    fn gif_stream_limits_and_allocation_have_distinct_causes() {
        assert!(!Error::Decode(Format::Gif, Cause::Gif(td_gif::Error::Limit)).resources());
        assert!(Error::Decode(Format::Gif, Cause::Gif(td_gif::Error::Allocation)).resources());
    }

    #[test]
    fn webp_stream_limits_and_allocation_have_distinct_causes() {
        let mut bytes = WEBP.to_vec();
        for _ in 0..=td_webp::MAX_CHUNKS {
            bytes.extend_from_slice(b"JUNK\0\0\0\0");
        }
        let len = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&len.to_le_bytes());
        let error = decode(Format::Webp, &bytes).unwrap_err();
        assert!(matches!(
            error,
            Error::Decode(Format::Webp, Cause::Webp(td_webp::Error::Limit))
        ));
        assert!(!error.resources());
        assert!(Error::Decode(Format::Webp, Cause::Webp(td_webp::Error::Allocation)).resources());
    }

    #[test]
    fn gif_dimensions_and_encoded_bytes_are_checked_before_decode() {
        let mut bytes = GIF[..13].to_vec();
        bytes[6..8].copy_from_slice(&((MAX_PICTURE_AXIS + 1) as u16).to_le_bytes());
        assert!(decode(Format::Gif, &bytes)
            .unwrap_err()
            .to_string()
            .contains("too large to show"));
        let bytes = vec![0; LIMITS.body as usize + 1];
        for format in [
            Format::Png,
            Format::Jpeg,
            Format::Gif,
            Format::Webp,
            Format::Avif,
        ] {
            assert!(decode(format, &bytes)
                .unwrap_err()
                .to_string()
                .contains("too large to read"));
        }
        let mut truncated = GIF.to_vec();
        truncated.truncate(truncated.len() - 2);
        assert!(decode(Format::Gif, &truncated)
            .unwrap_err()
            .to_string()
            .contains("could not be decoded"));
    }

    #[test]
    fn progressive_jpeg_uses_the_existing_rgb_conversion() {
        let baseline = include_bytes!("../../td-jpeg/tests/fixtures/progressive/420-base.jpg");
        let progressive = include_bytes!("../../td-jpeg/tests/fixtures/progressive/420-prog.jpg");
        let expected = decode(Format::Jpeg, baseline).unwrap();
        let actual = decode(Format::Jpeg, progressive).unwrap();
        assert_eq!(
            actual.fit(&UNLIMITED, 35, 27),
            expected.fit(&UNLIMITED, 35, 27)
        );
    }

    /// Each format's working peak is reckoned as its largest phase, not
    /// their sum: pinned to the figure each decoder's stated layout
    /// gives, so that any term of it changed shows.
    #[test]
    fn each_estimate_is_its_decoders_largest_phase() {
        let estimate = |format, body: &[u8]| {
            work(&plan(&UNLIMITED, format, body, LIMITS).unwrap(), body.len())
        };
        let up = |n: usize, step: usize| n.div_ceil(step) * step;
        // A baseline frame holds no coefficients: its planes beside RGB,
        // or RGB beside RGBA.
        for (name, body, progressive) in [
            (
                "base",
                include_bytes!("../../td-jpeg/tests/fixtures/progressive/420-base.jpg").as_slice(),
                false,
            ),
            (
                "prog",
                include_bytes!("../../td-jpeg/tests/fixtures/progressive/420-prog.jpg").as_slice(),
                true,
            ),
        ] {
            let h = td_jpeg::header(&UNLIMITED, body).unwrap();
            assert_eq!(h.progressive, progressive, "{name}");
            let pixels = h.width * h.height;
            let planes = up(h.width, 32) * up(h.height, 32) * 3;
            let coefficients = if progressive { planes * 2 } else { 0 };
            let peak = (coefficients + planes)
                .max(planes + pixels * 3)
                .max(pixels * 7);
            assert_eq!(
                estimate(Format::Jpeg, body),
                peak + 9 * 128 * 1024 + 4096,
                "{name}"
            );
        }
        // A PNG: the stream, reserved once at its length, beside the
        // inflated rows; those rows beside RGBA and two rows.
        for (width, height) in [(7, 5), (300, 200)] {
            let body =
                td_png::encode_rgb8(width, height, &[9, 8, 7].repeat(width * height)).unwrap();
            let row = 1 + width * 3;
            let inflated = (height * row).next_power_of_two();
            let peak = (body.len() + inflated).max(inflated + width * height * 4 + row * 2);
            assert_eq!(estimate(Format::Png, &body), peak + MIB, "{width}x{height}");
        }
        // Reduced, a PNG's stream beside the window, two whole rows, a
        // row of sums and the reduced RGBA.
        let (width, height) = (300, 200);
        let body = td_png::encode_rgb8(width, height, &[9, 8, 7].repeat(width * height)).unwrap();
        let mut half = plan(&UNLIMITED, Format::Png, &body, LIMITS).unwrap();
        half.scale = td_jpeg::Scale::Half;
        let row = 1 + width * 3;
        let streaming = body.len() + (32 << 10) + row * 2 + 150 * 64 + 150 * 100 * 4;
        assert_eq!(work(&half, body.len()), streaming + MIB);
        // A body far longer than its rows, past its end: once it beside
        // the rows, its stream never held past the body's length.
        let mut body = td_png::encode_rgb8(7, 5, &[9, 8, 7].repeat(35)).unwrap();
        body.resize(body.len() + 100_000, 0);
        let inflated = (5 * (1 + 7 * 3) as usize).next_power_of_two();
        assert_eq!(estimate(Format::Png, &body), body.len() + inflated + MIB);
        let gif = td_gif::header(GIF).unwrap();
        assert_eq!(estimate(Format::Gif, GIF), gif.width * gif.height * 4 + MIB);
        let webp = td_webp::header(WEBP).unwrap();
        let (pixels, blocks) = (
            webp.width * webp.height,
            up(webp.width, 16) * up(webp.height, 16),
        );
        assert_eq!(
            estimate(Format::Webp, WEBP),
            (pixels * 8).max(blocks * 2 + pixels * 4) + pixels * 2 + 3 * MIB
        );
        let avif = td_avif::header(&UNLIMITED, AVIF).unwrap();
        let (pixels, blocks) = (
            avif.width * avif.height,
            up(avif.width, 64) * up(avif.height, 64),
        );
        assert_eq!(
            estimate(Format::Avif, AVIF),
            (AVIF.len() + blocks * 8).max(blocks * 3 + pixels * 4) + 4 * MIB
        );
    }

    #[test]
    fn avif_peak_includes_the_joined_coded_extent_length() {
        // Repeat the fixture's single 32-bit offset/length entry sixteen times.
        let mut body = AVIF.to_vec();
        let tag = |kind: &[u8; 4]| AVIF.windows(4).position(|bytes| bytes == kind).unwrap();
        let iloc = tag(b"iloc");
        let first = iloc + 18;
        let count = 16u16;
        let extra = 8 * usize::from(count - 1);
        for box_tag in [tag(b"meta"), iloc] {
            let size = &mut body[box_tag - 4..box_tag];
            let old = u32::from_be_bytes(size[..].try_into().unwrap());
            size.copy_from_slice(&(old + extra as u32).to_be_bytes());
        }
        body[first - 2..first].copy_from_slice(&count.to_be_bytes());
        let start = (tag(b"mdat") + 4 + extra) as u32;
        body[first..first + 4].copy_from_slice(&start.to_be_bytes());
        let entry = body[first..first + 8].to_vec();
        body.splice(first..first + 8, entry.repeat(usize::from(count)));
        let joined = td_avif::primary_image(&UNLIMITED, &body)
            .unwrap()
            .data
            .len();
        assert!(joined > body.len());
        let admitted = plan(&UNLIMITED, Format::Avif, &body, LIMITS).unwrap();
        let peak = joined + up(admitted.width, 64) * up(admitted.height, 64) * AVIF_FRAME + 4 * MIB;
        assert_eq!(work(&admitted, body.len()), peak);
        let tight = Limits {
            work: peak - 1,
            ..LIMITS
        };
        assert!(
            matches!(plan(&UNLIMITED, Format::Avif, &body, tight), Err(Error::Work(Format::Avif, wanted)) if wanted == peak)
        );
    }

    #[test]
    fn largest_supported_avif_peak_fits_the_browser_limit() {
        let mut plan = plan(&UNLIMITED, Format::Avif, AVIF, LIMITS).unwrap();
        (plan.width, plan.height) = (2113, 7939);
        plan.shape = Shape::Avif {
            coded: td_avif::MAX_INPUT_BYTES,
        };
        assert!(fits(plan.width, plan.height));
        assert_eq!(reckoned(&plan, 16 * MIB), (64 + 80 + 4) * MIB);
    }

    /// What `painted` gives: the picture or the refusal, the term's use
    /// before and after (after its picture is let go), and the work left.
    type Outcome = (Result<Painted, Error>, usize, usize, u64);

    /// `body` painted as an SVG picture at `scale`, each attempt within
    /// `each` units of `work`, under a term of `room` bytes.
    fn painted_within(body: &str, scale: f64, (each, work): (u64, u64), room: usize) -> Outcome {
        painted_total(body, scale, (each, work, u64::MAX), room)
    }

    /// `painted_within`, all its attempts within `total`.
    fn painted_total(
        body: &str,
        scale: f64,
        (each, work, total): (u64, u64, u64),
        room: usize,
    ) -> Outcome {
        let term = td_alloc::Budget::new(room).unwrap();
        let before = term.used();
        let mut work = work;
        let cancel = AtomicBool::new(false);
        let paint = Paint {
            scale,
            least: LEAST_SHARE,
            object: None,
            color: BLACK,
            inline: false,
            each,
            work: &mut work,
            reading: &mut { u64::MAX },
            cancel: &cancel,
            total,
            bytes: None,
            pixels: None,
        };
        let out = paint_inline(body.as_bytes(), &term, LIMITS, paint);
        let after = match &out {
            Ok(_) => before,
            Err(_) => term.used(),
        };
        (out, before, after, work)
    }

    /// `body` painted at `scale` within `work` units, under a term of
    /// `room` bytes, `cancel` set or not.
    fn painted(body: &str, scale: f64, work: u64, room: usize, cancel: bool) -> Outcome {
        if !cancel {
            return painted_within(body, scale, (work, work), room);
        }
        let term = td_alloc::Budget::new(room).unwrap();
        let before = term.used();
        let mut left = work;
        let stop = AtomicBool::new(true);
        let paint = Paint {
            scale,
            least: LEAST_SHARE,
            object: None,
            color: BLACK,
            inline: false,
            each: work,
            work: &mut left,
            reading: &mut { u64::MAX },
            cancel: &stop,
            total: u64::MAX,
            bytes: None,
            pixels: None,
        };
        let out = paint_inline(body.as_bytes(), &term, LIMITS, paint);
        let after = term.used();
        (out, before, after, left)
    }

    fn svg(root: &str, inner: &str) -> String {
        format!("<svg xmlns='http://www.w3.org/2000/svg' {root}>{inner}</svg>")
    }

    fn size(painted: &Painted) -> (usize, usize) {
        (painted.picture.width, painted.picture.height)
    }

    fn opaque(painted: &Painted) -> bool {
        painted.picture.bgra.chunks(4).all(|p| p[3] == 255)
    }

    fn alpha(picture: &Fitted, x: usize, y: usize) -> u8 {
        picture.bgra[(y * picture.width + x) * 4 + 3]
    }

    /// An SVG is known by its declared type alone: its markup, with an XML
    /// declaration or without, is never sniffed as one, and the raster
    /// paths refuse it.
    #[test]
    fn an_svg_is_declared_never_sniffed() {
        assert_eq!(Format::from_mime("image/svg+xml"), Some(Format::Svg));
        for body in [
            b"<svg xmlns='http://www.w3.org/2000/svg'/>".as_slice(),
            b"<?xml version='1.0'?><svg/>",
            b"\xef\xbb\xbf<svg/>",
        ] {
            assert_eq!(Format::sniff(body), None);
        }
        assert!(matches!(
            plan(&UNLIMITED, Format::Svg, b"<svg/>", LIMITS),
            Err(Error::Vector)
        ));
    }

    /// A declared SVG is read as an image and painted at its natural size
    /// times the scale; its drawing let go, so only its pixels stay
    /// charged.
    #[test]
    fn an_svg_is_painted_at_its_natural_size_times_the_scale() {
        let body = svg(
            "width='24' height='12' viewBox='0 0 2 1'",
            "<rect width='1' height='1' fill='red'/>",
        );
        let term = td_alloc::Budget::new(64 << 20).unwrap();
        let before = term.used();
        let cancel = AtomicBool::new(false);
        let mut work = 1 << 20;
        let shown = paint_inline(
            body.as_bytes(),
            &term,
            LIMITS,
            Paint {
                scale: 2.0,
                least: LEAST_SHARE,
                object: None,
                color: BLACK,
                inline: false,
                each: 1 << 20,
                work: &mut work,
                reading: &mut { u64::MAX },
                cancel: &cancel,
                total: u64::MAX,
                bytes: None,
                pixels: None,
            },
        )
        .unwrap();
        assert_eq!(size(&shown), (48, 24));
        assert_eq!((shown.natural, shown.scale), ((24.0, 12.0), 2.0));
        assert_eq!(shown.picture.bgra[..4], [0, 0, 255, 255]);
        assert_eq!(alpha(&shown.picture, 30, 12), 0);
        assert!(work < 1 << 20);
        assert_eq!(term.used() - before, 48 * 24 * 4);
        drop(shown);
        assert_eq!(term.used(), before);
        // A scale not positive and finite is 1.
        for scale in [f64::NAN, 0.0, -2.0, f64::INFINITY] {
            let (out, ..) = painted(&body, scale, 1 << 20, 64 << 20, false);
            let painted = out.unwrap();
            assert_eq!((size(&painted), painted.scale), ((24, 12), 1.0), "{scale}");
        }
    }

    /// With no viewBox, an SVG picture painted at three times its size is
    /// all of it scaled, not its own size in the corner.
    #[test]
    fn an_svg_with_no_view_box_is_scaled_whole() {
        let body = svg("width='10' height='10'", "<rect width='10' height='10'/>");
        let (out, ..) = painted(&body, 3.0, 1 << 20, 64 << 20, false);
        let painted = out.unwrap();
        assert_eq!(size(&painted), (30, 30));
        assert!(opaque(&painted));
    }

    /// Its natural size: width and height; one of them and the viewBox's
    /// ratio; the ratio alone, within 300 by 150 and marked so, laid by
    /// it; neither, 300 by 150, a percentage none; a missing one the
    /// default's. Past td-pixels' bounds it is painted smaller, as one, its
    /// natural size kept.
    #[test]
    fn an_svgs_natural_size_is_the_default_sizing_algorithms() {
        for (root, natural, pixels) in [
            (
                "width='40' height='30' viewBox='0 0 1 1'",
                (40.0, 30.0),
                (40, 30),
            ),
            ("width='60' viewBox='0 0 2 1'", (60.0, 30.0), (60, 30)),
            ("height='60' viewBox='0 0 2 1'", (120.0, 60.0), (120, 60)),
            ("viewBox='0 0 4 1'", (300.0, 75.0), (300, 75)),
            ("viewBox='0 0 1 1'", (150.0, 150.0), (150, 150)),
            ("", (300.0, 150.0), (300, 150)),
            ("width='50%' height='20%'", (300.0, 150.0), (300, 150)),
            ("width='60'", (60.0, 150.0), (60, 150)),
            (
                "width='40000' height='10'",
                (40000.0, 10.0),
                (MAX_PICTURE_AXIS, 3),
            ),
            (
                "width='10' height='40000'",
                (10.0, 40000.0),
                (3, MAX_PICTURE_AXIS),
            ),
            ("width='5000' height='5000'", (5000.0, 5000.0), (4096, 4096)),
        ] {
            let body = svg(root, "");
            let (out, ..) = painted(&body, 1.0, 1 << 26, 256 << 20, false);
            let painted = out.unwrap();
            assert_eq!(
                (painted.natural, size(&painted)),
                (natural, pixels),
                "{root}"
            );
            // A ratio alone is laid by it, not by the box it is painted in.
            assert_eq!(painted.ratio_only, root.starts_with("viewBox"), "{root}");
        }
        // Its scale is what it was painted at, held by td-pixels' bounds.
        let body = svg("width='40000' height='10'", "");
        let (out, ..) = painted(&body, 2.0, 1 << 26, 256 << 20, false);
        let scale = out.unwrap().scale;
        assert!(
            (scale - MAX_PICTURE_AXIS as f64 / 40000.0).abs() < 1e-9,
            "{scale}"
        );
    }

    /// `body` painted at `scale` for the box `object` within `work`, with
    /// room to spare.
    fn painted_for(body: &str, scale: f64, object: Option<(f64, f64)>, work: u64) -> Painted {
        let term = td_alloc::Budget::new(64 << 20).unwrap();
        let mut work = work;
        let paint = Paint {
            scale,
            least: LEAST_SHARE,
            object,
            color: BLACK,
            inline: false,
            each: work,
            work: &mut work,
            reading: &mut { u64::MAX },
            cancel: &AtomicBool::new(false),
            total: u64::MAX,
            bytes: None,
            pixels: None,
        };
        paint_inline(body.as_bytes(), &term, LIMITS, paint).unwrap()
    }

    /// Painted for a box, an SVG fills the box's device pixels, its
    /// natural size kept for its layout: a sized one laid larger is
    /// painted at the larger box, sharp; a missing or percentage side,
    /// and its percentages, are the box's, so a box-filling rect fills
    /// it and a centred circle is centred in it. A box not finite or
    /// negative is none; a zero one paints nothing.
    #[test]
    fn an_svg_is_painted_for_its_box() {
        let sized = svg("width='24' height='12'", "<rect width='24' height='12'/>");
        let painted = painted_for(&sized, 2.0, Some((96.0, 48.0)), 1 << 26);
        assert_eq!(size(&painted), (192, 96));
        assert_eq!((painted.natural, painted.scale), ((24.0, 12.0), 2.0));
        assert!(opaque(&painted));
        // Its share clearing 10000 of the box's 18432 pixels, not held
        // lower by sixteenths but halved: painted in the box's pixels over
        // 2, an odd side's rounded up, which a layout draws with no copy.
        let empty = svg("width='24' height='12'", "");
        let painted = painted_for(&empty, 2.0, Some((96.0, 48.0)), 20_000);
        assert_eq!(size(&painted), (96, 48));
        let painted = painted_for(&empty, 1.0, Some((101.0, 51.0)), 6_000);
        assert_eq!(size(&painted), (51, 26));
        // At its natural size, held to the pixels its share clears.
        let painted = painted_for(&empty, 8.0, None, 20_000);
        let (width, height) = size(&painted);
        assert!(
            width > 96 && width < 192 && width * height <= 10_000,
            "{width}x{height}"
        );
        let filled = svg("", "<rect width='100%' height='100%'/>");
        let painted = painted_for(&filled, 1.0, Some((40.0, 10.0)), 1 << 26);
        assert_eq!(size(&painted), (40, 10));
        assert!(opaque(&painted), "the rect fills the box");
        let dot = svg("", "<circle cx='50%' cy='50%' r='5'/>");
        let painted = painted_for(&dot, 1.0, Some((40.0, 10.0)), 1 << 26);
        assert_eq!(alpha(&painted.picture, 20, 5), 255);
        assert_eq!(alpha(&painted.picture, 5, 5), 0);
        for object in [
            Some((f64::NAN, 10.0)),
            Some((40.0, -1.0)),
            Some((-1.0, 10.0)),
            Some((f64::INFINITY, 10.0)),
            Some((10.0, f64::INFINITY)),
            None,
        ] {
            let painted = painted_for(&sized, 1.0, object, 1 << 26);
            assert_eq!(size(&painted), (24, 12), "{object:?}");
        }
        // A box with a zero side, or a picture of one, paints nothing; a
        // ratio alone stays one.
        let ratio = svg("viewBox='0 0 4 1'", "<rect width='4' height='1'/>");
        let zero = svg("width='0' height='10'", "");
        let flat = svg("width='10' height='0'", "");
        for (body, object) in [
            (&sized, (0.0, 10.0)),
            (&sized, (40.0, 0.0)),
            (&zero, (40.0, 10.0)),
            (&flat, (40.0, 10.0)),
            (&ratio, (0.0, 10.0)),
        ] {
            let painted = painted_for(body, 1.0, Some(object), 1 << 26);
            assert_eq!(size(&painted), (1, 1), "{body} {object:?}");
            assert_eq!(alpha(&painted.picture, 0, 0), 0);
            assert_eq!(painted.ratio_only, body == &ratio, "{body}");
        }
        // A box past td-svg's bound is held to it, the box painted the
        // one read: a circle 200 wide is lost in it.
        let circle = svg("", "<circle cx='150' cy='5' r='100'/>");
        let huge = painted_for(&circle, 1.0, Some((1e39, 10.0)), 1 << 26);
        let held = painted_for(&circle, 1.0, Some((5e8, 10.0)), 1 << 26);
        assert_eq!(size(&huge), size(&held));
        assert_eq!(huge.picture.bgra, held.picture.bgra);
        assert_eq!(alpha(&huge.picture, huge.picture.width / 2, 0), 0);
        let circle = svg("", "<circle cx='5' cy='150' r='100'/>");
        let huge = painted_for(&circle, 1.0, Some((10.0, 1e39)), 1 << 26);
        let held = painted_for(&circle, 1.0, Some((10.0, 5e8)), 1 << 26);
        assert_eq!(size(&huge), size(&held));
        assert_eq!(huge.picture.bgra, held.picture.bgra);
        assert_eq!(alpha(&huge.picture, 0, huge.picture.height / 2), 0);
    }

    /// A fractional or sub-pixel natural size is kept, its pixels each
    /// rounded up and the drawing stretched onto them, every pixel of a
    /// filled box painted; where rounding up passes td-pixels' bounds, down.
    #[test]
    fn a_fractional_natural_size_is_painted_whole() {
        for (root, natural, pixels) in [
            ("width='1.5' height='100'", (1.5, 100.0), (2, 100)),
            (
                "width='0.4' height='40'",
                (f64::from(0.4f32), 40.0),
                (1, 40),
            ),
            ("width='7.5' height='12'", (7.5, 12.0), (8, 12)),
            ("width='10' height='7.5'", (10.0, 7.5), (10, 8)),
            (
                "width='7.5' height='12' viewBox='1000 500 7.5 12'",
                (7.5, 12.0),
                (8, 12),
            ),
        ] {
            let body = svg(
                root,
                "<rect width='100%' height='100%'/><rect x='1000' y='500' width='7.5' height='12'/>",
            );
            let (out, ..) = painted(&body, 1.0, 1 << 24, 64 << 20, false);
            let painted = out.unwrap();
            assert_eq!(
                (painted.natural, size(&painted)),
                (natural, pixels),
                "{root}"
            );
            assert!(opaque(&painted), "{root}");
        }
        // Rounded up past td-pixels' pixel bound: down.
        let body = svg(
            "width='5000.3' height='4500.7'",
            "<rect width='100%' height='100%'/>",
        );
        let (out, ..) = painted(&body, 1.0, 1 << 27, 256 << 20, false);
        let painted = out.unwrap();
        let natural = (f64::from(5000.3f32), f64::from(4500.7f32));
        assert_eq!((painted.natural, size(&painted)), (natural, (4317, 3885)));
        assert!(opaque(&painted));
    }

    /// A zero width or height is a natural size of zero: nothing painted,
    /// no work spent, a picture of one clear pixel held.
    #[test]
    fn an_svg_of_a_zero_side_is_painted_empty() {
        for attempts in 0..=1 {
            let term = td_alloc::Budget::with_reservation_limit(4096, attempts).unwrap();
            match empty(&term) {
                Ok(image) => {
                    assert_eq!(attempts, 1);
                    assert_eq!(image.bgra, [0; 4]);
                }
                Err(error) => {
                    assert_eq!(attempts, 0);
                    assert!(matches!(error, Error::Resources));
                }
            };
            assert_eq!(term.used(), td_alloc::Budget::metadata_bytes());
        }
        for (root, natural) in [
            ("width='0' height='10'", (0.0, 10.0)),
            ("height='0'", (300.0, 0.0)),
            ("width='0' viewBox='0 0 2 1'", (0.0, 0.0)),
        ] {
            let body = svg(root, "<rect width='10' height='10'/>");
            let (out, _, _, left) = painted(&body, 2.0, 1 << 20, 64 << 20, false);
            let painted = out.unwrap();
            assert_eq!(painted.natural, natural, "{root}");
            assert_eq!(size(&painted), (1, 1));
            assert_eq!(painted.picture.bgra[..], [0, 0, 0, 0]);
            assert_eq!(left, 1 << 20, "{root}");
        }
    }

    /// An attempt refused for its work or room is painted again at half
    /// the scale, from what is left of the work, down to `LEAST_SHARE` of
    /// the scale asked; its natural size kept. Past that, refused.
    #[test]
    fn a_costly_svg_is_painted_at_a_lower_scale() {
        let costly = svg(
            "width='64' height='64'",
            &"<rect width='64' height='64' fill-opacity='0.5'/>".repeat(40),
        );
        // Each attempt within 300,000 units: at scale 4 and 2 refused.
        let (out, before, after, left) = painted_within(&costly, 4.0, (300_000, 1 << 30), 64 << 20);
        let painted = out.unwrap();
        assert_eq!((size(&painted), painted.scale), ((64, 64), 1.0));
        assert!(!painted.short_of_room);
        assert_eq!(painted.natural, (64.0, 64.0));
        assert!((1 << 30) - left > 600_000, "{left}");
        assert_eq!(after, before);
        // Asked at 16, it would need a sixteenth: refused, charges back.
        let (out, before, after, _) = painted_within(&costly, 16.0, (300_000, 1 << 30), 64 << 20);
        assert!(matches!(out, Err(Error::Paint(td_svg_paint::Error::Work))));
        assert_eq!(after, before);
        // Refused for its room, a layer as large again, at scale 2: at 1.
        let layered = svg(
            "width='1024' height='1024'",
            "<g opacity='0.5'><rect width='1024' height='1024'/>\
             <rect width='512' height='1024' fill='red'/></g>",
        );
        let (out, ..) = painted_within(&layered, 2.0, (1 << 26, 1 << 30), 24 << 20);
        let painted = out.unwrap();
        assert_eq!((size(&painted), painted.scale), ((1024, 1024), 1.0));
        // Told it came out lower for its room, which its work does not.
        assert!(painted.short_of_room);
        let (out, ..) = painted_within(&layered, 1.0, (1 << 26, 1 << 30), 24 << 20);
        assert!(!out.unwrap().short_of_room);
    }

    /// What one painting of `body` at `scale` spends, unbounded.
    fn cost(body: &str, scale: f64) -> u64 {
        let (out, _, _, left) = painted_within(body, scale, (u64::MAX, u64::MAX), 64 << 20);
        assert!(out.is_ok());
        u64::MAX - left
    }

    /// Asked at 8, painted at its least, 1: each attempt within what
    /// scale 1 costs, the attempts at 8, 4 and 2 refused.
    #[test]
    fn a_costly_svg_is_painted_at_its_least_share() {
        let costly = svg(
            "width='64' height='64'",
            &"<rect width='64' height='64' fill-opacity='0.5'/>".repeat(40),
        );
        let one = cost(&costly, 1.0);
        assert!(cost(&costly, 2.0) > one);
        let (out, ..) = painted_within(&costly, 8.0, (one, u64::MAX), 64 << 20);
        let painted = out.unwrap();
        assert_eq!((size(&painted), painted.scale), ((64, 64), 1.0));
        let (out, ..) = painted_within(&costly, 8.0, (one - 1, u64::MAX), 64 << 20);
        assert!(out.is_err());
    }

    /// Painted again, its halvings go no lower than `Paint::least` of the
    /// scale asked: asked at 8 with work for scale 1 alone, a least of an
    /// eighth paints it at 1, a half or a quarter refuses it. A least
    /// below `LEAST_SHARE` is held to it, one past 1 is 1, and one not a
    /// number is 1: a single attempt.
    #[test]
    fn an_svg_painted_again_goes_no_lower_than_its_least() {
        let costly = svg(
            "width='64' height='64'",
            &"<rect width='64' height='64' fill-opacity='0.5'/>".repeat(40),
        );
        let one = cost(&costly, 1.0);
        let at = |scale: f64, least: f64, each: u64| {
            let term = td_alloc::Budget::new(64 << 20).unwrap();
            let mut work = u64::MAX;
            let paint = Paint {
                scale,
                least,
                object: None,
                color: BLACK,
                inline: false,
                each,
                work: &mut work,
                reading: &mut { u64::MAX },
                cancel: &AtomicBool::new(false),
                total: u64::MAX,
                bytes: None,
                pixels: None,
            };
            paint_inline(costly.as_bytes(), &term, LIMITS, paint).map(|painted| painted.scale)
        };
        assert_eq!(at(8.0, LEAST_SHARE, one).unwrap(), 1.0);
        assert_eq!(at(8.0, 0.0, one).unwrap(), 1.0);
        assert!(at(8.0, 0.5, one).is_err());
        assert!(at(8.0, 0.25, one).is_err());
        assert!(at(8.0, f64::NAN, one).is_err());
        assert!(at(1.0, 2.0, one - 1).is_err());
        assert_eq!(at(1.0, f64::NAN, one).unwrap(), 1.0);
        // A least below `LEAST_SHARE` is held to it: asked at 8 with work
        // for scale a half, refused at 1, not painted at a half.
        let half = cost(&costly, 0.5);
        assert!(half < one);
        assert_eq!(at(4.0, LEAST_SHARE, half).unwrap(), 0.5);
        assert!(at(8.0, 0.0, half).is_err());
        assert!(at(8.0, LEAST_SHARE / 2.0, half).is_err());
    }

    /// A box's side within a millionth of a whole pixel at the scale, as a
    /// laid box's device pixels over the scale come back, is painted in
    /// exactly that pixel count, not one more; past it, rounded up.
    #[test]
    fn a_box_of_whole_pixels_is_painted_in_them() {
        let filled = svg("", "<rect width='100%' height='100%'/>");
        let painted = painted_for(&filled, 3.0, Some((1001.0 / 3.0, 10.0)), 1 << 26);
        assert_eq!(size(&painted), (1001, 30));
        let painted = painted_for(&filled, 1.0, Some((40.000_000_1, 10.0)), 1 << 26);
        assert_eq!(size(&painted), (40, 10));
        let painted = painted_for(&filled, 1.0, Some((40.001, 10.0)), 1 << 26);
        assert_eq!(size(&painted), (41, 10));
    }

    /// With less left than its full scale costs, an attempt that may be
    /// halved after is lent half of what is left, so it is painted at a
    /// lower scale, not refused having spent it all.
    #[test]
    fn a_nearly_spent_page_has_it_painted_lower() {
        let costly = svg(
            "width='64' height='64'",
            &"<rect width='64' height='64' fill-opacity='0.5' stroke='red'/>".repeat(40),
        );
        let full = cost(&costly, 2.0);
        let (out, _, _, left) = painted_within(&costly, 2.0, (u64::MAX, full - 1), 64 << 20);
        let painted = out.unwrap();
        assert!(painted.scale < 2.0, "{}", painted.scale);
        assert_eq!(painted.natural, (64.0, 64.0));
        assert!(left < full);
        // The last attempt, at its least, is lent all that is left.
        let body = svg("width='64' height='64'", "");
        let (out, _, _, left) = painted_within(&body, 1.0, (64, 64), 64 << 20);
        let painted = out.unwrap();
        assert_eq!((size(&painted), painted.scale), ((8, 8), 0.125));
        assert_eq!(left, 0);
    }

    /// All its attempts spend at most `Paint::total`: a picture too costly
    /// at every scale stops there, and leaves the rest for another.
    #[test]
    fn a_picture_spends_at_most_its_total() {
        let hostile = svg(
            "width='512' height='512'",
            &"<rect width='512' height='512' fill-opacity='0.5'/>".repeat(200),
        );
        let total = 4 << 20;
        let work = 8 << 20;
        let (out, _, _, left) = painted_total(&hostile, 2.0, (u64::MAX, work, total), 64 << 20);
        assert!(out.is_err());
        let spent = work - left;
        assert!(spent <= total && spent > total / 2, "{spent}");
        let mid = svg("width='64' height='64'", "<circle cx='32' cy='32' r='30'/>");
        let (out, ..) = painted_total(&mid, 2.0, (u64::MAX, left, total), 64 << 20);
        assert_eq!(size(&out.unwrap()), (128, 128));
    }

    /// An attempt is first held to the pixels its share of the work pays
    /// to clear: painted at once at the most it may be, not refused at
    /// size and halved.
    #[test]
    fn the_first_attempt_is_held_to_what_its_work_clears() {
        let body = svg("width='64' height='64'", "");
        // Lent half of 1000, as it may be halved after: 22 by 22.
        let (out, _, _, left) = painted_within(&body, 1.0, (1000, 1000), 64 << 20);
        let painted = out.unwrap();
        assert_eq!(size(&painted), (22, 22));
        assert_eq!(left, 1000 - 484);
        // Held no lower than where the next attempt begins: at 730 the
        // first is past its range, and the second, from a half, is 18 by
        // 18 where shrinking on from 1 would be 19.
        let (out, _, _, left) = painted_within(&body, 1.0, (730, 730), 64 << 20);
        assert_eq!(size(&out.unwrap()), (18, 18));
        assert_eq!(left, 730 - 324);
        // With too little for its least share, refused unpainted.
        let (out, _, _, left) = painted_within(&body, 1.0, (10, 10), 64 << 20);
        assert!(matches!(out, Err(Error::Paint(td_svg_paint::Error::Work))));
        assert_eq!(left, 10);
    }

    /// The last attempt is held no lower than its least share: an empty
    /// 640 px picture at scale 1 needs 80 by 80 there, 6400 units.
    #[test]
    fn the_last_attempt_is_held_to_its_least_share() {
        let body = svg("width='640' height='640'", "");
        let (out, _, _, left) = painted_within(&body, 1.0, (6000, 6000), 64 << 20);
        assert!(matches!(out, Err(Error::Paint(td_svg_paint::Error::Work))));
        assert_eq!(left, 6000);
        let (out, _, _, left) = painted_within(&body, 1.0, (6400, 6400), 64 << 20);
        assert_eq!(size(&out.unwrap()), (80, 80));
        assert_eq!(left, 0);
    }

    #[test]
    fn outgoing_picture_extensions_use_canonical_media_types() {
        for (extension, media, format) in [
            ("AVIF", "image/avif", Format::Avif),
            ("Gif", "image/gif", Format::Gif),
            ("jpeg", "image/jpeg", Format::Jpeg),
            ("JpG", "image/jpeg", Format::Jpeg),
            ("png", "image/png", Format::Png),
            ("svg", "image/svg+xml", Format::Svg),
            ("WebP", "image/webp", Format::Webp),
        ] {
            assert_eq!(media_for_extension(extension), Some(media));
            assert_eq!(Format::from_mime(media), Some(format));
        }
        for other in ["", "png ", ".jpeg", "photo.avif", "xml", "svgz", "heic"] {
            assert_eq!(media_for_extension(other), None);
        }
    }

    /// A raster is sniffed whatever its type but XML's; an SVG is only
    /// what is declared one, whatever its bytes, and markup declared
    /// anything else, XML or a raster's type or none, is no picture.
    #[test]
    fn a_picture_is_sniffed_whatever_its_type_but_xml_and_svg_is_declared() {
        let png = b"\x89PNG\r\n\x1a\nrest";
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'/>";
        assert_eq!(declared_format(Some("image/jpeg"), png), Some(Format::Png));
        assert_eq!(declared_format(Some("text/plain"), png), Some(Format::Png));
        assert_eq!(declared_format(None, png), Some(Format::Png));
        assert_eq!(declared_format(Some("Text/XML; charset=utf-8"), png), None);
        assert_eq!(declared_format(Some("application/xml"), png), None);
        assert_eq!(declared_format(Some("application/xhtml+xml"), png), None);
        assert_eq!(
            declared_format(Some(" image/svg+xml "), png),
            Some(Format::Svg)
        );
        assert_eq!(
            declared_format(Some("Image/SVG+XML; charset=utf-8"), svg),
            Some(Format::Svg)
        );
        for kind in [
            None,
            Some("text/xml"),
            Some("application/xml"),
            Some("image/png"),
            Some("text/plain"),
        ] {
            assert_eq!(declared_format(kind, svg), None, "{kind:?}");
        }
    }

    /// A picture painted for a box makes its last attempt at the last
    /// halving at or above its least, held as `Paint::least` is: with
    /// work for that attempt's pixels alone, it comes there.
    #[test]
    fn the_last_halving_is_the_least_attempts() {
        for (least, halving) in [
            (1.0, 1),
            (0.69, 1),
            (0.5, 2),
            (0.49, 2),
            (0.3, 2),
            (0.25, 4),
            (0.125, 8),
            (0.01, 8),
            (f64::NAN, 1),
        ] {
            assert_eq!(last_halving(least), halving, "{least}");
        }
        let body = svg("width='10' height='5'", "");
        for least in [1.0, 0.69, 0.3, 0.2] {
            let halving = last_halving(least);
            let pixels = (101usize.div_ceil(halving), 51usize.div_ceil(halving));
            let work = (pixels.0 * pixels.1) as u64 * td_svg_paint::PIXEL_WORK;
            let term = td_alloc::Budget::new(64 << 20).unwrap();
            let mut left = work;
            let paint = Paint {
                scale: 1.0,
                least,
                object: Some((101.0, 51.0)),
                color: BLACK,
                inline: false,
                each: work,
                work: &mut left,
                reading: &mut { u64::MAX },
                cancel: &AtomicBool::new(false),
                total: u64::MAX,
                bytes: None,
                pixels: None,
            };
            let painted = paint_inline(body.as_bytes(), &term, LIMITS, paint).unwrap();
            assert_eq!(size(&painted), pixels, "{least}");
            // A unit less is refused.
            let mut left = work - 1;
            let paint = Paint {
                scale: 1.0,
                least,
                object: Some((101.0, 51.0)),
                color: BLACK,
                inline: false,
                each: work,
                work: &mut left,
                reading: &mut { u64::MAX },
                cancel: &AtomicBool::new(false),
                total: u64::MAX,
                bytes: None,
                pixels: None,
            };
            assert!(
                paint_inline(body.as_bytes(), &term, LIMITS, paint).is_err(),
                "{least}"
            );
        }
    }

    /// Refused for its work, its room, its body, its text or a cancel:
    /// every charge given back, and only the room a want of resources, the
    /// reading's among them.
    #[test]
    fn a_refused_svg_returns_every_charge() {
        let body = svg("width='64' height='64'", "<circle cx='32' cy='32' r='30'/>");
        let (out, before, after, _) = painted(&body, 1.0, 10, 64 << 20, false);
        let refused = out.err().unwrap();
        assert!(matches!(refused, Error::Paint(td_svg_paint::Error::Work)));
        assert!(!refused.resources());
        assert_eq!(after, before);
        let (out, before, after, _) = painted(&body, 1.0, 1 << 22, 64 << 10, false);
        let refused = out.err().unwrap();
        assert!(matches!(refused, Error::Paint(_)), "{refused:?}");
        assert!(refused.resources(), "{refused:?}");
        assert_eq!(after, before);
        // Out of room to read it.
        let (out, before, after, _) = painted(&body, 1.0, 1 << 22, 2 << 10, false);
        let refused = out.err().unwrap();
        assert!(matches!(refused, Error::Svg(_)), "{refused:?}");
        assert!(refused.resources(), "{refused:?}");
        assert_eq!(after, before);
        let (out, before, after, _) = painted(&body, 1.0, 1 << 22, 64 << 20, true);
        assert!(matches!(
            out,
            Err(Error::Paint(td_svg_paint::Error::Cancelled))
        ));
        assert_eq!(after, before);
        let term = td_alloc::Budget::new(1 << 20).unwrap();
        let cancel = AtomicBool::new(false);
        let short = Limits {
            body: 10,
            work: LIMITS.work,
        };
        let refusal = |body: &[u8], limits: Limits| {
            let mut work = 1 << 20;
            let paint = Paint {
                scale: 1.0,
                least: LEAST_SHARE,
                object: None,
                color: BLACK,
                inline: false,
                each: 1 << 20,
                work: &mut work,
                reading: &mut { u64::MAX },
                cancel: &cancel,
                total: u64::MAX,
                bytes: None,
                pixels: None,
            };
            paint_inline(body, &term, limits, paint).err().unwrap()
        };
        assert!(matches!(
            refusal(body.as_bytes(), short),
            Error::Input(Format::Svg)
        ));
        assert!(matches!(refusal(b"<svg>\xff</svg>", LIMITS), Error::Text));
        assert!(matches!(
            refusal(b"<html/>", LIMITS),
            Error::Svg(td_svg::Error::NotSvg)
        ));
    }

    /// An SVG is read within the td-svg work it is given, at most
    /// td-svg's own `MAX_WORK`, and charged what reading it spent; one
    /// past it is refused and charged all it was given, as it spent it;
    /// with none, it is refused unread, nothing charged.
    #[test]
    fn an_svg_is_read_within_its_reading_work() {
        let body = "<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'>\
                    <rect width='4' height='4' fill='blue'/></svg>";
        let read = |left: u64| {
            let term = td_alloc::Budget::new(16 << 20).unwrap();
            let mut reading = left;
            let paint = Paint {
                scale: 1.0,
                least: LEAST_SHARE,
                object: None,
                color: BLACK,
                inline: false,
                each: u64::MAX,
                work: &mut { u64::MAX },
                reading: &mut reading,
                cancel: &AtomicBool::new(false),
                total: u64::MAX,
                bytes: None,
                pixels: None,
            };
            let painted = paint_inline(body.as_bytes(), &term, LIMITS, paint);
            (painted.map(drop), reading)
        };
        let (painted, left) = read(1 << 20);
        assert!(painted.is_ok());
        let spent = (1 << 20) - left;
        assert!(spent >= body.len() as u64 && spent < 4096, "{spent}");
        // Past what it is given: refused, all of it charged.
        let (painted, left) = read(spent - 1);
        assert!(matches!(
            painted,
            Err(Error::Svg(td_svg::Error::Limit(td_svg::Limit::Work)))
        ));
        assert_eq!(left, 0);
        // Given more than td-svg's own bound, held to it: one that would
        // spend more is refused at it, charged no more.
        let (painted, left) = read(u64::MAX);
        assert!(painted.is_ok());
        assert_eq!(left, u64::MAX - spent);
        let mut stepped = format!("<defs><g id='l0'>{}</g>", "<!>".repeat(1300));
        for n in 1..=3 {
            let uses = format!("<use href='#l{}'/>", n - 1).repeat(24);
            stepped.push_str(&format!("<g id='l{n}'>{uses}</g>"));
        }
        let stepped = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'>\
             {stepped}</defs><use href='#l3'/></svg>"
        );
        let term = td_alloc::Budget::new(16 << 20).unwrap();
        let mut reading = u64::MAX;
        let paint = Paint {
            scale: 1.0,
            least: LEAST_SHARE,
            object: None,
            color: BLACK,
            inline: false,
            each: u64::MAX,
            work: &mut { u64::MAX },
            reading: &mut reading,
            cancel: &AtomicBool::new(false),
            total: u64::MAX,
            bytes: None,
            pixels: None,
        };
        assert!(matches!(
            paint_inline(stepped.as_bytes(), &term, LIMITS, paint),
            Err(Error::Svg(td_svg::Error::Limit(td_svg::Limit::Work)))
        ));
        assert_eq!(reading, u64::MAX - td_svg::MAX_WORK);
        let (painted, left) = read(0);
        assert!(matches!(
            painted,
            Err(Error::Svg(td_svg::Error::Limit(td_svg::Limit::Work)))
        ));
        assert_eq!(left, 0);
    }

    /// A body td-svg refuses for anything but its work is charged only
    /// the work reading it spent, not all it was given: little for one
    /// refused near its start, and what it read for one refused after
    /// reading much.
    #[test]
    fn a_refused_svg_is_charged_the_work_it_spent() {
        let refused = |body: &str| {
            let term = td_alloc::Budget::new(16 << 20).unwrap();
            let mut reading = td_svg::MAX_WORK;
            let paint = Paint {
                scale: 1.0,
                least: LEAST_SHARE,
                object: None,
                color: BLACK,
                inline: false,
                each: u64::MAX,
                work: &mut { u64::MAX },
                reading: &mut reading,
                cancel: &AtomicBool::new(false),
                total: u64::MAX,
                bytes: None,
                pixels: None,
            };
            let error = paint_inline(body.as_bytes(), &term, LIMITS, paint).err();
            (error, td_svg::MAX_WORK - reading)
        };
        let not_svg = format!("<html><p>{}</p></html>", "x".repeat(4000));
        let (error, spent) = refused(&not_svg);
        assert!(matches!(error, Some(Error::Svg(td_svg::Error::NotSvg))));
        assert!(
            spent >= not_svg.len() as u64 && spent < 4 * not_svg.len() as u64,
            "{spent}"
        );
        let ops = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'>{}</svg>",
            "<rect width='1' height='1'/>".repeat(td_svg::MAX_OPS + 1)
        );
        let (error, spent) = refused(&ops);
        assert!(matches!(
            error,
            Some(Error::Svg(td_svg::Error::Limit(td_svg::Limit::Ops)))
        ));
        let term = td_alloc::Budget::new(16 << 20).unwrap();
        let read = td_svg::parse_spent(&ops, &term, td_svg::Options::default()).1;
        assert_eq!(spent, read);
        assert!(
            spent > ops.len() as u64 && spent < td_svg::MAX_WORK / 2,
            "{spent}"
        );
    }

    /// The picture is a closed document: what it names in another, an
    /// `<image>`, a `<use>`, a paint's `url()`, a sheet's `@import` or
    /// font, is nothing, painted as without it, though the fragment it
    /// names is here; a clip's leaves its element unclipped. td-picture
    /// is given no fetcher, and td-svg resolves only `#id`.
    #[test]
    fn an_svg_picture_names_no_other_document() {
        // Each fragment named elsewhere is here too, so a reference read
        // as this document's would draw.
        let plain = "<defs><rect id='r' width='16' height='16' fill='red'/>\
                     <linearGradient id='g'><stop stop-color='lime'/></linearGradient>\
                     <clipPath id='c'><rect width='2' height='2'/></clipPath></defs>\
                     <rect x='4' y='4' width='8' height='8' fill='blue'/>";
        let draw = |extra: &str| {
            let body = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' \
                 width='16' height='16'>{extra}{plain}</svg>"
            );
            let (out, ..) = painted(&body, 1.0, 1 << 22, 64 << 20, false);
            out.unwrap().picture.bgra.to_vec()
        };
        let alone = draw("");
        for extra in [
            "<image href='https://example.org/a.png' width='16' height='16'/>",
            "<image xlink:href='https://example.org/a.png' width='16' height='16'/>",
            "<use href='https://example.org/b.svg#r'/>",
            "<use xlink:href='b.svg#r'/>",
            "<rect width='16' height='16' fill='url(https://example.org/g.svg#g)'/>",
            "<style>@import url(https://example.org/s.css); rect { fill: blue }</style>",
            "<style>@font-face { src: url(https://example.org/f.woff) }</style>",
        ] {
            assert_eq!(draw(extra), alone, "{extra}");
        }
        // A clip naming another document clips nothing.
        assert_eq!(
            draw("<rect width='16' height='16' clip-path='url(c.svg#c)'/>"),
            draw("<rect width='16' height='16'/>")
        );
    }

    #[test]
    fn same_slot_pictures_are_identified_by_generation() {
        use crate::inline::{Inline, Set, Shown};
        use td_alloc::{Budget, BudgetShared, BudgetVec};
        use td_html::document::{
            mutable::{Fuel, MutableDocument},
            Namespace,
        };
        let term = Budget::new(4 << 20).unwrap();
        let doc = td_html::document::parse("<img>").unwrap();
        let old = doc
            .nodes()
            .find(|(_, n)| n.element().is_some_and(|e| e.name.as_str() == "img"))
            .unwrap()
            .0;
        let mut live = MutableDocument::new(doc, Default::default()).unwrap();
        live.free(old).unwrap();
        let new = live
            .create_element("img", Namespace::Html, &mut Fuel::new(10000))
            .unwrap();
        assert_eq!(old.index(), new.index());
        let mut shown = BudgetVec::new(&term).unwrap();
        let mut add = |n| {
            let image = Inline::new(empty(&term).unwrap(), (1, 1), None);
            let id = image.serial();
            shown
                .try_push(Shown::new(n, BudgetShared::new(&term, image).unwrap()))
                .unwrap();
            id
        };
        let fresh = add(new);
        let stale = add(old);
        let set = Set::new(shown, &term, 1000).unwrap();
        assert_eq!(set.get(old).unwrap().serial(), stale);
        assert_eq!(set.get(new).unwrap().serial(), fresh);
        let size = Inline::new(empty(&term).unwrap(), (42, 20), None).natural_size();
        let mut sizes = BudgetVec::new(&term).unwrap();
        sizes.try_push((old, size.at(2.))).unwrap();
        let distant = Set::new(BudgetVec::new(&term).unwrap(), &term, 1000)
            .unwrap()
            .with_sizes(sizes);
        assert!(distant.get(old).is_none());
        assert!(distant.intrinsic(new).is_none());
        let got = distant.intrinsic(old).unwrap();
        assert_eq!((got.width, got.height), (Some(21 * 64), Some(10 * 64)));
        assert_eq!(got.ratio, Some((42, 20)));
        assert_eq!(size.at(1.5).intrinsic().width, Some(28 * 64));

        let mut sizes = BudgetVec::new(&term).unwrap();
        sizes.try_push((new, size)).unwrap();
        let current = set.with_sizes(sizes);
        assert_eq!(current.intrinsic(new).unwrap().width, Some(64));
    }

    /// `body` painted at scale 1 for `object`, if any, with `color`,
    /// inline or not.
    fn drawn(body: &str, color: [u8; 4], inline: bool, object: Option<(f64, f64)>) -> Painted {
        drawn_at(body, (color, inline), object, 1.0, 1 << 22)
    }

    /// `body` painted at `scale` for `object`, each attempt spending at
    /// most `each`.
    fn drawn_at(
        body: &str,
        (color, inline): ([u8; 4], bool),
        object: Option<(f64, f64)>,
        scale: f64,
        each: u64,
    ) -> Painted {
        let term = td_alloc::Budget::new(64 << 20).unwrap();
        let cancel = AtomicBool::new(false);
        let paint = Paint {
            scale,
            least: LEAST_SHARE,
            object,
            color,
            inline,
            each,
            work: &mut { 1 << 22 },
            reading: &mut { u64::MAX },
            cancel: &cancel,
            total: u64::MAX,
            bytes: None,
            pixels: None,
        };
        paint_inline(body.as_bytes(), &term, LIMITS, paint).unwrap()
    }

    #[test]
    fn a_label_face_is_confined_to_inline_drawings() {
        static FACE: td_svg::LabelFace = [[0xff; 16]; 95];
        let body = svg(
            "width='8' height='16'",
            "<rect width='8' height='16' fill='white'/><text y='13' fill='blue'>A</text>",
        );
        for (inline, expected) in [(true, [255, 0, 0, 255]), (false, [255; 4])] {
            let term = td_alloc::Budget::new(48 << 20).unwrap();
            let paint = Paint {
                scale: 1.,
                least: LEAST_SHARE,
                object: None,
                color: BLACK,
                inline,
                each: 1 << 22,
                work: &mut { 1 << 22 },
                reading: &mut { u64::MAX },
                cancel: &AtomicBool::new(false),
                total: u64::MAX,
                bytes: None,
                pixels: None,
            };
            let drawn =
                paint_inline_with_context(body.as_bytes(), &term, LIMITS, paint, None, Some(&FACE))
                    .unwrap();
            assert_eq!(drawn.picture.bgra[..4], expected);
        }
    }

    /// `currentColor` is the color it is painted with, each channel and
    /// its alpha: black for a picture, a box's own for a drawing.
    #[test]
    fn current_color_is_the_color_painted_with() {
        let body = svg(
            "width='4' height='4'",
            "<rect width='4' height='4' fill='currentColor'/>",
        );
        let black = drawn(&body, BLACK, false, None);
        assert_eq!(black.picture.bgra[..4], [0, 0, 0, 255]);
        // Premultiplied BGRA: each channel times 128/255, rounded.
        let own = drawn(&body, [200, 100, 50, 128], true, None);
        assert_eq!(own.picture.bgra[..4], [25, 50, 100, 128]);
    }

    /// A root with no viewBox, painted for a larger box: as a picture it
    /// is fitted to the box, as one of its width and height; inline it
    /// is at its own size in CSS px in the box's corner, the rest left
    /// clear, at whatever scale it is painted: asked, or one a refused
    /// attempt halved it to.
    #[test]
    fn an_inline_root_with_no_view_box_keeps_its_own_size() {
        let body = svg(
            "width='4' height='4'",
            "<rect width='4' height='4' fill='blue'/>",
        );
        let fitted = drawn(&body, BLACK, false, Some((8.0, 8.0)));
        let cornered = drawn(&body, BLACK, true, Some((8.0, 8.0)));
        assert_eq!((size(&fitted), size(&cornered)), ((8, 8), (8, 8)));
        assert_eq!(fitted.natural, cornered.natural);
        assert_eq!(alpha(&fitted.picture, 1, 1), 255);
        assert_eq!(alpha(&fitted.picture, 6, 6), 255);
        assert_eq!(alpha(&cornered.picture, 1, 1), 255);
        assert_eq!(alpha(&cornered.picture, 3, 3), 255);
        assert_eq!(alpha(&cornered.picture, 4, 4), 0);
        assert_eq!(alpha(&cornered.picture, 6, 6), 0);
        // Twice the scale: its own box, 4 CSS px, is all 8 pixels.
        let double = drawn_at(&body, (BLACK, true), Some((4.0, 4.0)), 2.0, 1 << 22);
        assert_eq!((size(&double), double.scale), ((8, 8), 2.0));
        assert_eq!(alpha(&double.picture, 7, 7), 255);
        // Half: of an 8-px box's 4 pixels, its 4 CSS px are 2.
        let half = drawn_at(&body, (BLACK, true), Some((8.0, 8.0)), 0.5, 1 << 22);
        assert_eq!((size(&half), half.scale), ((4, 4), 0.5));
        assert_eq!(alpha(&half.picture, 1, 1), 255);
        assert_eq!(alpha(&half.picture, 2, 2), 0);
        assert_eq!(alpha(&half.picture, 3, 3), 0);
        // Asked at 1, refused for its work (166 units; 80 at half) and
        // halved: as at half.
        let halved = drawn_at(&body, (BLACK, true), Some((8.0, 8.0)), 1.0, 100);
        assert_eq!((size(&halved), halved.scale), ((4, 4), 0.5));
        assert_eq!(alpha(&halved.picture, 1, 1), 255);
        assert_eq!(alpha(&halved.picture, 2, 2), 0);
        assert_eq!(halved.picture.bgra, half.picture.bgra);
    }

    /// Inline into a box, the box is the root's viewport: a `100%` rect
    /// fills a 20 px box though the root says 10, and a root saying 0 is
    /// painted, its size only layout's. As a picture a 0 is nothing.
    #[test]
    fn an_inline_roots_viewport_is_its_box() {
        let full = "<rect width='100%' height='100%' fill='blue'/>";
        let ten = drawn(
            &svg("width='10' height='10'", full),
            BLACK,
            true,
            Some((20.0, 20.0)),
        );
        assert_eq!(size(&ten), (20, 20));
        assert_eq!(alpha(&ten.picture, 15, 15), 255);
        assert_eq!(ten.natural, (10.0, 10.0));
        let zero = svg("width='0' height='10'", full);
        let inline = drawn(&zero, BLACK, true, Some((20.0, 20.0)));
        assert_eq!(size(&inline), (20, 20));
        assert_eq!(alpha(&inline.picture, 15, 15), 255);
        let picture = drawn(&zero, BLACK, false, Some((20.0, 20.0)));
        assert_eq!((size(&picture), alpha(&picture.picture, 0, 0)), ((1, 1), 0));
    }

    /// Read again at the box its ratio gives, a drawing's two readings
    /// share one `MAX_SVG_WORK` and read its bytes again from `bytes`:
    /// one whose first reading took over half that work is measured, a
    /// clear pixel and its ratio for the box asked, no more spent than
    /// that work; with its bytes left but one short, measured too.
    #[test]
    fn a_drawing_read_again_shares_one_reading_and_reads_its_bytes_again() {
        let rules = "rect{fill:blue}".repeat(180);
        let rects = "<rect width='1' height='1'/>".repeat(3000);
        let heavy = svg(
            "viewBox='0 0 10 10'",
            &format!("<style media='(min-width: 1px)'>{rules}</style>{rects}"),
        );
        let options = td_svg::Options {
            object: Some((40.0, 40.0)),
            max_work: MAX_SVG_WORK,
            ..td_svg::Options::default()
        };
        let term = td_alloc::Budget::new(64 << 20).unwrap();
        let (one, spent) = td_svg::parse_spent(&heavy, &term, options);
        assert!(
            one.is_ok() && spent > MAX_SVG_WORK / 2 && spent < MAX_SVG_WORK,
            "{spent} {:?}",
            one.as_ref().err()
        );
        let light = svg(
            "viewBox='0 0 10 5'",
            "<style media='(min-width: 1px)'>rect{fill:blue}</style>\
             <rect width='100%' height='100%'/>",
        );
        let paint = |body: &str, bytes: u64| {
            let mut reading = u64::MAX;
            let mut bytes = bytes;
            let cancel = AtomicBool::new(false);
            let paint = Paint {
                scale: 1.0,
                least: LEAST_SHARE,
                object: Some((40.0, 0.0)),
                color: BLACK,
                inline: true,
                each: 1 << 22,
                work: &mut { 1 << 22 },
                reading: &mut reading,
                cancel: &cancel,
                total: 1 << 22,
                bytes: Some(&mut bytes),
                pixels: None,
            };
            let painted = paint_inline(body.as_bytes(), &term, LIMITS, paint).unwrap();
            (size(&painted), painted.object, u64::MAX - reading, bytes)
        };
        let (pixels, object, spent, _) = paint(&heavy, u64::MAX);
        assert_eq!((pixels, object), ((1, 1), Some((40.0, 0.0))));
        assert!(spent <= MAX_SVG_WORK, "{spent}");
        let length = light.len() as u64;
        assert_eq!(paint(&light, length).0, (40, 20));
        assert_eq!(paint(&light, length).3, 0);
        let (pixels, object, ..) = paint(&light, length - 1);
        assert_eq!((pixels, object), ((1, 1), Some((40.0, 0.0))));
    }

    /// `body` painted inline at scale 1 into `object` within `reading` of
    /// td-svg's work and `bytes` to read it again, stopped if `cancel`:
    /// what comes, the work left to read and the bytes left.
    fn inline_into(
        body: &str,
        object: (f64, f64),
        (reading, bytes): (u64, Option<u64>),
        cancel: bool,
    ) -> (Result<Painted, Error>, u64, Option<u64>) {
        inline_with(body, object, (reading, bytes), cancel, 1 << 22)
    }

    /// `inline_into` with `work` to paint it.
    fn inline_with(
        body: &str,
        object: (f64, f64),
        (reading, bytes): (u64, Option<u64>),
        cancel: bool,
        work: u64,
    ) -> (Result<Painted, Error>, u64, Option<u64>) {
        let term = td_alloc::Budget::new(64 << 20).unwrap();
        let mut reading = reading;
        let mut bytes = bytes;
        let cancel = AtomicBool::new(cancel);
        let paint = Paint {
            scale: 1.0,
            least: LEAST_SHARE,
            object: Some(object),
            color: BLACK,
            inline: true,
            each: 1 << 22,
            work: &mut { work },
            reading: &mut reading,
            cancel: &cancel,
            total: 1 << 22,
            bytes: bytes.as_mut(),
            pixels: None,
        };
        let out = paint_inline(body.as_bytes(), &term, LIMITS, paint);
        (out, reading, bytes)
    }

    /// An image of a zero natural side is empty at any box, never to be
    /// painted again; a drawing, or an image painted for a box of no
    /// area, is measured for the box it will be laid in.
    #[test]
    fn an_image_of_no_natural_side_is_empty_at_any_box() {
        let zero = svg("width='0' height='10'", "<rect width='10' height='10'/>");
        let sized = svg("width='10' height='10'", "<rect width='10' height='10'/>");
        let blank = |body: &str, inline: bool, object| drawn(body, BLACK, inline, object).blank;
        use super::Blank::{Empty, Measured};
        assert_eq!(blank(&zero, false, None), Some(Empty));
        assert_eq!(blank(&zero, false, Some((40.0, 20.0))), Some(Empty));
        assert_eq!(blank(&sized, false, Some((0.0, 20.0))), Some(Measured));
        assert_eq!(blank(&sized, false, None), None);
        assert_eq!(blank(&zero, true, Some((0.0, 0.0))), Some(Measured));
    }

    /// A refusal at the last attempt is the painter's own, though the
    /// painting was stopped meanwhile: an image refused its room stays
    /// refused for its resources. Only one that would be measured, at
    /// the box its ratio gave, is stopped instead.
    #[test]
    fn a_painters_own_refusal_is_kept_though_stopped_meanwhile() {
        use td_svg_paint::Error::{Cancelled, Memory, Work};
        assert_eq!(last_refusal(Memory, true, false), Some(Memory));
        assert!(Error::Paint(Memory).resources());
        assert_eq!(last_refusal(Work, true, false), Some(Work));
        assert_eq!(last_refusal(Work, true, true), Some(Cancelled));
        assert_eq!(last_refusal(Memory, false, true), None);
        assert_eq!(last_refusal(Cancelled, false, true), Some(Cancelled));
        assert_eq!(last_refusal(Cancelled, false, false), Some(Cancelled));
    }

    /// A painting at the box its ratio gives, stopped, is stopped: not
    /// measured, as a refused one is; so with no work, which reaches no
    /// painter to see it, for one it would read again with no bytes, for
    /// a box of no area, and at its own box with no work.
    #[test]
    fn a_ratio_painting_stopped_is_stopped_not_measured() {
        let body = svg("viewBox='0 0 10 5'", "<rect width='10' height='5'/>");
        let media = svg(
            "viewBox='0 0 10 5'",
            "<style media='(min-width: 1px)'>rect{fill:blue}</style><rect width='10' height='5'/>",
        );
        for (body, object, work) in [
            (&body, (40.0, 0.0), 1 << 22),
            (&body, (40.0, 0.0), 0),
            (&media, (40.0, 0.0), 1 << 22),
            // A box of no area, a clear pixel with no painting.
            (&body, (0.0, 0.0), 1 << 22),
            // Its own box, with no work to reach a painter.
            (&body, (40.0, 20.0), 0),
        ] {
            let (out, ..) = inline_with(body, object, (u64::MAX, None), true, work);
            assert!(
                matches!(out, Err(Error::Paint(td_svg_paint::Error::Cancelled))),
                "{object:?} {work} {:?}",
                out.map(|painted| painted.blank)
            );
        }
        let (out, ..) = inline_into(&body, (40.0, 0.0), (u64::MAX, None), false);
        assert_eq!(out.map(|painted| size(&painted)).ok(), Some((40, 20)));
    }

    /// A reading again whose work left cannot pay td-svg's first charge,
    /// the markup's length, takes none of its bytes: it is measured, the
    /// bytes kept for another; with that work, it reads.
    #[test]
    fn a_reading_again_the_work_cannot_begin_takes_no_bytes() {
        let body = svg(
            "viewBox='0 0 10 5'",
            "<style media='(min-width: 1px)'>rect{fill:blue}</style>\
             <rect width='100%' height='100%'/>",
        );
        let length = body.len() as u64;
        // Its first reading's work, measured with no bytes to read again.
        let (out, left, _) = inline_into(&body, (40.0, 0.0), (u64::MAX, None), false);
        assert_eq!(out.unwrap().blank, Some(Blank::Measured));
        let first = u64::MAX - left;
        let (out, _, bytes) = inline_into(
            &body,
            (40.0, 0.0),
            (first + length - 1, Some(length)),
            false,
        );
        let out = out.unwrap();
        assert_eq!(
            (out.blank.is_some(), out.object, bytes),
            (true, Some((40.0, 0.0)), Some(length))
        );
        let (out, _, bytes) = inline_into(&body, (40.0, 0.0), (u64::MAX, Some(length)), false);
        let out = out.unwrap();
        assert_eq!(
            (size(&out), out.blank.is_some(), bytes),
            ((40, 20), false, Some(0))
        );
    }

    /// Inline in a box with one zero side, a width alone before its ratio
    /// came, a drawing is read and painted at the box its ratio gives,
    /// and says so; in one with no area, or with no ratio, it is a clear
    /// pixel, read for the box asked. As an image it is the box asked.
    #[test]
    fn an_inline_box_with_one_zero_side_is_given_it_by_its_ratio() {
        let full = "<rect width='100%' height='100%' fill='blue'/>";
        let wide = svg("viewBox='0 0 10 5'", full);
        let by_width = drawn(&wide, BLACK, true, Some((40.0, 0.0)));
        assert_eq!(size(&by_width), (40, 20));
        assert_eq!(alpha(&by_width.picture, 35, 15), 255);
        assert_eq!(by_width.object, Some((40.0, 20.0)));
        let by_height = drawn(&wide, BLACK, true, Some((0.0, 10.0)));
        assert_eq!(
            (size(&by_height), by_height.object),
            ((20, 10), Some((20.0, 10.0)))
        );
        let none = drawn(&wide, BLACK, true, Some((0.0, 0.0)));
        assert_eq!((size(&none), none.object), ((1, 1), Some((0.0, 0.0))));
        let flat = drawn(
            &svg("width='10' height='0'", full),
            BLACK,
            true,
            Some((40.0, 0.0)),
        );
        assert_eq!((size(&flat), flat.object), ((1, 1), Some((40.0, 0.0))));
        let image = drawn(&wide, BLACK, false, Some((40.0, 0.0)));
        assert_eq!((size(&image), image.object), ((1, 1), Some((40.0, 0.0))));
    }
}
