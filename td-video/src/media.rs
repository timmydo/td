//! Seekable local media. Decode only the selected video frame.
use crate::avi::Avi;
use std::io::{Read, Seek, SeekFrom};
use td_ui::picture::Fitted;

type Result<T> = std::result::Result<T, &'static str>;

const HEADER: &str = "Expected VP8 WebM/IVF, VP8 or MJPEG MKV, MJPEG AVI or YUV4MPEG2";
const MAX_AXIS: usize = 4096;
const MAX_SURFACE: usize = 8192;
const SIZE: &str = "Expected a video size within 4096 by 4096";
const RATE: &str = "Expected a frame rate between 1 and 240 fps";
const FRAMES: &str = "Expected whole frames with plain FRAME headers";
const MARKER: &[u8] = b"FRAME\n";
const STORAGE: &str = "Not enough memory for video";

#[derive(Clone, Copy, Debug)]
pub struct Info {
    pub width: usize,
    pub height: usize,
    pub numerator: u64,
    pub denominator: u64,
    pub frames: u64,
    pub format: &'static str,
}

impl Info {
    pub fn checked(self) -> Result<Self> {
        if !(1..=MAX_AXIS).contains(&self.width) || !(1..=MAX_AXIS).contains(&self.height) {
            return Err(SIZE);
        }
        let d = self.denominator;
        if d == 0 || d > 1_000_000 || self.numerator < d || self.numerator > 240 * d {
            return Err(RATE);
        }
        if !(1..=100_000_000).contains(&self.frames) {
            return Err(FRAMES);
        }
        Ok(self)
    }
}

pub struct Movie {
    pub info: Info,
    pub audio: Option<crate::audio::Pcm>,
    source: Source,
    stream: VideoState,
}

enum Source {
    Indexed(crate::container::Index),
    Avi(Avi),
    Y4m(Planar),
}

struct Planar {
    start: u64,
    stride: usize,
    chroma: (usize, usize),
    full: bool,
}

fn ratio(value: &str) -> Option<(u64, u64)> {
    let (a, b) = value.split_once(':')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

impl Movie {
    pub fn open(file: &mut (impl Read + Seek), budget: &td_alloc::Budget) -> Result<Self> {
        let end = file.seek(SeekFrom::End(0)).map_err(|_| FRAMES)?;
        file.rewind().map_err(|_| FRAMES)?;
        let mut buf = [0; 1024];
        let bytes = buf.get_mut(..end.min(1024) as usize).ok_or(HEADER)?;
        file.read_exact(bytes).map_err(|_| HEADER)?;
        let ivf = bytes.starts_with(b"DKIF");
        if ivf || bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
            let (info, index, audio) = if ivf {
                let (info, index) = crate::container::ivf(file, end, budget)?;
                (info, index, None)
            } else {
                crate::container::matroska(file, end, budget)?
            };
            return Ok(Self {
                info,
                stream: VideoState::default(),
                audio,
                source: Source::Indexed(index),
            });
        }
        if bytes.starts_with(b"RIFF") {
            let (info, avi, audio) = Avi::open(file, end, budget)?;
            return Ok(Self {
                info,
                audio,
                stream: VideoState::default(),
                source: Source::Avi(avi),
            });
        }
        let newline = bytes.iter().position(|&b| b == b'\n').ok_or(HEADER)?;
        let line = bytes.get(..newline).ok_or(HEADER)?;
        let start = line.len() as u64 + 1;
        let mut fields = std::str::from_utf8(line)
            .map_err(|_| HEADER)?
            .split_ascii_whitespace();
        if fields.next() != Some("YUV4MPEG2") {
            return Err(HEADER);
        }
        let (mut width, mut height, mut rate, mut chroma) = (None, None, None, None);
        let mut full = false;
        for field in fields {
            let (tag, value) = field.split_at_checked(1).ok_or(HEADER)?;
            match tag {
                "W" if width.is_none() => width = Some(value.parse::<usize>().map_err(|_| SIZE)?),
                "H" if height.is_none() => height = Some(value.parse::<usize>().map_err(|_| SIZE)?),
                "F" if rate.is_none() => rate = Some(ratio(value).ok_or(RATE)?),
                "I" if matches!(value, "p" | "?") => {}
                "I" => return Err("Only progressive video is supported"),
                "A" => {
                    let (a, b) = ratio(value).ok_or(HEADER)?;
                    if a != 0 && a != b {
                        return Err("Only square pixels are supported");
                    }
                }
                "C" if chroma.is_none() => {
                    chroma = Some(match value {
                        "420" | "420jpeg" | "420mpeg2" | "420paldv" => (2, 2),
                        "422" => (2, 1),
                        "444" => (1, 1),
                        _ => return Err("Expected 8-bit planar 420, 422 or 444 video"),
                    })
                }
                "X" => {
                    if let Some(range) = value.strip_prefix("COLORRANGE=") {
                        full = match range {
                            "FULL" => true,
                            "LIMITED" => false,
                            _ => return Err("Unknown colour range"),
                        };
                    }
                }
                _ => return Err(HEADER),
            }
        }
        let (numerator, denominator) = rate.ok_or(RATE)?;
        let info = Info {
            width: width.ok_or(SIZE)?,
            height: height.ok_or(SIZE)?,
            numerator,
            denominator,
            frames: 1,
            format: "Y4M",
        }
        .checked()?;
        let Info { width, height, .. } = info;
        let (dx, dy) = chroma.unwrap_or((2, 2));
        let stride = MARKER.len() + width * height + 2 * width.div_ceil(dx) * height.div_ceil(dy);
        let payload = end - start;
        let frames = payload / stride as u64;
        if !payload.is_multiple_of(stride as u64) {
            return Err(FRAMES);
        }
        Ok(Self {
            info: Info { frames, ..info }.checked()?,
            audio: None,
            stream: VideoState::default(),
            source: Source::Y4m(Planar {
                start,
                stride,
                chroma: (dx, dy),
                full,
            }),
        })
    }

    // Only the window knows whether a decoded picture reached the front.
    pub fn retain_display(&mut self, frame: u64) {
        let Source::Indexed(index) = &self.source else {
            return;
        };
        if index.vp8
            && self.stream.retained != Some(frame)
            && index
                .locate(frame)
                .is_ok_and(|goal| goal + 1 == self.stream.next)
            && self.stream.decoder.yuv_row(0).is_some()
        {
            self.stream.decoder.retain_display();
            self.stream.retained = Some(frame);
        }
    }

    pub fn render(
        &mut self,
        file: &mut (impl Read + Seek),
        target: Target,
        raw: &mut Vec<u8>,
        out: &mut Fitted,
        admission: &impl td_alloc::Reservations,
    ) -> Result<()> {
        if target.frame >= self.info.frames {
            return Err("Frame past the end of the video");
        }

        let Target { width, height, .. } = target;
        if width == 0
            || height == 0
            || width > MAX_SURFACE
            || height > MAX_SURFACE
            || width * height > 8 << 20
        {
            return Err("Invalid playback surface");
        }
        td_alloc::resize_in(admission, &mut out.bgra, width * height * 4, 0)
            .map_err(|_| STORAGE)?;
        out.width = width;
        out.height = height;
        match &self.source {
            Source::Indexed(index) if index.vp8 => {
                if self.stream.retained == Some(target.frame) {
                    return planar(out, self.info, (2, 2), false, |row| {
                        self.stream.decoder.retained_yuv_row(row)
                    });
                }
                self.stream
                    .picture(index, target.frame, self.info, file, raw, admission)?;
                planar(out, self.info, (2, 2), false, |row| {
                    self.stream.decoder.yuv_row(row)
                })
            }
            Source::Avi(_) | Source::Indexed(_) => {
                let (offset, size) = match &self.source {
                    Source::Avi(avi) => avi.span(target.frame)?,
                    Source::Indexed(index) => {
                        let p = index
                            .packets
                            .get(index.locate(target.frame)?)
                            .ok_or(FRAMES)?;
                        (p.offset, p.bytes)
                    }
                    _ => return Err(FRAMES),
                };
                read_frame(file, offset, size, raw, admission)?;
                let rgb = crate::avi::decode(self.info, target, raw, admission)?;
                if (rgb.width, rgb.height) == (width, height) {
                    for (pixel, &[r, g, b]) in out
                        .bgra
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(rgb.data.as_chunks::<3>().0)
                    {
                        *pixel =
                            (0xff00_0000 | u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b))
                                .to_le_bytes();
                    }
                    return Ok(());
                }
                resample(out, rgb.width, rgb.height, |sy, positions, dest| {
                    let start = 3 * sy * rgb.width;
                    let src = rgb
                        .data
                        .get(start..start + 3 * rgb.width)
                        .ok_or(FRAMES)?
                        .as_chunks::<3>()
                        .0;
                    for (p, &sx) in dest.iter_mut().zip(positions) {
                        let &[r, g, b] = src.get(usize::from(sx)).ok_or(FRAMES)?;
                        *p = [b, g, r, 255];
                    }
                    Ok(())
                })
            }
            Source::Y4m(yuv) => {
                read_frame(
                    file,
                    yuv.start + target.frame * yuv.stride as u64,
                    yuv.stride,
                    raw,
                    admission,
                )?;
                let planes = raw.strip_prefix(MARKER).ok_or(FRAMES)?;
                let Info { width, height, .. } = self.info;
                let (y, uv) = planes.split_at_checked(width * height).ok_or(FRAMES)?;
                let (u, v) = uv.split_at_checked(uv.len() / 2).ok_or(FRAMES)?;
                let (dx, dy) = yuv.chroma;
                let stride = width.div_ceil(dx);
                planar(out, self.info, yuv.chroma, yuv.full, |row| {
                    let c = (row / dy) * stride;
                    Some((
                        y.get(row * width..row * width + width)?,
                        u.get(c..c + stride)?,
                        v.get(c..c + stride)?,
                    ))
                })
            }
        }
    }
}

fn planar<'a>(
    out: &mut Fitted,
    info: Info,
    (dx, dy): (usize, usize),
    full: bool,
    row_at: impl Fn(usize) -> Option<(&'a [u8], &'a [u8], &'a [u8])>,
) -> Result<()> {
    let Info { width, height, .. } = info;
    let native = (out.width, out.height) == (width, height) && dx == 2 && width.is_multiple_of(2);
    if native && dy == 2 && width.is_multiple_of(32) {
        for (i, rows) in out.bgra.chunks_mut(8 * width).enumerate() {
            let (y, u, v) = row_at(2 * i).ok_or(FRAMES)?;
            let (top, bottom) = rows.split_at_mut_checked(4 * width).ok_or(FRAMES)?;
            if bottom.is_empty() {
                native_row(top, y, u, v, full);
            } else {
                let (other, _, _) = row_at(2 * i + 1).ok_or(FRAMES)?;
                paired_rows(top, bottom, y, other, u, v, full);
            }
        }
        return Ok(());
    }
    if native {
        for (row, dest) in out.bgra.chunks_exact_mut(4 * width).enumerate() {
            let (y, u, v) = row_at(row).ok_or(FRAMES)?;
            native_row(dest, y, u, v, full);
        }
        return Ok(());
    }
    // For modest reductions and enlargement, converting a whole
    // source row is faster than gathering three channels per pixel.
    let packed = dx == 2 && width.is_multiple_of(2) && width <= out.width * 4;
    let mut scratch = [0u8; 4 * MAX_AXIS];
    resample(out, width, height, |sy, positions, dest| {
        let (luma, cb, cr) = row_at(sy).ok_or(FRAMES)?;
        if packed {
            let row = scratch.get_mut(..4 * width).ok_or(SIZE)?;
            native_row(row, luma, cb, cr, full);
            let pixels = row.as_chunks::<4>().0;
            for (pixel, &column) in dest.iter_mut().zip(positions) {
                *pixel = *pixels.get(usize::from(column)).ok_or(FRAMES)?;
            }
        } else {
            for (pixel, &column) in dest.iter_mut().zip(positions) {
                let sx = usize::from(column);
                let c = if dx == 2 { sx / 2 } else { sx };
                *pixel = bgra(
                    *luma.get(sx).ok_or(FRAMES)?,
                    *cb.get(c).ok_or(FRAMES)?,
                    *cr.get(c).ok_or(FRAMES)?,
                    full,
                );
            }
        }
        Ok(())
    })
}

// Nearest-neighbour sample centres are identical across rows.
// When enlarging, reuse every repeated row including its conversion.
fn resample(
    out: &mut Fitted,
    width: usize,
    height: usize,
    mut draw: impl FnMut(usize, &[u16], &mut [[u8; 4]]) -> Result<()>,
) -> Result<()> {
    let mut columns = [0u16; MAX_SURFACE];
    let positions = columns.get_mut(..out.width).ok_or(SIZE)?;
    for (x, sx) in positions.iter_mut().enumerate() {
        *sx = ((2 * x + 1) * width / (2 * out.width)) as u16;
    }
    let mut previous: Option<(usize, &[u8])> = None;
    for (row, dest) in out.bgra.chunks_exact_mut(4 * out.width).enumerate() {
        let sy = (2 * row + 1) * height / (2 * out.height);
        if let Some((_, prior)) = previous.filter(|&(y, _)| y == sy) {
            dest.copy_from_slice(prior);
        } else {
            draw(sy, positions, dest.as_chunks_mut::<4>().0)?;
        }
        previous = Some((sy, dest));
    }
    Ok(())
}

// Two 4:2:0 rows share chroma. Compare whole luma strips before
// repeating a conversion. Keep nonuniform strips on the vector loop.
fn paired_rows(
    top: &mut [u8],
    bottom: &mut [u8],
    first: &[u8],
    second: &[u8],
    u: &[u8],
    v: &[u8],
    full: bool,
) {
    let output = top
        .as_chunks_mut::<128>()
        .0
        .iter_mut()
        .zip(bottom.as_chunks_mut::<128>().0);
    let luma = first
        .as_chunks::<32>()
        .0
        .iter()
        .zip(second.as_chunks::<32>().0);
    let chroma = u.as_chunks::<16>().0.iter().zip(v.as_chunks::<16>().0);
    for (((a, b), (y, z)), (cb, cr)) in output.zip(luma).zip(chroma) {
        let &[level, ..] = y;
        let &[blue, ..] = cb;
        let &[red, ..] = cr;
        if *y == [level; 32] && *cb == [blue; 16] && *cr == [red; 16] {
            a.as_chunks_mut::<4>()
                .0
                .fill(pair_pixel(level, blue, red, full));
        } else {
            native_row(a, y, cb, cr, full);
        }
        if y == z {
            b.copy_from_slice(a);
        } else {
            native_row(b, z, cb, cr, full);
        }
    }
}

// Load adjacent luma samples as a word. Their chroma is shared, so
// the compiler can handle several pairs in parallel.
fn native_row(dest: &mut [u8], y: &[u8], u: &[u8], v: &[u8], full: bool) {
    if full {
        convert::<true>(dest, y, u, v)
    } else {
        convert::<false>(dest, y, u, v)
    }
}

fn convert<const FULL: bool>(dest: &mut [u8], luma: &[u8], cb: &[u8], cr: &[u8]) {
    let pairs = dest.as_chunks_mut::<4>().0.as_chunks_mut::<2>().0;
    for (((out, y), &u), &v) in pairs
        .iter_mut()
        .zip(luma.as_chunks::<2>().0)
        .zip(cb)
        .zip(cr)
    {
        let word = u16::from_le_bytes(*y);
        *out = [
            pair_pixel(word as u8, u, v, FULL),
            pair_pixel((word >> 8) as u8, u, v, FULL),
        ];
    }
}

// Half the BT.601 coefficients with the output centred on zero.
// Only V has odd coefficients, so flooring its half
// before the final shift preserves the original rounding exactly.
#[inline(always)]
fn pair_pixel(y: u8, u: u8, v: u8, full: bool) -> [u8; 4] {
    let half = (v >> 1) as i16 - 64;
    let (y, u, v) = (y as i16, u as i16 - 128, v as i16 - 128);
    // (y - 16) * 149 + 64 - 128 * 128, rebased to fit i16.
    let l = if full {
        (y - 128) * 128 + 64
    } else {
        (y - 128) * 149 + 368
    };
    let (b, g, r) = if full {
        (
            l.saturating_add(227 * u),
            l.saturating_add(-44 * u - 92 * v + half),
            l.saturating_add(179 * v + half),
        )
    } else {
        // Split 258 * u because 258 * -128 would overflow. Both
        // terms have the same sign, so early saturation is exact.
        (
            l.saturating_add(u << 8).saturating_add(2 * u),
            l.saturating_add(-50 * u - 104 * v),
            l.saturating_add(204 * v + half),
        )
    };
    // Doubling with saturation clips to a signed byte in the high
    // half. Undo the bias and pack one little-endian BGRA word.
    let sat = |n: i16| (n.saturating_add(n) as u16 >> 8) ^ 128;
    let lo = sat(b) | (sat(g) << 8);
    let hi = sat(r) | 0xff00;
    (lo as u32 | (hi as u32) << 16).to_le_bytes()
}

fn read_frame(
    file: &mut (impl Read + Seek),
    offset: u64,
    size: usize,
    raw: &mut Vec<u8>,
    admission: &impl td_alloc::Reservations,
) -> Result<()> {
    td_alloc::resize_in(admission, raw, size, 0).map_err(|_| STORAGE)?;
    file.seek(SeekFrom::Start(offset))
        .and_then(|_| file.read_exact(raw))
        .map_err(|_| "Cannot read video frame")
}

#[derive(Default)]
struct VideoState {
    decoder: td_webp::Vp8Decoder,
    retained: Option<u64>,
    next: usize,
}

impl VideoState {
    fn picture(
        &mut self,
        index: &crate::container::Index,
        frame: u64,
        info: Info,
        file: &mut (impl Read + Seek),
        raw: &mut Vec<u8>,
        admission: &impl td_alloc::Reservations,
    ) -> Result<()> {
        const BAD: &str = "Cannot decode VP8 frame";
        let goal = index.locate(frame)?;
        if self.next != goal + 1 || self.decoder.yuv_row(0).is_none() {
            // A late display may skip pictures, but the decoder needs the
            // reference updates, including invisible packets.
            let start = if self.next <= goal { self.next } else { 0 };
            let mut from = goal;
            while from > start && !index.packets.get(from).ok_or(BAD)?.key {
                if goal - from >= 512 {
                    return Err("VP8 seek exceeds 512 dependent frames");
                }
                from -= 1;
            }
            // A keyframe resets prediction without releasing the window's
            // retained display. Advance the cursor only on success.
            for (i, p) in index
                .packets
                .get(from..=goal)
                .ok_or(BAD)?
                .iter()
                .enumerate()
            {
                read_frame(file, p.offset, p.bytes, raw, admission)?;
                let tag = *raw.first().ok_or(BAD)?;
                if (tag & 1 == 0) != p.key || (tag & 16 != 0) != p.show {
                    return Err(BAD);
                }
                if p.key {
                    let h = td_webp::vp8_header(raw).map_err(|_| BAD)?;
                    if (h.width, h.height) != (info.width, info.height) {
                        return Err("VP8 dimensions changed");
                    }
                }
                let visible = self.decoder.advance(admission, raw).map_err(|e| match e {
                    td_webp::Error::Allocation => STORAGE,
                    _ => BAD,
                })?;
                if visible != p.show {
                    return Err(BAD);
                }
                self.next = from + i + 1;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub frame: u64,
    pub width: usize,
    pub height: usize,
}

// BT.601, rounded after conversion. The raster takes premultiplied BGRA.
fn bgra(y: u8, u: u8, v: u8, full: bool) -> [u8; 4] {
    let (y, u, v) = (i32::from(y), i32::from(u) - 128, i32::from(v) - 128);
    let (b, g, r) = if full {
        let l = 256 * y;
        (l + 454 * u, l - 88 * u - 183 * v, l + 359 * v)
    } else {
        let l = 298 * (y - 16);
        (l + 516 * u, l - 100 * u - 208 * v, l + 409 * v)
    };
    let sample = |n: i32| ((n + 128) >> 8).clamp(0, 255) as u8;
    [sample(b), sample(g), sample(r), 255]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use std::io::Cursor;
    use td_alloc::Budget;

    #[test]
    fn full_range_and_subsampled_odd_edges() {
        let mut data = b"YUV4MPEG2 W3 H1 F30000:1001 Ip C420 XCOLORRANGE=FULL\nFRAME\n".to_vec();
        data.extend([0, 255, 76, 128, 85, 128, 255]);
        let budget = Budget::new(4096).unwrap();
        let mut file = Cursor::new(data);
        let mut movie = Movie::open(&mut file, &budget).unwrap();
        let target = Target {
            frame: 0,
            width: 3,
            height: 1,
        };
        let mut out = crate::player::empty();
        let mut raw = Vec::new();
        assert!(movie
            .render(
                &mut file,
                target,
                &mut raw,
                &mut out,
                &td_alloc::Alloc::new(0)
            )
            .is_err());
        movie
            .render(&mut file, target, &mut raw, &mut out, &budget)
            .unwrap();
        assert_eq!(&out.bgra[..8], &[0, 0, 0, 255, 255, 255, 255, 255]);
        assert_eq!(&out.bgra[8..], &[0, 0, 254, 255]);
        file.get_mut().pop();
        assert!(movie
            .render(&mut file, target, &mut raw, &mut out, &budget)
            .is_err());
    }

    #[test]
    fn packed_conversion_matches_bt601_in_both_ranges() {
        // Enumerate the full cube in release mode. Sweep chroma edges
        // and rounding boundaries on every debug run.
        let y = std::array::from_fn::<_, 256, _>(|i| i as u8);
        let mut pixels = [0u8; 1024];
        for full in [false, true] {
            for u in 0..=255u8 {
                if cfg!(debug_assertions) && !matches!(u,0..=2|16|64|126..=130|235|253..=255) {
                    continue;
                }
                for v in 0..=255u8 {
                    native_row(&mut pixels, &y, &[u; 128], &[v; 128], full);
                    for (pixel, &level) in pixels.as_chunks::<4>().0.iter().zip(&y) {
                        assert_eq!(*pixel, bgra(level, u, v, full), "{level} {u} {v} {full}");
                    }
                }
            }
        }
    }

    #[test]
    fn subsampling_and_luma_both_govern_strip_reuse() {
        let info = Info {
            width: 96,
            height: 3,
            numerator: 1,
            denominator: 1,
            frames: 1,
            format: "Y4M",
        };
        let mut out = crate::player::empty();
        out.width = 96;
        out.height = 3;
        out.bgra.resize(96 * 3 * 4, 0);
        let mut y = [53; 288];
        for i in 32..64 {
            y[i] = i as u8;
            y[i + 96] = i as u8;
        }
        y[96 + 17] = 200;
        let mut u = [105; 144];
        u[48..96].fill(179);
        let mut v = [162; 144];
        for (cb, cr) in [(230, 162), (105, 255)] {
            u[47] = cb;
            v[32] = cr;
            for full in [true, false] {
                for dy in [1, 2] {
                    planar(&mut out, info, (2, dy), full, |r| {
                        let c = r / dy * 48;
                        Some((&y[96 * r..96 * r + 96], &u[c..c + 48], &v[c..c + 48]))
                    })
                    .unwrap();
                    for (i, pixel) in out.bgra.as_chunks::<4>().0.iter().enumerate() {
                        let c = (i / 96 / dy) * 48 + (i % 96) / 2;
                        assert_eq!(*pixel, bgra(y[i], u[c], v[c], full));
                    }
                }
            }
        }
    }

    #[test]
    fn fitted_planar_pixels_match_scalar_centres() {
        let y: Vec<u8> = (0..1024).map(|i| (i * 13) as u8).collect();
        for (width, dx) in [(32, 2), (31, 2), (32, 1)] {
            let height = 7;
            let info = Info {
                width,
                height,
                numerator: 1,
                denominator: 1,
                frames: 1,
                format: "Y4M",
            };
            for (w, h) in [(1, 1), (16, 4), (19, 5), (32, 7), (79, 17), (8192, 1)] {
                let mut out = crate::player::empty();
                out.width = w;
                out.height = h;
                out.bgra.resize(w * h * 4, 0);
                for full in [false, true] {
                    planar(&mut out, info, (dx, 2), full, |r| {
                        let a = r * width;
                        let c = (r / 2) * width.div_ceil(dx);
                        Some((&y[a..a + width], &y[300 + c..], &y[600 + c..]))
                    })
                    .unwrap();
                    for (i, p) in out.bgra.as_chunks::<4>().0.iter().enumerate() {
                        let x = (2 * (i % w) + 1) * width / (2 * w);
                        let r = (2 * (i / w) + 1) * height / (2 * h);
                        let c = (r / 2) * width.div_ceil(dx) + x / dx;
                        assert_eq!(*p, bgra(y[r * width + x], y[300 + c], y[600 + c], full));
                    }
                }
            }
        }
    }

    #[test]
    fn invalid_headers_and_truncated_payloads() {
        let budget = Budget::new(4096).unwrap();
        for field in ["It", "A4:3", "C420p10", "F60:1", "Cmono", "W4097"] {
            let bytes = format!("YUV4MPEG2 W1 H1 F2:1 {field}\nFRAME\nxxx");
            assert!(Movie::open(&mut Cursor::new(bytes), &budget).is_err());
        }
        for rate in ["0:1", "1:0", "241:1", "1:18446744073709551615"] {
            let bytes = format!("YUV4MPEG2 W1 H1 F{rate}\nFRAME\nxxx");
            assert!(Movie::open(&mut Cursor::new(bytes), &budget).is_err());
        }
        let bytes = b"YUV4MPEG2 W1 H1 F25:1\nFRAME\nxxx";
        for cut in 0..bytes.len() {
            assert!(Movie::open(&mut Cursor::new(&bytes[..cut]), &budget).is_err());
        }
    }

    fn chunk(name: &[u8; 4], mut data: Vec<u8>) -> Vec<u8> {
        let n = data.len() as u32;
        if n % 2 == 1 {
            data.push(0);
        }
        [name.as_slice(), &n.to_le_bytes(), &data].concat()
    }

    fn avi() -> Vec<u8> {
        avi_with_first_frame(&[0; 192])
    }

    fn avi_with_first_frame(first: &[u8; 192]) -> Vec<u8> {
        let mut h = [0; 56];
        h[..8].copy_from_slice(b"vidsMJPG");
        h[20] = 1;
        h[24] = 30;
        h[32] = 2;
        let mut f = [0; 40];
        f[0] = 40;
        f[4] = 8;
        f[8] = 8;
        f[12] = 1;
        f[14] = 24;
        f[16..20].copy_from_slice(b"MJPG");
        let stream = chunk(
            b"LIST",
            [
                b"strl".to_vec(),
                chunk(b"strh", h.to_vec()),
                chunk(b"strf", f.to_vec()),
            ]
            .concat(),
        );
        let mut audio = [0u8; 56];
        audio[..4].copy_from_slice(b"auds");
        audio[20] = 2;
        audio[24..28].copy_from_slice(&96000u32.to_le_bytes());
        audio[32] = 4;
        audio[44] = 2;
        let sound = chunk(
            b"LIST",
            [
                b"strl".to_vec(),
                chunk(b"strh", audio.to_vec()),
                chunk(
                    b"strf",
                    vec![1, 0, 1, 0, 128, 187, 0, 0, 0, 119, 1, 0, 2, 0, 16, 0],
                ),
            ]
            .concat(),
        );
        let hdrl = chunk(b"LIST", [b"hdrl".to_vec(), stream, sound].concat());
        let jpeg = |rgb: &[u8; 192]| {
            let mut encoder = td_jpeg::Encoder::new(8, 8, 92).unwrap();
            encoder.encode_rows(rgb, &td_jpeg::InOrder).unwrap();
            chunk(b"00dc", encoder.finish(&td_jpeg::InOrder).unwrap())
        };
        let movi = chunk(
            b"LIST",
            [
                b"movi".to_vec(),
                jpeg(first),
                chunk(b"JUNK", vec![0]),
                chunk(b"01wb", vec![0; 8]),
                jpeg(&[255; 192]),
            ]
            .concat(),
        );
        chunk(
            b"RIFF",
            [b"AVI ".to_vec(), hdrl, movi, chunk(b"idx1", vec![0xff; 32])].concat(),
        )
    }

    #[test]
    fn fitted_mjpeg_matches_native_pixel_centres() {
        let budget = Budget::new(1 << 20).unwrap();
        let rgb = std::array::from_fn(|i| (i * 47) as u8);
        let mut file = Cursor::new(avi_with_first_frame(&rgb));
        let mut movie = Movie::open(&mut file, &budget).unwrap();
        let mut raw = Vec::new();
        let mut out = crate::player::empty();
        let mut render = |n| {
            movie
                .render(
                    &mut file,
                    Target {
                        frame: 0,
                        width: n,
                        height: n,
                    },
                    &mut raw,
                    &mut out,
                    &budget,
                )
                .unwrap();
            out.bgra.as_chunks::<4>().0.to_vec()
        };
        let native = render(8);
        assert_ne!(native[0], native[63]);
        for side in [7, 13] {
            let fit = render(side);
            let source = |i| (2 * i + 1) * 8 / (2 * side);
            for (i, pixel) in fit.iter().enumerate() {
                assert_eq!(*pixel, native[source(i / side) * 8 + source(i % side)]);
            }
        }
    }

    #[test]
    fn avi_audio_format_and_alignment() {
        let budget = Budget::new(4096).unwrap();
        let mut file = Cursor::new(avi());
        let movie = Movie::open(&mut file, &budget).unwrap();
        assert_eq!(movie.audio.unwrap().length(), 4);
        let bytes = file.get_mut();
        let at = bytes.windows(4).rposition(|w| w == b"strf").unwrap() + 8;
        bytes[at + 12] = 1;
        assert!(Movie::open(&mut file, &budget).is_err());
        file.get_mut()[at] = 85; // compressed audio
        assert!(Movie::open(&mut file, &budget).unwrap().audio.is_none());
    }

    #[test]
    fn avi_index_skips_padding_and_audio_and_ignores_untrusted_idx1() {
        let budget = Budget::new(4096).unwrap();
        let mut file = Cursor::new(avi());
        let mut movie = Movie::open(&mut file, &budget).unwrap();
        assert_eq!(movie.info.frames, 2);
        assert_eq!(movie.info.numerator, 30);
        let mut out = crate::player::empty();
        let mut raw = Vec::new();
        for frame in [1, 0, 1] {
            movie
                .render(
                    &mut file,
                    Target {
                        frame,
                        width: 8,
                        height: 8,
                    },
                    &mut raw,
                    &mut out,
                    &budget,
                )
                .unwrap();
            assert_eq!(out.bgra[0], frame as u8 * 255);
        }
        let bytes = file.get_mut();
        let first = bytes.windows(4).position(|w| w == b"00dc").unwrap();
        bytes[first + 4..first + 8].fill(255);
        assert!(Movie::open(&mut file, &budget).is_err());
    }
}
