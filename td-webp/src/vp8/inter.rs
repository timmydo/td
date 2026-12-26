//! VP8 inter prediction and motion probabilities (RFC 6386 §§16–18).
use super::{at, put, Bool, Error, Macroblock, Params, Picture, Plane};

#[derive(Clone, Copy)]
pub(super) struct MotionProbs([[u8; 19]; 2]);

impl Default for MotionProbs {
    fn default() -> Self {
        Self([
            [
                162, 128, 225, 146, 172, 147, 214, 39, 156, 128, 129, 132, 75, 145, 178, 206, 239,
                254, 254,
            ],
            [
                164, 128, 204, 170, 119, 235, 140, 230, 228, 128, 130, 130, 74, 148, 180, 203, 236,
                254, 254,
            ],
        ])
    }
}
impl MotionProbs {
    pub(super) fn update(&mut self, bits: &mut Bool<'_>) -> Result<(), Error> {
        const UPDATE: [[u8; 19]; 2] = [
            [
                237, 246, 253, 253, 254, 254, 254, 254, 254, 254, 254, 254, 254, 254, 250, 250,
                252, 254, 254,
            ],
            [
                231, 243, 245, 253, 254, 254, 254, 254, 254, 254, 254, 254, 254, 254, 251, 251,
                254, 254, 254,
            ],
        ];
        for (component, update) in self.0.iter_mut().zip(UPDATE) {
            for (prob, flag) in component.iter_mut().zip(update) {
                if bits.bit(flag)? {
                    *prob = (bits.literal(7)? as u8 * 2).max(1);
                }
            }
        }
        Ok(())
    }
}

fn component(bits: &mut Bool<'_>, probs: &[u8; 19]) -> Result<i32, Error> {
    let mut magnitude = 0;
    if bits.bit(at(probs, 0)?)? {
        for i in [0, 1, 2, 9, 8, 7, 6, 5, 4] {
            magnitude |= i32::from(bits.bit(at(probs, i + 9)?)?) << i;
        }
        if magnitude < 16 || bits.bit(at(probs, 12)?)? {
            magnitude |= 8;
        }
    } else {
        magnitude = bits.tree(
            &[2, 8, 4, 6, 0, -1, -2, -3, 10, 12, -4, -5, -6, -7],
            probs.get(2..).ok_or(Error::Bitstream)?,
            0,
        )? as i32;
    }
    if magnitude != 0 && bits.bit(at(probs, 1)?)? {
        magnitude = -magnitude;
    }
    Ok(magnitude * 2)
}

// Eighth-pixel units. Keep sums wide until checking the VP8 range.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Vector {
    x: i32,
    y: i32,
}

impl Vector {
    const ZERO: Self = Self { x: 0, y: 0 };

    fn offset(self, bits: &mut Bool<'_>, probs: &MotionProbs) -> Result<Self, Error> {
        let [row, col] = &probs.0;
        let y = self.y + component(bits, row)?;
        let x = self.x + component(bits, col)?;
        if i16::try_from(x).is_err() || i16::try_from(y).is_err() {
            return Err(Error::Bitstream);
        }
        Ok(Self { x, y })
    }

    fn clamped(self, (x, y): (usize, usize), (w, h): (usize, usize)) -> Self {
        let limit = |v: i32, at: usize, size: usize| {
            v.clamp(-(at as i32 + 1) * 128, (size - at) as i32 * 128)
        };
        Self {
            x: limit(self.x, x, w),
            y: limit(self.y, y, h),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Motion {
    pub(super) reference: usize,
    pub(super) mode: usize,
    vectors: [Vector; 16],
}

#[derive(Default)]
struct Candidates {
    vectors: [Vector; 4],
    count: [usize; 4],
}

impl Candidates {
    fn from_neighbors(
        neighbors: [&Motion; 3],
        reference: usize,
        sign: &[bool; 4],
    ) -> Result<Self, Error> {
        let mut candidates = Self::default();
        let mut next = 0;
        let mut split = 0;
        for (neighbor, weight) in neighbors.into_iter().zip([2, 2, 1]) {
            if neighbor.reference == 0 {
                continue;
            }
            if neighbor.split() {
                split += weight;
            }
            let mut vector = at(&neighbor.vectors, 15)?;
            let i = if vector == Vector::ZERO {
                0
            } else {
                if at(sign, reference)? != at(sign, neighbor.reference)? {
                    vector.x = -vector.x;
                    vector.y = -vector.y;
                }
                if vector != at(&candidates.vectors, next)? {
                    next += 1;
                    put(&mut candidates.vectors, next, vector)?;
                }
                next
            };
            *candidates.count.get_mut(i).ok_or(Error::Bitstream)? += weight;
        }
        let [_, nearest, near, corner] = &mut candidates.vectors;
        let [_, first, second, third] = &mut candidates.count;
        if corner == nearest {
            *first += *third;
        }
        *third = split;
        if *second > *first {
            core::mem::swap(first, second);
            core::mem::swap(nearest, near);
        }
        Ok(candidates)
    }

    fn mode(&self, bits: &mut Bool<'_>) -> Result<usize, Error> {
        const CONTEXT: [[u8; 4]; 6] = [
            [7, 1, 1, 143],
            [14, 18, 14, 107],
            [135, 64, 57, 68],
            [60, 56, 128, 65],
            [159, 134, 128, 34],
            [234, 188, 128, 28],
        ];
        for (i, count) in self.count.into_iter().enumerate() {
            if !bits.bit(at(&at(&CONTEXT, count)?, i)?)? {
                return Ok(i);
            }
        }
        Ok(4)
    }
}

impl Motion {
    pub(super) fn split(&self) -> bool {
        self.mode == 3
    }

    pub(super) fn read(
        bits: &mut Bool<'_>,
        p: &Params,
        prior: &[Macroblock],
        pos: (usize, usize),
        size: (usize, usize),
    ) -> Result<Self, Error> {
        let reference = if !bits.bit(p.last)? {
            1
        } else if !bits.bit(p.gold)? {
            2
        } else {
            3
        };
        let (x, y) = pos;
        let empty = Self::default();
        let get = |dx: usize, dy: usize| -> Result<&Self, Error> {
            if dx > x || dy > y {
                return Ok(&empty);
            }
            Ok(&prior
                .get((y - dy) * size.0 + x - dx)
                .ok_or(Error::Bitstream)?
                .motion)
        };
        let above = get(0, 1)?;
        let left = get(1, 0)?;
        let candidates = Candidates::from_neighbors([above, left, get(1, 1)?], reference, &p.sign)?;
        let [_, nearest, near, _] = candidates.vectors;
        let [zeros, first, _, _] = candidates.count;
        let best = if first >= zeros {
            nearest.clamped(pos, size)
        } else {
            Vector::ZERO
        };
        let probs = &p.state.entropy.motion;
        let mut motion = Self {
            reference,
            ..Self::default()
        };
        let mode = candidates.mode(bits)?;
        let vector = match mode {
            0 => Vector::ZERO,
            1 => nearest.clamped(pos, size),
            2 => near.clamped(pos, size),
            3 => best.offset(bits, probs)?,
            _ => {
                motion.mode = 3;
                motion.partition(bits, probs, best, left, above)?;
                return Ok(motion);
            }
        };
        motion.mode = if mode == 0 { 1 } else { 2 };
        motion.vectors.fill(vector);
        Ok(motion)
    }

    fn partition(
        &mut self,
        bits: &mut Bool<'_>,
        probs: &MotionProbs,
        best: Vector,
        left: &Self,
        above: &Self,
    ) -> Result<(), Error> {
        let (w, h) = if !bits.bit(110)? {
            (1, 1)
        } else if !bits.bit(111)? {
            (2, 2)
        } else if !bits.bit(150)? {
            (4, 2)
        } else {
            (2, 4)
        };
        for y in (0..4).step_by(h) {
            for x in (0..4).step_by(w) {
                let i = y * 4 + x;
                let l = if x == 0 {
                    at(&left.vectors, i + 3)?
                } else {
                    at(&self.vectors, i - 1)?
                };
                let a = if y == 0 {
                    at(&above.vectors, i + 12)?
                } else {
                    at(&self.vectors, i - 4)?
                };
                let context = match (l == Vector::ZERO, a == Vector::ZERO, l == a) {
                    (true, true, _) => [208, 1, 1],
                    (_, _, true) => [223, 1, 34],
                    (_, true, _) => [179, 121, 1],
                    (true, _, _) => [106, 145, 1],
                    _ => [147, 136, 18],
                };
                let vector = match bits.tree(&[0, 2, -1, 4, -2, -3], &context, 0)? {
                    0 => l,
                    1 => a,
                    2 => Vector::ZERO,
                    _ => best.offset(bits, probs)?,
                };
                for row in y..y + h {
                    let start = row * 4 + x;
                    self.vectors
                        .get_mut(start..start + w)
                        .ok_or(Error::Bitstream)?
                        .fill(vector);
                }
            }
        }
        Ok(())
    }

    fn chroma(&self, i: usize, version: usize) -> Result<Vector, Error> {
        let start = (i / 2) * 8 + (i % 2) * 2;
        let mut sum = Vector::ZERO;
        for index in [start, start + 1, start + 4, start + 5] {
            let v = at(&self.vectors, index)?;
            sum.x += v.x;
            sum.y += v.y;
        }
        let round = |v: i32| {
            let avg = (v + 4 * v.signum()) / 8;
            if version == 3 {
                avg & !7
            } else {
                avg
            }
        };
        Ok(Vector {
            x: round(sum.x),
            y: round(sum.y),
        })
    }

    pub(super) fn predict(
        &self,
        (ry, ru, rv): &Picture,
        (y, u, v): (&mut Plane, &mut Plane, &mut Plane),
        mx: usize,
        my: usize,
        version: usize,
    ) -> Result<(), Error> {
        if !self.split() {
            let luma = at(&self.vectors, 0)?;
            let chroma = self.chroma(0, version)?;
            y.project::<16>(ry, mx * 16, my * 16, luma, version)?;
            u.project::<8>(ru, mx * 8, my * 8, chroma, version)?;
            return v.project::<8>(rv, mx * 8, my * 8, chroma, version);
        }
        for (i, mv) in self.vectors.iter().enumerate() {
            y.project::<4>(
                ry,
                mx * 16 + (i % 4) * 4,
                my * 16 + (i / 4) * 4,
                *mv,
                version,
            )?;
        }
        for i in 0..4 {
            let vector = self.chroma(i, version)?;
            let x = mx * 8 + (i % 2) * 4;
            let row = my * 8 + (i / 2) * 4;
            u.project::<4>(ru, x, row, vector, version)?;
            v.project::<4>(rv, x, row, vector, version)?;
        }
        Ok(())
    }
}

fn taps(fraction: i32, version: usize) -> Result<[i32; 6], Error> {
    const SIX_TAP: [[i32; 6]; 8] = [
        [0, 0, 128, 0, 0, 0],
        [0, -6, 123, 12, -1, 0],
        [2, -11, 108, 36, -8, 1],
        [0, -9, 93, 50, -6, 0],
        [3, -16, 77, 77, -16, 3],
        [0, -6, 50, 93, -9, 0],
        [1, -8, 36, 108, -11, 2],
        [0, -1, 12, 123, -6, 0],
    ];
    if version == 0 {
        at(&SIX_TAP, fraction as usize)
    } else {
        Ok([0, 0, 128 - fraction * 16, fraction * 16, 0, 0])
    }
}

impl Plane {
    pub(super) fn copy_run<const N: usize>(
        &mut self,
        reference: &Self,
        mx: usize,
        my: usize,
        count: usize,
    ) -> Result<(), Error> {
        for row in 0..N {
            let start = (my * N + row) * self.width + mx * N;
            let end = start + count * N;
            self.data
                .get_mut(start..end)
                .ok_or(Error::Bitstream)?
                .copy_from_slice(reference.data.get(start..end).ok_or(Error::Bitstream)?);
        }
        Ok(())
    }

    // Extend only rows that actually cross the reference boundary.
    fn source_row<'a>(
        &'a self,
        x: i32,
        y: i32,
        len: usize,
        edge: &'a mut [u8; 21],
    ) -> Result<&'a [u8], Error> {
        let row = y.clamp(0, self.height as i32 - 1) as usize;
        if x >= 0 && x as usize + len <= self.width {
            return crate::take(&self.data, row * self.width + x as usize, len);
        }
        let row = crate::take(&self.data, row * self.width, self.width)?;
        let out = edge.get_mut(..len).ok_or(Error::Bitstream)?;
        for (i, value) in out.iter_mut().enumerate() {
            *value = at(row, (x + i as i32).clamp(0, self.width as i32 - 1) as usize)?;
        }
        Ok(out)
    }

    fn project<const N: usize>(
        &mut self,
        reference: &Self,
        x: usize,
        y: usize,
        mv: Vector,
        version: usize,
    ) -> Result<(), Error> {
        let sx = x as i32 + (mv.x >> 3);
        let sy = y as i32 + (mv.y >> 3);
        let fx = mv.x & 7;
        let fy = mv.y & 7;
        let horizontal = taps(fx, version)?;
        let vertical = taps(fy, version)?;
        // A whole luma block needs at most 16 pixels plus five tap
        // positions. Reuse each horizontally filtered row across all
        // adjacent subblocks sharing this motion vector.
        let mut edge = [0u8; 21];
        let mut rows = [[0u8; N]; 21];
        for j in 0..if fy == 0 { N } else { N + 5 } {
            let out = if fy == 0 {
                let start = (y + j) * self.width + x;
                self.data
                    .get_mut(start..start + N)
                    .ok_or(Error::Bitstream)?
            } else {
                rows.get_mut(j).ok_or(Error::Bitstream)?.as_mut_slice()
            };
            let py = sy + j as i32 - if fy == 0 { 0 } else { 2 };
            if fx == 0 {
                out.copy_from_slice(reference.source_row(sx, py, N, &mut edge)?);
            } else {
                let src = reference.source_row(sx - 2, py, N + 5, &mut edge)?;
                for (dst, &samples) in out.iter_mut().zip(src.array_windows::<6>()) {
                    *dst = interpolate(samples, horizontal);
                }
            }
        }
        if fy != 0 {
            for (j, [a, b, c, d, e, f]) in rows.array_windows::<6>().take(N).enumerate() {
                let start = (y + j) * self.width + x;
                let out = self
                    .data
                    .get_mut(start..start + N)
                    .ok_or(Error::Bitstream)?;
                for (i, dst) in out.iter_mut().enumerate() {
                    *dst = interpolate(
                        [
                            at(a, i)?,
                            at(b, i)?,
                            at(c, i)?,
                            at(d, i)?,
                            at(e, i)?,
                            at(f, i)?,
                        ],
                        vertical,
                    );
                }
            }
        }
        Ok(())
    }
}

#[inline]
fn interpolate([a, b, c, d, e, f]: [u8; 6], [p, q, r, s, t, u]: [i32; 6]) -> u8 {
    let sum = i32::from(a) * p
        + i32::from(b) * q
        + i32::from(c) * r
        + i32::from(d) * s
        + i32::from(e) * t
        + i32::from(f) * u;
    ((sum + 64) >> 7).clamp(0, 255) as u8
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

    fn compare<const N: usize>(width: usize, dx: usize, dy: usize) {
        let mut reference = Plane::new(&UNLIMITED, width, width).unwrap();
        let mut target = Plane::new(&UNLIMITED, width, width).unwrap();
        for (i, p) in reference.data.iter_mut().enumerate() {
            *p = (i * i + 17 * i) as u8;
        }
        let round = |v: i32| ((v + 64) >> 7).clamp(0, 255);
        for version in [0, 1] {
            for (sx, sy) in [(-3, -5), (6, 7), (27, 29)] {
                for fx in 0..8 {
                    for fy in 0..8 {
                        let mv = Vector {
                            x: (sx - dx as i32) * 8 + fx,
                            y: (sy - dy as i32) * 8 + fy,
                        };
                        target
                            .project::<N>(&reference, dx, dy, mv, version)
                            .unwrap();
                        let h = taps(fx, version).unwrap();
                        let v = taps(fy, version).unwrap();
                        for i in 0..N * N {
                            let pixel = target.data[(dy + i / N) * width + dx + i % N];
                            let mut sum = 0;
                            for (j, &vertical) in v.iter().enumerate() {
                                let y = (sy + (i / N + j) as i32 - 2).clamp(0, width as i32 - 1)
                                    as usize;
                                let mut row = 0;
                                for (k, &horizontal) in h.iter().enumerate() {
                                    let x = (sx + (i % N + k) as i32 - 2).clamp(0, width as i32 - 1)
                                        as usize;
                                    row += horizontal * i32::from(reference.data[y * width + x]);
                                }
                                sum += vertical * round(row);
                            }
                            assert_eq!(pixel, round(sum) as u8);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn block_interpolation_matches_scalar_at_all_phases() {
        compare::<4>(32, 4, 8);
        compare::<8>(32, 8, 16);
        compare::<16>(32, 16, 16);
        compare::<8>(8, 0, 0);
        compare::<16>(16, 0, 0);
    }
}
