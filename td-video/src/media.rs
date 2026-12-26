//! Seekable local media. Decode only the selected video frame.
use crate::avi::Avi;
use std::io::{Read, Seek, SeekFrom};
use td_ui::picture::Fitted;

type Result<T> = std::result::Result<T, &'static str>;

const HEADER: &str = "Expected Motion JPEG AVI or YUV4MPEG2 (header up to 1024 bytes)";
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
        if !(1..=4096).contains(&self.width) || !(1..=4096).contains(&self.height) {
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
}

enum Source {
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
        if bytes.starts_with(b"RIFF") {
            let (info, avi, audio) = Avi::open(file, end, budget)?;
            return Ok(Self {
                info,
                audio,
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
            source: Source::Y4m(Planar {
                start,
                stride,
                chroma: (dx, dy),
                full,
            }),
        })
    }

    pub fn render(
        &self,
        file: &mut (impl Read + Seek),
        target: Target,
        raw: &mut Vec<u8>,
        out: &mut Fitted,
        admission: &impl td_alloc::Reservations,
    ) -> Result<()> {
        if target.frame >= self.info.frames {
            return Err("Frame past the end of the video");
        }
        let (offset, size) = match &self.source {
            Source::Y4m(yuv) => (yuv.start + target.frame * yuv.stride as u64, yuv.stride),
            Source::Avi(avi) => avi.span(target.frame)?,
        };
        td_alloc::resize_in(admission, raw, size, 0).map_err(|_| STORAGE)?;
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.read_exact(raw))
            .map_err(|_| "Cannot read video frame")?;
        let Target { width, height, .. } = target;
        if width == 0 || height == 0 || width > 8192 || height > 8192 || width * height > 8 << 20 {
            return Err("Invalid playback surface");
        }
        td_alloc::resize_in(admission, &mut out.bgra, width * height * 4, 0)
            .map_err(|_| STORAGE)?;
        out.width = width;
        out.height = height;
        match &self.source {
            Source::Avi(_) => {
                let rgb = crate::avi::decode(self.info, target, raw, admission)?;
                scale(out, rgb.width, rgb.height, |x, y| {
                    let pos = 3 * (y * rgb.width + x);
                    let [r, g, b] = *rgb.data.get(pos..)?.first_chunk::<3>()?;
                    Some([b, g, r, 255])
                })
            }
            Source::Y4m(yuv) => {
                let planes = raw.strip_prefix(MARKER).ok_or(FRAMES)?;
                let Info { width, height, .. } = self.info;
                let (y, uv) = planes.split_at_checked(width * height).ok_or(FRAMES)?;
                let (u, v) = uv.split_at_checked(uv.len() / 2).ok_or(FRAMES)?;
                let (dx, dy) = yuv.chroma;
                let stride = width.div_ceil(dx);
                scale(out, width, height, |sx, sy| {
                    let c = (sy / dy) * stride + sx / dx;
                    Some(bgra(
                        *y.get(sy * width + sx)?,
                        *u.get(c)?,
                        *v.get(c)?,
                        yuv.full,
                    ))
                })
            }
        }
    }
}

fn scale(
    out: &mut Fitted,
    width: usize,
    height: usize,
    sample: impl Fn(usize, usize) -> Option<[u8; 4]>,
) -> Result<()> {
    for (row, dest) in out.bgra.chunks_exact_mut(4 * out.width).enumerate() {
        let sy = (2 * row + 1) * height / (2 * out.height);
        for (column, pixel) in dest.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let sx = (2 * column + 1) * width / (2 * out.width);
            *pixel = sample(sx, sy).ok_or(FRAMES)?;
        }
    }
    Ok(())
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
        let movie = Movie::open(&mut file, &budget).unwrap();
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
        let jpeg = |colour| {
            let mut encoder = td_jpeg::Encoder::new(8, 8, 92).unwrap();
            encoder
                .encode_rows(&[colour; 192], &td_jpeg::InOrder)
                .unwrap();
            chunk(b"00dc", encoder.finish(&td_jpeg::InOrder).unwrap())
        };
        let movi = chunk(
            b"LIST",
            [
                b"movi".to_vec(),
                jpeg(0),
                chunk(b"JUNK", vec![0]),
                chunk(b"01wb", vec![0; 8]),
                jpeg(255),
            ]
            .concat(),
        );
        chunk(
            b"RIFF",
            [b"AVI ".to_vec(), hdrl, movi, chunk(b"idx1", vec![0xff; 32])].concat(),
        )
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
        let movie = Movie::open(&mut file, &budget).unwrap();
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
