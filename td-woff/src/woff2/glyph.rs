//! WOFF2 sections 5.1–5.3. Measure and write with the same walk.
use super::{put, Bad, Checked, Limit, Reader, Shape, Storage, MAX_SFNT_BYTES};

struct Writer<'a> {
    bytes: Option<&'a mut [u8]>,
    n: usize,
}
impl Writer<'_> {
    fn patch(&mut self, pos: usize, data: &[u8]) -> Checked<()> {
        if let Some(out) = self.bytes.as_deref_mut() {
            put(out, pos, data)?;
        }
        Ok(())
    }
    fn emit(&mut self, data: &[u8]) -> Checked<()> {
        self.patch(self.n, data)?;
        self.n += data.len();
        if self.n > MAX_SFNT_BYTES {
            return Err(Limit("rebuilt glyf"));
        }
        Ok(())
    }
    fn word(&mut self, x: u16) -> Checked<()> {
        self.emit(&x.to_be_bytes())
    }
    fn even(&mut self) -> Checked<()> {
        if self.n & 1 != 0 {
            self.emit(&[0])?;
        }
        Ok(())
    }
}

fn marked(mask: &[u8], i: usize) -> bool {
    mask.get(i / 8).is_some_and(|b| b & (128 >> (i % 8)) != 0)
}

pub(super) fn rebuild(
    bytes: &[u8],
    shape: Shape,
    out: Option<(&mut [u8], &mut [u8])>,
) -> Checked<usize> {
    let mut input = Reader(bytes);
    let version = input.word()?;
    let flags = input.word()?;
    let count = usize::from(input.word()?);
    let index = input.word()?;
    if version != 0 || flags > 1 || count != shape.count || index != u16::from(shape.long) {
        return Err(Bad("glyf header"));
    }
    let mut sizes = Reader(input.take(28)?);
    let mut stream = || -> Checked<Reader<'_>> {
        let n = super::usize_at(sizes.take(4)?, 0, "glyf stream size")?;
        Ok(Reader(input.take(n)?))
    };
    let mut contours = stream()?;
    let mut points = stream()?;
    let mut codes = stream()?;
    let mut data = stream()?;
    let mut components = stream()?;
    let mut boxes = stream()?;
    let mut instructions = stream()?;
    let bbox = boxes.take(4 * count.div_ceil(32))?;
    let overlaps = if flags == 1 {
        input.take(count.div_ceil(8))?
    } else {
        &[]
    };
    if !input.0.is_empty() || contours.0.len() != 2 * count {
        return Err(Bad("glyf stream sizes"));
    }
    let (glyf, loca) = out.unzip();
    let mut glyph = Writer { bytes: glyf, n: 0 };
    let mut offsets = Writer { bytes: loca, n: 0 };
    for i in 0..=count {
        if shape.long {
            offsets.emit(&(glyph.n as u32).to_be_bytes())?;
        } else {
            offsets.word(u16::try_from(glyph.n / 2).map_err(|_| Bad("short loca offset"))?)?;
        }
        if i == count {
            break;
        }
        let n = contours.word()? as i16;
        let explicit = marked(bbox, i);
        if n == 0 {
            if explicit {
                return Err(Bad("empty glyph bounds"));
            }
            continue;
        }
        glyph.word(n as u16)?;
        let bounds = glyph.n;
        glyph.emit(if explicit { boxes.take(8)? } else { &[0; 8] })?;
        if n == -1 {
            if !explicit {
                return Err(Bad("composite bounds"));
            }
            if composite(&mut glyph, &mut components, count)? {
                program(&mut glyph, &mut data, &mut instructions)?;
            }
        } else {
            if n < 0 {
                return Err(Bad("contour count"));
            }
            let mut total = 0u32;
            for _ in 0..n {
                let size = points.short()?;
                if size == 0 {
                    return Err(Bad("empty contour"));
                }
                total += u32::from(size);
                glyph.word(u16::try_from(total - 1).map_err(|_| Bad("contour end"))?)?;
            }
            let flags = codes.take(total as usize)?;
            let start = data;
            let bbox = measure(&mut data, flags)?;
            if !explicit {
                for (k, v) in bbox.iter().enumerate() {
                    glyph.patch(bounds + 2 * k, &v.to_be_bytes())?;
                }
            }
            program(&mut glyph, &mut data, &mut instructions)?;
            simple(&mut glyph, start, flags, marked(overlaps, i))?;
        }
        glyph.even()?;
    }
    for stream in [points, codes, data, components, boxes, instructions] {
        if !stream.0.is_empty() {
            return Err(Bad("unused glyph data"));
        }
    }
    if glyph
        .bytes
        .as_ref()
        .is_some_and(|bytes| bytes.len() != glyph.n)
    {
        return Err(Storage);
    }
    Ok(glyph.n)
}

fn program(out: &mut Writer, data: &mut Reader, instructions: &mut Reader) -> Checked<()> {
    let n = data.short()?;
    out.word(n)?;
    out.emit(instructions.take(usize::from(n))?)
}

fn composite(out: &mut Writer, components: &mut Reader, count: usize) -> Checked<bool> {
    let mut program = false;
    loop {
        let flags = components.word()?;
        let child = components.word()?;
        if usize::from(child) >= count {
            return Err(Bad("component glyph"));
        }
        let transform = match flags & (8 | 64 | 128) {
            0 => 0,
            8 => 2,
            64 => 4,
            128 => 8,
            _ => return Err(Bad("component transform")),
        };
        let args = if flags & 1 != 0 { 4 } else { 2 };
        out.word(flags)?;
        out.word(child)?;
        out.emit(components.take(args + transform)?)?;
        program |= flags & 256 != 0;
        if flags & 32 == 0 {
            return Ok(program);
        }
    }
}

// The low seven bits select magnitude fields and signs. Zero axes
// use only one sign bit. Larger forms interleave x and y high bits.
fn point(data: &mut Reader, flag: u8) -> Checked<(i16, i16)> {
    let tag = u16::from(flag & 127);
    let byte = |d: &mut Reader| d.byte().map(u16::from);
    let (x, y) = match tag {
        0..=9 => (0, ((tag >> 1) << 8) + byte(data)?),
        10..=19 => ((((tag - 10) >> 1) << 8) + byte(data)?, 0),
        20..=83 => {
            let b = byte(data)?;
            let pair = (tag - 20) >> 2;
            (
                1 + (pair / 4) * 16 + (b >> 4),
                1 + (pair % 4) * 16 + (b & 15),
            )
        }
        84..=119 => {
            let pair = (tag - 84) >> 2;
            (
                1 + (pair / 3) * 256 + byte(data)?,
                1 + (pair % 3) * 256 + byte(data)?,
            )
        }
        120..=123 => {
            let first = data.word()?;
            (first >> 4, ((first & 15) << 8) + byte(data)?)
        }
        _ => (data.word()?, data.word()?),
    };
    let sign = |v: u16, positive: bool| {
        let v = i32::from(v);
        i16::try_from(if positive { v } else { -v }).map_err(|_| Bad("point delta"))
    };
    Ok((
        sign(x, tag & 1 != 0)?,
        sign(y, tag & (if tag < 10 { 1 } else { 2 }) != 0)?,
    ))
}

fn measure(data: &mut Reader, flags: &[u8]) -> Checked<[i16; 4]> {
    let (mut x, mut y) = (0i16, 0i16);
    let (mut left, mut top, mut right, mut bottom) = (i16::MAX, i16::MAX, i16::MIN, i16::MIN);
    for &flag in flags {
        let (dx, dy) = point(data, flag)?;
        x = x.checked_add(dx).ok_or(Bad("point x"))?;
        y = y.checked_add(dy).ok_or(Bad("point y"))?;
        left = left.min(x);
        right = right.max(x);
        top = top.min(y);
        bottom = bottom.max(y);
    }
    Ok([left, top, right, bottom])
}

fn axis_bits(delta: i16) -> u8 {
    if delta == 0 {
        16
    } else if delta.unsigned_abs() < 256 {
        2 | if delta > 0 { 16 } else { 0 }
    } else {
        0
    }
}
fn run(out: &mut Writer, flag: u8, n: usize) -> Checked<()> {
    if n > 1 {
        out.emit(&[flag | 8, (n - 1) as u8])
    } else if n == 1 {
        out.emit(&[flag])
    } else {
        Ok(())
    }
}
// Re-read the triplets for flags, x and y. No per-point array.
fn simple(out: &mut Writer, start: Reader, flags: &[u8], overlap: bool) -> Checked<()> {
    let mut data = start;
    let (mut last, mut n) = (0, 0);
    for (i, &code) in flags.iter().enumerate() {
        let (x, y) = point(&mut data, code)?;
        let mut flag = u8::from(code & 128 == 0) | axis_bits(x) | (axis_bits(y) << 1);
        if i == 0 && overlap {
            flag |= 64;
        }
        if flag != last || n == 256 {
            run(out, last, n)?;
            n = 0;
        }
        last = flag;
        n += 1;
    }
    run(out, last, n)?;
    for vertical in [false, true] {
        let mut data = start;
        for &code in flags {
            let (x, y) = point(&mut data, code)?;
            let delta = if vertical { y } else { x };
            match delta.unsigned_abs() {
                0 => (),
                n if n < 256 => out.emit(&[n as u8])?,
                _ => out.word(delta as u16)?,
            }
        }
    }
    Ok(())
}
