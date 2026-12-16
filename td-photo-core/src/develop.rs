//! Development: the superpixel demosaic that makes level 1 from a decoded
//! frame, the full-resolution bilinear demosaic export runs in row bands,
//! the separable area/bilinear resampler, the per-pixel pipeline (white
//! balance and clip, exposure, camera matrix, transfer) and the
//! orientation step. Row bands are pulled from one shared queue by the
//! caller and the scoped threads it could start, so a thread the system
//! refuses costs parallelism and never the result; buffers are sized once
//! per call under `image::MAX_AXIS` and `image::MAX_IMAGE_PIXELS`. Nothing
//! here reads a file, the environment or a clock.

use crate::image::IMAGE_RESERVATIONS;
use core::fmt;
use td_std::prelude::*;

use crate::color::{apply, CameraColor, Matrix, Transfer, LUMA};
use crate::image::{Rgb8, MAX_AXIS, MAX_IMAGE_PIXELS};
use crate::look::Look;
use crate::nef::{Cfa, Channel, Crop, Decoded, MAX_RAW_SAMPLES};

/// The most threads any step spreads over.
pub const MAX_THREADS: usize = 16;

/// Level-0 CFA frames the window holds in memory at once: the current
/// photo and its prefetched neighbours, evicted least-recently-shown
/// first. A budget the tests pin, not enforced in this pure module.
pub const RAW_CACHE_BYTES: usize = 512 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The crop does not lie inside the frame.
    Crop,
    /// A buffer does not match its axes, or an axis is zero or past the
    /// ceiling.
    Size,
    /// White is not above black.
    Levels,
    /// A part of the frame asked for clarity without the whole frame's
    /// base map.
    Clarity,
    /// A part of the frame asked for lighting without the whole frame's
    /// lighting map.
    Lighting,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Crop => "crop lies outside the frame",
            Self::Size => "image buffer does not match its axes or exceeds the ceiling",
            Self::Levels => "white level is not above black",
            Self::Clarity => "clarity needs the whole frame's base map",
            Self::Lighting => "lighting needs the whole frame's base map",
        })
    }
}

impl core::error::Error for Error {}

/// Level 1: camera-native linear RGB, black-subtracted and scaled so the
/// white level is 65535, one pixel per 2x2 quad of the crop from
/// `superpixel`, or one per photosite of a region from `bilinear`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Level1 {
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<u16>,
}

/// Level 2: level 1 resampled to the canvas and oriented, interleaved
/// linear `f32` per channel, camera-native and un-balanced. The only
/// `f32` image buffer the pipeline retains; the display pixels (level 3)
/// are made from it per exposure and look edit without touching it. The
/// resampler's middle pass and the orient hold transient `f32` buffers.
#[derive(Clone, Debug, PartialEq)]
pub struct Level2 {
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<f32>,
}

fn thread_count(requested: usize, rows: usize) -> usize {
    requested.clamp(1, MAX_THREADS).min(rows.max(1))
}

/// Rows per band: a few bands per thread so a slow one is shared out.
fn band_rows(rows: usize, threads: usize) -> usize {
    rows.div_ceil(threads.saturating_mul(4).max(1)).max(1)
}

/// Execute every item exactly once and finish all work before returning.
/// Keep the native single-precision lighting and exposure operations in
/// the adapter so rendering uses the same pixel math as the live preview.
pub trait Runner {
    fn bands<T: Send>(items: Vec<T>, threads: usize, work: impl Fn(T) + Sync);
    fn log2(value: f32) -> f32;
    fn exp2(value: f32) -> f32;
    fn exp(value: f32) -> f32;
    fn gain(stops: f32) -> f32;
}

/// Each 2x2 quad of `crop` becomes one pixel: the red and blue samples as
/// they are, the two greens averaged, all through the black/white scale.
pub fn superpixel<R: Runner>(
    decoded: &Decoded,
    cfa: Cfa,
    crop: Crop,
    black: u16,
    white: u16,
    threads: usize,
) -> Result<Level1, Error> {
    let source = Source {
        decoded,
        cfa,
        crop,
        black,
        white,
    };
    source.check()?;
    let scale = source.scale();
    let out_w = crop.width / 2;
    let out_h = crop.height / 2;
    let mut rgb = vec![0u16; out_w * out_h * 3];
    let threads = thread_count(threads, out_h);
    let band = band_rows(out_h, threads);
    let width = decoded.width;
    let samples = &decoded.samples;
    let scale = &scale;
    let items: Vec<(usize, &mut [u16])> = rgb.chunks_mut(band * out_w * 3).enumerate().collect();
    R::bands(items, threads, |(band_index, chunk)| {
        let first_row = band_index * band;
        for (r, out_row) in chunk.chunks_exact_mut(out_w * 3).enumerate() {
            let y0 = crop.top + 2 * (first_row + r);
            let y1 = y0 + 1;
            let start0 = y0 * width + crop.left;
            let start1 = y1 * width + crop.left;
            let (Some(row0), Some(row1)) = (
                samples.get(start0..start0 + crop.width),
                samples.get(start1..start1 + crop.width),
            ) else {
                continue;
            };
            let channels = [
                cfa.at(crop.left, y0),
                cfa.at(crop.left + 1, y0),
                cfa.at(crop.left, y1),
                cfa.at(crop.left + 1, y1),
            ];
            for ((out_px, &[t0, t1]), &[b0, b1]) in out_row
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(row0.as_chunks::<2>().0.iter())
                .zip(row1.as_chunks::<2>().0.iter())
            {
                let mut red = 0u32;
                let mut green = 0u32;
                let mut blue = 0u32;
                for (channel, value) in channels.iter().zip([t0, t1, b0, b1]) {
                    match channel {
                        Channel::Red => red = u32::from(value),
                        Channel::Green => green += u32::from(value),
                        Channel::Blue => blue = u32::from(value),
                    }
                }
                let look = |v: u32| scale.get(v as usize).copied().unwrap_or(u16::MAX);
                *out_px = [look(red), look(green / 2), look(blue)];
            }
        }
    });
    Ok(Level1 {
        width: out_w,
        height: out_h,
        rgb,
    })
}

/// A decoded frame with the facts the demosaics read it by: the CFA
/// layout, the sensor crop, and the black and white levels. Borrowed, so
/// the window's cached level 0 is read in place.
#[derive(Clone, Copy, Debug)]
pub struct Source<'a> {
    pub decoded: &'a Decoded,
    pub cfa: Cfa,
    pub crop: Crop,
    pub black: u16,
    pub white: u16,
}

impl Source<'_> {
    /// The raw ceilings `nef` applies to a parsed frame, applied again
    /// since `Decoded`'s fields are public; the crop within the frame; and
    /// the levels' order.
    fn check(&self) -> Result<(), Error> {
        let d = self.decoded;
        if !axis_ok(d.width)
            || !axis_ok(d.height)
            || d.width
                .checked_mul(d.height)
                .is_none_or(|n| n != d.samples.len() || n > MAX_RAW_SAMPLES)
        {
            return Err(Error::Size);
        }
        if !self.crop.fits(d.width, d.height) {
            return Err(Error::Crop);
        }
        if self.white <= self.black {
            return Err(Error::Levels);
        }
        Ok(())
    }

    /// Black subtraction and scaling to 65535 at the white level, as a
    /// table over every sample value. Guarded on its own, though every
    /// caller checks first, since the fields are public.
    fn scale(&self) -> Vec<u16> {
        let range = u32::from(self.white.saturating_sub(self.black)).max(1);
        (0..=u16::MAX)
            .map(|s| {
                let v = u32::from(s.saturating_sub(self.black)) * 65535 / range;
                v.min(65535) as u16
            })
            .collect()
    }
}

/// A rectangle of the sensor crop, in the crop's own coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub left: usize,
    pub top: usize,
    pub width: usize,
    pub height: usize,
}

impl Region {
    fn fits(self, width: usize, height: usize) -> bool {
        self.width != 0
            && self.height != 0
            && self
                .left
                .checked_add(self.width)
                .is_some_and(|right| right <= width)
            && self
                .top
                .checked_add(self.height)
                .is_some_and(|bottom| bottom <= height)
    }
}

/// The full-resolution bilinear demosaic of `region`: every photosite
/// becomes one pixel, its own channel the sample as it is and each other
/// channel the mean, rounded, of the neighbours of that channel in the
/// 3x3 around it (on a Bayer grid the four axial neighbours or the four
/// diagonals at a red or blue site, a facing pair at a green one); a
/// neighbour past the crop's edge is left out of the mean, so an edge
/// pixel averages the neighbours it has. Black-subtracted and scaled
/// like `superpixel`, so its output is a level 1 at full resolution.
/// Export runs it band by band from level 0, so no whole-frame RGB buffer
/// is ever held.
pub fn bilinear<R: Runner>(
    source: &Source<'_>,
    region: Region,
    threads: usize,
) -> Result<Level1, Error> {
    source.check()?;
    let crop = source.crop;
    if !region.fits(crop.width, crop.height) {
        return Err(Error::Crop);
    }
    if !pixels_ok(region.width, region.height) {
        return Err(Error::Size);
    }
    let scale = source.scale();
    let (out_w, out_h) = (region.width, region.height);
    let mut rgb = vec![0u16; out_w * out_h * 3];
    let threads = thread_count(threads, out_h);
    let band = band_rows(out_h, threads);
    let width = source.decoded.width;
    let samples = &source.decoded.samples;
    let cfa = source.cfa;
    let scale = &scale;
    // Absolute sensor bounds of the crop, exclusive: a neighbour outside
    // them is not in the mean.
    let (x_end, y_end) = (crop.left + crop.width, crop.top + crop.height);
    let items: Vec<(usize, &mut [u16])> = rgb.chunks_mut(band * out_w * 3).enumerate().collect();
    R::bands(items, threads, |(band_index, chunk)| {
        let first_row = band_index * band;
        for (r, out_row) in chunk.chunks_exact_mut(out_w * 3).enumerate() {
            let ay = crop.top + region.top + first_row + r;
            let ys = (ay.saturating_sub(1)..=ay + 1).filter(|&y| y >= crop.top && y < y_end);
            for (c, out_px) in out_row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let ax = crop.left + region.left + c;
                let own = cfa.at(ax, ay);
                // Sum and count of the neighbours by channel, red, green,
                // blue.
                let mut acc = [(0u32, 0u32); 3];
                for ny in ys.clone() {
                    for nx in
                        (ax.saturating_sub(1)..=ax + 1).filter(|&x| x >= crop.left && x < x_end)
                    {
                        if nx == ax && ny == ay {
                            continue;
                        }
                        let value = samples.get(ny * width + nx).copied().unwrap_or(0);
                        if let Some((sum, count)) = acc.get_mut(cfa.at(nx, ny) as usize) {
                            *sum += u32::from(value);
                            *count += 1;
                        }
                    }
                }
                let centre = samples.get(ay * width + ax).copied().unwrap_or(0);
                let mut px = [0u16; 3];
                for ((channel, slot), &(sum, count)) in px.iter_mut().enumerate().zip(acc.iter()) {
                    let raw = if channel == own as usize {
                        u32::from(centre)
                    } else {
                        (sum + count / 2).checked_div(count).unwrap_or(0)
                    };
                    *slot = scale.get(raw as usize).copied().unwrap_or(u16::MAX);
                }
                *out_px = px;
            }
        }
    });
    Ok(Level1 {
        width: out_w,
        height: out_h,
        rgb,
    })
}

/// The geometry of one export: the region of the sensor crop the user
/// crop selects (the whole crop without one) and the oriented output's
/// axes. `export_band` develops the output a band of rows at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Export {
    pub region: Region,
    pub width: usize,
    pub height: usize,
    pub orientation: u16,
}

impl Export {
    /// A multiple of the encoder block row, bounded independently of
    /// the height of the oriented source. Only the tail can be shorter.
    pub fn bands(&self) -> impl Iterator<Item = (usize, usize)> {
        const ROWS: usize = 64;
        let height = self.height;
        (0..height)
            .step_by(ROWS)
            .map(move |first| (first, ROWS.min(height - first)))
    }
}

/// Plans an export of `source` at full resolution: the user crop's
/// fractions of the oriented frame mapped back through the orientation to
/// the sensor crop by the mapping `level2` applies to level 1 (the same
/// rounding at twice the scale, so the two agree to within level 1's
/// pixel). A degenerate crop is `Crop`.
pub fn export_geometry(
    source: &Source<'_>,
    crop: Option<[f32; 4]>,
    orientation: u16,
) -> Result<Export, Error> {
    source.check()?;
    let (w, h) = (source.crop.width, source.crop.height);
    if !pixels_ok(w, h) {
        return Err(Error::Size);
    }
    let region = match crop {
        None => Region {
            left: 0,
            top: 0,
            width: w,
            height: h,
        },
        Some(fractions) => {
            let (left, top, width, height) =
                source_rect(fractions, w, h, orientation).ok_or(Error::Crop)?;
            Region {
                left,
                top,
                width,
                height,
            }
        }
    };
    let (width, height) = if matches!(orientation, 6 | 8) {
        (region.height, region.width)
    } else {
        (region.width, region.height)
    };
    Ok(Export {
        region,
        width,
        height,
        orientation,
    })
}

/// The sensor region that becomes output rows `first..first + rows` of
/// the oriented image: the band's rows themselves upright, the mirrored
/// rows turned half way round, and a run of columns for a quarter turn,
/// the inverse of `oriented3`'s per-pixel map applied to a band. `None`
/// when the band does not lie within the export's region (its fields are
/// public, so an `Export` is not trusted to be consistent).
fn band_region(export: &Export, first: usize, rows: usize) -> Option<Region> {
    let r = export.region;
    // The offset of the band from the far edge, for the turned cases.
    let from_end = |extent: usize| extent.checked_sub(first)?.checked_sub(rows);
    Some(match export.orientation {
        3 => Region {
            left: r.left,
            top: r.top.checked_add(from_end(r.height)?)?,
            width: r.width,
            height: rows,
        },
        6 => Region {
            left: r.left.checked_add(first)?,
            top: r.top,
            width: rows,
            height: r.height,
        },
        8 => Region {
            left: r.left.checked_add(from_end(r.width)?)?,
            top: r.top,
            width: rows,
            height: r.height,
        },
        _ => Region {
            left: r.left,
            top: r.top.checked_add(first)?,
            width: r.width,
            height: rows,
        },
    })
}

/// Output rows `first..first + rows` of the export, developed from level
/// 0: the band's sensor region through the bilinear demosaic, oriented, then
/// the per-pixel pipeline at `params`. `rows` is clipped to the end, so
/// the last band may be short; a band that starts past the end, or of no
/// rows, is `Size`. The bands concatenate to the whole image whatever
/// their size, so peak memory is one band's, never the frame's.
// It composes the demosaic and level 3, so it carries both stages' inputs.
#[allow(clippy::too_many_arguments)]
pub fn export_band<R: Runner>(
    source: &Source<'_>,
    export: &Export,
    first: usize,
    rows: usize,
    wb: [f32; 3],
    color: &CameraColor,
    transfer: &Transfer,
    params: &Params<'_>,
) -> Result<Rgb8, Error> {
    // The export's fields are public, so its axes are held to its region
    // and its region to the crop before either selects a band.
    let (turned_w, turned_h) = if matches!(export.orientation, 6 | 8) {
        (export.region.height, export.region.width)
    } else {
        (export.region.width, export.region.height)
    };
    if (export.width, export.height) != (turned_w, turned_h) {
        return Err(Error::Size);
    }
    if !export.region.fits(source.crop.width, source.crop.height) {
        return Err(Error::Crop);
    }
    let rows = rows.min(export.height.saturating_sub(first));
    if rows == 0 {
        return Err(Error::Size);
    }
    let region = band_region(export, first, rows).ok_or(Error::Size)?;
    let level = bilinear::<R>(source, region, params.threads)?;
    let linear: Vec<f32> = level.rgb.iter().map(|v| f32::from(*v) / 65535.0).collect();
    let (rgb, width, height) =
        match oriented3(&linear, level.width, level.height, export.orientation) {
            Some(turned) => turned,
            None => (linear, level.width, level.height),
        };
    if (width, height) != (export.width, rows) {
        return Err(Error::Size);
    }
    // The band is rows of the whole export: its clarity and lighting read
    // the whole frame's maps at the band's share of it, never maps of its
    // own.
    let frame = [
        0.0,
        first as f32 / export.height as f32,
        1.0,
        rows as f32 / export.height as f32,
    ];
    if params.clarity_base.is_none() && amount(params.clarity) != 0.0 {
        return Err(Error::Clarity);
    }
    if params.lighting_base.is_none() && amount(params.lighting) != 0.0 {
        return Err(Error::Lighting);
    }
    let params = Params {
        clarity_base: params
            .clarity_base
            .map(|base| ClarityBase { frame, ..base }),
        lighting_base: params
            .lighting_base
            .map(|base| LightingBase { frame, ..base }),
        ..*params
    };
    level3::<R>(&Level2 { width, height, rgb }, wb, color, transfer, &params)
}

/// One destination index's source contributions along one axis.
#[derive(Clone, Debug, PartialEq)]
struct Span {
    first: usize,
    weights: Vec<f32>,
}

/// Area averaging when reducing, bilinear when enlarging.
fn spans(src: usize, dst: usize) -> Vec<Span> {
    let scale = src as f32 / dst as f32;
    (0..dst)
        .map(|d| {
            if scale >= 1.0 {
                let start = d as f32 * scale;
                let end = (start + scale).min(src as f32);
                let first = (start as usize).min(src.saturating_sub(1));
                let last = (td_math::f64::ceil(f64::from(end)) as usize)
                    .min(src)
                    .max(first + 1);
                let weights = (first..last)
                    .map(|s| {
                        let lo = (s as f32).max(start);
                        let hi = ((s + 1) as f32).min(end);
                        ((hi - lo) / scale).max(0.0)
                    })
                    .collect();
                Span { first, weights }
            } else {
                let center = ((d as f32 + 0.5) * scale - 0.5).max(0.0);
                let i0 = (center as usize).min(src.saturating_sub(1));
                let i1 = (i0 + 1).min(src.saturating_sub(1));
                let t = center - i0 as f32;
                if i0 == i1 {
                    Span {
                        first: i0,
                        weights: vec![1.0],
                    }
                } else {
                    Span {
                        first: i0,
                        weights: vec![1.0 - t, t],
                    }
                }
            }
        })
        .collect()
}

fn axis_ok(n: usize) -> bool {
    n != 0 && n <= MAX_AXIS
}

/// Both axes within `MAX_AXIS` (so the product cannot overflow) and the
/// pixel count within `MAX_IMAGE_PIXELS`.
fn pixels_ok(width: usize, height: usize) -> bool {
    axis_ok(width) && axis_ok(height) && width * height <= MAX_IMAGE_PIXELS
}

/// The resampler over any interleaved three-channel source, each sample
/// mapped to `f32` as it is read, so a `u16` level is resampled to `f32`
/// without a whole-frame copy. Horizontal pass then vertical, rows split
/// across threads; every axis is nonzero and at most `image::MAX_AXIS`.
fn resample_core<R: Runner, T: Copy + Sync>(
    src: &[T],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    threads: usize,
    to_f32: impl Fn(T) -> f32 + Sync,
) -> Result<Vec<f32>, Error> {
    // Source, destination and the middle (destination width by source
    // height) buffers all stay under the pixel budget.
    if !pixels_ok(sw, sh) || !pixels_ok(dw, dh) || !pixels_ok(dw, sh) || src.len() != sw * sh * 3 {
        return Err(Error::Size);
    }
    let xs = spans(sw, dw);
    let ys = spans(sh, dh);
    let mut middle = vec![0.0f32; dw * sh * 3];
    let threads_h = thread_count(threads, sh);
    let band_h = band_rows(sh, threads_h);
    let xs_ref = &xs;
    let to = &to_f32;
    let items: Vec<(usize, &mut [f32])> = middle.chunks_mut(band_h * dw * 3).enumerate().collect();
    R::bands(items, threads_h, |(band_index, chunk)| {
        for (r, out_row) in chunk.chunks_exact_mut(dw * 3).enumerate() {
            let y = band_index * band_h + r;
            let Some(in_row) = src.get(y * sw * 3..(y + 1) * sw * 3) else {
                continue;
            };
            let in_px = in_row.as_chunks::<3>().0;
            for (out_px, span) in out_row.as_chunks_mut::<3>().0.iter_mut().zip(xs_ref.iter()) {
                let mut acc = [0.0f32; 3];
                for (k, w) in span.weights.iter().enumerate() {
                    if let Some(&[r, g, b]) = in_px.get(span.first + k) {
                        acc[0] += to(r) * w;
                        acc[1] += to(g) * w;
                        acc[2] += to(b) * w;
                    }
                }
                *out_px = acc;
            }
        }
    });
    let mut out = vec![0.0f32; dw * dh * 3];
    let threads_v = thread_count(threads, dh);
    let band_v = band_rows(dh, threads_v);
    let middle_ref = &middle;
    let ys_ref = &ys;
    let items: Vec<(usize, &mut [f32])> = out.chunks_mut(band_v * dw * 3).enumerate().collect();
    R::bands(items, threads_v, |(band_index, chunk)| {
        for (r, out_row) in chunk.chunks_exact_mut(dw * 3).enumerate() {
            let y = band_index * band_v + r;
            let Some(span) = ys_ref.get(y) else {
                continue;
            };
            for (k, w) in span.weights.iter().enumerate() {
                let sy = span.first + k;
                let Some(in_row) = middle_ref.get(sy * dw * 3..(sy + 1) * dw * 3) else {
                    continue;
                };
                for (slot, value) in out_row.iter_mut().zip(in_row.iter()) {
                    *slot += value * w;
                }
            }
        }
    });
    Ok(out)
}

/// Resamples interleaved three-channel `f32` rows from `sw`x`sh` to
/// `dw`x`dh`. Shared with the thumbnail rule.
pub fn resample<R: Runner>(
    src: &[f32],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    threads: usize,
) -> Result<Vec<f32>, Error> {
    resample_core::<R, _>(src, sw, sh, dw, dh, threads, |v| v)
}

/// Resamples an interleaved three-channel `u16` level directly to `f32`,
/// each sample scaled to `0..=1` by 65535 as it is read (the same value
/// the whole-frame conversion would give, in the same order), so no
/// whole-frame `f32` copy of level 1 is retained (a `dw` by `sh` middle
/// pass is held transiently, as the vertical pass needs it).
pub fn resample_u16<R: Runner>(
    src: &[u16],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    threads: usize,
) -> Result<Vec<f32>, Error> {
    resample_core::<R, _>(src, sw, sh, dw, dh, threads, |v| f32::from(v) / 65535.0)
}

/// The most of a look the pipeline applies: twice the whole, each change
/// the look makes doubled.
pub const MAX_LOOK_SHARE: f32 = 2.0;

/// What the pipeline takes beyond the camera's facts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params<'a> {
    /// Exposure in stops.
    pub exposure: f32,
    /// The photo's own adjustments, its contrast and tonal regions
    /// (`Look::adjust`), applied after the matrix and before the look,
    /// when given.
    pub contrast: Option<&'a Look>,
    pub threads: usize,
    /// Applied after the matrix and before the transfer, when given.
    pub look: Option<&'a Look>,
    /// The share of the look applied, `0..=2`: each pixel moves this far
    /// from the one the look was given to the one it made, past it beyond
    /// 1. 1 is the whole look; a value outside is held to that range.
    pub look_intensity: f32,
    /// The photo's clarity, `-1..=1`: local contrast about the blurred
    /// luminance (`ClarityMap`), raised above zero and smoothed below;
    /// held to the range, NaN none.
    pub clarity: f32,
    /// The whole frame's clarity map and the part of the frame the level
    /// 2 covers, for a level 2 that is not the whole frame (a zoom, an
    /// export band); without it level 3 makes the map from its own level
    /// 2, the whole frame.
    pub clarity_base: Option<ClarityBase<'a>>,
    /// The photo's lighting, `-1..=1`: each pixel's exposure moved by the
    /// light of its neighbourhood (`LightingMap`), dark ones lifted and,
    /// with the exposure past zero, bright ones held back toward white,
    /// the reverse below; held to the range, NaN none.
    pub lighting: f32,
    /// The whole frame's lighting map and the part of the frame the level
    /// 2 covers, as `clarity_base` is for clarity.
    pub lighting_base: Option<LightingBase<'a>>,
}

/// Clarity's base map's long edge: the whole cropped frame resampled to
/// it, so the map is the same for every render of the frame.
pub const CLARITY_EDGE: usize = 320;
/// The base's blur, a share of the map's long edge (about 5 px).
const CLARITY_SIGMA: f32 = 0.015;

/// The blurred perceptual luminance (`sqrt` of linear luminance, at the
/// photo's exposure, contrast and tonal regions) of the whole cropped,
/// oriented frame at `CLARITY_EDGE`: what clarity measures each pixel's
/// local contrast against.
#[derive(Clone, Debug, PartialEq)]
pub struct ClarityMap {
    pub width: usize,
    pub height: usize,
    pub p: Vec<f32>,
}

/// A clarity map and the part of the frame a level 2 covers, `x y w h`
/// fractions of the oriented, cropped frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClarityBase<'a> {
    pub map: &'a ClarityMap,
    pub frame: [f32; 4],
}

/// A clarity or lighting amount as the pipeline applies it: held to
/// `-1..=1`, NaN none.
fn amount(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(-1.0, 1.0)
    }
}

/// The edge-aware light of the whole cropped, oriented frame at
/// `CLARITY_EDGE`, as a guided filter's coefficients: a pixel of log2
/// linear luminance `l` (after the exposure, before the contrast) at a
/// place has the light `a l + b`, `a` and `b` read there, `a` the window's
/// variance over itself and `LIGHTING_EPS`. Across a strong edge `a`
/// nears one, so the light follows the pixel and the lift stops at the
/// edge rather than spilling over it as a halo; within an area varying
/// well under a stop `a` nears zero and the light is the area's mean, so
/// its texture is lifted whole (an area varying about a stop has `a`
/// near a half, its local contrast eased by the lift's slope that much).
#[derive(Clone, Debug, PartialEq)]
pub struct LightingMap {
    pub width: usize,
    pub height: usize,
    pub a: Vec<f32>,
    pub b: Vec<f32>,
}

/// A lighting map and the part of the frame a level 2 covers, `x y w h`
/// fractions of the oriented, cropped frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LightingBase<'a> {
    pub map: &'a LightingMap,
    pub frame: [f32; 4],
}

/// The frame's maps a develop of part of it reads (`frame_maps`): each
/// made when its amount is not zero.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FrameMaps {
    pub clarity: Option<ClarityMap>,
    pub lighting: Option<LightingMap>,
}

/// The guided filter's window radius, a share of the map's long edge
/// (about 13 px): the neighbourhood whose light a pixel is given.
const LIGHTING_RADIUS: f32 = 0.04;
/// The guided filter's regularization, in squared stops: an area whose
/// log luminance varies less than about a stop is lit as one, more and
/// its edges are kept.
const LIGHTING_EPS: f32 = 1.0;
/// The light the lift is about: middle grey, in log2
/// (`color::MIDDLE_GREY`, which a test ties it to).
pub const LIGHTING_ANCHOR: f32 = -2.438;
/// The lift, stops a stop of light below the anchor, and its most.
const LIGHTING_LIFT: f32 = 0.6;
const LIGHTING_MOST_LIFT: f32 = 2.0;
/// The most of a pixel's own stops under white a lift takes: a
/// highlight in a dark neighbourhood (a catchlight, a lamp) is carried
/// at most this share of the way to white, never past it.
const LIGHTING_HEADROOM: f32 = 0.5;
/// Where the hold's shoulder starts, log2: light above it, up to the
/// camera's white at the exposure, is eased so that white lands at white.
const LIGHTING_SHOULDER: f32 = -1.0;
/// The most exposure the hold reads, so its slope stays finite.
const LIGHTING_MOST_WHITE: f32 = 8.0;
/// The least luminance the lighting takes a log of, about 12 stops
/// under white.
const LIGHTING_FLOOR: f32 = 1.0 / 4096.0;

/// Where the camera's white lies at `exposure` stops, log2, for the hold:
/// the exposure past zero, none for one that is not finite.
fn lighting_white(exposure: f32) -> f32 {
    if exposure.is_finite() {
        exposure.clamp(0.0, LIGHTING_MOST_WHITE)
    } else {
        0.0
    }
}

/// The exposure, in stops, lighting gives light `light` (log2) at amount
/// 1, the camera's white at `white` (`lighting_white`): a lift below the
/// anchor, `LIGHTING_LIFT` a stop to `LIGHTING_MOST_LIFT`, and a hold
/// above `LIGHTING_SHOULDER`, the stops from it to `white` eased into
/// those from it to zero, so the camera's white lands at white and
/// nothing is held at an exposure of zero or less.
fn lighting_gain(light: f32, white: f32) -> f32 {
    let lift = (LIGHTING_LIFT * (LIGHTING_ANCHOR - light)).clamp(0.0, LIGHTING_MOST_LIFT);
    let hold =
        ((light - LIGHTING_SHOULDER) * white / (white - LIGHTING_SHOULDER)).clamp(0.0, white);
    lift - hold
}

/// One pixel's lighting: its light `a l + b` from its own log luminance
/// `l`, and the colour scaled by `2^(amount gain)`, keeping its hue in
/// linear (a channel clipped at the encode shifts it, as an exposure's
/// does); a raising gain held to `LIGHTING_HEADROOM` of the stops `l` lies under white. A
/// pixel or coefficient that is not finite is left.
fn lighting_pixel<R: Runner>(rgb: [f32; 3], amount: f32, white: f32, a: f32, b: f32) -> [f32; 3] {
    let y = luma(rgb);
    if !y.is_finite() || !a.is_finite() || !b.is_finite() {
        return rgb;
    }
    let own = R::log2(y.max(LIGHTING_FLOOR));
    let gain = amount * lighting_gain(a * own + b, white);
    let gain = if gain > 0.0 {
        gain.min((-LIGHTING_HEADROOM * own).max(0.0))
    } else {
        gain
    };
    rgb.map(|v| v * R::exp2(gain))
}

/// The mean of each pixel's window `2 r + 1` square, cut to the image,
/// of a `w` by `h` plane.
fn box_mean(src: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let run = |line: &mut dyn Iterator<Item = f32>, len: usize| -> Vec<f32> {
        let mut sums = Vec::with_capacity(len + 1);
        sums.push(0.0f64);
        let mut total = 0.0f64;
        for v in line {
            total += f64::from(v);
            sums.push(total);
        }
        (0..len)
            .map(|i| {
                let (lo, hi) = (i.saturating_sub(r), (i + r + 1).min(len));
                let sum =
                    sums.get(hi).copied().unwrap_or(0.0) - sums.get(lo).copied().unwrap_or(0.0);
                (sum / (hi - lo).max(1) as f64) as f32
            })
            .collect()
    };
    let mut across = Vec::with_capacity(w * h);
    for y in 0..h {
        let row = src.get(y * w..(y + 1) * w).unwrap_or(&[]);
        across.extend(run(&mut row.iter().copied(), w));
    }
    let mut out = vec![0.0; w * h];
    for x in 0..w {
        let column = run(
            &mut (0..h).map(|y| across.get(y * w + x).copied().unwrap_or(0.0)),
            h,
        );
        for (y, v) in column.into_iter().enumerate() {
            if let Some(slot) = out.get_mut(y * w + x) {
                *slot = v;
            }
        }
    }
    out
}

/// The lighting map of a `w` by `h` plane of log2 luminance: a guided
/// filter of it guided by itself, its coefficients averaged.
fn lighting_of(light: &[f32], w: usize, h: usize) -> LightingMap {
    let r = (td_math::f64::round(f64::from(LIGHTING_RADIUS * w.max(h) as f32)) as usize).max(1);
    let mean = box_mean(light, w, h, r);
    let squares: Vec<f32> = light.iter().map(|l| l * l).collect();
    let mean_sq = box_mean(&squares, w, h, r);
    let (a, b): (Vec<f32>, Vec<f32>) = mean
        .iter()
        .zip(&mean_sq)
        .map(|(&m, &sq)| {
            let variance = (sq - m * m).max(0.0);
            let a = variance / (variance + LIGHTING_EPS);
            (a, m - a * m)
        })
        .unzip();
    LightingMap {
        width: w,
        height: h,
        a: box_mean(&a, w, h, r),
        b: box_mean(&b, w, h, r),
    }
}

/// The camera matrix with the exposure folded in.
fn exposed<R: Runner>(color: &CameraColor, exposure: f32) -> Matrix {
    let gain = R::gain(exposure);
    let mut matrix: Matrix = color.rgb_cam;
    for row in matrix.iter_mut() {
        for cell in row.iter_mut() {
            *cell *= gain;
        }
    }
    matrix
}

fn luma(rgb: [f32; 3]) -> f32 {
    LUMA[0] * rgb[0] + LUMA[1] * rgb[1] + LUMA[2] * rgb[2]
}

/// The frame's maps of `whole`, a level 2 of the whole cropped frame at
/// any size, resampled to fit `CLARITY_EDGE` (never enlarged), each made
/// when `params` sets its amount. The lighting map: each pixel through
/// the matrix and exposure, its log2 luminance (floored at
/// `LIGHTING_FLOOR`), then `lighting_of`. The clarity map: each pixel
/// through the pipeline to the photo's lighting and adjustments
/// (`params.contrast`) and its perceptual luminance taken, then a
/// separable Gaussian blur of `CLARITY_SIGMA` of the long edge, edges
/// held.
pub fn frame_maps<R: Runner>(
    whole: &Level2,
    wb: [f32; 3],
    color: &CameraColor,
    params: &Params<'_>,
) -> Result<FrameMaps, Error> {
    let (w, h) = (whole.width, whole.height);
    if !pixels_ok(w, h) || whole.rgb.len() != w * h * 3 {
        return Err(Error::Size);
    }
    let (clarity, lighting) = (amount(params.clarity), amount(params.lighting));
    if clarity == 0.0 && lighting == 0.0 {
        return Ok(FrameMaps::default());
    }
    let (mw, mh) = fit(w, h, CLARITY_EDGE);
    let small = if (mw, mh) == (w, h) {
        whole.rgb.clone()
    } else {
        resample::<R>(&whole.rgb, w, h, mw, mh, params.threads)?
    };
    let matrix = exposed::<R>(color, params.exposure);
    let exposed: Vec<[f32; 3]> = small
        .as_chunks::<3>()
        .0
        .iter()
        .map(|&[r, g, b]| {
            let cam = [
                (r * wb[0]).min(1.0),
                (g * wb[1]).min(1.0),
                (b * wb[2]).min(1.0),
            ];
            apply(&matrix, cam)
        })
        .collect();
    let lit = (lighting != 0.0).then(|| {
        let light: Vec<f32> = exposed
            .iter()
            .map(|&rgb| R::log2(luma(rgb).max(LIGHTING_FLOOR)))
            .collect();
        lighting_of(&light, mw, mh)
    });
    let clarity = if clarity == 0.0 {
        None
    } else {
        Some(clarity_plane::<R>(
            &exposed,
            mw,
            mh,
            lighting,
            lit.as_ref(),
            params,
        )?)
    };
    Ok(FrameMaps {
        clarity,
        lighting: lit,
    })
}

/// The clarity map of a `mw` by `mh` frame of exposed pixels, lit by
/// `lit` at `lighting` when given (the map is the frame's own size).
fn clarity_plane<R: Runner>(
    exposed: &[[f32; 3]],
    mw: usize,
    mh: usize,
    lighting: f32,
    lit: Option<&LightingMap>,
    params: &Params<'_>,
) -> Result<ClarityMap, Error> {
    let white = lighting_white(params.exposure);
    let p: Vec<f32> = exposed
        .iter()
        .enumerate()
        .map(|(i, &rgb)| {
            let rgb = match lit.and_then(|map| Some((*map.a.get(i)?, *map.b.get(i)?))) {
                Some((a, b)) => lighting_pixel::<R>(rgb, lighting, white, a, b),
                None => rgb,
            };
            let rgb = match params.contrast {
                Some(adjust) => adjust.apply(rgb),
                None => rgb,
            };
            td_math::f32::sqrt(luma(rgb).max(0.0))
        })
        .collect();
    let sigma = CLARITY_SIGMA * mw.max(mh) as f32;
    let radius = td_math::f64::ceil(f64::from(3.0 * sigma)) as usize;
    let kernel: Vec<f32> = (0..=2 * radius)
        .map(|i| {
            let d = i as f32 - radius as f32;
            R::exp(-d * d / (2.0 * sigma * sigma))
        })
        .collect();
    let total: f32 = kernel.iter().sum();
    let kernel: Vec<f32> = kernel.iter().map(|k| k / total).collect();
    // Edge-held taps: an index past either end reads the end.
    let blur = |src: &[f32], len: usize, at: &dyn Fn(usize) -> usize| -> Vec<f32> {
        (0..len)
            .map(|i| {
                kernel
                    .iter()
                    .enumerate()
                    .map(|(k, weight)| {
                        let j = (i + k).saturating_sub(radius).min(len.saturating_sub(1));
                        weight * src.get(at(j)).copied().unwrap_or(0.0)
                    })
                    .sum()
            })
            .collect()
    };
    let mut across = Vec::with_capacity(mw * mh);
    for y in 0..mh {
        let row = p.get(y * mw..(y + 1) * mw).ok_or(Error::Size)?;
        across.extend(blur(row, mw, &|j| j));
    }
    let mut out = vec![0.0; mw * mh];
    for x in 0..mw {
        let column = blur(&across, mh, &|j| j * mw + x);
        for (y, v) in column.into_iter().enumerate() {
            if let Some(slot) = out.get_mut(y * mw + x) {
                *slot = v;
            }
        }
    }
    Ok(ClarityMap {
        width: mw,
        height: mh,
        p: out,
    })
}

/// The maps of the whole cropped frame from level 1: its level 2 at
/// `CLARITY_EDGE`, then `frame_maps`; none, and no level 2, when neither
/// amount is set. For a render that is part of the frame (a zoom, an
/// export).
pub fn frame_base<R: Runner>(
    level1: &Level1,
    crop: Option<[f32; 4]>,
    orientation: u16,
    wb: [f32; 3],
    color: &CameraColor,
    params: &Params<'_>,
) -> Result<FrameMaps, Error> {
    if amount(params.clarity) == 0.0 && amount(params.lighting) == 0.0 {
        return Ok(FrameMaps::default());
    }
    let whole = level2::<R>(level1, crop, CLARITY_EDGE, orientation, params.threads)?;
    frame_maps::<R>(&whole, wb, color, params)
}

/// A `width` by `height` plane at `x y`, fractions of the frame,
/// bilinear between its pixel centres and held at its edges.
fn plane_at(plane: &[f32], width: usize, height: usize, x: f32, y: f32) -> Option<f32> {
    let axis = |f: f32, n: usize| {
        let v = (f * n as f32 - 0.5).clamp(0.0, n.saturating_sub(1) as f32);
        let i = v as usize;
        (i, (i + 1).min(n.saturating_sub(1)), v - i as f32)
    };
    let (x0, x1, tx) = axis(x, width);
    let (y0, y1, ty) = axis(y, height);
    let at = |x: usize, y: usize| plane.get(y * width + x).copied();
    let top = at(x0, y0)? + (at(x1, y0)? - at(x0, y0)?) * tx;
    let bottom = at(x0, y1)? + (at(x1, y1)? - at(x0, y1)?) * tx;
    Some(top + (bottom - top) * ty)
}

impl ClarityMap {
    /// The map at `x y`, fractions of the frame.
    fn at(&self, x: f32, y: f32) -> Option<f32> {
        plane_at(&self.p, self.width, self.height, x, y)
    }
}

impl LightingMap {
    /// The coefficients at `x y`, fractions of the frame.
    fn at(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        Some((
            plane_at(&self.a, self.width, self.height, x, y)?,
            plane_at(&self.b, self.width, self.height, x, y)?,
        ))
    }
}

/// Clarity's gain on the softened local difference.
const CLARITY_GAIN: f32 = 1.0;

/// One pixel's clarity: its perceptual luminance `p` moved by `amount` of
/// its difference from the base, softened (`d / (1 + 2|d|)`, so an edge's
/// large step is moved less than texture's small ones, which keeps halos
/// down) and weighted to the midtones (`4 p (1 - p)`, nothing at black,
/// white or past it); the colour scaled to the new luminance, keeping its
/// hue. `amount` -1 at the midtones moves a pixel `1 / (1 + 2|d|)` of
/// the way to its base. A base that is not finite leaves the pixel.
fn clarity_pixel(rgb: [f32; 3], amount: f32, base: f32) -> [f32; 3] {
    let y = luma(rgb);
    if y.is_nan() || y <= 1e-6 || !base.is_finite() {
        return rgb;
    }
    let p = td_math::f32::sqrt(y);
    let weight = if p < 1.0 { 4.0 * p * (1.0 - p) } else { 0.0 };
    let d = p - base;
    let d = d / (1.0 + 2.0 * d.abs());
    let moved = (p + amount * CLARITY_GAIN * weight * d).max(0.0);
    let k = (moved / p) * (moved / p);
    rgb.map(|v| v * k)
}

/// The axes that fit `long_edge` without enlarging, keeping aspect.
pub fn fit(width: usize, height: usize, long_edge: usize) -> (usize, usize) {
    // Clamped to the axis ceiling so the products below cannot overflow
    // for any caller.
    let width = width.clamp(1, MAX_AXIS);
    let height = height.clamp(1, MAX_AXIS);
    let long = width.max(height);
    let target = long_edge.clamp(1, long);
    let short = |s: usize| ((s * target + long / 2) / long).max(1);
    if width >= height {
        (target, short(height))
    } else {
        (short(width), target)
    }
}

/// Shrinks an image to fit within `width` by `height` without enlarging,
/// keeping its shape, by the thumbnail rule's resampler and rounding; an
/// image that fits is returned as it came. A zero axis, or a buffer that is
/// not its axes' size, is `Size`; a box axis past `MAX_AXIS` is taken as
/// `MAX_AXIS`, which no image exceeds.
pub fn shrink<R: Runner>(
    image: Rgb8,
    width: usize,
    height: usize,
    threads: usize,
) -> Result<Rgb8, Error> {
    if !pixels_ok(image.width, image.height)
        || width == 0
        || height == 0
        || image.data.len() != image.width * image.height * 3
    {
        return Err(Error::Size);
    }
    // All four axes within `MAX_AXIS`, so the products below cannot
    // overflow.
    let (width, height) = (width.min(MAX_AXIS), height.min(MAX_AXIS));
    if image.width <= width && image.height <= height {
        return Ok(image);
    }
    // The axis the box limits gives the target; the other is rounded from
    // the shape, as `fit` rounds, and falls within the box.
    let (dw, dh) = if image.width * height >= image.height * width {
        (
            width,
            ((image.height * width + image.width / 2) / image.width).max(1),
        )
    } else {
        (
            ((image.width * height + image.height / 2) / image.height).max(1),
            height,
        )
    };
    let linear: Vec<f32> = image.data.iter().map(|v| f32::from(*v) / 255.0).collect();
    let small = resample::<R>(&linear, image.width, image.height, dw, dh, threads)?;
    let mut out = Rgb8::new(&IMAGE_RESERVATIONS, dw, dh).ok_or(Error::Size)?;
    for (dst, src) in out.data.iter_mut().zip(small) {
        *dst = (src * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
    }
    Ok(out)
}

/// A fraction in `0..=1` to a pixel index in `0..=dim`, rounded and
/// clamped, so a fraction the caller validated cannot land outside the axis.
fn frac_px(fraction: f32, dim: usize) -> usize {
    let scaled = td_math::f64::round(f64::from(fraction.clamp(0.0, 1.0) * dim as f32)) as f32;
    (scaled.max(0.0) as usize).min(dim)
}

/// The user crop, four fractions `x y w h` of the oriented image, mapped to
/// the rectangle it selects in the un-oriented level 1 (`x0, y0, width,
/// height`). The oriented image is level 1 turned by `orientation`, so the
/// crop is turned the other way to reach level 1: this is the inverse of
/// `oriented3`'s per-pixel map. `None` when the rectangle is degenerate.
fn source_rect(
    fractions: [f32; 4],
    w: usize,
    h: usize,
    orientation: u16,
) -> Option<(usize, usize, usize, usize)> {
    let [fx, fy, fw, fh] = fractions;
    // The oriented image's axes: swapped from level 1 for a quarter turn.
    let (ow, oh) = if matches!(orientation, 6 | 8) {
        (h, w)
    } else {
        (w, h)
    };
    let (ox, oy) = (frac_px(fx, ow), frac_px(fy, oh));
    // The room from the origin to the far edge; `frac_px` keeps ox, oy within
    // 0..=ow/oh, so the subtraction cannot underflow.
    let (room_w, room_h) = (ow.checked_sub(ox)?, oh.checked_sub(oy)?);
    // The requested extent, held to the room. A zero extent -- a start at the
    // edge, or a fraction that rounds to nothing -- is a degenerate crop, so
    // no crop.
    let ocw = frac_px(fw, ow).min(room_w);
    let och = frac_px(fh, oh).min(room_h);
    if ocw == 0 || och == 0 {
        return None;
    }
    // Inverse of `oriented3`: an oriented rectangle back to level 1.
    let rect = match orientation {
        3 => (w - ox - ocw, h - oy - och, ocw, och),
        6 => (oy, h - ox - ocw, och, ocw),
        8 => (w - oy - och, ox, och, ocw),
        _ => (ox, oy, ocw, och),
    };
    Some(rect)
}

/// The `cw` by `ch` window at `x0, y0` of a `w`-wide interleaved level 1,
/// row by row. `None` if it runs past a row or past the buffer.
fn subimage(rgb: &[u16], w: usize, x0: usize, y0: usize, cw: usize, ch: usize) -> Option<Vec<u16>> {
    // A window wider than the row would wrap into the next row while staying
    // inside the buffer; that is running past this row.
    if x0.checked_add(cw)? > w {
        return None;
    }
    let row_bytes = cw.checked_mul(3)?;
    let mut out = Vec::with_capacity(row_bytes.checked_mul(ch)?);
    for row in y0..y0.checked_add(ch)? {
        let start = row.checked_mul(w)?.checked_add(x0)?.checked_mul(3)?;
        out.extend_from_slice(rgb.get(start..start.checked_add(row_bytes)?)?);
    }
    Some(out)
}

/// The zoom steps a view walks, in percent of full resolution: a full
/// resolution pixel is `zoom / 100` canvas pixels. Through `HALF_ZOOM` a
/// zoom is made from level 1 (the superpixel demosaic is half resolution);
/// past it from level 0, bilinearly demosaiced in the window alone.
pub const ZOOM_STEPS: [u32; 3] = [25, 50, 100];
pub const HALF_ZOOM: u32 = 50;
/// The unit a zoom's centre is given in: ten-thousandths of the oriented,
/// cropped image, as a crop's fractions are.
pub const CENTRE_UNIT: u32 = 10_000;

/// A zoomed view as asked for: the zoom in percent of full resolution,
/// its centre in `CENTRE_UNIT`s of the oriented, cropped image, and the
/// box it fills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Zoom {
    pub percent: u32,
    pub centre: (u32, u32),
    pub box_w: usize,
    pub box_h: usize,
}

/// A zoomed view's geometry over level 1: the window of the level shown,
/// in the level's own (unoriented) coordinates, the window's size on the
/// canvas before the orientation (the box, or less where the crop cuts
/// the window short), and the zoom it is at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    pub x0: usize,
    pub y0: usize,
    pub width: usize,
    pub height: usize,
    pub target: (usize, usize),
    pub zoom: u32,
}

/// The oriented, cropped image's extent at full resolution (two photosites
/// a level-1 pixel on each axis) for a `w1` by `h1` level 1: what a zoom
/// is a percentage of and its centre a fraction of. `None` for a
/// degenerate crop or level.
pub fn extent(
    w1: usize,
    h1: usize,
    crop: Option<[f32; 4]>,
    orientation: u16,
) -> Option<(usize, usize)> {
    if !pixels_ok(w1, h1) {
        return None;
    }
    let (_, _, ccw, cch) = match crop {
        None => (0, 0, w1, h1),
        Some(fractions) => source_rect(fractions, w1, h1, orientation)?,
    };
    let (ocw, och) = if matches!(orientation, 6 | 8) {
        (cch, ccw)
    } else {
        (ccw, cch)
    };
    Some((ocw.checked_mul(2)?, och.checked_mul(2)?))
}

/// The zoom, in percent, the fit shows the extent at in a `box_w` by
/// `box_h` box: the lesser axis ratio, floored, at least 1 and at most
/// `HALF_ZOOM`, since the fit never enlarges level 1, which is half
/// resolution. What the zoom ladder steps from and back to.
pub fn fit_zoom(extent: (usize, usize), box_w: usize, box_h: usize) -> u32 {
    let ratio = |px: usize, full: usize| {
        u32::try_from(px.saturating_mul(100) / full.max(1)).unwrap_or(u32::MAX)
    };
    ratio(box_w, extent.0)
        .min(ratio(box_h, extent.1))
        .clamp(1, HALF_ZOOM)
}

/// The window of a `w1` by `h1` level 1 the zoom's box shows at its
/// percent of full resolution, centred as near its centre (past the unit
/// clamped) as the crop's edges allow: the crop's oriented rectangle (the
/// whole level with none), a window of it `box / (2 * zoom / 100)`
/// level-1 pixels on each axis, rounded up and cut to the crop, moved
/// inside it, then mapped back through the orientation as the crop is;
/// its target is the window at `2 * zoom / 100`, rounded, and no more
/// than the box (the rounding up can overshoot it by a pixel, which the
/// zoomed level 2 leaves out rather than resamples away), so at
/// `HALF_ZOOM` level 1 is shown as it is. A zoom of zero or past the last
/// `ZOOM_STEPS`, an empty box, a degenerate crop or a bad level is
/// refused.
pub fn viewport(
    w1: usize,
    h1: usize,
    crop: Option<[f32; 4]>,
    orientation: u16,
    zoom: Zoom,
) -> Result<Viewport, Error> {
    viewport_framed(w1, h1, crop, orientation, zoom).map(|(view, _)| view)
}

/// `viewport`, with the window's place in the oriented, cropped frame as
/// `x y w h` fractions of it: where a zoomed level 2 reads the frame's
/// clarity map (`ClarityBase`).
pub fn viewport_framed(
    w1: usize,
    h1: usize,
    crop: Option<[f32; 4]>,
    orientation: u16,
    zoom: Zoom,
) -> Result<(Viewport, [f32; 4]), Error> {
    let Zoom {
        percent: zoom,
        centre,
        box_w,
        box_h,
    } = zoom;
    let last = ZOOM_STEPS.last().copied().unwrap_or(HALF_ZOOM);
    if !pixels_ok(w1, h1) || zoom == 0 || zoom > last || box_w == 0 || box_h == 0 {
        return Err(Error::Size);
    }
    let (cx0, cy0, ccw, cch) = match crop {
        None => (0, 0, w1, h1),
        Some(fractions) => source_rect(fractions, w1, h1, orientation).ok_or(Error::Crop)?,
    };
    // The crop's oriented axes.
    let turned = matches!(orientation, 6 | 8);
    let (ocw, och) = if turned { (cch, ccw) } else { (ccw, cch) };
    let zoom_px = zoom as usize;
    // The window, in oriented level-1 pixels: what the box holds at this
    // zoom, cut to the crop.
    let span = |px: usize, extent: usize| {
        px.saturating_mul(100)
            .div_ceil(2 * zoom_px)
            .clamp(1, extent.max(1))
    };
    let (vw, vh) = (span(box_w, ocw), span(box_h, och));
    let at = |fraction: u32, extent: usize, window: usize| {
        let unit = CENTRE_UNIT as usize;
        let centre = (fraction.min(CENTRE_UNIT) as usize).saturating_mul(extent) / unit;
        centre
            .saturating_sub(window / 2)
            .min(extent.saturating_sub(window))
    };
    let (vx0, vy0) = (at(centre.0, ocw, vw), at(centre.1, och, vh));
    // Back through the orientation to level 1, the inverse `source_rect`
    // applies, then into the level from the crop's origin.
    let (x0, y0, width, height) = match orientation {
        3 => (ccw - vx0 - vw, cch - vy0 - vh, vw, vh),
        6 => (vy0, cch - vx0 - vw, vh, vw),
        8 => (ccw - vy0 - vh, vx0, vh, vw),
        _ => (vx0, vy0, vw, vh),
    };
    let scale = |px: usize| (px.saturating_mul(2 * zoom_px).saturating_add(50) / 100).max(1);
    // The target follows the window's axes, which the orientation swaps
    // back to the box's.
    let (box_x, box_y) = if turned {
        (box_h, box_w)
    } else {
        (box_w, box_h)
    };
    let share = |part: usize, whole: usize| part as f32 / whole.max(1) as f32;
    Ok((
        Viewport {
            x0: cx0 + x0,
            y0: cy0 + y0,
            width,
            height,
            target: (scale(width).min(box_x), scale(height).min(box_y)),
            zoom,
        },
        [
            share(vx0, ocw),
            share(vy0, och),
            share(vw, ocw),
            share(vh, och),
        ],
    ))
}

/// Level 1 to a zoomed level 2: the viewport's window of the level
/// resampled to its target and oriented. For zooms through `HALF_ZOOM`,
/// where level 1 has every pixel the canvas shows.
pub fn zoom_level2<R: Runner>(
    level1: &Level1,
    view: Viewport,
    orientation: u16,
    threads: usize,
) -> Result<Level2, Error> {
    let (w, h) = (level1.width, level1.height);
    if !pixels_ok(w, h) || level1.rgb.len() != w * h * 3 {
        return Err(Error::Size);
    }
    let region =
        subimage(&level1.rgb, w, view.x0, view.y0, view.width, view.height).ok_or(Error::Crop)?;
    let (tw, th) = view.target;
    let canvas = resample_u16::<R>(&region, view.width, view.height, tw, th, threads)?;
    Ok(orient_level2(canvas, tw, th, orientation))
}

/// Level 0 to a zoomed level 2 at full resolution: the viewport's window
/// doubled onto the sensor crop (level 1 is one pixel a quad), cut to the
/// photosites the target shows at the zoom (`target * 100 / zoom`, so at
/// 100 the region is the target and every photosite is a pixel),
/// demosaiced bilinearly, resampled to the target and oriented. For zooms
/// past `HALF_ZOOM`, where level 1 has fewer pixels than the canvas shows.
pub fn zoom_level2_full<R: Runner>(
    source: &Source<'_>,
    view: Viewport,
    orientation: u16,
    threads: usize,
) -> Result<Level2, Error> {
    let zoom = (view.zoom as usize).max(1);
    let shown = |target: usize, window: usize| {
        (target.saturating_mul(100) / zoom).clamp(1, window.saturating_mul(2))
    };
    let region = Region {
        left: view.x0.saturating_mul(2),
        top: view.y0.saturating_mul(2),
        width: shown(view.target.0, view.width),
        height: shown(view.target.1, view.height),
    };
    let level1 = bilinear::<R>(source, region, threads)?;
    let (tw, th) = view.target;
    let canvas = resample_u16::<R>(&level1.rgb, level1.width, level1.height, tw, th, threads)?;
    Ok(orient_level2(canvas, tw, th, orientation))
}

fn orient_level2(canvas: Vec<f32>, w: usize, h: usize, orientation: u16) -> Level2 {
    let (rgb, width, height) = match oriented3(&canvas, w, h, orientation) {
        Some(turned) => turned,
        None => (canvas, w, h),
    };
    Level2 { width, height, rgb }
}

/// Level 1 to level 2: the user crop's region of the `u16` level (the whole
/// frame when there is none) resampled to the canvas that fits `long_edge`
/// on the long side, then oriented. The crop is `x y w h` fractions of the
/// oriented image; cropping level 1 before the resample keeps the crop at
/// full canvas resolution, and the fit and orient are the uncropped path's
/// applied to the cropped region, so an uncropped develop is unchanged.
/// Level 2 is the only `f32` image buffer retained, reused across exposure
/// and look edits; the resample and the orient hold transient `f32` buffers.
pub fn level2<R: Runner>(
    level1: &Level1,
    crop: Option<[f32; 4]>,
    long_edge: usize,
    orientation: u16,
    threads: usize,
) -> Result<Level2, Error> {
    let (w, h) = (level1.width, level1.height);
    if !pixels_ok(w, h) || level1.rgb.len() != w * h * 3 {
        return Err(Error::Size);
    }
    let (sw, sh, canvas) = match crop {
        None => {
            let (dw, dh) = fit(w, h, long_edge);
            (
                dw,
                dh,
                resample_u16::<R>(&level1.rgb, w, h, dw, dh, threads)?,
            )
        }
        Some(fractions) => {
            let (x0, y0, cw, ch) = source_rect(fractions, w, h, orientation).ok_or(Error::Crop)?;
            let region = subimage(&level1.rgb, w, x0, y0, cw, ch).ok_or(Error::Crop)?;
            let (dw, dh) = fit(cw, ch, long_edge);
            (dw, dh, resample_u16::<R>(&region, cw, ch, dw, dh, threads)?)
        }
    };
    Ok(orient_level2(canvas, sw, sh, orientation))
}

/// Level 2 to level 3: per pixel white balance and clip at the camera
/// white, exposure folded into the camera matrix, the contrast when there
/// is one, the look when there is one at its intensity, then the sRGB
/// transfer to 8 bits.
/// Level 2 is already oriented, so the display buffer follows its axes.
/// This is what an exposure, contrast or look edit reruns; level 2 is
/// untouched.
pub fn level3<R: Runner>(
    level2: &Level2,
    wb: [f32; 3],
    color: &CameraColor,
    transfer: &Transfer,
    params: &Params<'_>,
) -> Result<Rgb8, Error> {
    let (dw, dh) = (level2.width, level2.height);
    if !pixels_ok(dw, dh) || level2.rgb.len() != dw * dh * 3 {
        return Err(Error::Size);
    }
    let matrix = exposed::<R>(color, params.exposure);
    let white = lighting_white(params.exposure);
    let sharpen = amount(params.clarity);
    let lighting = amount(params.lighting);
    // Without a base this level 2 is the whole frame: its own maps.
    let whole = [0.0, 0.0, 1.0, 1.0];
    let own = if (sharpen != 0.0 && params.clarity_base.is_none())
        || (lighting != 0.0 && params.lighting_base.is_none())
    {
        frame_maps::<R>(level2, wb, color, params)?
    } else {
        FrameMaps::default()
    };
    let clarity = match (sharpen != 0.0, params.clarity_base) {
        (false, _) => None,
        (true, Some(base)) => Some(base),
        (true, None) => own
            .clarity
            .as_ref()
            .map(|map| ClarityBase { map, frame: whole }),
    };
    let lit = match (lighting != 0.0, params.lighting_base) {
        (false, _) => None,
        (true, Some(base)) => Some(base),
        (true, None) => own
            .lighting
            .as_ref()
            .map(|map| LightingBase { map, frame: whole }),
    };
    let mut out = vec![0u8; dw * dh * 3];
    let threads = thread_count(params.threads, dh);
    let band = band_rows(dh, threads);
    let small_ref = &level2.rgb;
    let matrix_ref = &matrix;
    let (contrast, look) = (params.contrast, params.look);
    // NaN is held to the whole look, as no setting is.
    let intensity = if params.look_intensity.is_nan() {
        1.0
    } else {
        params.look_intensity.clamp(0.0, MAX_LOOK_SHARE)
    };
    // No share of it is no look, and skips its cost.
    let look = look.filter(|_| intensity > 0.0);
    let items: Vec<(usize, &mut [u8])> = out.chunks_mut(band * dw * 3).enumerate().collect();
    R::bands(items, threads, |(band_index, chunk)| {
        let start = band_index * band * dw * 3;
        let Some(input) = small_ref.get(start..start + chunk.len()) else {
            return;
        };
        for (i, (out_px, &[r, g, b])) in chunk
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(input.as_chunks::<3>().0.iter())
            .enumerate()
        {
            let cam = [
                (r * wb[0]).min(1.0),
                (g * wb[1]).min(1.0),
                (b * wb[2]).min(1.0),
            ];
            let rgb = apply(matrix_ref, cam);
            // The pixel's place in a frame `x y w h` of the whole.
            let place = |frame: [f32; 4]| {
                let pixel = start / 3 + i;
                let (x, y) = ((pixel % dw) as f32, (pixel / dw) as f32);
                (
                    frame[0] + (x + 0.5) / dw as f32 * frame[2],
                    frame[1] + (y + 0.5) / dh as f32 * frame[3],
                )
            };
            let rgb = match lit {
                Some(LightingBase { map, frame }) => {
                    let (fx, fy) = place(frame);
                    match map.at(fx, fy) {
                        Some((a, b)) => lighting_pixel::<R>(rgb, lighting, white, a, b),
                        None => rgb,
                    }
                }
                None => rgb,
            };
            let rgb = match contrast {
                Some(contrast) => contrast.apply(rgb),
                None => rgb,
            };
            let rgb = match clarity {
                Some(ClarityBase { map, frame }) => {
                    let (fx, fy) = place(frame);
                    match map.at(fx, fy) {
                        Some(base) => clarity_pixel(rgb, sharpen, base),
                        None => rgb,
                    }
                }
                None => rgb,
            };
            let rgb = match look {
                Some(look) if intensity != 1.0 => {
                    let ([r, g, b], [lr, lg, lb]) = (rgb, look.apply(rgb));
                    [
                        r + intensity * (lr - r),
                        g + intensity * (lg - g),
                        b + intensity * (lb - b),
                    ]
                }
                Some(look) => look.apply(rgb),
                None => rgb,
            };
            *out_px = rgb.map(|v| transfer.encode(v));
        }
    });
    Ok(Rgb8 {
        width: dw,
        height: dh,
        data: out,
    })
}

/// Develops level 1 to 8-bit sRGB at most `long_edge` on its long side, by
/// way of level 2 (crop, resample and orient) then level 3 (the per-pixel
/// pipeline): what the headless verb runs, one frame at a time.
// It composes both stages, so it carries both stages' inputs.
#[allow(clippy::too_many_arguments)]
pub fn render<R: Runner>(
    level1: &Level1,
    crop: Option<[f32; 4]>,
    long_edge: usize,
    orientation: u16,
    wb: [f32; 3],
    color: &CameraColor,
    transfer: &Transfer,
    params: &Params<'_>,
) -> Result<Rgb8, Error> {
    let l2 = level2::<R>(level1, crop, long_edge, orientation, params.threads)?;
    level3::<R>(&l2, wb, color, transfer, params)
}

/// Turns an interleaved three-channel buffer by a TIFF orientation into a
/// fresh buffer of the turned axes: 3 half way round, 6 a quarter turn
/// clockwise, 8 a quarter the other way. Any other orientation, or a
/// buffer that is not its axes, is `None`, left to the caller to keep as it
/// came.
fn oriented3<T: Copy + Default>(
    src: &[T],
    w: usize,
    h: usize,
    orientation: u16,
) -> Option<(Vec<T>, usize, usize)> {
    // A zero axis is left to the caller (both of ours reject it first, by
    // `pixels_ok` and `is_consistent`); guarded here so a future caller
    // cannot reach the zero-width `chunks_exact_mut` or the `w - 1` below.
    if !matches!(orientation, 3 | 6 | 8)
        || w == 0
        || h == 0
        || src.len() != w.checked_mul(h)?.checked_mul(3)?
    {
        return None;
    }
    let (ow, oh) = if orientation == 3 { (w, h) } else { (h, w) };
    let mut data = vec![T::default(); src.len()];
    for (oy, out_row) in data.chunks_exact_mut(ow * 3).enumerate() {
        for (ox, out_px) in out_row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let (x, y) = match orientation {
                3 => (w - 1 - ox, h - 1 - oy),
                6 => (oy, h - 1 - ox),
                _ => (w - 1 - oy, ox),
            };
            let base = (y * w + x) * 3;
            if let Some(px) = src
                .get(base..base + 3)
                .and_then(|s| s.as_chunks::<3>().0.first())
            {
                *out_px = *px;
            }
        }
    }
    Some((data, ow, oh))
}

/// Applies a TIFF orientation to an image: 3 half way round, 6 a quarter
/// turn clockwise, 8 a quarter anticlockwise; anything else, and an
/// inconsistent buffer, is returned as it came.
pub fn orient(image: Rgb8, orientation: u16) -> Rgb8 {
    if !image.is_consistent() {
        return image;
    }
    match oriented3(&image.data, image.width, image.height, orientation) {
        Some((data, width, height)) => Rgb8 {
            width,
            height,
            data,
        },
        None => image,
    }
}
