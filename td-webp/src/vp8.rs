//! VP8 decoding, as specified by RFC 6386.
use super::vp8_tables::{AC_Q, BMODE_PROBS, COEFF_PROBS, DC_Q, UPDATE_PROBS};
use crate::{Error, Header, Rgba8};
use td_std::prelude::*;
mod inter;
use inter::{Motion, MotionProbs};

fn at<T: Copy>(s: &[T], i: usize) -> Result<T, Error> {
    s.get(i).copied().ok_or(Error::Bitstream)
}
fn put<T>(s: &mut [T], i: usize, v: T) -> Result<(), Error> {
    *s.get_mut(i).ok_or(Error::Bitstream)? = v;
    Ok(())
}
fn zeros<T: Clone>(
    admission: &impl td_alloc::Reservations,
    n: usize,
    v: T,
) -> Result<Vec<T>, Error> {
    let mut out = Vec::new();
    td_alloc::reserve_vec_exact(admission, &mut out, n).map_err(|_| Error::Allocation)?;
    out.resize(n, v);
    Ok(out)
}

struct Bool<'a> {
    bytes: &'a [u8],
    pos: usize,
    value: u32,
    range: u32,
    shifts: u32,
    initialized: bool,
    work: usize,
    limit: usize,
}
impl<'a> Bool<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 2,
            value: 0,
            range: 255,
            shifts: 0,
            initialized: false,
            work: 0,
            limit: crate::MAX_WORK,
        }
    }
    #[inline]
    fn bit(&mut self, probability: u8) -> Result<bool, Error> {
        if !self.initialized {
            self.value = (u32::from(at(self.bytes, 0)?) << 8) | u32::from(at(self.bytes, 1)?);
            self.initialized = true;
        }
        if self.work >= self.limit {
            return Err(Error::Limit);
        }
        self.work += 1;
        let split = 1 + (((self.range - 1) * u32::from(probability)) >> 8);
        let one = self.value >= split << 8;
        if one {
            self.value -= split << 8;
            self.range -= split;
        } else {
            self.range = split;
        }
        // The selected interval is in 1..=254. Normalize in one shift,
        // fetching at most one byte at the exact original read boundary.
        let shift = self.range.leading_zeros() - 24;
        self.value <<= shift;
        self.range <<= shift;
        self.shifts += shift;
        if self.shifts >= 8 {
            self.shifts -= 8;
            self.value |= u32::from(at(self.bytes, self.pos)?) << self.shifts;
            self.pos += 1;
        }
        Ok(one)
    }
    fn literal(&mut self, n: usize) -> Result<i32, Error> {
        let mut value = 0;
        for _ in 0..n {
            value = (value << 1) | i32::from(self.bit(128)?);
        }
        Ok(value)
    }
    fn signed(&mut self, n: usize) -> Result<i32, Error> {
        let v = self.literal(n)?;
        Ok(if self.bit(128)? { -v } else { v })
    }
    fn optional(&mut self, n: usize) -> Result<i32, Error> {
        if self.bit(128)? {
            self.signed(n)
        } else {
            Ok(0)
        }
    }
    fn tree(&mut self, tree: &[i8], probs: &[u8], start: usize) -> Result<usize, Error> {
        let mut p = start;
        for _ in 0..12 {
            let branch = usize::from(self.bit(at(probs, p / 2)?)?);
            let next = at(tree, p + branch)?;
            if next <= 0 {
                return Ok((-i32::from(next)) as usize);
            }
            p = next as usize;
        }
        Err(Error::Bitstream)
    }
}
#[derive(Clone, Copy)]
struct Entropy {
    probs: [u8; 1056],
    y_mode: [u8; 4],
    uv_mode: [u8; 3],
    motion: MotionProbs,
}

impl Default for Entropy {
    fn default() -> Self {
        Self {
            probs: COEFF_PROBS,
            y_mode: [112, 86, 140, 37],
            uv_mode: [162, 101, 204],
            motion: MotionProbs::default(),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct State {
    entropy: Entropy,
    segment_absolute: bool,
    segment_quant: [i32; 4],
    segment_filter: [i32; 4],
    ref_delta: [i32; 4],
    mode_delta: [i32; 4],
}

#[derive(Default)]
struct Params {
    state: State,
    key: bool,
    version: usize,
    segment_map: bool,
    segment_probs: [u8; 3],
    segmented: bool,
    simple: bool,
    filter: i32,
    sharpness: i32,
    adjust_filter: bool,
    quant: i32,
    deltas: [i32; 5],
    skip: Option<u8>,
    partitions: usize,
    refresh: [bool; 3],
    copy_gold: i32,
    copy_alt: i32,
    sign: [bool; 4],
    refresh_entropy: bool,
    intra: u8,
    last: u8,
    gold: u8,
}
impl Params {
    fn read(bits: &mut Bool<'_>, tag: usize, previous: &State) -> Result<Self, Error> {
        let key = tag & 1 == 0;
        if key {
            if bits.bit(128)? {
                return Err(Error::Unsupported);
            }
            let _clamp = bits.bit(128)?;
        }
        let mut p = Self {
            state: if key { State::default() } else { *previous },
            key,
            version: (tag >> 1) & 7,
            segment_probs: [255; 3],
            segmented: bits.bit(128)?,
            ..Self::default()
        };
        if p.segmented {
            p.segment_map = bits.bit(128)?;
            if bits.bit(128)? {
                p.state.segment_absolute = bits.bit(128)?;
                for q in &mut p.state.segment_quant {
                    *q = bits.optional(7)?;
                }
                for f in &mut p.state.segment_filter {
                    *f = bits.optional(6)?;
                }
            }
            if p.segment_map {
                for prob in &mut p.segment_probs {
                    if bits.bit(128)? {
                        *prob = bits.literal(8)? as u8;
                    }
                }
            }
        }
        p.simple = bits.bit(128)?;
        p.filter = bits.literal(6)?;
        p.sharpness = bits.literal(3)?;
        p.adjust_filter = bits.bit(128)?;
        if p.adjust_filter && bits.bit(128)? {
            for delta in p.state.ref_delta.iter_mut().chain(&mut p.state.mode_delta) {
                if bits.bit(128)? {
                    *delta = bits.signed(6)?;
                }
            }
        }
        p.partitions = 1 << bits.literal(2)?;
        p.quant = bits.literal(7)?;
        for delta in &mut p.deltas {
            *delta = bits.optional(4)?;
        }
        let refresh_gold = key || bits.bit(128)?;
        let refresh_alt = key || bits.bit(128)?;
        if !refresh_gold {
            p.copy_gold = bits.literal(2)?;
        }
        if !refresh_alt {
            p.copy_alt = bits.literal(2)?;
        }
        if !key {
            p.sign = [false, false, bits.bit(128)?, bits.bit(128)?];
        }
        p.refresh_entropy = bits.bit(128)?;
        p.refresh = [key || bits.bit(128)?, refresh_gold, refresh_alt];
        for (prob, update) in p.state.entropy.probs.iter_mut().zip(UPDATE_PROBS) {
            if bits.bit(update)? {
                *prob = bits.literal(8)? as u8;
            }
        }
        if bits.bit(128)? {
            p.skip = Some(bits.literal(8)? as u8);
        }
        if !key {
            p.intra = bits.literal(8)? as u8;
            p.last = bits.literal(8)? as u8;
            p.gold = bits.literal(8)? as u8;
            let entropy = &mut p.state.entropy;
            for probs in [
                entropy.y_mode.as_mut_slice(),
                entropy.uv_mode.as_mut_slice(),
            ] {
                if bits.bit(128)? {
                    for prob in probs {
                        *prob = bits.literal(8)? as u8;
                    }
                }
            }
            entropy.motion.update(bits)?;
        }
        Ok(p)
    }

    fn references(&self, [last, gold, alt]: [usize; 3], new: usize) -> Result<[usize; 3], Error> {
        // Copy alternate first, then golden, before installing the new frame.
        let alt = match self.copy_alt {
            0 => alt,
            1 => last,
            2 => gold,
            _ => return Err(Error::Bitstream),
        };
        let gold = match self.copy_gold {
            0 => gold,
            1 => last,
            2 => alt,
            _ => return Err(Error::Bitstream),
        };
        let mut refs = [last, gold, alt];
        for (slot, update) in refs.iter_mut().zip(self.refresh) {
            if update {
                *slot = new;
            }
        }
        Ok(refs)
    }
    fn quantizers(&self, segment: usize) -> Result<[[i32; 2]; 3], Error> {
        let mut q = self.quant;
        if self.segmented {
            q = at(&self.state.segment_quant, segment)?
                + if self.state.segment_absolute { 0 } else { q };
        }
        q = q.clamp(0, 127);
        let dc = |delta: i32| at(&DC_Q, (q + delta).clamp(0, 127) as usize);
        let ac = |delta: i32| at(&AC_Q, (q + delta).clamp(0, 127) as usize);
        Ok([
            [dc(at(&self.deltas, 0)?)?, ac(0)?],
            [
                2 * dc(at(&self.deltas, 1)?)?,
                (ac(at(&self.deltas, 2)?)? * 155 / 100).max(8),
            ],
            [
                dc(at(&self.deltas, 3)?)?.min(132),
                ac(at(&self.deltas, 4)?)?,
            ],
        ])
    }
    fn strength(&self, mb: &Macroblock) -> Result<i32, Error> {
        let mut f = self.filter;
        if self.segmented {
            f = at(&self.state.segment_filter, mb.segment)?
                + if self.state.segment_absolute { 0 } else { f };
        }
        if !self.adjust_filter {
            return Ok(f.clamp(0, 63));
        }
        let delta = if mb.motion.reference != 0 || mb.y == 4 {
            at(&self.state.mode_delta, mb.motion.mode)?
        } else {
            0
        };
        Ok((f.clamp(0, 63) + at(&self.state.ref_delta, mb.motion.reference)? + delta).clamp(0, 63))
    }
}
#[derive(Clone)]
struct Macroblock {
    segment: usize,
    skip: bool,
    // Both 4x4 intra prediction and split motion omit the Y2 transform.
    y: usize,
    uv: usize,
    modes: [u8; 16],
    motion: Motion,
    nonzero: bool,
}
fn modes(
    admission: &impl td_alloc::Reservations,
    bits: &mut Bool<'_>,
    params: &Params,
    mw: usize,
    mh: usize,
    map: &[u8],
) -> Result<Vec<Macroblock>, Error> {
    let mut above = zeros(admission, mw * 4, 0usize)?;
    let mut output = Vec::new();
    td_alloc::reserve_vec_exact(admission, &mut output, mw * mh).map_err(|_| Error::Allocation)?;
    for row in 0..mh {
        let mut left = [0usize; 4];
        for x in 0..mw {
            let segment = if params.segment_map {
                bits.tree(&[2, 4, 0, -1, -2, -3], &params.segment_probs, 0)?
            } else if !params.key && !map.is_empty() {
                usize::from(at(map, output.len())?)
            } else {
                0
            };
            let skip = if let Some(prob) = params.skip {
                bits.bit(prob)?
            } else {
                false
            };
            if !params.key && bits.bit(params.intra)? {
                let motion = Motion::read(bits, params, &output, (x, row), (mw, mh))?;
                output.push(Macroblock {
                    segment,
                    skip,
                    y: if motion.split() { 4 } else { 0 },
                    uv: 0,
                    modes: [0; 16],
                    motion,
                    nonzero: false,
                });
                continue;
            }
            let y = if params.key {
                bits.tree(&[-4, 2, 4, 6, 0, -1, -2, -3], &[145, 156, 163, 128], 0)?
            } else {
                bits.tree(
                    &[0, 2, 4, 6, -1, -2, -3, -4],
                    &params.state.entropy.y_mode,
                    0,
                )?
            };
            let mut modes = [0; 16];
            for by in 0..4 {
                for bx in 0..4 {
                    let mode = if y == 4 {
                        let context = (at(&above, x * 4 + bx)? * 10 + at(&left, by)?) * 9;
                        bits.tree(
                            &[
                                0, 2, -1, 4, -2, 6, 8, 12, -3, 10, -5, -6, -4, 14, -7, 16, -8, -9,
                            ],
                            if params.key {
                                BMODE_PROBS
                                    .get(context..context + 9)
                                    .ok_or(Error::Bitstream)?
                            } else {
                                &[120, 90, 79, 133, 87, 85, 80, 111, 151]
                            },
                            0,
                        )?
                    } else {
                        at(&[0, 2, 3, 1], y)?
                    };
                    put(&mut modes, by * 4 + bx, mode as u8)?;
                    put(&mut above, x * 4 + bx, mode)?;
                    put(&mut left, by, mode)?;
                }
            }
            let uv = bits.tree(
                &[0, 2, -1, 4, -2, -3],
                if params.key {
                    &[142, 114, 183]
                } else {
                    &params.state.entropy.uv_mode
                },
                0,
            )?;
            output.push(Macroblock {
                segment,
                skip,
                y,
                uv,
                modes,
                motion: Motion::default(),
                nonzero: false,
            });
        }
    }
    Ok(output)
}
fn coefficient_block(
    bits: &mut Bool<'_>,
    probs: &[u8],
    plane: usize,
    context: usize,
    quant: [i32; 2],
) -> Result<([i32; 16], bool), Error> {
    const LARGE: [i8; 16] = [2, 6, -2, 4, -3, -4, 8, 10, -5, -6, 12, 14, -7, -8, -9, -10];
    const BANDS: [usize; 16] = [0, 1, 2, 3, 6, 4, 5, 6, 6, 6, 6, 6, 6, 6, 6, 7];
    const ZIG: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];
    const CATS: [&[u8]; 6] = [
        &[159],
        &[165, 145],
        &[173, 148, 140],
        &[176, 155, 140, 135],
        &[180, 157, 141, 134, 130],
        &[254, 254, 243, 230, 196, 177, 153, 140, 133, 130, 129],
    ];
    let mut out = [0i32; 16];
    let mut context = context;
    let mut zero = false;
    let mut nonzero = false;
    for pos in usize::from(plane == 0)..16 {
        let atp = ((plane * 8 + at(&BANDS, pos)?) * 3 + context) * 11;
        let p = probs.get(atp..atp + 11).ok_or(Error::Bitstream)?;
        // End-of-block, zero and unit magnitude dominate the token tree.
        if !zero && !bits.bit(at(p, 0)?)? {
            break;
        }
        if !bits.bit(at(p, 1)?)? {
            zero = true;
            context = 0;
            continue;
        }
        let token = if !bits.bit(at(p, 2)?)? {
            1
        } else {
            bits.tree(&LARGE, p.get(3..).ok_or(Error::Bitstream)?, 0)?
        };
        let mut value = token as i32;
        if token >= 5 {
            let cat = token - 5;
            let mut extra = 0;
            for &prob in at(&CATS, cat)? {
                extra = (extra << 1) | i32::from(bits.bit(prob)?);
            }
            value = at(&[5, 7, 11, 19, 35, 67], cat)? + extra;
        }
        zero = false;
        nonzero = true;
        context = value.min(2) as usize;
        if bits.bit(128)? {
            value = -value;
        }
        let dequant = value * at(&quant, usize::from(pos != 0))?;
        put(&mut out, at(&ZIG, pos)?, i32::from(dequant as i16))?;
    }
    Ok((out, nonzero))
}
fn transform(input: [i32; 16], walsh: bool) -> Result<[i32; 16], Error> {
    fn one([a, b, c, d]: [i32; 4], walsh: bool) -> [i32; 4] {
        if walsh {
            [a + d + b + c, b - c + a - d, a + d - b - c, a - d - b + c]
        } else {
            let p = ((b * 35468) >> 16) - d - ((d * 20091) >> 16);
            let q = b + ((b * 20091) >> 16) + ((d * 35468) >> 16);
            [a + c + q, a - c + p, a - c - p, a + c - q]
        }
    }
    let mut tmp = [0; 16];
    let mut out = [0; 16];
    for x in 0..4 {
        let v = one(
            [
                at(&input, x)?,
                at(&input, x + 4)?,
                at(&input, x + 8)?,
                at(&input, x + 12)?,
            ],
            walsh,
        );
        for (y, p) in v.into_iter().enumerate() {
            put(&mut tmp, y * 4 + x, i32::from(p as i16))?;
        }
    }
    for y in 0..4 {
        let pos = y * 4;
        let v = one(
            [
                at(&tmp, pos)?,
                at(&tmp, pos + 1)?,
                at(&tmp, pos + 2)?,
                at(&tmp, pos + 3)?,
            ],
            walsh,
        );
        for (x, p) in v.into_iter().enumerate() {
            put(&mut out, pos + x, (p + if walsh { 3 } else { 4 }) >> 3)?;
        }
    }
    Ok(out)
}
struct Plane {
    width: usize,
    height: usize,
    data: Vec<u8>,
}
impl Plane {
    fn new(
        admission: &impl td_alloc::Reservations,
        width: usize,
        height: usize,
    ) -> Result<Self, Error> {
        Ok(Self {
            width,
            height,
            data: zeros(admission, width * height, 0)?,
        })
    }
    fn get(&self, x: isize, y: isize) -> Result<i32, Error> {
        if y < 0 {
            return Ok(127);
        }
        if x < 0 {
            return Ok(129);
        }
        if y as usize >= self.height {
            return Err(Error::Bitstream);
        }
        Ok(i32::from(at(
            &self.data,
            y as usize * self.width + (x as usize).min(self.width - 1),
        )?))
    }
    fn set(&mut self, x: usize, y: usize, v: i32) -> Result<(), Error> {
        put(&mut self.data, y * self.width + x, v.clamp(0, 255) as u8)
    }
    fn predict<const N: usize>(&mut self, x: usize, y: usize, mode: usize) -> Result<(), Error> {
        let mut top = [127u8; N];
        let mut left = [129u8; N];
        if y != 0 && mode != 2 {
            top.copy_from_slice(crate::take(&self.data, (y - 1) * self.width + x, N)?);
        }
        if x != 0 && mode != 1 {
            for (i, pixel) in left.iter_mut().enumerate() {
                *pixel = at(&self.data, (y + i) * self.width + x - 1)?;
            }
        }
        if mode == 0 {
            let sum = |row: &[u8]| row.iter().map(|&p| u32::from(p)).sum::<u32>();
            let n = N as u32;
            let dc = match (x == 0, y == 0) {
                (true, true) => 128,
                (false, true) => (sum(&left) + n / 2) / n,
                (true, false) => (sum(&top) + n / 2) / n,
                (false, false) => (sum(&left) + sum(&top) + n) / (2 * n),
            };
            left.fill(dc as u8);
        }
        let corner = if mode == 3 {
            self.get(x as isize - 1, y as isize - 1)?
        } else {
            0
        };
        for (i, p) in left.into_iter().enumerate() {
            let start = (y + i) * self.width + x;
            let row = self
                .data
                .get_mut(start..start + N)
                .ok_or(Error::Bitstream)?;
            match mode {
                0 | 2 => row.fill(p),
                1 => row.copy_from_slice(&top),
                3 => {
                    let delta = i32::from(p) - corner;
                    for (dst, &v) in row.iter_mut().zip(&top) {
                        *dst = (i32::from(v) + delta).clamp(0, 255) as u8;
                    }
                }
                _ => return Err(Error::Bitstream),
            }
        }
        Ok(())
    }
    fn add(&mut self, x: usize, y: usize, coeffs: [i32; 16]) -> Result<(), Error> {
        let residual = if coeffs
            .get(1..)
            .ok_or(Error::Bitstream)?
            .iter()
            .all(|&c| c == 0)
        {
            let dc = (at(&coeffs, 0)? + 4) >> 3;
            if dc == 0 {
                return Ok(());
            }
            [dc; 16]
        } else {
            transform(coeffs, false)?
        };
        for (i, block) in residual.as_chunks::<4>().0.iter().enumerate() {
            let start = (y + i) * self.width + x;
            let row = self
                .data
                .get_mut(start..start + 4)
                .ok_or(Error::Bitstream)?;
            for (dst, &p) in row.iter_mut().zip(block) {
                *dst = (i32::from(*dst) + p).clamp(0, 255) as u8;
            }
        }
        Ok(())
    }
}

fn avg2(a: i32, b: i32) -> i32 {
    (a + b + 1) >> 1
}
fn avg3(a: i32, b: i32, c: i32) -> i32 {
    (a + 2 * b + c + 2) >> 2
}
fn corner_prediction(edge: &[i32; 9], x: usize, y: usize) -> Result<i32, Error> {
    let d = 2 * x as i32 - y as i32;
    if d >= 0 && d % 2 == 0 {
        let k = 4 + d as usize / 2;
        Ok(avg2(at(edge, k)?, at(edge, k + 1)?))
    } else {
        let k = if d < 0 {
            (5 + d) as usize
        } else {
            5 + d as usize / 2
        };
        Ok(avg3(at(edge, k - 1)?, at(edge, k)?, at(edge, k + 1)?))
    }
}
impl Plane {
    fn small_prediction(&mut self, x: usize, y: usize, mode: usize) -> Result<(), Error> {
        let mut top = [0i32; 8];
        let mut left = [0i32; 4];
        for (i, v) in top.iter_mut().enumerate() {
            let py = if i >= 4 && x % 16 == 12 {
                y / 16 * 16
            } else {
                y
            };
            *v = self.get((x + i) as isize, py as isize - 1)?;
        }
        for (i, v) in left.iter_mut().enumerate() {
            *v = self.get(x as isize - 1, (y + i) as isize)?;
        }
        let corner = self.get(x as isize - 1, y as isize - 1)?;
        let mut edge = [corner; 9];
        let mut transpose = [corner; 9];
        for i in 0..4 {
            put(&mut edge, 3 - i, at(&left, i)?)?;
            put(&mut edge, 5 + i, at(&top, i)?)?;
            put(&mut transpose, 3 - i, at(&top, i)?)?;
            put(&mut transpose, 5 + i, at(&left, i)?)?;
        }
        let dc = (top.iter().take(4).sum::<i32>() + left.iter().sum::<i32>() + 4) >> 3;
        for by in 0..4 {
            for bx in 0..4 {
                let v = match mode {
                    0 => dc,
                    1 => at(&top, bx)? + at(&left, by)? - corner,
                    2 => avg3(
                        if bx == 0 { corner } else { at(&top, bx - 1)? },
                        at(&top, bx)?,
                        at(&top, bx + 1)?,
                    ),
                    3 => avg3(
                        if by == 0 { corner } else { at(&left, by - 1)? },
                        at(&left, by)?,
                        at(&left, (by + 1).min(3))?,
                    ),
                    4 => {
                        let k = bx + by;
                        avg3(at(&top, k)?, at(&top, k + 1)?, at(&top, (k + 2).min(7))?)
                    }
                    5 => {
                        let k = 4 + bx - by;
                        avg3(at(&edge, k - 1)?, at(&edge, k)?, at(&edge, k + 1)?)
                    }
                    6 => corner_prediction(&edge, bx, by)?,
                    7 => {
                        let d = 2 * bx + by;
                        if d >= 8 {
                            avg3(at(&top, d - 4)?, at(&top, d - 3)?, at(&top, d - 2)?)
                        } else if d % 2 == 0 {
                            avg2(at(&top, d / 2)?, at(&top, d / 2 + 1)?)
                        } else {
                            avg3(at(&top, d / 2)?, at(&top, d / 2 + 1)?, at(&top, d / 2 + 2)?)
                        }
                    }
                    8 => corner_prediction(&transpose, by, bx)?,
                    9 => {
                        let d = 2 * by + bx;
                        let a = at(&left, (d / 2).min(3))?;
                        let b = at(&left, (d / 2 + 1).min(3))?;
                        if d % 2 == 0 {
                            avg2(a, b)
                        } else {
                            avg3(a, b, at(&left, (d / 2 + 2).min(3))?)
                        }
                    }
                    _ => return Err(Error::Bitstream),
                };
                self.set(x + bx, y + by, v)?;
            }
        }
        Ok(())
    }
}
fn coefficients(
    bits: &mut Bool<'_>,
    params: &Params,
    mb: &mut Macroblock,
    above: &mut [u8; 9],
    left: &mut [u8; 9],
    blocks: &mut [[i32; 16]; 24],
) -> Result<(), Error> {
    if mb.skip {
        above.get_mut(..8).ok_or(Error::Bitstream)?.fill(0);
        left.get_mut(..8).ok_or(Error::Bitstream)?.fill(0);
        if mb.y != 4 {
            put(above, 8, 0)?;
            put(left, 8, 0)?;
        }
        return Ok(());
    }
    let q = params.quantizers(mb.segment)?;
    if mb.y != 4 {
        let context = usize::from(at(above, 8)? + at(left, 8)?);
        let (coeffs, nz) =
            coefficient_block(bits, &params.state.entropy.probs, 1, context, at(&q, 1)?)?;
        mb.nonzero |= nz;
        put(above, 8, u8::from(nz))?;
        put(left, 8, u8::from(nz))?;
        let dc = transform(coeffs, true)?;
        for (block, value) in blocks.iter_mut().take(16).zip(dc) {
            put(block, 0, value)?;
        }
    }
    for (i, block) in blocks.iter_mut().enumerate() {
        let (plane, ax, ly, qi) = if i < 16 {
            (if mb.y == 4 { 3 } else { 0 }, i % 4, i / 4, 0)
        } else {
            let base = 4 + (i - 16) / 4 * 2;
            (2, base + i % 2, base + (i % 4) / 2, 2)
        };
        let context = usize::from(at(above, ax)? + at(left, ly)?);
        let (mut coeffs, nz) = coefficient_block(
            bits,
            &params.state.entropy.probs,
            plane,
            context,
            at(&q, qi)?,
        )?;
        if plane == 0 {
            put(&mut coeffs, 0, at(block, 0)?)?;
        }
        *block = coeffs;
        mb.nonzero |= nz;
        put(above, ax, u8::from(nz))?;
        put(left, ly, u8::from(nz))?;
    }
    Ok(())
}
#[derive(Clone, Copy)]
struct Filter {
    interior: i32,
    edge: i32,
    threshold: i32,
    simple: bool,
}

impl Filter {
    fn new(level: i32, params: &Params) -> Self {
        let sharpness = params.sharpness;
        let key = params.key;
        let mut interior = level;
        if sharpness > 0 {
            interior = (interior >> if sharpness > 4 { 2 } else { 1 }).min(9 - sharpness);
        }
        interior = interior.max(1);
        let edge = 2 * level + interior;
        let threshold = if !key && level >= 40 {
            3
        } else if level >= 40 || (!key && level >= 20) {
            2
        } else if level >= 15 {
            1
        } else {
            0
        };

        Self {
            interior,
            edge,
            threshold,
            simple: params.simple,
        }
    }
    #[inline]
    fn segment<const MB: bool>(self, pixels: [u8; 8]) -> [u8; 8] {
        let [_, _, p1, p0, q0, q1, _, _] = pixels;
        // Both filters give zero correction across a symmetric center.
        if p0 == q0 && p1 == q1 {
            return pixels;
        }
        let Self {
            interior,
            edge,
            threshold,
            simple,
        } = self;
        let edge = edge + if MB { 4 } else { 0 };
        let [p3, p2, p1, p0, q0, q1, q2, q3] = pixels.map(i32::from);
        if 2 * (p0 - q0).abs() + (p1 - q1).abs() / 2 > edge {
            return pixels;
        }
        if !simple
            && [
                (p3 - p2),
                (p2 - p1),
                (p1 - p0),
                (q1 - q0),
                (q2 - q1),
                (q3 - q2),
            ]
            .iter()
            .any(|d| d.abs() > interior)
        {
            return pixels;
        }

        let hev = (p1 - p0).abs() > threshold || (q1 - q0).abs() > threshold;
        let clip = |v: i32| v.clamp(-128, 127);
        let p = if !simple && MB && !hev {
            let w = clip(clip(p1 - q1) + 3 * (q0 - p0));
            let a = (27 * w + 63) >> 7;
            let b = (18 * w + 63) >> 7;
            let c = (9 * w + 63) >> 7;
            [
                p3,
                (p2 + c).clamp(0, 255),
                (p1 + b).clamp(0, 255),
                (p0 + a).clamp(0, 255),
                (q0 - a).clamp(0, 255),
                (q1 - b).clamp(0, 255),
                (q2 - c).clamp(0, 255),
                q3,
            ]
        } else {
            let a = clip((if simple || hev { clip(p1 - q1) } else { 0 }) + 3 * (q0 - p0));
            let down = clip(a + 4) >> 3;
            let up = clip(a + 3) >> 3;
            let outer = if !simple && !hev { (down + 1) >> 1 } else { 0 };
            [
                p3,
                p2,
                (p1 + outer).clamp(0, 255),
                (p0 + up).clamp(0, 255),
                (q0 - down).clamp(0, 255),
                (q1 - outer).clamp(0, 255),
                q2,
                q3,
            ]
        };
        p.map(|v| v as u8)
    }
}

impl Plane {
    fn vertical<const N: usize, const MB: bool>(
        &mut self,
        edge: usize,
        filter: Filter,
    ) -> Result<(), Error> {
        let start = edge.checked_sub(4).ok_or(Error::Bitstream)?;
        // Adjacent lanes often repeat. Reuse the correction only when all
        // eight samples match; the all-zero initial lane filters to itself.
        let mut last = [0u8; 8];
        let mut out = last;
        for i in 0..N {
            let offset = start + i * self.width;
            let segment = self
                .data
                .get_mut(offset..)
                .and_then(<[u8]>::first_chunk_mut::<8>)
                .ok_or(Error::Bitstream)?;
            if *segment != last {
                last = *segment;
                out = filter.segment::<MB>(last);
            }
            *segment = out;
        }
        Ok(())
    }

    fn horizontal<const N: usize, const MB: bool>(
        &mut self,
        edge: usize,
        filter: Filter,
    ) -> Result<(), Error> {
        let start = edge.checked_sub(4 * self.width).ok_or(Error::Bitstream)?;
        let mut rows = self
            .data
            .get_mut(start..)
            .ok_or(Error::Bitstream)?
            .chunks_mut(self.width);
        let mut row = || {
            rows.next()
                .and_then(<[u8]>::first_chunk_mut::<N>)
                .ok_or(Error::Bitstream)
        };
        let [a, b, c, d, e, f, g, h] = [
            row()?,
            row()?,
            row()?,
            row()?,
            row()?,
            row()?,
            row()?,
            row()?,
        ];
        if d == e && c == f {
            return Ok(());
        }
        let mut last = [0u8; 8];
        let mut out = last;
        for i in 0..N {
            let segment = [
                at(a, i)?,
                at(b, i)?,
                at(c, i)?,
                at(d, i)?,
                at(e, i)?,
                at(f, i)?,
                at(g, i)?,
                at(h, i)?,
            ];
            if segment != last {
                last = segment;
                out = filter.segment::<MB>(last);
            }
            let [_, p2, p1, p0, q0, q1, q2, _] = out;
            if MB {
                put(b, i, p2)?;
                put(g, i, q2)?;
            }
            put(c, i, p1)?;
            put(d, i, p0)?;
            put(e, i, q0)?;
            put(f, i, q1)?;
        }
        Ok(())
    }

    fn filter<const N: usize>(
        &mut self,
        mx: usize,
        my: usize,
        mb: &Macroblock,
        filter: Filter,
    ) -> Result<(), Error> {
        let start = (my * self.width + mx) * N;
        let inner = mb.y == 4 || mb.nonzero;
        if mx != 0 {
            self.vertical::<N, true>(start, filter)?;
        }
        if inner {
            for dx in (4..N).step_by(4) {
                self.vertical::<N, false>(start + dx, filter)?;
            }
        }
        if my != 0 {
            self.horizontal::<N, true>(start, filter)?;
        }
        if inner {
            for dy in (4..N).step_by(4) {
                self.horizontal::<N, false>(start + dy * self.width, filter)?;
            }
        }
        Ok(())
    }
}
fn reconstruct(
    admission: &impl td_alloc::Reservations,
    data: &[u8],
    header: Header,
) -> Result<(Plane, Plane, Plane), Error> {
    Ok(reconstruct_packet(admission, data, header, &Vp8Decoder::default())?.picture)
}

struct Packet {
    picture: Picture,
    params: Params,
    map: Option<Vec<u8>>,
}

fn reconstruct_packet(
    admission: &impl td_alloc::Reservations,
    data: &[u8],
    header: Header,
    decoder: &Vp8Decoder,
) -> Result<Packet, Error> {
    let tag = crate::le(crate::take(data, 0, 3)?);
    let start = if tag & 1 == 0 { 10 } else { 3 };
    let first_size = tag >> 5;
    let mut first = Bool::new(crate::take(data, start, first_size)?);
    let params = Params::read(&mut first, tag, &decoder.state)?;
    let (mw, mh) = (header.width.div_ceil(16), header.height.div_ceil(16));
    let mut macroblocks = modes(admission, &mut first, &params, mw, mh, &decoder.map)?;
    let sizes_at = start + first_size;
    let mut pos = sizes_at + 3 * (params.partitions - 1);
    let mut partitions = Vec::new();
    td_alloc::reserve_vec_exact(admission, &mut partitions, params.partitions)
        .map_err(|_| Error::Allocation)?;
    for i in 0..params.partitions {
        let n = if i + 1 == params.partitions {
            data.len().checked_sub(pos).ok_or(Error::Truncated)?
        } else {
            crate::le(crate::take(data, sizes_at + 3 * i, 3)?)
        };
        partitions.push(Bool::new(crate::take(data, pos, n)?));
        pos += n;
    }
    let mut y = Plane::new(admission, mw * 16, mh * 16)?;
    let mut u = Plane::new(admission, mw * 8, mh * 8)?;
    let mut v = Plane::new(admission, mw * 8, mh * 8)?;
    let mut above = zeros(admission, mw, [0u8; 9])?;
    // Every coded macroblock overwrites all coefficients. A skipped one
    // only clears its contexts and never reads the previous residuals.
    let mut coeffs = [[0i32; 16]; 24];
    let mut work = first.work;
    for my in 0..mh {
        let mut left = [0u8; 9];
        let mut copied = 0;
        let bits = partitions
            .get_mut(my % params.partitions)
            .ok_or(Error::Bitstream)?;
        let row = macroblocks
            .get_mut(my * mw..(my + 1) * mw)
            .ok_or(Error::Bitstream)?;
        for mx in 0..mw {
            // Batch contiguous copies on static backgrounds.
            if mx >= copied {
                let rest = row.get(mx..).ok_or(Error::Bitstream)?;
                let motion = &rest.first().ok_or(Error::Bitstream)?.motion;
                if motion.mode == 1 && motion.reference != 0 {
                    let count = rest
                        .iter()
                        .take_while(|b| {
                            b.motion.mode == 1 && b.motion.reference == motion.reference
                        })
                        .count();
                    let (ry, ru, rv) = decoder.reference(motion.reference)?;
                    y.copy_run::<16>(ry, mx, my, count)?;
                    u.copy_run::<8>(ru, mx, my, count)?;
                    v.copy_run::<8>(rv, mx, my, count)?;
                    copied = mx + count;
                }
            }
            let mb = row.get_mut(mx).ok_or(Error::Bitstream)?;
            let before = bits.work;
            bits.limit = before + crate::MAX_WORK.checked_sub(work).ok_or(Error::Limit)?;
            coefficients(
                bits,
                &params,
                mb,
                above.get_mut(mx).ok_or(Error::Bitstream)?,
                &mut left,
                &mut coeffs,
            )?;
            work += bits.work - before;
            let small_intra = mb.motion.reference == 0 && mb.y == 4;
            if mb.motion.reference == 0 {
                if !small_intra {
                    y.predict::<16>(mx * 16, my * 16, mb.y)?;
                }
                u.predict::<8>(mx * 8, my * 8, mb.uv)?;
                v.predict::<8>(mx * 8, my * 8, mb.uv)?;
            } else if mx >= copied {
                let reference = decoder.reference(mb.motion.reference)?;
                mb.motion
                    .predict(reference, (&mut y, &mut u, &mut v), mx, my, params.version)?;
            }
            if !small_intra && !mb.nonzero {
                continue;
            }
            for i in 0..16 {
                let (x, py) = (mx * 16 + (i % 4) * 4, my * 16 + (i / 4) * 4);
                if small_intra {
                    y.small_prediction(x, py, usize::from(at(&mb.modes, i)?))?;
                }
                if mb.nonzero {
                    y.add(x, py, at(&coeffs, i)?)?;
                }
            }
            if !mb.nonzero {
                continue;
            }
            for (plane, offset) in [(&mut u, 16), (&mut v, 20)] {
                for i in 0..4 {
                    plane.add(
                        mx * 8 + (i % 2) * 4,
                        my * 8 + (i / 2) * 4,
                        at(&coeffs, offset + i)?,
                    )?;
                }
            }
        }
    }
    if params.filter != 0 {
        for my in 0..mh {
            for mx in 0..mw {
                let mb = macroblocks.get(my * mw + mx).ok_or(Error::Bitstream)?;
                let level = params.strength(mb)?;
                if level == 0 {
                    continue;
                }
                let filter = Filter::new(level, &params);
                y.filter::<16>(mx, my, mb, filter)?;
                if !params.simple {
                    u.filter::<8>(mx, my, mb, filter)?;
                    v.filter::<8>(mx, my, mb, filter)?;
                }
            }
        }
    }
    let map = if params.segment_map {
        let mut map = zeros(admission, macroblocks.len(), 0u8)?;
        for (id, mb) in map.iter_mut().zip(macroblocks) {
            *id = mb.segment as u8;
        }
        Some(map)
    } else if params.key {
        Some(Vec::new())
    } else {
        None
    };
    Ok(Packet {
        picture: (y, u, v),
        params,
        map,
    })
}
type Picture = (Plane, Plane, Plane);

/// Read a raw VP8 key frame's coded dimensions without decompressing it.
pub fn vp8_header(data: &[u8]) -> Result<Header, Error> {
    if data.len() > crate::MAX_INPUT_BYTES {
        return Err(Error::Limit);
    }
    let tag = crate::le(crate::take(data, 0, 3)?);
    if tag & 1 != 0 || (tag >> 1) & 7 > 3 || crate::take(data, 3, 3)? != [0x9d, 1, 0x2a] {
        return Err(Error::Bitstream);
    }
    crate::dimensions(
        crate::le(crate::take(data, 6, 2)?) & 0x3fff,
        crate::le(crate::take(data, 8, 2)?) & 0x3fff,
    )
}

/// Decoder for one VP8 stream in decode order. Start on a key frame.
#[derive(Default)]
pub struct Vp8Decoder {
    header: Option<Header>,
    pictures: [Option<Picture>; 5],
    retained: Option<(usize, Header)>,
    display: Option<usize>,
    refs: [usize; 3],
    map: Vec<u8>,
    state: State,
}

impl Vp8Decoder {
    fn reference(&self, id: usize) -> Result<&Picture, Error> {
        let slot = at(&self.refs, id.checked_sub(1).ok_or(Error::Bitstream)?)?;
        self.pictures
            .get(slot)
            .and_then(Option::as_ref)
            .ok_or(Error::Bitstream)
    }
    /// Decode a complete raw VP8 packet. Invisible frames update references
    /// and return None. Errors leave the prior references intact.
    pub fn decode(
        &mut self,
        admission: &impl td_alloc::Reservations,
        data: &[u8],
    ) -> Result<Option<Rgba8>, Error> {
        self.packet(admission, data, false)
    }

    /// Decode without allocating or converting a display image. A true
    /// result makes the current picture available through yuv_row.
    pub fn advance(
        &mut self,
        admission: &impl td_alloc::Reservations,
        data: &[u8],
    ) -> Result<bool, Error> {
        self.packet(admission, data, true)?;
        Ok(self.display.is_some())
    }

    /// Unpadded Y, Cb and Cr slices for a luma row of the displayed
    /// 4:2:0 picture, valid until the next decode or advance attempt.
    pub fn yuv_row(&self, row: usize) -> Option<(&[u8], &[u8], &[u8])> {
        self.row(self.display?, self.header?, row)
    }

    /// Keep the current planar display across future packets, replacing
    /// the previous retention. With no display this releases it.
    pub fn retain_display(&mut self) {
        self.retained = self.display.zip(self.header);
        self.release_unused();
    }

    /// Borrow a row from the last display kept by retain_display.
    pub fn retained_yuv_row(&self, row: usize) -> Option<(&[u8], &[u8], &[u8])> {
        let (slot, header) = self.retained?;
        self.row(slot, header, row)
    }

    fn row(&self, slot: usize, header: Header, row: usize) -> Option<(&[u8], &[u8], &[u8])> {
        if row >= header.height {
            return None;
        }
        let (y, u, v) = self.pictures.get(slot)?.as_ref()?;
        let cw = header.width.div_ceil(2);
        Some((
            crate::take(&y.data, row * y.width, header.width).ok()?,
            crate::take(&u.data, row / 2 * u.width, cw).ok()?,
            crate::take(&v.data, row / 2 * v.width, cw).ok()?,
        ))
    }

    fn packet(
        &mut self,
        admission: &impl td_alloc::Reservations,
        data: &[u8],
        planar: bool,
    ) -> Result<Option<Rgba8>, Error> {
        self.display = None;
        self.release_unused();
        if data.len() > crate::MAX_INPUT_BYTES {
            return Err(Error::Limit);
        }
        let tag = crate::le(crate::take(data, 0, 3)?);
        let header = if tag & 1 == 0 {
            vp8_header(data)?
        } else {
            if (tag >> 1) & 7 > 3 {
                return Err(Error::Unsupported);
            }
            self.header.ok_or(Error::Bitstream)?
        };
        let Packet {
            picture,
            mut params,
            map,
        } = reconstruct_packet(admission, data, header, self)?;
        let image = if !planar && tag & 16 != 0 {
            Some(rgba(admission, &picture, header)?)
        } else {
            None
        };
        let slot = self
            .pictures
            .iter()
            .position(Option::is_none)
            .ok_or(Error::Bitstream)?;
        let refs = params.references(self.refs, slot)?;
        put(&mut self.pictures, slot, Some(picture))?;
        if !params.refresh_entropy {
            params.state.entropy = if params.key {
                Entropy::default()
            } else {
                self.state.entropy
            };
        }
        self.state = params.state;
        if let Some(map) = map {
            self.map = map;
        }
        self.header = Some(header);
        self.refs = refs;
        self.display = (planar && tag & 16 != 0).then_some(slot);
        self.release_unused();
        Ok(image)
    }

    fn release_unused(&mut self) {
        let retained = self.retained.map(|(slot, _)| slot);
        for (i, frame) in self.pictures.iter_mut().enumerate() {
            if self.display != Some(i) && retained != Some(i) && !self.refs.contains(&i) {
                *frame = None;
            }
        }
    }
}
pub(super) fn decode(
    admission: &impl td_alloc::Reservations,
    data: &[u8],
    header: Header,
) -> Result<Rgba8, Error> {
    rgba(admission, &reconstruct(admission, data, header)?, header)
}

fn rgba(
    admission: &impl td_alloc::Reservations,
    (y, u, v): &Picture,
    header: Header,
) -> Result<Rgba8, Error> {
    let mut rgba = zeros(admission, header.width * header.height * 4, 0u8)?;
    for (py, row) in rgba.chunks_exact_mut(header.width * 4).enumerate() {
        let luma = crate::take(&y.data, py * y.width, header.width)?;
        let cb = crate::take(&u.data, py / 2 * u.width, header.width.div_ceil(2))?;
        let cr = crate::take(&v.data, py / 2 * v.width, header.width.div_ceil(2))?;
        for ((pixels, levels), (&u, &v)) in
            row.chunks_mut(8).zip(luma.chunks(2)).zip(cb.iter().zip(cr))
        {
            let (u, v) = (i32::from(u) - 128, i32::from(v) - 128);
            for (out, &sample) in pixels.as_chunks_mut::<4>().0.iter_mut().zip(levels) {
                let l = 298 * (i32::from(sample) - 16) + 128;
                out.copy_from_slice(&[
                    ((l + 409 * v) >> 8).clamp(0, 255) as u8,
                    ((l - 100 * u - 208 * v) >> 8).clamp(0, 255) as u8,
                    ((l + 516 * u) >> 8).clamp(0, 255) as u8,
                    255,
                ]);
            }
        }
    }
    Ok(Rgba8 {
        width: header.width,
        height: header.height,
        data: rgba,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
    use super::*;
    #[test]
    fn bulk_normalization_matches_serial_bits_and_budget() {
        let data = include_bytes!("../tests/fixtures/slide.ivf");
        let mut bits = Bool::new(data);
        bits.limit = 16384;
        let mut range = 255u32;
        let mut value = u32::from(u16::from_be_bytes([data[0], data[1]]));
        let (mut pos, mut shifts) = (2, 0);
        for i in 0..bits.limit {
            let prob = (i * 71) as u8;
            let split = 1 + (((range - 1) * u32::from(prob)) >> 8);
            let one = value >= (split << 8);
            if one {
                value -= split << 8;
                range -= split;
            } else {
                range = split;
            }
            while range < 128 {
                range <<= 1;
                value <<= 1;
                shifts += 1;
                if shifts == 8 {
                    value |= u32::from(data[pos]);
                    pos += 1;
                    shifts = 0;
                }
            }
            assert_eq!(bits.bit(prob), Ok(one));
            assert_eq!(
                (bits.range, bits.value, bits.pos, bits.shifts),
                (range, value, pos, shifts)
            );
        }
        assert_eq!(bits.bit(128), Err(Error::Limit));
    }

    #[test]
    fn normalization_rejects_missing_refill_even_mid_shift() {
        for n in 2..=6 {
            let mut bits = Bool::new(&[0; 6][..n]);
            // Probability zero selects a one-wide interval at value zero.
            // Each bit needs seven shifts, so refill straddles a shift.
            for _ in 1..n {
                assert_eq!(bits.bit(0), Ok(false));
            }
            assert_eq!(bits.bit(0), Err(Error::Bitstream));
            assert_eq!(bits.pos, n);
        }
    }

    #[test]
    fn dc_only_matches_full_transform() {
        let mut plane = Plane::new(&UNLIMITED, 4, 4).unwrap();
        for dc in [-32768, -1024, -5, -4, 0, 3, 4, 7, 1024, 32767] {
            plane.data.fill(127);
            let mut coeffs = [0; 16];
            coeffs[0] = dc;
            let expected = transform(coeffs, false)
                .unwrap()
                .map(|v| (127 + v).clamp(0, 255) as u8);
            plane.add(0, 0, coeffs).unwrap();
            assert_eq!(plane.data, expected);
        }
    }

    #[test]
    fn independent_libwebp_planes() {
        for (data, expected) in [
            (
                &include_bytes!("../tests/fixtures/single-lossy.webp")[..],
                &include_bytes!("../tests/fixtures/single-lossy.yuv")[..],
            ),
            (
                &include_bytes!("../tests/fixtures/palette-lossy.webp")[..],
                &include_bytes!("../tests/fixtures/palette-lossy.yuv")[..],
            ),
            (
                &include_bytes!("../tests/fixtures/gradient-lossy.webp")[..],
                &include_bytes!("../tests/fixtures/gradient-lossy.yuv")[..],
            ),
            (
                &include_bytes!("../tests/fixtures/noise-lossy.webp")[..],
                &include_bytes!("../tests/fixtures/noise-lossy.yuv")[..],
            ),
            (
                &include_bytes!("../tests/fixtures/vertical-lossy.webp")[..],
                &include_bytes!("../tests/fixtures/vertical-lossy.yuv")[..],
            ),
            (
                &include_bytes!("../tests/fixtures/horizontal-lossy.webp")[..],
                &include_bytes!("../tests/fixtures/horizontal-lossy.yuv")[..],
            ),
        ] {
            let header = crate::header(data).unwrap();
            let (y, u, v) = reconstruct(&UNLIMITED, &data[20..], header).unwrap();
            let mut actual = Vec::new();
            for (plane, w, h) in [
                (y, header.width, header.height),
                (u, header.width.div_ceil(2), header.height.div_ceil(2)),
                (v, header.width.div_ceil(2), header.height.div_ceil(2)),
            ] {
                for row in 0..h {
                    actual.extend_from_slice(&plane.data[row * plane.width..row * plane.width + w]);
                }
            }
            if actual != expected {
                let mismatch = actual
                    .iter()
                    .zip(expected)
                    .position(|(a, b)| a != b)
                    .unwrap();
                assert_eq!(
                    actual[mismatch], expected[mismatch],
                    "{}x{} offset {}",
                    header.width, header.height, mismatch
                );
            }
        }
    }
    #[test]
    fn truncated_and_mutated_partitions_are_bounded() {
        let data = include_bytes!("../tests/fixtures/gradient-lossy.webp");
        let header = crate::header(data).unwrap();
        let body = &data[20..];
        for n in 0..body.len() {
            let _ = decode(&UNLIMITED, &body[..n], header);
        }
        let mut seed = 0xb331c1a5u32;
        for _ in 0..3000 {
            let mut bytes = body.to_vec();
            for _ in 0..3 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let at = seed as usize % bytes.len();
                bytes[at] ^= (seed >> 16) as u8;
            }
            if let Ok(image) = decode(&UNLIMITED, &bytes, header) {
                assert_eq!(image.data.len(), header.width * header.height * 4);
            }
        }
    }
}
