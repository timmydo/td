//! The AV1 transforms the AVIF export codes with: the integer inverse DCT
//! and ADST the specification fixes (AV1 bitstream specification, section
//! 7.13), which every decoder reproduces bit for bit, the forward
//! butterflies libaom pairs them with, the quantizer steps, and the
//! coefficient scans. Square sizes of 4 to 64 points and the 2:1
//! rectangles of 4 to 32: every transform a block the export codes
//! reaches, a 64-point square coding only its lower 32 frequencies each
//! way (the spec zeroes the rest). The butterflies are
//! tables of stages, each output one operation over the previous stage,
//! extracted from libaom 3.9.1's `av1_inv_txfm1d.c` and
//! `av1_fwd_txfm1d.c`, which `butterfly!` expands to straight code; the
//! tests hold them to a floating-point reference.

use core::convert::TryFrom;

/// A transform's size, width by height: the squares, and the 2:1
/// rectangles of 4 to 32 points.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Size {
    S4,
    S8,
    S16,
    S32,
    S4x8,
    S8x4,
    S8x16,
    S16x8,
    S16x32,
    S32x16,
    S64,
}

impl Size {
    /// Points across.
    pub fn width(self) -> usize {
        match self {
            Size::S4 | Size::S4x8 => 4,
            Size::S8 | Size::S8x4 | Size::S8x16 => 8,
            Size::S16 | Size::S16x8 | Size::S16x32 => 16,
            Size::S32 | Size::S32x16 => 32,
            Size::S64 => 64,
        }
    }

    /// Points down.
    pub fn height(self) -> usize {
        match self {
            Size::S4 | Size::S8x4 => 4,
            Size::S8 | Size::S4x8 | Size::S16x8 => 8,
            Size::S16 | Size::S8x16 | Size::S32x16 => 16,
            Size::S32 | Size::S16x32 => 32,
            Size::S64 => 64,
        }
    }

    /// Points in all.
    pub fn area(self) -> usize {
        self.width() * self.height()
    }

    /// The size `width` across by `height` down, if there is one.
    pub fn of(width: usize, height: usize) -> Option<Size> {
        Some(match (width, height) {
            (4, 4) => Size::S4,
            (8, 8) => Size::S8,
            (16, 16) => Size::S16,
            (32, 32) => Size::S32,
            (4, 8) => Size::S4x8,
            (8, 4) => Size::S8x4,
            (8, 16) => Size::S8x16,
            (16, 8) => Size::S16x8,
            (16, 32) => Size::S16x32,
            (32, 16) => Size::S32x16,
            (64, 64) => Size::S64,
            _ => return None,
        })
    }

    /// Whether one side is twice the other, which the row pass scales
    /// by the root of a half.
    fn is_rect2(self) -> bool {
        let (w, h) = (self.width(), self.height());
        w == 2 * h || h == 2 * w
    }

    /// The size whose coefficients are coded: a 64-point square's lower
    /// 32 frequencies each way, packed row-major as a 32x32's.
    pub fn coded(self) -> Size {
        match self {
            Size::S64 => Size::S32,
            other => other,
        }
    }

    /// The spec's `TX_4X4`..`TX_32X16` index, `TX_4X8` 5 on.
    pub fn index(self) -> usize {
        match self {
            Size::S4 => 0,
            Size::S8 => 1,
            Size::S16 => 2,
            Size::S32 => 3,
            Size::S64 => 4,
            Size::S4x8 => 5,
            Size::S8x4 => 6,
            Size::S8x16 => 7,
            Size::S16x8 => 8,
            Size::S16x32 => 9,
            Size::S32x16 => 10,
        }
    }

    /// The spec's `Transform_Row_Shift`.
    fn row_shift(self) -> u32 {
        match self {
            Size::S4 | Size::S4x8 | Size::S8x4 => 0,
            Size::S8 | Size::S8x16 | Size::S16x8 | Size::S16x32 | Size::S32x16 => 1,
            Size::S16 | Size::S32 | Size::S64 => 2,
        }
    }

    /// libaom's forward shifts (`fwd_shift_*`): up on the input, down
    /// after the columns and after the rows, which keep the forward
    /// pair's output at the scale the inverse expects.
    fn forward_shifts(self) -> (u32, u32, u32) {
        match self {
            Size::S4 => (2, 0, 0),
            Size::S8 | Size::S4x8 | Size::S8x4 => (2, 1, 0),
            Size::S16 | Size::S8x16 | Size::S16x8 => (2, 2, 0),
            Size::S32 | Size::S16x32 | Size::S32x16 => (2, 4, 0),
            Size::S64 => (0, 2, 2),
        }
    }

    /// The spec's `dqDenom` shift: a transform of more than 256 points
    /// dequantizes to half, of more than 1024 to a quarter.
    pub fn dequant_shift(self) -> u32 {
        u32::from(self.area() > 256) + u32::from(self.area() > 1024)
    }

    /// The default scan of this size.
    pub fn scan(self) -> &'static [u16] {
        match self {
            Size::S4 => &SCAN_4,
            Size::S8 => &SCAN_8,
            Size::S16 => &SCAN_16,
            Size::S32 => &SCAN_32,
            Size::S4x8 => &SCAN_4X8,
            Size::S8x4 => &SCAN_8X4,
            Size::S8x16 => &SCAN_8X16,
            Size::S16x8 => &SCAN_16X8,
            Size::S16x32 => &SCAN_16X32,
            Size::S32x16 => &SCAN_32X16,
            Size::S64 => &SCAN_32,
        }
    }
}

/// The 1D kernel a direction uses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kernel {
    Dct,
    Adst,
}

/// A 2D transform type, the spec's `DCT_DCT`, `ADST_DCT`, `DCT_ADST` and
/// `ADST_ADST`: the vertical kernel then the horizontal one. A 32x32 is
/// DCT both ways whatever the mode asks (`TX_SET_DCTONLY`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxType {
    DctDct,
    AdstDct,
    DctAdst,
    AdstAdst,
}

impl TxType {
    pub fn vertical(self) -> Kernel {
        match self {
            TxType::DctDct | TxType::DctAdst => Kernel::Dct,
            TxType::AdstDct | TxType::AdstAdst => Kernel::Adst,
        }
    }

    pub fn horizontal(self) -> Kernel {
        match self {
            TxType::DctDct | TxType::AdstDct => Kernel::Dct,
            TxType::DctAdst | TxType::AdstAdst => Kernel::Adst,
        }
    }

    /// The symbol of the spec's `Tx_Type_Intra_Inv_Set2`: `IDTX` is 0.
    pub fn symbol(self) -> usize {
        match self {
            TxType::DctDct => 1,
            TxType::AdstAdst => 2,
            TxType::AdstDct => 3,
            TxType::DctAdst => 4,
        }
    }
}

/// `cos(i * pi / 128)` at twelve bits: the inverse transforms' constants.
const COSPI12: [i32; 64] = [
    4096, 4095, 4091, 4085, 4076, 4065, 4052, 4036, 4017, 3996, 3973, 3948, 3920, 3889, 3857, 3822,
    3784, 3745, 3703, 3659, 3612, 3564, 3513, 3461, 3406, 3349, 3290, 3229, 3166, 3102, 3035, 2967,
    2896, 2824, 2751, 2675, 2598, 2520, 2440, 2359, 2276, 2191, 2106, 2019, 1931, 1842, 1751, 1660,
    1567, 1474, 1380, 1285, 1189, 1092, 995, 897, 799, 700, 601, 501, 401, 301, 201, 101,
];

/// The same at thirteen bits: the forward transforms' constants.
const COSPI13: [i32; 64] = [
    8192, 8190, 8182, 8170, 8153, 8130, 8103, 8071, 8035, 7993, 7946, 7895, 7839, 7779, 7713, 7643,
    7568, 7489, 7405, 7317, 7225, 7128, 7027, 6921, 6811, 6698, 6580, 6458, 6333, 6203, 6070, 5933,
    5793, 5649, 5501, 5351, 5197, 5040, 4880, 4717, 4551, 4383, 4212, 4038, 3862, 3683, 3503, 3320,
    3135, 2948, 2760, 2570, 2378, 2185, 1990, 1795, 1598, 1401, 1202, 1003, 803, 603, 402, 201,
];

/// The ADST4's `sqrt(2) * sin(i * pi / 9) * 2 / 3` at twelve bits, the
/// first two summing to the fourth (spec `SINPI_1_9`..`SINPI_4_9`).
const SINPI12: [i32; 5] = [0, 1321, 2482, 3344, 3803];
/// The same at thirteen bits.
const SINPI13: [i32; 5] = [0, 2642, 4964, 6689, 7606];

const INVERSE_BITS: u32 = 12;
const FORWARD_BITS: u32 = 13;

/// `Round2(x, n)`.
fn round2(x: i64, n: u32) -> i32 {
    if n == 0 {
        return x as i32;
    }
    ((x + (1i64 << (n - 1))) >> n) as i32
}

/// The spec's sixteen-bit intermediate clamp for eight-bit video.
fn clamp16(x: i32) -> i32 {
    x.clamp(-32768, 32767)
}

fn cosine(table: &[i32; 64], index: i8) -> i32 {
    let c = table
        .get(usize::from(index.unsigned_abs()))
        .copied()
        .unwrap_or(0);
    if index < 0 {
        -c
    } else {
        c
    }
}

/// One output of a butterfly stage over the previous stage's values
/// `$v`: `C(i)` is `x[i]`, `N(i)` is `-x[i]`, `A(i, j)` and `S(i, j)` are
/// `x[i] + x[j]` and `x[i] - x[j]` through `$clamp` (the inverse's
/// sixteen-bit clamp, the forward's `keep`), and `B(a, i, b, j)` is
/// `Round2(cos(a) * x[i] + cos(b) * x[j], bits)`, a negative index for a
/// negated cosine (spec `B()`). The value indices are literals into a
/// fixed array, so a wrong one is a compile error, not a silent zero.
macro_rules! butterfly_op {
    ($v:ident, $t:ident, $bits:ident, $clamp:ident, C($i:literal)) => {
        $v[$i]
    };
    ($v:ident, $t:ident, $bits:ident, $clamp:ident, N($i:literal)) => {
        -$v[$i]
    };
    ($v:ident, $t:ident, $bits:ident, $clamp:ident, A($i:literal, $j:literal)) => {
        $clamp($v[$i] + $v[$j])
    };
    ($v:ident, $t:ident, $bits:ident, $clamp:ident, S($i:literal, $j:literal)) => {
        $clamp($v[$i] - $v[$j])
    };
    (
        $v:ident,
        $t:ident,
        $bits:ident,
        $clamp:ident,
        B($a:literal, $i:literal, $b:literal, $j:literal)
    ) => {
        round2(
            i64::from(cosine(&$t, $a)) * i64::from($v[$i])
                + i64::from(cosine(&$t, $b)) * i64::from($v[$j]),
            $bits,
        )
    };
}

/// A butterfly kernel from its table of stages, each a row of the
/// stage's outputs over the previous one's values: expanded to straight
/// code over fixed arrays, the table the one source of the transform.
macro_rules! butterfly {
    (
        $(#[$doc:meta])*
        fn $name:ident($n:literal, $t:ident, $bits:ident, $clamp:ident)
        [$([$($op:ident($($arg:literal),+)),+ $(,)?]),+ $(,)?]
    ) => {
        $(#[$doc])*
        fn $name(x: &mut [i32; $n]) {
            let v = *x;
            $(
                let v: [i32; $n] = [$(butterfly_op!(v, $t, $bits, $clamp, $op($($arg),+))),+];
            )+
            *x = v;
        }
    };
}

/// The forward kernels' `A` and `S`: no clamp.
fn keep(x: i32) -> i32 {
    x
}

/// Runs a kernel over `x` when it is the kernel's length; a slice of
/// another length is left as it is.
fn run<const N: usize>(x: &mut [i32], kernel: impl FnOnce(&mut [i32; N])) {
    if let Ok(x) = <&mut [i32; N]>::try_from(x) {
        kernel(x);
    }
}

/// The spec's inverse ADST4 (7.13.2.6): no intermediate clamps.
fn iadst4(x: &mut [i32]) {
    let Ok(x) = <&mut [i32; 4]>::try_from(x) else {
        return;
    };
    let s = &SINPI12;
    let (x0, x1, x2, x3) = (
        i64::from(x[0]),
        i64::from(x[1]),
        i64::from(x[2]),
        i64::from(x[3]),
    );
    let (s1, s2, s3, s4) = (
        i64::from(s[1]),
        i64::from(s[2]),
        i64::from(s[3]),
        i64::from(s[4]),
    );
    let mut a0 = s1 * x0;
    let mut a1 = s2 * x0;
    let a2 = s3 * x1;
    let a3 = s4 * x2;
    let a4 = s1 * x2;
    let a5 = s2 * x3;
    let a6 = s4 * x3;
    let b7 = (x0 - x2) + x3;
    a0 += a3;
    a1 -= a4;
    let a3 = a2;
    let a2 = s3 * b7;
    a0 += a5;
    a1 -= a6;
    let y0 = a0 + a3;
    let y1 = a1 + a3;
    let y2 = a2;
    let y3 = a0 + a1 - a3;
    x[0] = round2(y0, INVERSE_BITS);
    x[1] = round2(y1, INVERSE_BITS);
    x[2] = round2(y2, INVERSE_BITS);
    x[3] = round2(y3, INVERSE_BITS);
}

/// libaom's forward ADST4, the inverse's pair.
fn fadst4(x: &mut [i32]) {
    let Ok(x) = <&mut [i32; 4]>::try_from(x) else {
        return;
    };
    let s = &SINPI13;
    let (x0, x1, x2, x3) = (
        i64::from(x[0]),
        i64::from(x[1]),
        i64::from(x[2]),
        i64::from(x[3]),
    );
    let (s1, s2, s3, s4) = (
        i64::from(s[1]),
        i64::from(s[2]),
        i64::from(s[3]),
        i64::from(s[4]),
    );
    let a0 = s1 * x0;
    let a1 = s4 * x0;
    let a2 = s2 * x1;
    let a3 = s1 * x1;
    let a4 = s3 * x2;
    let a5 = s4 * x3;
    let a6 = s2 * x3;
    let a7 = x0 + x1 - x3;
    let mut y0 = a0 + a2;
    let y1 = s3 * a7;
    let mut y2 = a1 - a3;
    let y3 = a4;
    y0 += a5;
    y2 += a6;
    let b0 = y0 + y3;
    let b1 = y1;
    let b2 = y2 - y3;
    let b3 = y2 - y0 + y3;
    x[0] = round2(b0, FORWARD_BITS);
    x[1] = round2(b1, FORWARD_BITS);
    x[2] = round2(b2, FORWARD_BITS);
    x[3] = round2(b3, FORWARD_BITS);
}

/// One 1D inverse kernel over `x`, whose length picks the size.
fn inverse_1d(kernel: Kernel, x: &mut [i32]) {
    match (kernel, x.len()) {
        (Kernel::Dct, 4) => run(x, idct4),
        (Kernel::Dct, 8) => run(x, idct8),
        (Kernel::Dct, 16) => run(x, idct16),
        (Kernel::Dct, 32) => run(x, idct32),
        (Kernel::Dct, 64) => run(x, idct64),
        (Kernel::Adst, 4) => iadst4(x),
        (Kernel::Adst, 8) => run(x, iadst8),
        (Kernel::Adst, 16) => run(x, iadst16),
        _ => {}
    }
}

/// One 1D forward kernel over `x`.
fn forward_1d(kernel: Kernel, x: &mut [i32]) {
    match (kernel, x.len()) {
        (Kernel::Dct, 4) => run(x, fdct4),
        (Kernel::Dct, 8) => run(x, fdct8),
        (Kernel::Dct, 16) => run(x, fdct16),
        (Kernel::Dct, 32) => run(x, fdct32),
        (Kernel::Dct, 64) => run(x, fdct64),
        (Kernel::Adst, 4) => fadst4(x),
        (Kernel::Adst, 8) => run(x, fadst8),
        (Kernel::Adst, 16) => run(x, fadst16),
        _ => {}
    }
}

/// The spec's 2D inverse transform (7.13.3) of `coeffs`, row-major with
/// the row the vertical frequency at the coded size, into `residual`,
/// row-major pixels' worth of difference at the full size: rows first (a
/// 2:1 rectangle's inputs scaled by the root of a half) with their
/// shift, then columns with the final `Round2(.., 4)`, sixteen-bit
/// clamps at each entry. Slices of other lengths are left untouched.
pub fn inverse(size: Size, tx: TxType, coeffs: &[i32], residual: &mut [i32]) {
    let (w, h) = (size.width(), size.height());
    let coded_w = size.coded().width();
    if coeffs.len() != size.coded().area() || residual.len() != w * h {
        return;
    }
    let mut column = [0i32; 64];
    let Some(column) = column.get_mut(..h) else {
        return;
    };
    let mut rows = coeffs.chunks_exact(coded_w);
    for out in residual.chunks_exact_mut(w) {
        // Past the coded frequencies a row is zero, and so is its
        // transform.
        out.fill(0);
        let Some(row) = rows.next() else {
            continue;
        };
        for (o, &c) in out.iter_mut().zip(row) {
            let c = if size.is_rect2() {
                round2(i64::from(c) * 2896, 12)
            } else {
                c
            };
            *o = clamp16(c);
        }
        inverse_1d(tx.horizontal(), out);
        for o in out.iter_mut() {
            *o = round2(i64::from(*o), size.row_shift());
        }
    }
    for j in 0..w {
        for (c, row) in column.iter_mut().zip(residual.chunks_exact(w)) {
            *c = clamp16(row.get(j).copied().unwrap_or(0));
        }
        inverse_1d(tx.vertical(), column);
        for (c, row) in column.iter().zip(residual.chunks_exact_mut(w)) {
            if let Some(o) = row.get_mut(j) {
                *o = round2(i64::from(*c), 4);
            }
        }
    }
}

/// libaom's 2D forward transform of `residual` at the full size into
/// `coeffs` at the coded size, the scale the inverse undoes: columns
/// first over the residual shifted up, the column shift, then rows, a
/// 2:1 rectangle's scaled by the root of two, with the row shift; a
/// 64-point side keeps its lower 32 frequencies. Every pass's cosines
/// have thirteen bits, where libaom's 64-point rows have ten. Slices of
/// other lengths are left untouched.
pub fn forward(size: Size, tx: TxType, residual: &[i32], coeffs: &mut [i32]) {
    let (w, h) = (size.width(), size.height());
    let (coded_w, coded_h) = (size.coded().width(), size.coded().height());
    if coeffs.len() != coded_w * coded_h || residual.len() != w * h {
        return;
    }
    if w == coded_w {
        forward_in(size, tx, residual, coeffs);
        return;
    }
    // A 64-point row needs all its columns' outputs, which `coeffs` is
    // too narrow to hold.
    let mut wide = [0i32; 64 * 32];
    let Some(wide) = wide.get_mut(..w * coded_h) else {
        return;
    };
    forward_in(size, tx, residual, wide);
    for (src, out) in wide.chunks_exact(w).zip(coeffs.chunks_exact_mut(coded_w)) {
        for (o, &c) in out.iter_mut().zip(src) {
            *o = c;
        }
    }
}

/// `forward` into `out`, the full width by the coded height.
fn forward_in(size: Size, tx: TxType, residual: &[i32], out: &mut [i32]) {
    let (w, h) = (size.width(), size.height());
    let (up, column_shift, row_shift) = size.forward_shifts();
    let mut column = [0i32; 64];
    let Some(column) = column.get_mut(..h) else {
        return;
    };
    for j in 0..w {
        for (c, r) in column.iter_mut().zip(residual.chunks_exact(w)) {
            *c = r.get(j).copied().unwrap_or(0) << up;
        }
        forward_1d(tx.vertical(), column);
        for (c, r) in column.iter().zip(out.chunks_exact_mut(w)) {
            if let Some(o) = r.get_mut(j) {
                *o = round2(i64::from(*c), column_shift);
            }
        }
    }
    for row in out.chunks_exact_mut(w) {
        forward_1d(tx.horizontal(), row);
        for c in row.iter_mut() {
            let v = if size.is_rect2() {
                round2(i64::from(*c) * 5793, 12)
            } else {
                *c
            };
            *c = round2(i64::from(v), row_shift);
        }
    }
}

/// The DC quantizer step of a `qindex`.
pub fn dc_q(qindex: u8) -> i32 {
    DC_Q.get(usize::from(qindex)).copied().map_or(4, i32::from)
}

/// The AC quantizer step of a `qindex`.
pub fn ac_q(qindex: u8) -> i32 {
    AC_Q.get(usize::from(qindex)).copied().map_or(4, i32::from)
}
butterfly! {
    /// The inverse DCT of 4 points, stage by stage (spec 7.13.2.3).
    fn idct4(4, COSPI12, INVERSE_BITS, clamp16) [
        [
            C(0), C(2), C(1), C(3),
        ],
        [
            B(32, 0, 32, 1), B(32, 0, -32, 1), B(48, 2, -16, 3), B(16, 2, 48, 3),
        ],
        [
            A(0, 3), A(1, 2), S(1, 2), S(0, 3),
        ],
    ]
}

butterfly! {
    /// The inverse DCT of 8 points, stage by stage (spec 7.13.2.3).
    fn idct8(8, COSPI12, INVERSE_BITS, clamp16) [
        [
            C(0), C(4), C(2), C(6), C(1), C(5), C(3), C(7),
        ],
        [
            C(0), C(1), C(2), C(3), B(56, 4, -8, 7), B(24, 5, -40, 6),
            B(40, 5, 24, 6), B(8, 4, 56, 7),
        ],
        [
            B(32, 0, 32, 1), B(32, 0, -32, 1), B(48, 2, -16, 3), B(16, 2, 48, 3),
            A(4, 5), S(4, 5), S(7, 6), A(6, 7),
        ],
        [
            A(0, 3), A(1, 2), S(1, 2), S(0, 3), C(4), B(-32, 5, 32, 6),
            B(32, 5, 32, 6), C(7),
        ],
        [
            A(0, 7), A(1, 6), A(2, 5), A(3, 4), S(3, 4), S(2, 5), S(1, 6), S(0, 7),
        ],
    ]
}

butterfly! {
    /// The inverse DCT of 16 points, stage by stage (spec 7.13.2.3).
    fn idct16(16, COSPI12, INVERSE_BITS, clamp16) [
        [
            C(0), C(8), C(4), C(12), C(2), C(10), C(6), C(14), C(1), C(9), C(5),
            C(13), C(3), C(11), C(7), C(15),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), B(60, 8, -4, 15),
            B(28, 9, -36, 14), B(44, 10, -20, 13), B(12, 11, -52, 12),
            B(52, 11, 12, 12), B(20, 10, 44, 13), B(36, 9, 28, 14), B(4, 8, 60, 15),
        ],
        [
            C(0), C(1), C(2), C(3), B(56, 4, -8, 7), B(24, 5, -40, 6),
            B(40, 5, 24, 6), B(8, 4, 56, 7), A(8, 9), S(8, 9), S(11, 10), A(10, 11),
            A(12, 13), S(12, 13), S(15, 14), A(14, 15),
        ],
        [
            B(32, 0, 32, 1), B(32, 0, -32, 1), B(48, 2, -16, 3), B(16, 2, 48, 3),
            A(4, 5), S(4, 5), S(7, 6), A(6, 7), C(8), B(-16, 9, 48, 14),
            B(-48, 10, -16, 13), C(11), C(12), B(-16, 10, 48, 13), B(48, 9, 16, 14),
            C(15),
        ],
        [
            A(0, 3), A(1, 2), S(1, 2), S(0, 3), C(4), B(-32, 5, 32, 6),
            B(32, 5, 32, 6), C(7), A(8, 11), A(9, 10), S(9, 10), S(8, 11),
            S(15, 12), S(14, 13), A(13, 14), A(12, 15),
        ],
        [
            A(0, 7), A(1, 6), A(2, 5), A(3, 4), S(3, 4), S(2, 5), S(1, 6), S(0, 7),
            C(8), C(9), B(-32, 10, 32, 13), B(-32, 11, 32, 12), B(32, 11, 32, 12),
            B(32, 10, 32, 13), C(14), C(15),
        ],
        [
            A(0, 15), A(1, 14), A(2, 13), A(3, 12), A(4, 11), A(5, 10), A(6, 9),
            A(7, 8), S(7, 8), S(6, 9), S(5, 10), S(4, 11), S(3, 12), S(2, 13),
            S(1, 14), S(0, 15),
        ],
    ]
}

butterfly! {
    /// The inverse DCT of 32 points, stage by stage (spec 7.13.2.3).
    fn idct32(32, COSPI12, INVERSE_BITS, clamp16) [
        [
            C(0), C(16), C(8), C(24), C(4), C(20), C(12), C(28), C(2), C(18), C(10),
            C(26), C(6), C(22), C(14), C(30), C(1), C(17), C(9), C(25), C(5), C(21),
            C(13), C(29), C(3), C(19), C(11), C(27), C(7), C(23), C(15), C(31),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), C(8), C(9), C(10),
            C(11), C(12), C(13), C(14), C(15), B(62, 16, -2, 31),
            B(30, 17, -34, 30), B(46, 18, -18, 29), B(14, 19, -50, 28),
            B(54, 20, -10, 27), B(22, 21, -42, 26), B(38, 22, -26, 25),
            B(6, 23, -58, 24), B(58, 23, 6, 24), B(26, 22, 38, 25),
            B(42, 21, 22, 26), B(10, 20, 54, 27), B(50, 19, 14, 28),
            B(18, 18, 46, 29), B(34, 17, 30, 30), B(2, 16, 62, 31),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), B(60, 8, -4, 15),
            B(28, 9, -36, 14), B(44, 10, -20, 13), B(12, 11, -52, 12),
            B(52, 11, 12, 12), B(20, 10, 44, 13), B(36, 9, 28, 14), B(4, 8, 60, 15),
            A(16, 17), S(16, 17), S(19, 18), A(18, 19), A(20, 21), S(20, 21),
            S(23, 22), A(22, 23), A(24, 25), S(24, 25), S(27, 26), A(26, 27),
            A(28, 29), S(28, 29), S(31, 30), A(30, 31),
        ],
        [
            C(0), C(1), C(2), C(3), B(56, 4, -8, 7), B(24, 5, -40, 6),
            B(40, 5, 24, 6), B(8, 4, 56, 7), A(8, 9), S(8, 9), S(11, 10), A(10, 11),
            A(12, 13), S(12, 13), S(15, 14), A(14, 15), C(16), B(-8, 17, 56, 30),
            B(-56, 18, -8, 29), C(19), C(20), B(-40, 21, 24, 26),
            B(-24, 22, -40, 25), C(23), C(24), B(-40, 22, 24, 25),
            B(24, 21, 40, 26), C(27), C(28), B(-8, 18, 56, 29), B(56, 17, 8, 30),
            C(31),
        ],
        [
            B(32, 0, 32, 1), B(32, 0, -32, 1), B(48, 2, -16, 3), B(16, 2, 48, 3),
            A(4, 5), S(4, 5), S(7, 6), A(6, 7), C(8), B(-16, 9, 48, 14),
            B(-48, 10, -16, 13), C(11), C(12), B(-16, 10, 48, 13), B(48, 9, 16, 14),
            C(15), A(16, 19), A(17, 18), S(17, 18), S(16, 19), S(23, 20), S(22, 21),
            A(21, 22), A(20, 23), A(24, 27), A(25, 26), S(25, 26), S(24, 27),
            S(31, 28), S(30, 29), A(29, 30), A(28, 31),
        ],
        [
            A(0, 3), A(1, 2), S(1, 2), S(0, 3), C(4), B(-32, 5, 32, 6),
            B(32, 5, 32, 6), C(7), A(8, 11), A(9, 10), S(9, 10), S(8, 11),
            S(15, 12), S(14, 13), A(13, 14), A(12, 15), C(16), C(17),
            B(-16, 18, 48, 29), B(-16, 19, 48, 28), B(-48, 20, -16, 27),
            B(-48, 21, -16, 26), C(22), C(23), C(24), C(25), B(-16, 21, 48, 26),
            B(-16, 20, 48, 27), B(48, 19, 16, 28), B(48, 18, 16, 29), C(30), C(31),
        ],
        [
            A(0, 7), A(1, 6), A(2, 5), A(3, 4), S(3, 4), S(2, 5), S(1, 6), S(0, 7),
            C(8), C(9), B(-32, 10, 32, 13), B(-32, 11, 32, 12), B(32, 11, 32, 12),
            B(32, 10, 32, 13), C(14), C(15), A(16, 23), A(17, 22), A(18, 21),
            A(19, 20), S(19, 20), S(18, 21), S(17, 22), S(16, 23), S(31, 24),
            S(30, 25), S(29, 26), S(28, 27), A(27, 28), A(26, 29), A(25, 30),
            A(24, 31),
        ],
        [
            A(0, 15), A(1, 14), A(2, 13), A(3, 12), A(4, 11), A(5, 10), A(6, 9),
            A(7, 8), S(7, 8), S(6, 9), S(5, 10), S(4, 11), S(3, 12), S(2, 13),
            S(1, 14), S(0, 15), C(16), C(17), C(18), C(19), B(-32, 20, 32, 27),
            B(-32, 21, 32, 26), B(-32, 22, 32, 25), B(-32, 23, 32, 24),
            B(32, 23, 32, 24), B(32, 22, 32, 25), B(32, 21, 32, 26),
            B(32, 20, 32, 27), C(28), C(29), C(30), C(31),
        ],
        [
            A(0, 31), A(1, 30), A(2, 29), A(3, 28), A(4, 27), A(5, 26), A(6, 25),
            A(7, 24), A(8, 23), A(9, 22), A(10, 21), A(11, 20), A(12, 19),
            A(13, 18), A(14, 17), A(15, 16), S(15, 16), S(14, 17), S(13, 18),
            S(12, 19), S(11, 20), S(10, 21), S(9, 22), S(8, 23), S(7, 24), S(6, 25),
            S(5, 26), S(4, 27), S(3, 28), S(2, 29), S(1, 30), S(0, 31),
        ],
    ]
}

butterfly! {
    /// The inverse ADST of 8 points, stage by stage (spec 7.13.2.6/7).
    fn iadst8(8, COSPI12, INVERSE_BITS, clamp16) [
        [
            C(7), C(0), C(5), C(2), C(3), C(4), C(1), C(6),
        ],
        [
            B(4, 0, 60, 1), B(60, 0, -4, 1), B(20, 2, 44, 3), B(44, 2, -20, 3),
            B(36, 4, 28, 5), B(28, 4, -36, 5), B(52, 6, 12, 7), B(12, 6, -52, 7),
        ],
        [
            A(0, 4), A(1, 5), A(2, 6), A(3, 7), S(0, 4), S(1, 5), S(2, 6), S(3, 7),
        ],
        [
            C(0), C(1), C(2), C(3), B(16, 4, 48, 5), B(48, 4, -16, 5),
            B(-48, 6, 16, 7), B(16, 6, 48, 7),
        ],
        [
            A(0, 2), A(1, 3), S(0, 2), S(1, 3), A(4, 6), A(5, 7), S(4, 6), S(5, 7),
        ],
        [
            C(0), C(1), B(32, 2, 32, 3), B(32, 2, -32, 3), C(4), C(5),
            B(32, 6, 32, 7), B(32, 6, -32, 7),
        ],
        [
            C(0), N(4), C(6), N(2), C(3), N(7), C(5), N(1),
        ],
    ]
}

butterfly! {
    /// The inverse ADST of 16 points, stage by stage (spec 7.13.2.6/7).
    fn iadst16(16, COSPI12, INVERSE_BITS, clamp16) [
        [
            C(15), C(0), C(13), C(2), C(11), C(4), C(9), C(6), C(7), C(8), C(5),
            C(10), C(3), C(12), C(1), C(14),
        ],
        [
            B(2, 0, 62, 1), B(62, 0, -2, 1), B(10, 2, 54, 3), B(54, 2, -10, 3),
            B(18, 4, 46, 5), B(46, 4, -18, 5), B(26, 6, 38, 7), B(38, 6, -26, 7),
            B(34, 8, 30, 9), B(30, 8, -34, 9), B(42, 10, 22, 11),
            B(22, 10, -42, 11), B(50, 12, 14, 13), B(14, 12, -50, 13),
            B(58, 14, 6, 15), B(6, 14, -58, 15),
        ],
        [
            A(0, 8), A(1, 9), A(2, 10), A(3, 11), A(4, 12), A(5, 13), A(6, 14),
            A(7, 15), S(0, 8), S(1, 9), S(2, 10), S(3, 11), S(4, 12), S(5, 13),
            S(6, 14), S(7, 15),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), B(8, 8, 56, 9),
            B(56, 8, -8, 9), B(40, 10, 24, 11), B(24, 10, -40, 11),
            B(-56, 12, 8, 13), B(8, 12, 56, 13), B(-24, 14, 40, 15),
            B(40, 14, 24, 15),
        ],
        [
            A(0, 4), A(1, 5), A(2, 6), A(3, 7), S(0, 4), S(1, 5), S(2, 6), S(3, 7),
            A(8, 12), A(9, 13), A(10, 14), A(11, 15), S(8, 12), S(9, 13), S(10, 14),
            S(11, 15),
        ],
        [
            C(0), C(1), C(2), C(3), B(16, 4, 48, 5), B(48, 4, -16, 5),
            B(-48, 6, 16, 7), B(16, 6, 48, 7), C(8), C(9), C(10), C(11),
            B(16, 12, 48, 13), B(48, 12, -16, 13), B(-48, 14, 16, 15),
            B(16, 14, 48, 15),
        ],
        [
            A(0, 2), A(1, 3), S(0, 2), S(1, 3), A(4, 6), A(5, 7), S(4, 6), S(5, 7),
            A(8, 10), A(9, 11), S(8, 10), S(9, 11), A(12, 14), A(13, 15), S(12, 14),
            S(13, 15),
        ],
        [
            C(0), C(1), B(32, 2, 32, 3), B(32, 2, -32, 3), C(4), C(5),
            B(32, 6, 32, 7), B(32, 6, -32, 7), C(8), C(9), B(32, 10, 32, 11),
            B(32, 10, -32, 11), C(12), C(13), B(32, 14, 32, 15), B(32, 14, -32, 15),
        ],
        [
            C(0), N(8), C(12), N(4), C(6), N(14), C(10), N(2), C(3), N(11), C(15),
            N(7), C(5), N(13), C(9), N(1),
        ],
    ]
}

butterfly! {
    /// The forward DCT of 4 points: libaom's butterflies, the inverse's transpose.
    fn fdct4(4, COSPI13, FORWARD_BITS, keep) [
        [
            A(0, 3), A(1, 2), S(1, 2), S(0, 3),
        ],
        [
            B(32, 0, 32, 1), B(-32, 1, 32, 0), B(48, 2, 16, 3), B(48, 3, -16, 2),
        ],
        [
            C(0), C(2), C(1), C(3),
        ],
    ]
}

butterfly! {
    /// The forward DCT of 8 points: libaom's butterflies, the inverse's transpose.
    fn fdct8(8, COSPI13, FORWARD_BITS, keep) [
        [
            A(0, 7), A(1, 6), A(2, 5), A(3, 4), S(3, 4), S(2, 5), S(1, 6), S(0, 7),
        ],
        [
            A(0, 3), A(1, 2), S(1, 2), S(0, 3), C(4), B(-32, 5, 32, 6),
            B(32, 6, 32, 5), C(7),
        ],
        [
            B(32, 0, 32, 1), B(-32, 1, 32, 0), B(48, 2, 16, 3), B(48, 3, -16, 2),
            A(4, 5), S(4, 5), S(7, 6), A(7, 6),
        ],
        [
            C(0), C(1), C(2), C(3), B(56, 4, 8, 7), B(24, 5, 40, 6),
            B(24, 6, -40, 5), B(56, 7, -8, 4),
        ],
        [
            C(0), C(4), C(2), C(6), C(1), C(5), C(3), C(7),
        ],
    ]
}

butterfly! {
    /// The forward DCT of 16 points: libaom's butterflies, the inverse's transpose.
    fn fdct16(16, COSPI13, FORWARD_BITS, keep) [
        [
            A(0, 15), A(1, 14), A(2, 13), A(3, 12), A(4, 11), A(5, 10), A(6, 9),
            A(7, 8), S(7, 8), S(6, 9), S(5, 10), S(4, 11), S(3, 12), S(2, 13),
            S(1, 14), S(0, 15),
        ],
        [
            A(0, 7), A(1, 6), A(2, 5), A(3, 4), S(3, 4), S(2, 5), S(1, 6), S(0, 7),
            C(8), C(9), B(-32, 10, 32, 13), B(-32, 11, 32, 12), B(32, 12, 32, 11),
            B(32, 13, 32, 10), C(14), C(15),
        ],
        [
            A(0, 3), A(1, 2), S(1, 2), S(0, 3), C(4), B(-32, 5, 32, 6),
            B(32, 6, 32, 5), C(7), A(8, 11), A(9, 10), S(9, 10), S(8, 11),
            S(15, 12), S(14, 13), A(14, 13), A(15, 12),
        ],
        [
            B(32, 0, 32, 1), B(-32, 1, 32, 0), B(48, 2, 16, 3), B(48, 3, -16, 2),
            A(4, 5), S(4, 5), S(7, 6), A(7, 6), C(8), B(-16, 9, 48, 14),
            B(-48, 10, -16, 13), C(11), C(12), B(48, 13, -16, 10), B(16, 14, 48, 9),
            C(15),
        ],
        [
            C(0), C(1), C(2), C(3), B(56, 4, 8, 7), B(24, 5, 40, 6),
            B(24, 6, -40, 5), B(56, 7, -8, 4), A(8, 9), S(8, 9), S(11, 10),
            A(11, 10), A(12, 13), S(12, 13), S(15, 14), A(15, 14),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), B(60, 8, 4, 15),
            B(28, 9, 36, 14), B(44, 10, 20, 13), B(12, 11, 52, 12),
            B(12, 12, -52, 11), B(44, 13, -20, 10), B(28, 14, -36, 9),
            B(60, 15, -4, 8),
        ],
        [
            C(0), C(8), C(4), C(12), C(2), C(10), C(6), C(14), C(1), C(9), C(5),
            C(13), C(3), C(11), C(7), C(15),
        ],
    ]
}

butterfly! {
    /// The forward DCT of 32 points: libaom's butterflies, the inverse's transpose.
    fn fdct32(32, COSPI13, FORWARD_BITS, keep) [
        [
            A(0, 31), A(1, 30), A(2, 29), A(3, 28), A(4, 27), A(5, 26), A(6, 25),
            A(7, 24), A(8, 23), A(9, 22), A(10, 21), A(11, 20), A(12, 19),
            A(13, 18), A(14, 17), A(15, 16), S(15, 16), S(14, 17), S(13, 18),
            S(12, 19), S(11, 20), S(10, 21), S(9, 22), S(8, 23), S(7, 24), S(6, 25),
            S(5, 26), S(4, 27), S(3, 28), S(2, 29), S(1, 30), S(0, 31),
        ],
        [
            A(0, 15), A(1, 14), A(2, 13), A(3, 12), A(4, 11), A(5, 10), A(6, 9),
            A(7, 8), S(7, 8), S(6, 9), S(5, 10), S(4, 11), S(3, 12), S(2, 13),
            S(1, 14), S(0, 15), C(16), C(17), C(18), C(19), B(-32, 20, 32, 27),
            B(-32, 21, 32, 26), B(-32, 22, 32, 25), B(-32, 23, 32, 24),
            B(32, 24, 32, 23), B(32, 25, 32, 22), B(32, 26, 32, 21),
            B(32, 27, 32, 20), C(28), C(29), C(30), C(31),
        ],
        [
            A(0, 7), A(1, 6), A(2, 5), A(3, 4), S(3, 4), S(2, 5), S(1, 6), S(0, 7),
            C(8), C(9), B(-32, 10, 32, 13), B(-32, 11, 32, 12), B(32, 12, 32, 11),
            B(32, 13, 32, 10), C(14), C(15), A(16, 23), A(17, 22), A(18, 21),
            A(19, 20), S(19, 20), S(18, 21), S(17, 22), S(16, 23), S(31, 24),
            S(30, 25), S(29, 26), S(28, 27), A(28, 27), A(29, 26), A(30, 25),
            A(31, 24),
        ],
        [
            A(0, 3), A(1, 2), S(1, 2), S(0, 3), C(4), B(-32, 5, 32, 6),
            B(32, 6, 32, 5), C(7), A(8, 11), A(9, 10), S(9, 10), S(8, 11),
            S(15, 12), S(14, 13), A(14, 13), A(15, 12), C(16), C(17),
            B(-16, 18, 48, 29), B(-16, 19, 48, 28), B(-48, 20, -16, 27),
            B(-48, 21, -16, 26), C(22), C(23), C(24), C(25), B(48, 26, -16, 21),
            B(48, 27, -16, 20), B(16, 28, 48, 19), B(16, 29, 48, 18), C(30), C(31),
        ],
        [
            B(32, 0, 32, 1), B(-32, 1, 32, 0), B(48, 2, 16, 3), B(48, 3, -16, 2),
            A(4, 5), S(4, 5), S(7, 6), A(7, 6), C(8), B(-16, 9, 48, 14),
            B(-48, 10, -16, 13), C(11), C(12), B(48, 13, -16, 10), B(16, 14, 48, 9),
            C(15), A(16, 19), A(17, 18), S(17, 18), S(16, 19), S(23, 20), S(22, 21),
            A(22, 21), A(23, 20), A(24, 27), A(25, 26), S(25, 26), S(24, 27),
            S(31, 28), S(30, 29), A(30, 29), A(31, 28),
        ],
        [
            C(0), C(1), C(2), C(3), B(56, 4, 8, 7), B(24, 5, 40, 6),
            B(24, 6, -40, 5), B(56, 7, -8, 4), A(8, 9), S(8, 9), S(11, 10),
            A(11, 10), A(12, 13), S(12, 13), S(15, 14), A(15, 14), C(16),
            B(-8, 17, 56, 30), B(-56, 18, -8, 29), C(19), C(20), B(-40, 21, 24, 26),
            B(-24, 22, -40, 25), C(23), C(24), B(24, 25, -40, 22),
            B(40, 26, 24, 21), C(27), C(28), B(56, 29, -8, 18), B(8, 30, 56, 17),
            C(31),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), B(60, 8, 4, 15),
            B(28, 9, 36, 14), B(44, 10, 20, 13), B(12, 11, 52, 12),
            B(12, 12, -52, 11), B(44, 13, -20, 10), B(28, 14, -36, 9),
            B(60, 15, -4, 8), A(16, 17), S(16, 17), S(19, 18), A(19, 18), A(20, 21),
            S(20, 21), S(23, 22), A(23, 22), A(24, 25), S(24, 25), S(27, 26),
            A(27, 26), A(28, 29), S(28, 29), S(31, 30), A(31, 30),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), C(8), C(9), C(10),
            C(11), C(12), C(13), C(14), C(15), B(62, 16, 2, 31), B(30, 17, 34, 30),
            B(46, 18, 18, 29), B(14, 19, 50, 28), B(54, 20, 10, 27),
            B(22, 21, 42, 26), B(38, 22, 26, 25), B(6, 23, 58, 24),
            B(6, 24, -58, 23), B(38, 25, -26, 22), B(22, 26, -42, 21),
            B(54, 27, -10, 20), B(14, 28, -50, 19), B(46, 29, -18, 18),
            B(30, 30, -34, 17), B(62, 31, -2, 16),
        ],
        [
            C(0), C(16), C(8), C(24), C(4), C(20), C(12), C(28), C(2), C(18), C(10),
            C(26), C(6), C(22), C(14), C(30), C(1), C(17), C(9), C(25), C(5), C(21),
            C(13), C(29), C(3), C(19), C(11), C(27), C(7), C(23), C(15), C(31),
        ],
    ]
}

butterfly! {
    /// The inverse DCT of 64 points, stage by stage (spec 7.13.2.3).
    fn idct64(64, COSPI12, INVERSE_BITS, clamp16) [
        [
            C(0), C(32), C(16), C(48), C(8), C(40), C(24), C(56), C(4), C(36), C(20), C(52),
            C(12), C(44), C(28), C(60), C(2), C(34), C(18), C(50), C(10), C(42), C(26),
            C(58), C(6), C(38), C(22), C(54), C(14), C(46), C(30), C(62), C(1), C(33),
            C(17), C(49), C(9), C(41), C(25), C(57), C(5), C(37), C(21), C(53), C(13),
            C(45), C(29), C(61), C(3), C(35), C(19), C(51), C(11), C(43), C(27), C(59),
            C(7), C(39), C(23), C(55), C(15), C(47), C(31), C(63),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), C(8), C(9), C(10), C(11), C(12),
            C(13), C(14), C(15), C(16), C(17), C(18), C(19), C(20), C(21), C(22), C(23),
            C(24), C(25), C(26), C(27), C(28), C(29), C(30), C(31), B(63, 32, -1, 63),
            B(31, 33, -33, 62), B(47, 34, -17, 61), B(15, 35, -49, 60), B(55, 36, -9, 59),
            B(23, 37, -41, 58), B(39, 38, -25, 57), B(7, 39, -57, 56), B(59, 40, -5, 55),
            B(27, 41, -37, 54), B(43, 42, -21, 53), B(11, 43, -53, 52), B(51, 44, -13, 51),
            B(19, 45, -45, 50), B(35, 46, -29, 49), B(3, 47, -61, 48), B(61, 47, 3, 48),
            B(29, 46, 35, 49), B(45, 45, 19, 50), B(13, 44, 51, 51), B(53, 43, 11, 52),
            B(21, 42, 43, 53), B(37, 41, 27, 54), B(5, 40, 59, 55), B(57, 39, 7, 56),
            B(25, 38, 39, 57), B(41, 37, 23, 58), B(9, 36, 55, 59), B(49, 35, 15, 60),
            B(17, 34, 47, 61), B(33, 33, 31, 62), B(1, 32, 63, 63),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), C(8), C(9), C(10), C(11), C(12),
            C(13), C(14), C(15), B(62, 16, -2, 31), B(30, 17, -34, 30), B(46, 18, -18, 29),
            B(14, 19, -50, 28), B(54, 20, -10, 27), B(22, 21, -42, 26), B(38, 22, -26, 25),
            B(6, 23, -58, 24), B(58, 23, 6, 24), B(26, 22, 38, 25), B(42, 21, 22, 26),
            B(10, 20, 54, 27), B(50, 19, 14, 28), B(18, 18, 46, 29), B(34, 17, 30, 30),
            B(2, 16, 62, 31), A(32, 33), S(32, 33), S(35, 34), A(34, 35), A(36, 37),
            S(36, 37), S(39, 38), A(38, 39), A(40, 41), S(40, 41), S(43, 42), A(42, 43),
            A(44, 45), S(44, 45), S(47, 46), A(46, 47), A(48, 49), S(48, 49), S(51, 50),
            A(50, 51), A(52, 53), S(52, 53), S(55, 54), A(54, 55), A(56, 57), S(56, 57),
            S(59, 58), A(58, 59), A(60, 61), S(60, 61), S(63, 62), A(62, 63),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), B(60, 8, -4, 15),
            B(28, 9, -36, 14), B(44, 10, -20, 13), B(12, 11, -52, 12), B(52, 11, 12, 12),
            B(20, 10, 44, 13), B(36, 9, 28, 14), B(4, 8, 60, 15), A(16, 17), S(16, 17),
            S(19, 18), A(18, 19), A(20, 21), S(20, 21), S(23, 22), A(22, 23), A(24, 25),
            S(24, 25), S(27, 26), A(26, 27), A(28, 29), S(28, 29), S(31, 30), A(30, 31),
            C(32), B(-4, 33, 60, 62), B(-60, 34, -4, 61), C(35), C(36), B(-36, 37, 28, 58),
            B(-28, 38, -36, 57), C(39), C(40), B(-20, 41, 44, 54), B(-44, 42, -20, 53),
            C(43), C(44), B(-52, 45, 12, 50), B(-12, 46, -52, 49), C(47), C(48),
            B(-52, 46, 12, 49), B(12, 45, 52, 50), C(51), C(52), B(-20, 42, 44, 53),
            B(44, 41, 20, 54), C(55), C(56), B(-36, 38, 28, 57), B(28, 37, 36, 58), C(59),
            C(60), B(-4, 34, 60, 61), B(60, 33, 4, 62), C(63),
        ],
        [
            C(0), C(1), C(2), C(3), B(56, 4, -8, 7), B(24, 5, -40, 6), B(40, 5, 24, 6),
            B(8, 4, 56, 7), A(8, 9), S(8, 9), S(11, 10), A(10, 11), A(12, 13), S(12, 13),
            S(15, 14), A(14, 15), C(16), B(-8, 17, 56, 30), B(-56, 18, -8, 29), C(19),
            C(20), B(-40, 21, 24, 26), B(-24, 22, -40, 25), C(23), C(24),
            B(-40, 22, 24, 25), B(24, 21, 40, 26), C(27), C(28), B(-8, 18, 56, 29),
            B(56, 17, 8, 30), C(31), A(32, 35), A(33, 34), S(33, 34), S(32, 35), S(39, 36),
            S(38, 37), A(37, 38), A(36, 39), A(40, 43), A(41, 42), S(41, 42), S(40, 43),
            S(47, 44), S(46, 45), A(45, 46), A(44, 47), A(48, 51), A(49, 50), S(49, 50),
            S(48, 51), S(55, 52), S(54, 53), A(53, 54), A(52, 55), A(56, 59), A(57, 58),
            S(57, 58), S(56, 59), S(63, 60), S(62, 61), A(61, 62), A(60, 63),
        ],
        [
            B(32, 0, 32, 1), B(32, 0, -32, 1), B(48, 2, -16, 3), B(16, 2, 48, 3), A(4, 5),
            S(4, 5), S(7, 6), A(6, 7), C(8), B(-16, 9, 48, 14), B(-48, 10, -16, 13), C(11),
            C(12), B(-16, 10, 48, 13), B(48, 9, 16, 14), C(15), A(16, 19), A(17, 18),
            S(17, 18), S(16, 19), S(23, 20), S(22, 21), A(21, 22), A(20, 23), A(24, 27),
            A(25, 26), S(25, 26), S(24, 27), S(31, 28), S(30, 29), A(29, 30), A(28, 31),
            C(32), C(33), B(-8, 34, 56, 61), B(-8, 35, 56, 60), B(-56, 36, -8, 59),
            B(-56, 37, -8, 58), C(38), C(39), C(40), C(41), B(-40, 42, 24, 53),
            B(-40, 43, 24, 52), B(-24, 44, -40, 51), B(-24, 45, -40, 50), C(46), C(47),
            C(48), C(49), B(-40, 45, 24, 50), B(-40, 44, 24, 51), B(24, 43, 40, 52),
            B(24, 42, 40, 53), C(54), C(55), C(56), C(57), B(-8, 37, 56, 58),
            B(-8, 36, 56, 59), B(56, 35, 8, 60), B(56, 34, 8, 61), C(62), C(63),
        ],
        [
            A(0, 3), A(1, 2), S(1, 2), S(0, 3), C(4), B(-32, 5, 32, 6), B(32, 5, 32, 6),
            C(7), A(8, 11), A(9, 10), S(9, 10), S(8, 11), S(15, 12), S(14, 13), A(13, 14),
            A(12, 15), C(16), C(17), B(-16, 18, 48, 29), B(-16, 19, 48, 28),
            B(-48, 20, -16, 27), B(-48, 21, -16, 26), C(22), C(23), C(24), C(25),
            B(-16, 21, 48, 26), B(-16, 20, 48, 27), B(48, 19, 16, 28), B(48, 18, 16, 29),
            C(30), C(31), A(32, 39), A(33, 38), A(34, 37), A(35, 36), S(35, 36), S(34, 37),
            S(33, 38), S(32, 39), S(47, 40), S(46, 41), S(45, 42), S(44, 43), A(43, 44),
            A(42, 45), A(41, 46), A(40, 47), A(48, 55), A(49, 54), A(50, 53), A(51, 52),
            S(51, 52), S(50, 53), S(49, 54), S(48, 55), S(63, 56), S(62, 57), S(61, 58),
            S(60, 59), A(59, 60), A(58, 61), A(57, 62), A(56, 63),
        ],
        [
            A(0, 7), A(1, 6), A(2, 5), A(3, 4), S(3, 4), S(2, 5), S(1, 6), S(0, 7), C(8),
            C(9), B(-32, 10, 32, 13), B(-32, 11, 32, 12), B(32, 11, 32, 12),
            B(32, 10, 32, 13), C(14), C(15), A(16, 23), A(17, 22), A(18, 21), A(19, 20),
            S(19, 20), S(18, 21), S(17, 22), S(16, 23), S(31, 24), S(30, 25), S(29, 26),
            S(28, 27), A(27, 28), A(26, 29), A(25, 30), A(24, 31), C(32), C(33), C(34),
            C(35), B(-16, 36, 48, 59), B(-16, 37, 48, 58), B(-16, 38, 48, 57),
            B(-16, 39, 48, 56), B(-48, 40, -16, 55), B(-48, 41, -16, 54),
            B(-48, 42, -16, 53), B(-48, 43, -16, 52), C(44), C(45), C(46), C(47), C(48),
            C(49), C(50), C(51), B(-16, 43, 48, 52), B(-16, 42, 48, 53), B(-16, 41, 48, 54),
            B(-16, 40, 48, 55), B(48, 39, 16, 56), B(48, 38, 16, 57), B(48, 37, 16, 58),
            B(48, 36, 16, 59), C(60), C(61), C(62), C(63),
        ],
        [
            A(0, 15), A(1, 14), A(2, 13), A(3, 12), A(4, 11), A(5, 10), A(6, 9), A(7, 8),
            S(7, 8), S(6, 9), S(5, 10), S(4, 11), S(3, 12), S(2, 13), S(1, 14), S(0, 15),
            C(16), C(17), C(18), C(19), B(-32, 20, 32, 27), B(-32, 21, 32, 26),
            B(-32, 22, 32, 25), B(-32, 23, 32, 24), B(32, 23, 32, 24), B(32, 22, 32, 25),
            B(32, 21, 32, 26), B(32, 20, 32, 27), C(28), C(29), C(30), C(31), A(32, 47),
            A(33, 46), A(34, 45), A(35, 44), A(36, 43), A(37, 42), A(38, 41), A(39, 40),
            S(39, 40), S(38, 41), S(37, 42), S(36, 43), S(35, 44), S(34, 45), S(33, 46),
            S(32, 47), S(63, 48), S(62, 49), S(61, 50), S(60, 51), S(59, 52), S(58, 53),
            S(57, 54), S(56, 55), A(55, 56), A(54, 57), A(53, 58), A(52, 59), A(51, 60),
            A(50, 61), A(49, 62), A(48, 63),
        ],
        [
            A(0, 31), A(1, 30), A(2, 29), A(3, 28), A(4, 27), A(5, 26), A(6, 25), A(7, 24),
            A(8, 23), A(9, 22), A(10, 21), A(11, 20), A(12, 19), A(13, 18), A(14, 17),
            A(15, 16), S(15, 16), S(14, 17), S(13, 18), S(12, 19), S(11, 20), S(10, 21),
            S(9, 22), S(8, 23), S(7, 24), S(6, 25), S(5, 26), S(4, 27), S(3, 28), S(2, 29),
            S(1, 30), S(0, 31), C(32), C(33), C(34), C(35), C(36), C(37), C(38), C(39),
            B(-32, 40, 32, 55), B(-32, 41, 32, 54), B(-32, 42, 32, 53), B(-32, 43, 32, 52),
            B(-32, 44, 32, 51), B(-32, 45, 32, 50), B(-32, 46, 32, 49), B(-32, 47, 32, 48),
            B(32, 47, 32, 48), B(32, 46, 32, 49), B(32, 45, 32, 50), B(32, 44, 32, 51),
            B(32, 43, 32, 52), B(32, 42, 32, 53), B(32, 41, 32, 54), B(32, 40, 32, 55),
            C(56), C(57), C(58), C(59), C(60), C(61), C(62), C(63),
        ],
        [
            A(0, 63), A(1, 62), A(2, 61), A(3, 60), A(4, 59), A(5, 58), A(6, 57), A(7, 56),
            A(8, 55), A(9, 54), A(10, 53), A(11, 52), A(12, 51), A(13, 50), A(14, 49),
            A(15, 48), A(16, 47), A(17, 46), A(18, 45), A(19, 44), A(20, 43), A(21, 42),
            A(22, 41), A(23, 40), A(24, 39), A(25, 38), A(26, 37), A(27, 36), A(28, 35),
            A(29, 34), A(30, 33), A(31, 32), S(31, 32), S(30, 33), S(29, 34), S(28, 35),
            S(27, 36), S(26, 37), S(25, 38), S(24, 39), S(23, 40), S(22, 41), S(21, 42),
            S(20, 43), S(19, 44), S(18, 45), S(17, 46), S(16, 47), S(15, 48), S(14, 49),
            S(13, 50), S(12, 51), S(11, 52), S(10, 53), S(9, 54), S(8, 55), S(7, 56),
            S(6, 57), S(5, 58), S(4, 59), S(3, 60), S(2, 61), S(1, 62), S(0, 63),
        ],
    ]
}

butterfly! {
    /// The forward DCT of 64 points: libaom's butterflies, the inverse's transpose.
    fn fdct64(64, COSPI13, FORWARD_BITS, keep) [
        [
            A(0, 63), A(1, 62), A(2, 61), A(3, 60), A(4, 59), A(5, 58), A(6, 57), A(7, 56),
            A(8, 55), A(9, 54), A(10, 53), A(11, 52), A(12, 51), A(13, 50), A(14, 49),
            A(15, 48), A(16, 47), A(17, 46), A(18, 45), A(19, 44), A(20, 43), A(21, 42),
            A(22, 41), A(23, 40), A(24, 39), A(25, 38), A(26, 37), A(27, 36), A(28, 35),
            A(29, 34), A(30, 33), A(31, 32), S(31, 32), S(30, 33), S(29, 34), S(28, 35),
            S(27, 36), S(26, 37), S(25, 38), S(24, 39), S(23, 40), S(22, 41), S(21, 42),
            S(20, 43), S(19, 44), S(18, 45), S(17, 46), S(16, 47), S(15, 48), S(14, 49),
            S(13, 50), S(12, 51), S(11, 52), S(10, 53), S(9, 54), S(8, 55), S(7, 56),
            S(6, 57), S(5, 58), S(4, 59), S(3, 60), S(2, 61), S(1, 62), S(0, 63),
        ],
        [
            A(0, 31), A(1, 30), A(2, 29), A(3, 28), A(4, 27), A(5, 26), A(6, 25), A(7, 24),
            A(8, 23), A(9, 22), A(10, 21), A(11, 20), A(12, 19), A(13, 18), A(14, 17),
            A(15, 16), S(15, 16), S(14, 17), S(13, 18), S(12, 19), S(11, 20), S(10, 21),
            S(9, 22), S(8, 23), S(7, 24), S(6, 25), S(5, 26), S(4, 27), S(3, 28), S(2, 29),
            S(1, 30), S(0, 31), C(32), C(33), C(34), C(35), C(36), C(37), C(38), C(39),
            B(-32, 40, 32, 55), B(-32, 41, 32, 54), B(-32, 42, 32, 53), B(-32, 43, 32, 52),
            B(-32, 44, 32, 51), B(-32, 45, 32, 50), B(-32, 46, 32, 49), B(-32, 47, 32, 48),
            B(32, 48, 32, 47), B(32, 49, 32, 46), B(32, 50, 32, 45), B(32, 51, 32, 44),
            B(32, 52, 32, 43), B(32, 53, 32, 42), B(32, 54, 32, 41), B(32, 55, 32, 40),
            C(56), C(57), C(58), C(59), C(60), C(61), C(62), C(63),
        ],
        [
            A(0, 15), A(1, 14), A(2, 13), A(3, 12), A(4, 11), A(5, 10), A(6, 9), A(7, 8),
            S(7, 8), S(6, 9), S(5, 10), S(4, 11), S(3, 12), S(2, 13), S(1, 14), S(0, 15),
            C(16), C(17), C(18), C(19), B(-32, 20, 32, 27), B(-32, 21, 32, 26),
            B(-32, 22, 32, 25), B(-32, 23, 32, 24), B(32, 24, 32, 23), B(32, 25, 32, 22),
            B(32, 26, 32, 21), B(32, 27, 32, 20), C(28), C(29), C(30), C(31), A(32, 47),
            A(33, 46), A(34, 45), A(35, 44), A(36, 43), A(37, 42), A(38, 41), A(39, 40),
            S(39, 40), S(38, 41), S(37, 42), S(36, 43), S(35, 44), S(34, 45), S(33, 46),
            S(32, 47), S(63, 48), S(62, 49), S(61, 50), S(60, 51), S(59, 52), S(58, 53),
            S(57, 54), S(56, 55), A(56, 55), A(57, 54), A(58, 53), A(59, 52), A(60, 51),
            A(61, 50), A(62, 49), A(63, 48),
        ],
        [
            A(0, 7), A(1, 6), A(2, 5), A(3, 4), S(3, 4), S(2, 5), S(1, 6), S(0, 7), C(8),
            C(9), B(-32, 10, 32, 13), B(-32, 11, 32, 12), B(32, 12, 32, 11),
            B(32, 13, 32, 10), C(14), C(15), A(16, 23), A(17, 22), A(18, 21), A(19, 20),
            S(19, 20), S(18, 21), S(17, 22), S(16, 23), S(31, 24), S(30, 25), S(29, 26),
            S(28, 27), A(28, 27), A(29, 26), A(30, 25), A(31, 24), C(32), C(33), C(34),
            C(35), B(-16, 36, 48, 59), B(-16, 37, 48, 58), B(-16, 38, 48, 57),
            B(-16, 39, 48, 56), B(-48, 40, -16, 55), B(-48, 41, -16, 54),
            B(-48, 42, -16, 53), B(-48, 43, -16, 52), C(44), C(45), C(46), C(47), C(48),
            C(49), C(50), C(51), B(48, 52, -16, 43), B(48, 53, -16, 42), B(48, 54, -16, 41),
            B(48, 55, -16, 40), B(16, 56, 48, 39), B(16, 57, 48, 38), B(16, 58, 48, 37),
            B(16, 59, 48, 36), C(60), C(61), C(62), C(63),
        ],
        [
            A(0, 3), A(1, 2), S(1, 2), S(0, 3), C(4), B(-32, 5, 32, 6), B(32, 6, 32, 5),
            C(7), A(8, 11), A(9, 10), S(9, 10), S(8, 11), S(15, 12), S(14, 13), A(14, 13),
            A(15, 12), C(16), C(17), B(-16, 18, 48, 29), B(-16, 19, 48, 28),
            B(-48, 20, -16, 27), B(-48, 21, -16, 26), C(22), C(23), C(24), C(25),
            B(48, 26, -16, 21), B(48, 27, -16, 20), B(16, 28, 48, 19), B(16, 29, 48, 18),
            C(30), C(31), A(32, 39), A(33, 38), A(34, 37), A(35, 36), S(35, 36), S(34, 37),
            S(33, 38), S(32, 39), S(47, 40), S(46, 41), S(45, 42), S(44, 43), A(44, 43),
            A(45, 42), A(46, 41), A(47, 40), A(48, 55), A(49, 54), A(50, 53), A(51, 52),
            S(51, 52), S(50, 53), S(49, 54), S(48, 55), S(63, 56), S(62, 57), S(61, 58),
            S(60, 59), A(60, 59), A(61, 58), A(62, 57), A(63, 56),
        ],
        [
            B(32, 0, 32, 1), B(-32, 1, 32, 0), B(48, 2, 16, 3), B(48, 3, -16, 2), A(4, 5),
            S(4, 5), S(7, 6), A(7, 6), C(8), B(-16, 9, 48, 14), B(-48, 10, -16, 13), C(11),
            C(12), B(48, 13, -16, 10), B(16, 14, 48, 9), C(15), A(16, 19), A(17, 18),
            S(17, 18), S(16, 19), S(23, 20), S(22, 21), A(22, 21), A(23, 20), A(24, 27),
            A(25, 26), S(25, 26), S(24, 27), S(31, 28), S(30, 29), A(30, 29), A(31, 28),
            C(32), C(33), B(-8, 34, 56, 61), B(-8, 35, 56, 60), B(-56, 36, -8, 59),
            B(-56, 37, -8, 58), C(38), C(39), C(40), C(41), B(-40, 42, 24, 53),
            B(-40, 43, 24, 52), B(-24, 44, -40, 51), B(-24, 45, -40, 50), C(46), C(47),
            C(48), C(49), B(24, 50, -40, 45), B(24, 51, -40, 44), B(40, 52, 24, 43),
            B(40, 53, 24, 42), C(54), C(55), C(56), C(57), B(56, 58, -8, 37),
            B(56, 59, -8, 36), B(8, 60, 56, 35), B(8, 61, 56, 34), C(62), C(63),
        ],
        [
            C(0), C(1), C(2), C(3), B(56, 4, 8, 7), B(24, 5, 40, 6), B(24, 6, -40, 5),
            B(56, 7, -8, 4), A(8, 9), S(8, 9), S(11, 10), A(11, 10), A(12, 13), S(12, 13),
            S(15, 14), A(15, 14), C(16), B(-8, 17, 56, 30), B(-56, 18, -8, 29), C(19),
            C(20), B(-40, 21, 24, 26), B(-24, 22, -40, 25), C(23), C(24),
            B(24, 25, -40, 22), B(40, 26, 24, 21), C(27), C(28), B(56, 29, -8, 18),
            B(8, 30, 56, 17), C(31), A(32, 35), A(33, 34), S(33, 34), S(32, 35), S(39, 36),
            S(38, 37), A(38, 37), A(39, 36), A(40, 43), A(41, 42), S(41, 42), S(40, 43),
            S(47, 44), S(46, 45), A(46, 45), A(47, 44), A(48, 51), A(49, 50), S(49, 50),
            S(48, 51), S(55, 52), S(54, 53), A(54, 53), A(55, 52), A(56, 59), A(57, 58),
            S(57, 58), S(56, 59), S(63, 60), S(62, 61), A(62, 61), A(63, 60),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), B(60, 8, 4, 15),
            B(28, 9, 36, 14), B(44, 10, 20, 13), B(12, 11, 52, 12), B(12, 12, -52, 11),
            B(44, 13, -20, 10), B(28, 14, -36, 9), B(60, 15, -4, 8), A(16, 17), S(16, 17),
            S(19, 18), A(19, 18), A(20, 21), S(20, 21), S(23, 22), A(23, 22), A(24, 25),
            S(24, 25), S(27, 26), A(27, 26), A(28, 29), S(28, 29), S(31, 30), A(31, 30),
            C(32), B(-4, 33, 60, 62), B(-60, 34, -4, 61), C(35), C(36), B(-36, 37, 28, 58),
            B(-28, 38, -36, 57), C(39), C(40), B(-20, 41, 44, 54), B(-44, 42, -20, 53),
            C(43), C(44), B(-52, 45, 12, 50), B(-12, 46, -52, 49), C(47), C(48),
            B(12, 49, -52, 46), B(52, 50, 12, 45), C(51), C(52), B(44, 53, -20, 42),
            B(20, 54, 44, 41), C(55), C(56), B(28, 57, -36, 38), B(36, 58, 28, 37), C(59),
            C(60), B(60, 61, -4, 34), B(4, 62, 60, 33), C(63),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), C(8), C(9), C(10), C(11), C(12),
            C(13), C(14), C(15), B(62, 16, 2, 31), B(30, 17, 34, 30), B(46, 18, 18, 29),
            B(14, 19, 50, 28), B(54, 20, 10, 27), B(22, 21, 42, 26), B(38, 22, 26, 25),
            B(6, 23, 58, 24), B(6, 24, -58, 23), B(38, 25, -26, 22), B(22, 26, -42, 21),
            B(54, 27, -10, 20), B(14, 28, -50, 19), B(46, 29, -18, 18), B(30, 30, -34, 17),
            B(62, 31, -2, 16), A(32, 33), S(32, 33), S(35, 34), A(35, 34), A(36, 37),
            S(36, 37), S(39, 38), A(39, 38), A(40, 41), S(40, 41), S(43, 42), A(43, 42),
            A(44, 45), S(44, 45), S(47, 46), A(47, 46), A(48, 49), S(48, 49), S(51, 50),
            A(51, 50), A(52, 53), S(52, 53), S(55, 54), A(55, 54), A(56, 57), S(56, 57),
            S(59, 58), A(59, 58), A(60, 61), S(60, 61), S(63, 62), A(63, 62),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), C(8), C(9), C(10), C(11), C(12),
            C(13), C(14), C(15), C(16), C(17), C(18), C(19), C(20), C(21), C(22), C(23),
            C(24), C(25), C(26), C(27), C(28), C(29), C(30), C(31), B(63, 32, 1, 63),
            B(31, 33, 33, 62), B(47, 34, 17, 61), B(15, 35, 49, 60), B(55, 36, 9, 59),
            B(23, 37, 41, 58), B(39, 38, 25, 57), B(7, 39, 57, 56), B(59, 40, 5, 55),
            B(27, 41, 37, 54), B(43, 42, 21, 53), B(11, 43, 53, 52), B(51, 44, 13, 51),
            B(19, 45, 45, 50), B(35, 46, 29, 49), B(3, 47, 61, 48), B(3, 48, -61, 47),
            B(35, 49, -29, 46), B(19, 50, -45, 45), B(51, 51, -13, 44), B(11, 52, -53, 43),
            B(43, 53, -21, 42), B(27, 54, -37, 41), B(59, 55, -5, 40), B(7, 56, -57, 39),
            B(39, 57, -25, 38), B(23, 58, -41, 37), B(55, 59, -9, 36), B(15, 60, -49, 35),
            B(47, 61, -17, 34), B(31, 62, -33, 33), B(63, 63, -1, 32),
        ],
        [
            C(0), C(32), C(16), C(48), C(8), C(40), C(24), C(56), C(4), C(36), C(20), C(52),
            C(12), C(44), C(28), C(60), C(2), C(34), C(18), C(50), C(10), C(42), C(26),
            C(58), C(6), C(38), C(22), C(54), C(14), C(46), C(30), C(62), C(1), C(33),
            C(17), C(49), C(9), C(41), C(25), C(57), C(5), C(37), C(21), C(53), C(13),
            C(45), C(29), C(61), C(3), C(35), C(19), C(51), C(11), C(43), C(27), C(59),
            C(7), C(39), C(23), C(55), C(15), C(47), C(31), C(63),
        ],
    ]
}

butterfly! {
    /// The forward ADST of 8 points: libaom's butterflies.
    fn fadst8(8, COSPI13, FORWARD_BITS, keep) [
        [
            C(0), N(7), N(3), C(4), N(1), C(6), C(2), N(5),
        ],
        [
            C(0), C(1), B(32, 2, 32, 3), B(32, 2, -32, 3), C(4), C(5),
            B(32, 6, 32, 7), B(32, 6, -32, 7),
        ],
        [
            A(0, 2), A(1, 3), S(0, 2), S(1, 3), A(4, 6), A(5, 7), S(4, 6), S(5, 7),
        ],
        [
            C(0), C(1), C(2), C(3), B(16, 4, 48, 5), B(48, 4, -16, 5),
            B(-48, 6, 16, 7), B(16, 6, 48, 7),
        ],
        [
            A(0, 4), A(1, 5), A(2, 6), A(3, 7), S(0, 4), S(1, 5), S(2, 6), S(3, 7),
        ],
        [
            B(4, 0, 60, 1), B(60, 0, -4, 1), B(20, 2, 44, 3), B(44, 2, -20, 3),
            B(36, 4, 28, 5), B(28, 4, -36, 5), B(52, 6, 12, 7), B(12, 6, -52, 7),
        ],
        [
            C(1), C(6), C(3), C(4), C(5), C(2), C(7), C(0),
        ],
    ]
}

butterfly! {
    /// The forward ADST of 16 points: libaom's butterflies.
    fn fadst16(16, COSPI13, FORWARD_BITS, keep) [
        [
            C(0), N(15), N(7), C(8), N(3), C(12), C(4), N(11), N(1), C(14), C(6),
            N(9), C(2), N(13), N(5), C(10),
        ],
        [
            C(0), C(1), B(32, 2, 32, 3), B(32, 2, -32, 3), C(4), C(5),
            B(32, 6, 32, 7), B(32, 6, -32, 7), C(8), C(9), B(32, 10, 32, 11),
            B(32, 10, -32, 11), C(12), C(13), B(32, 14, 32, 15), B(32, 14, -32, 15),
        ],
        [
            A(0, 2), A(1, 3), S(0, 2), S(1, 3), A(4, 6), A(5, 7), S(4, 6), S(5, 7),
            A(8, 10), A(9, 11), S(8, 10), S(9, 11), A(12, 14), A(13, 15), S(12, 14),
            S(13, 15),
        ],
        [
            C(0), C(1), C(2), C(3), B(16, 4, 48, 5), B(48, 4, -16, 5),
            B(-48, 6, 16, 7), B(16, 6, 48, 7), C(8), C(9), C(10), C(11),
            B(16, 12, 48, 13), B(48, 12, -16, 13), B(-48, 14, 16, 15),
            B(16, 14, 48, 15),
        ],
        [
            A(0, 4), A(1, 5), A(2, 6), A(3, 7), S(0, 4), S(1, 5), S(2, 6), S(3, 7),
            A(8, 12), A(9, 13), A(10, 14), A(11, 15), S(8, 12), S(9, 13), S(10, 14),
            S(11, 15),
        ],
        [
            C(0), C(1), C(2), C(3), C(4), C(5), C(6), C(7), B(8, 8, 56, 9),
            B(56, 8, -8, 9), B(40, 10, 24, 11), B(24, 10, -40, 11),
            B(-56, 12, 8, 13), B(8, 12, 56, 13), B(-24, 14, 40, 15),
            B(40, 14, 24, 15),
        ],
        [
            A(0, 8), A(1, 9), A(2, 10), A(3, 11), A(4, 12), A(5, 13), A(6, 14),
            A(7, 15), S(0, 8), S(1, 9), S(2, 10), S(3, 11), S(4, 12), S(5, 13),
            S(6, 14), S(7, 15),
        ],
        [
            B(2, 0, 62, 1), B(62, 0, -2, 1), B(10, 2, 54, 3), B(54, 2, -10, 3),
            B(18, 4, 46, 5), B(46, 4, -18, 5), B(26, 6, 38, 7), B(38, 6, -26, 7),
            B(34, 8, 30, 9), B(30, 8, -34, 9), B(42, 10, 22, 11),
            B(22, 10, -42, 11), B(50, 12, 14, 13), B(14, 12, -50, 13),
            B(58, 14, 6, 15), B(6, 14, -58, 15),
        ],
        [
            C(1), C(14), C(3), C(12), C(5), C(10), C(7), C(8), C(9), C(6), C(11),
            C(4), C(13), C(2), C(15), C(0),
        ],
    ]
}

/// The default scan of a 4x4 transform (spec `Default_Scan_4x4`),
/// each entry `row * 4 + column`.
#[rustfmt::skip]
pub const SCAN_4: [u16; 16] = [
    0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15,
];

/// The default scan of a 8x8 transform (spec `Default_Scan_8x8`),
/// each entry `row * 8 + column`.
#[rustfmt::skip]
pub const SCAN_8: [u16; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40,
    48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36,
    29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61,
    54, 47, 55, 62, 63,
];

/// The default scan of a 16x16 transform (spec `Default_Scan_16x16`),
/// each entry `row * 16 + column`.
#[rustfmt::skip]
pub const SCAN_16: [u16; 256] = [
    0, 1, 16, 32, 17, 2, 3, 18, 33, 48, 64, 49, 34, 19, 4, 5, 20, 35, 50, 65,
    80, 96, 81, 66, 51, 36, 21, 6, 7, 22, 37, 52, 67, 82, 97, 112, 128, 113, 98,
    83, 68, 53, 38, 23, 8, 9, 24, 39, 54, 69, 84, 99, 114, 129, 144, 160, 145,
    130, 115, 100, 85, 70, 55, 40, 25, 10, 11, 26, 41, 56, 71, 86, 101, 116,
    131, 146, 161, 176, 192, 177, 162, 147, 132, 117, 102, 87, 72, 57, 42, 27,
    12, 13, 28, 43, 58, 73, 88, 103, 118, 133, 148, 163, 178, 193, 208, 224,
    209, 194, 179, 164, 149, 134, 119, 104, 89, 74, 59, 44, 29, 14, 15, 30, 45,
    60, 75, 90, 105, 120, 135, 150, 165, 180, 195, 210, 225, 240, 241, 226, 211,
    196, 181, 166, 151, 136, 121, 106, 91, 76, 61, 46, 31, 47, 62, 77, 92, 107,
    122, 137, 152, 167, 182, 197, 212, 227, 242, 243, 228, 213, 198, 183, 168,
    153, 138, 123, 108, 93, 78, 63, 79, 94, 109, 124, 139, 154, 169, 184, 199,
    214, 229, 244, 245, 230, 215, 200, 185, 170, 155, 140, 125, 110, 95, 111,
    126, 141, 156, 171, 186, 201, 216, 231, 246, 247, 232, 217, 202, 187, 172,
    157, 142, 127, 143, 158, 173, 188, 203, 218, 233, 248, 249, 234, 219, 204,
    189, 174, 159, 175, 190, 205, 220, 235, 250, 251, 236, 221, 206, 191, 207,
    222, 237, 252, 253, 238, 223, 239, 254, 255,
];

/// The default scan of a 32x32 transform (spec `Default_Scan_32x32`),
/// each entry `row * 32 + column`.
#[rustfmt::skip]
pub const SCAN_32: [u16; 1024] = [
    0, 1, 32, 64, 33, 2, 3, 34, 65, 96, 128, 97, 66, 35, 4, 5, 36, 67, 98, 129,
    160, 192, 161, 130, 99, 68, 37, 6, 7, 38, 69, 100, 131, 162, 193, 224, 256,
    225, 194, 163, 132, 101, 70, 39, 8, 9, 40, 71, 102, 133, 164, 195, 226, 257,
    288, 320, 289, 258, 227, 196, 165, 134, 103, 72, 41, 10, 11, 42, 73, 104,
    135, 166, 197, 228, 259, 290, 321, 352, 384, 353, 322, 291, 260, 229, 198,
    167, 136, 105, 74, 43, 12, 13, 44, 75, 106, 137, 168, 199, 230, 261, 292,
    323, 354, 385, 416, 448, 417, 386, 355, 324, 293, 262, 231, 200, 169, 138,
    107, 76, 45, 14, 15, 46, 77, 108, 139, 170, 201, 232, 263, 294, 325, 356,
    387, 418, 449, 480, 512, 481, 450, 419, 388, 357, 326, 295, 264, 233, 202,
    171, 140, 109, 78, 47, 16, 17, 48, 79, 110, 141, 172, 203, 234, 265, 296,
    327, 358, 389, 420, 451, 482, 513, 544, 576, 545, 514, 483, 452, 421, 390,
    359, 328, 297, 266, 235, 204, 173, 142, 111, 80, 49, 18, 19, 50, 81, 112,
    143, 174, 205, 236, 267, 298, 329, 360, 391, 422, 453, 484, 515, 546, 577,
    608, 640, 609, 578, 547, 516, 485, 454, 423, 392, 361, 330, 299, 268, 237,
    206, 175, 144, 113, 82, 51, 20, 21, 52, 83, 114, 145, 176, 207, 238, 269,
    300, 331, 362, 393, 424, 455, 486, 517, 548, 579, 610, 641, 672, 704, 673,
    642, 611, 580, 549, 518, 487, 456, 425, 394, 363, 332, 301, 270, 239, 208,
    177, 146, 115, 84, 53, 22, 23, 54, 85, 116, 147, 178, 209, 240, 271, 302,
    333, 364, 395, 426, 457, 488, 519, 550, 581, 612, 643, 674, 705, 736, 768,
    737, 706, 675, 644, 613, 582, 551, 520, 489, 458, 427, 396, 365, 334, 303,
    272, 241, 210, 179, 148, 117, 86, 55, 24, 25, 56, 87, 118, 149, 180, 211,
    242, 273, 304, 335, 366, 397, 428, 459, 490, 521, 552, 583, 614, 645, 676,
    707, 738, 769, 800, 832, 801, 770, 739, 708, 677, 646, 615, 584, 553, 522,
    491, 460, 429, 398, 367, 336, 305, 274, 243, 212, 181, 150, 119, 88, 57, 26,
    27, 58, 89, 120, 151, 182, 213, 244, 275, 306, 337, 368, 399, 430, 461, 492,
    523, 554, 585, 616, 647, 678, 709, 740, 771, 802, 833, 864, 896, 865, 834,
    803, 772, 741, 710, 679, 648, 617, 586, 555, 524, 493, 462, 431, 400, 369,
    338, 307, 276, 245, 214, 183, 152, 121, 90, 59, 28, 29, 60, 91, 122, 153,
    184, 215, 246, 277, 308, 339, 370, 401, 432, 463, 494, 525, 556, 587, 618,
    649, 680, 711, 742, 773, 804, 835, 866, 897, 928, 960, 929, 898, 867, 836,
    805, 774, 743, 712, 681, 650, 619, 588, 557, 526, 495, 464, 433, 402, 371,
    340, 309, 278, 247, 216, 185, 154, 123, 92, 61, 30, 31, 62, 93, 124, 155,
    186, 217, 248, 279, 310, 341, 372, 403, 434, 465, 496, 527, 558, 589, 620,
    651, 682, 713, 744, 775, 806, 837, 868, 899, 930, 961, 992, 993, 962, 931,
    900, 869, 838, 807, 776, 745, 714, 683, 652, 621, 590, 559, 528, 497, 466,
    435, 404, 373, 342, 311, 280, 249, 218, 187, 156, 125, 94, 63, 95, 126, 157,
    188, 219, 250, 281, 312, 343, 374, 405, 436, 467, 498, 529, 560, 591, 622,
    653, 684, 715, 746, 777, 808, 839, 870, 901, 932, 963, 994, 995, 964, 933,
    902, 871, 840, 809, 778, 747, 716, 685, 654, 623, 592, 561, 530, 499, 468,
    437, 406, 375, 344, 313, 282, 251, 220, 189, 158, 127, 159, 190, 221, 252,
    283, 314, 345, 376, 407, 438, 469, 500, 531, 562, 593, 624, 655, 686, 717,
    748, 779, 810, 841, 872, 903, 934, 965, 996, 997, 966, 935, 904, 873, 842,
    811, 780, 749, 718, 687, 656, 625, 594, 563, 532, 501, 470, 439, 408, 377,
    346, 315, 284, 253, 222, 191, 223, 254, 285, 316, 347, 378, 409, 440, 471,
    502, 533, 564, 595, 626, 657, 688, 719, 750, 781, 812, 843, 874, 905, 936,
    967, 998, 999, 968, 937, 906, 875, 844, 813, 782, 751, 720, 689, 658, 627,
    596, 565, 534, 503, 472, 441, 410, 379, 348, 317, 286, 255, 287, 318, 349,
    380, 411, 442, 473, 504, 535, 566, 597, 628, 659, 690, 721, 752, 783, 814,
    845, 876, 907, 938, 969, 1000, 1001, 970, 939, 908, 877, 846, 815, 784, 753,
    722, 691, 660, 629, 598, 567, 536, 505, 474, 443, 412, 381, 350, 319, 351,
    382, 413, 444, 475, 506, 537, 568, 599, 630, 661, 692, 723, 754, 785, 816,
    847, 878, 909, 940, 971, 1002, 1003, 972, 941, 910, 879, 848, 817, 786, 755,
    724, 693, 662, 631, 600, 569, 538, 507, 476, 445, 414, 383, 415, 446, 477,
    508, 539, 570, 601, 632, 663, 694, 725, 756, 787, 818, 849, 880, 911, 942,
    973, 1004, 1005, 974, 943, 912, 881, 850, 819, 788, 757, 726, 695, 664, 633,
    602, 571, 540, 509, 478, 447, 479, 510, 541, 572, 603, 634, 665, 696, 727,
    758, 789, 820, 851, 882, 913, 944, 975, 1006, 1007, 976, 945, 914, 883, 852,
    821, 790, 759, 728, 697, 666, 635, 604, 573, 542, 511, 543, 574, 605, 636,
    667, 698, 729, 760, 791, 822, 853, 884, 915, 946, 977, 1008, 1009, 978, 947,
    916, 885, 854, 823, 792, 761, 730, 699, 668, 637, 606, 575, 607, 638, 669,
    700, 731, 762, 793, 824, 855, 886, 917, 948, 979, 1010, 1011, 980, 949, 918,
    887, 856, 825, 794, 763, 732, 701, 670, 639, 671, 702, 733, 764, 795, 826,
    857, 888, 919, 950, 981, 1012, 1013, 982, 951, 920, 889, 858, 827, 796, 765,
    734, 703, 735, 766, 797, 828, 859, 890, 921, 952, 983, 1014, 1015, 984, 953,
    922, 891, 860, 829, 798, 767, 799, 830, 861, 892, 923, 954, 985, 1016, 1017,
    986, 955, 924, 893, 862, 831, 863, 894, 925, 956, 987, 1018, 1019, 988, 957,
    926, 895, 927, 958, 989, 1020, 1021, 990, 959, 991, 1022, 1023,
];

pub const SCAN_4X8: [u16; 32] = [
    0, 1, 4, 2, 5, 8, 3, 6, 9, 12, 7, 10, 13, 16, 11, 14, 17, 20, 15, 18, 21, 24, 19, 22, 25, 28,
    23, 26, 29, 27, 30, 31,
];

pub const SCAN_8X4: [u16; 32] = [
    0, 8, 1, 16, 9, 2, 24, 17, 10, 3, 25, 18, 11, 4, 26, 19, 12, 5, 27, 20, 13, 6, 28, 21, 14, 7,
    29, 22, 15, 30, 23, 31,
];

pub const SCAN_8X16: [u16; 128] = [
    0, 1, 8, 2, 9, 16, 3, 10, 17, 24, 4, 11, 18, 25, 32, 5, 12, 19, 26, 33, 40, 6, 13, 20, 27, 34,
    41, 48, 7, 14, 21, 28, 35, 42, 49, 56, 15, 22, 29, 36, 43, 50, 57, 64, 23, 30, 37, 44, 51, 58,
    65, 72, 31, 38, 45, 52, 59, 66, 73, 80, 39, 46, 53, 60, 67, 74, 81, 88, 47, 54, 61, 68, 75, 82,
    89, 96, 55, 62, 69, 76, 83, 90, 97, 104, 63, 70, 77, 84, 91, 98, 105, 112, 71, 78, 85, 92, 99,
    106, 113, 120, 79, 86, 93, 100, 107, 114, 121, 87, 94, 101, 108, 115, 122, 95, 102, 109, 116,
    123, 103, 110, 117, 124, 111, 118, 125, 119, 126, 127,
];

pub const SCAN_16X8: [u16; 128] = [
    0, 16, 1, 32, 17, 2, 48, 33, 18, 3, 64, 49, 34, 19, 4, 80, 65, 50, 35, 20, 5, 96, 81, 66, 51,
    36, 21, 6, 112, 97, 82, 67, 52, 37, 22, 7, 113, 98, 83, 68, 53, 38, 23, 8, 114, 99, 84, 69, 54,
    39, 24, 9, 115, 100, 85, 70, 55, 40, 25, 10, 116, 101, 86, 71, 56, 41, 26, 11, 117, 102, 87,
    72, 57, 42, 27, 12, 118, 103, 88, 73, 58, 43, 28, 13, 119, 104, 89, 74, 59, 44, 29, 14, 120,
    105, 90, 75, 60, 45, 30, 15, 121, 106, 91, 76, 61, 46, 31, 122, 107, 92, 77, 62, 47, 123, 108,
    93, 78, 63, 124, 109, 94, 79, 125, 110, 95, 126, 111, 127,
];

pub const SCAN_16X32: [u16; 512] = [
    0, 1, 16, 2, 17, 32, 3, 18, 33, 48, 4, 19, 34, 49, 64, 5, 20, 35, 50, 65, 80, 6, 21, 36, 51,
    66, 81, 96, 7, 22, 37, 52, 67, 82, 97, 112, 8, 23, 38, 53, 68, 83, 98, 113, 128, 9, 24, 39, 54,
    69, 84, 99, 114, 129, 144, 10, 25, 40, 55, 70, 85, 100, 115, 130, 145, 160, 11, 26, 41, 56, 71,
    86, 101, 116, 131, 146, 161, 176, 12, 27, 42, 57, 72, 87, 102, 117, 132, 147, 162, 177, 192,
    13, 28, 43, 58, 73, 88, 103, 118, 133, 148, 163, 178, 193, 208, 14, 29, 44, 59, 74, 89, 104,
    119, 134, 149, 164, 179, 194, 209, 224, 15, 30, 45, 60, 75, 90, 105, 120, 135, 150, 165, 180,
    195, 210, 225, 240, 31, 46, 61, 76, 91, 106, 121, 136, 151, 166, 181, 196, 211, 226, 241, 256,
    47, 62, 77, 92, 107, 122, 137, 152, 167, 182, 197, 212, 227, 242, 257, 272, 63, 78, 93, 108,
    123, 138, 153, 168, 183, 198, 213, 228, 243, 258, 273, 288, 79, 94, 109, 124, 139, 154, 169,
    184, 199, 214, 229, 244, 259, 274, 289, 304, 95, 110, 125, 140, 155, 170, 185, 200, 215, 230,
    245, 260, 275, 290, 305, 320, 111, 126, 141, 156, 171, 186, 201, 216, 231, 246, 261, 276, 291,
    306, 321, 336, 127, 142, 157, 172, 187, 202, 217, 232, 247, 262, 277, 292, 307, 322, 337, 352,
    143, 158, 173, 188, 203, 218, 233, 248, 263, 278, 293, 308, 323, 338, 353, 368, 159, 174, 189,
    204, 219, 234, 249, 264, 279, 294, 309, 324, 339, 354, 369, 384, 175, 190, 205, 220, 235, 250,
    265, 280, 295, 310, 325, 340, 355, 370, 385, 400, 191, 206, 221, 236, 251, 266, 281, 296, 311,
    326, 341, 356, 371, 386, 401, 416, 207, 222, 237, 252, 267, 282, 297, 312, 327, 342, 357, 372,
    387, 402, 417, 432, 223, 238, 253, 268, 283, 298, 313, 328, 343, 358, 373, 388, 403, 418, 433,
    448, 239, 254, 269, 284, 299, 314, 329, 344, 359, 374, 389, 404, 419, 434, 449, 464, 255, 270,
    285, 300, 315, 330, 345, 360, 375, 390, 405, 420, 435, 450, 465, 480, 271, 286, 301, 316, 331,
    346, 361, 376, 391, 406, 421, 436, 451, 466, 481, 496, 287, 302, 317, 332, 347, 362, 377, 392,
    407, 422, 437, 452, 467, 482, 497, 303, 318, 333, 348, 363, 378, 393, 408, 423, 438, 453, 468,
    483, 498, 319, 334, 349, 364, 379, 394, 409, 424, 439, 454, 469, 484, 499, 335, 350, 365, 380,
    395, 410, 425, 440, 455, 470, 485, 500, 351, 366, 381, 396, 411, 426, 441, 456, 471, 486, 501,
    367, 382, 397, 412, 427, 442, 457, 472, 487, 502, 383, 398, 413, 428, 443, 458, 473, 488, 503,
    399, 414, 429, 444, 459, 474, 489, 504, 415, 430, 445, 460, 475, 490, 505, 431, 446, 461, 476,
    491, 506, 447, 462, 477, 492, 507, 463, 478, 493, 508, 479, 494, 509, 495, 510, 511,
];

pub const SCAN_32X16: [u16; 512] = [
    0, 32, 1, 64, 33, 2, 96, 65, 34, 3, 128, 97, 66, 35, 4, 160, 129, 98, 67, 36, 5, 192, 161, 130,
    99, 68, 37, 6, 224, 193, 162, 131, 100, 69, 38, 7, 256, 225, 194, 163, 132, 101, 70, 39, 8,
    288, 257, 226, 195, 164, 133, 102, 71, 40, 9, 320, 289, 258, 227, 196, 165, 134, 103, 72, 41,
    10, 352, 321, 290, 259, 228, 197, 166, 135, 104, 73, 42, 11, 384, 353, 322, 291, 260, 229, 198,
    167, 136, 105, 74, 43, 12, 416, 385, 354, 323, 292, 261, 230, 199, 168, 137, 106, 75, 44, 13,
    448, 417, 386, 355, 324, 293, 262, 231, 200, 169, 138, 107, 76, 45, 14, 480, 449, 418, 387,
    356, 325, 294, 263, 232, 201, 170, 139, 108, 77, 46, 15, 481, 450, 419, 388, 357, 326, 295,
    264, 233, 202, 171, 140, 109, 78, 47, 16, 482, 451, 420, 389, 358, 327, 296, 265, 234, 203,
    172, 141, 110, 79, 48, 17, 483, 452, 421, 390, 359, 328, 297, 266, 235, 204, 173, 142, 111, 80,
    49, 18, 484, 453, 422, 391, 360, 329, 298, 267, 236, 205, 174, 143, 112, 81, 50, 19, 485, 454,
    423, 392, 361, 330, 299, 268, 237, 206, 175, 144, 113, 82, 51, 20, 486, 455, 424, 393, 362,
    331, 300, 269, 238, 207, 176, 145, 114, 83, 52, 21, 487, 456, 425, 394, 363, 332, 301, 270,
    239, 208, 177, 146, 115, 84, 53, 22, 488, 457, 426, 395, 364, 333, 302, 271, 240, 209, 178,
    147, 116, 85, 54, 23, 489, 458, 427, 396, 365, 334, 303, 272, 241, 210, 179, 148, 117, 86, 55,
    24, 490, 459, 428, 397, 366, 335, 304, 273, 242, 211, 180, 149, 118, 87, 56, 25, 491, 460, 429,
    398, 367, 336, 305, 274, 243, 212, 181, 150, 119, 88, 57, 26, 492, 461, 430, 399, 368, 337,
    306, 275, 244, 213, 182, 151, 120, 89, 58, 27, 493, 462, 431, 400, 369, 338, 307, 276, 245,
    214, 183, 152, 121, 90, 59, 28, 494, 463, 432, 401, 370, 339, 308, 277, 246, 215, 184, 153,
    122, 91, 60, 29, 495, 464, 433, 402, 371, 340, 309, 278, 247, 216, 185, 154, 123, 92, 61, 30,
    496, 465, 434, 403, 372, 341, 310, 279, 248, 217, 186, 155, 124, 93, 62, 31, 497, 466, 435,
    404, 373, 342, 311, 280, 249, 218, 187, 156, 125, 94, 63, 498, 467, 436, 405, 374, 343, 312,
    281, 250, 219, 188, 157, 126, 95, 499, 468, 437, 406, 375, 344, 313, 282, 251, 220, 189, 158,
    127, 500, 469, 438, 407, 376, 345, 314, 283, 252, 221, 190, 159, 501, 470, 439, 408, 377, 346,
    315, 284, 253, 222, 191, 502, 471, 440, 409, 378, 347, 316, 285, 254, 223, 503, 472, 441, 410,
    379, 348, 317, 286, 255, 504, 473, 442, 411, 380, 349, 318, 287, 505, 474, 443, 412, 381, 350,
    319, 506, 475, 444, 413, 382, 351, 507, 476, 445, 414, 383, 508, 477, 446, 415, 509, 478, 447,
    510, 479, 511,
];

/// The DC quantizer step of every `qindex` at 8 bits (spec `Dc_Qlookup[0]`).
#[rustfmt::skip]
pub const DC_Q: [u16; 256] = [
    4, 8, 8, 9, 10, 11, 12, 12, 13, 14, 15, 16, 17, 18, 19, 19, 20, 21, 22, 23,
    24, 25, 26, 26, 27, 28, 29, 30, 31, 32, 32, 33, 34, 35, 36, 37, 38, 38, 39,
    40, 41, 42, 43, 43, 44, 45, 46, 47, 48, 48, 49, 50, 51, 52, 53, 53, 54, 55,
    56, 57, 57, 58, 59, 60, 61, 62, 62, 63, 64, 65, 66, 66, 67, 68, 69, 70, 70,
    71, 72, 73, 74, 74, 75, 76, 77, 78, 78, 79, 80, 81, 81, 82, 83, 84, 85, 85,
    87, 88, 90, 92, 93, 95, 96, 98, 99, 101, 102, 104, 105, 107, 108, 110, 111,
    113, 114, 116, 117, 118, 120, 121, 123, 125, 127, 129, 131, 134, 136, 138,
    140, 142, 144, 146, 148, 150, 152, 154, 156, 158, 161, 164, 166, 169, 172,
    174, 177, 180, 182, 185, 187, 190, 192, 195, 199, 202, 205, 208, 211, 214,
    217, 220, 223, 226, 230, 233, 237, 240, 243, 247, 250, 253, 257, 261, 265,
    269, 272, 276, 280, 284, 288, 292, 296, 300, 304, 309, 313, 317, 322, 326,
    330, 335, 340, 344, 349, 354, 359, 364, 369, 374, 379, 384, 389, 395, 400,
    406, 411, 417, 423, 429, 435, 441, 447, 454, 461, 467, 475, 482, 489, 497,
    505, 513, 522, 530, 539, 549, 559, 569, 579, 590, 602, 614, 626, 640, 654,
    668, 684, 700, 717, 736, 755, 775, 796, 819, 843, 869, 896, 925, 955, 988,
    1022, 1058, 1098, 1139, 1184, 1232, 1282, 1336,
];

/// The AC quantizer step of every `qindex` at 8 bits (spec `Ac_Qlookup[0]`).
#[rustfmt::skip]
pub const AC_Q: [u16; 256] = [
    4, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26,
    27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45,
    46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64,
    65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83,
    84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 101,
    102, 104, 106, 108, 110, 112, 114, 116, 118, 120, 122, 124, 126, 128, 130,
    132, 134, 136, 138, 140, 142, 144, 146, 148, 150, 152, 155, 158, 161, 164,
    167, 170, 173, 176, 179, 182, 185, 188, 191, 194, 197, 200, 203, 207, 211,
    215, 219, 223, 227, 231, 235, 239, 243, 247, 251, 255, 260, 265, 270, 275,
    280, 285, 290, 295, 300, 305, 311, 317, 323, 329, 335, 341, 347, 353, 359,
    366, 373, 380, 387, 394, 401, 408, 416, 424, 432, 440, 448, 456, 465, 474,
    483, 492, 501, 510, 520, 530, 540, 550, 560, 571, 582, 593, 604, 615, 627,
    639, 651, 663, 676, 689, 702, 715, 729, 743, 757, 771, 786, 801, 816, 832,
    848, 864, 881, 898, 915, 933, 951, 969, 988, 1007, 1026, 1046, 1066, 1087,
    1108, 1129, 1151, 1173, 1196, 1219, 1243, 1267, 1292, 1317, 1343, 1369,
    1396, 1423, 1451, 1479, 1508, 1537, 1567, 1597, 1628, 1660, 1692, 1725,
    1759, 1793, 1828,
];

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// A small deterministic generator: no dependency, no clock.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }

        fn signed(&mut self, magnitude: i32) -> i32 {
            (self.next() % (2 * magnitude as u32 + 1)) as i32 - magnitude
        }
    }

    const SIZES: [Size; 5] = [Size::S4, Size::S8, Size::S16, Size::S32, Size::S64];
    const ALL: [Size; 11] = [
        Size::S4,
        Size::S8,
        Size::S16,
        Size::S32,
        Size::S4x8,
        Size::S8x4,
        Size::S8x16,
        Size::S16x8,
        Size::S16x32,
        Size::S32x16,
        Size::S64,
    ];
    const TYPES: [TxType; 4] = [
        TxType::DctDct,
        TxType::AdstDct,
        TxType::DctAdst,
        TxType::AdstAdst,
    ];

    #[test]
    fn the_cosines_are_the_rounded_reals() {
        for (i, (c12, c13)) in COSPI12.iter().zip(COSPI13.iter()).enumerate() {
            let real = (i as f64 * std::f64::consts::PI / 128.0).cos();
            assert!(((real * 4096.0).round() as i32 - c12).abs() <= 1, "{i}");
            assert!(((real * 8192.0).round() as i32 - c13).abs() <= 1, "{i}");
        }
        for (i, (s12, s13)) in SINPI12.iter().zip(SINPI13.iter()).enumerate() {
            let real = (i as f64 * std::f64::consts::PI / 9.0).sin() * 2f64.sqrt() * 2.0 / 3.0;
            assert!(((real * 4096.0).round() as i32 - s12).abs() <= 2, "{i}");
            assert!(((real * 8192.0).round() as i32 - s13).abs() <= 3, "{i}");
        }
        assert_eq!(SINPI12[1] + SINPI12[2], SINPI12[4]);
        assert_eq!(SINPI13[1] + SINPI13[2], SINPI13[4]);
    }

    /// The unnormalised DCT-III the spec's inverse DCT computes: the DC
    /// term at `1/sqrt(2)`, the others at unit gain.
    fn reference_idct(coeffs: &[i32]) -> Vec<f64> {
        let n = coeffs.len();
        (0..n)
            .map(|i| {
                coeffs
                    .iter()
                    .enumerate()
                    .map(|(k, &c)| {
                        let scale = if k == 0 { 0.5f64.sqrt() } else { 1.0 };
                        f64::from(c)
                            * scale
                            * ((2 * i + 1) as f64 * k as f64 * std::f64::consts::PI
                                / (2 * n) as f64)
                                .cos()
                    })
                    .sum()
            })
            .collect()
    }

    #[test]
    fn the_inverse_dct_tables_compute_the_dct() {
        let mut rng = Lcg(7);
        for size in SIZES {
            let n = size.width();
            for _ in 0..200 {
                let coeffs: Vec<i32> = (0..n).map(|_| rng.signed(2000)).collect();
                let mut x = coeffs.clone();
                inverse_1d(Kernel::Dct, &mut x);
                let want = reference_idct(&coeffs);
                for (i, (got, want)) in x.iter().zip(want.iter()).enumerate() {
                    // Two more stages' rounding at 64 points.
                    let error = (f64::from(*got) - want).abs();
                    let tolerance = if n == 64 { 12.0 } else { 8.0 };
                    assert!(error <= tolerance, "{size:?} [{i}] {got} vs {want}");
                }
            }
        }
    }

    /// The columns of each inverse kernel, the responses to unit
    /// impulses: nearly orthogonal at nearly equal norms, so a wrong
    /// index or sign in a table shows.
    #[test]
    fn every_inverse_kernel_is_orthogonal() {
        for size in SIZES {
            let n = size.width();
            for kernel in [Kernel::Dct, Kernel::Adst] {
                if kernel == Kernel::Adst && size.width() >= 32 {
                    continue;
                }
                let columns: Vec<Vec<f64>> = (0..n)
                    .map(|k| {
                        let mut x = vec![0i32; n];
                        x[k] = 4096;
                        inverse_1d(kernel, &mut x);
                        x.iter().map(|&v| f64::from(v) / 4096.0).collect()
                    })
                    .collect();
                for a in 0..n {
                    for b in 0..n {
                        let dot: f64 = columns[a].iter().zip(&columns[b]).map(|(x, y)| x * y).sum();
                        let want = if a == b { (n / 2) as f64 } else { 0.0 };
                        assert!(
                            (dot - want).abs() < 0.02 * n as f64,
                            "{size:?} {kernel:?} {a} {b} {dot}"
                        );
                    }
                }
            }
        }
    }

    /// A residual of `size` whose frequencies along a 64-point side all
    /// lie in the lower 32, which the coded coefficients keep: random
    /// cosines at those frequencies, at most 255 in all.
    fn band_limited(size: Size, rng: &mut Lcg) -> Vec<i32> {
        let (w, h) = (size.width(), size.height());
        let terms: Vec<(f64, usize, usize)> = (0..6)
            .map(|_| {
                let u = rng.next() as usize % w.min(32);
                let v = rng.next() as usize % h.min(32);
                (f64::from(rng.signed(40)), u, v)
            })
            .collect();
        let wave = |k: usize, i: usize, n: usize| {
            ((2 * i + 1) as f64 * k as f64 * std::f64::consts::PI / (2 * n) as f64).cos()
        };
        (0..w * h)
            .map(|p| {
                let (y, x) = (p / w, p % w);
                terms
                    .iter()
                    .map(|&(a, u, v)| a * wave(u, x, w) * wave(v, y, h))
                    .sum::<f64>()
                    .round() as i32
            })
            .collect()
    }

    #[test]
    fn the_forward_and_inverse_round_trip_a_residual() {
        let mut rng = Lcg(11);
        for size in ALL {
            let n = size.area();
            let coded = size.coded().area();
            for tx in TYPES {
                // No 32- or 64-point ADST: such a side is DCT only.
                if size.width().max(size.height()) >= 32 && tx != TxType::DctDct {
                    continue;
                }
                for _ in 0..20 {
                    // What a 64-point side codes is its lower half.
                    let residual: Vec<i32> = if coded < n {
                        band_limited(size, &mut rng)
                    } else {
                        (0..n).map(|_| rng.signed(255)).collect()
                    };
                    let mut coeffs = vec![0i32; coded];
                    forward(size, tx, &residual, &mut coeffs);
                    let mut back = vec![0i32; n];
                    inverse(size, tx, &coeffs, &mut back);
                    // A 64-point side also drops its upper half of the
                    // rounding the residual carries.
                    let tolerance = if coded < n { 3 } else { 2 };
                    for (i, (b, r)) in back.iter().zip(&residual).enumerate() {
                        assert!(
                            (b - r).abs() <= tolerance,
                            "{size:?} {tx:?} [{i}] {b} vs {r}"
                        );
                    }
                }
                // The extremes stay within the sixteen-bit ranges.
                for v in [-255, 255] {
                    let residual = vec![v; n];
                    let mut coeffs = vec![0i32; coded];
                    forward(size, tx, &residual, &mut coeffs);
                    let mut back = vec![0i32; n];
                    inverse(size, tx, &coeffs, &mut back);
                    assert!(
                        back.iter().all(|b| (b - v).abs() <= 1),
                        "{size:?} {tx:?} {v}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_flat_block_is_one_dc_coefficient_at_the_documented_scale() {
        // Eight times the orthonormal DC, four past 256 points and two
        // past 1024, as the dequantizer halves and quarters: the root of
        // the area times 8, 4 or 2.
        for size in ALL {
            let n = size.area();
            let residual = vec![100i32; n];
            let mut coeffs = vec![0i32; size.coded().area()];
            forward(size, TxType::DctDct, &residual, &mut coeffs);
            let scale = 8.0 / f64::from(1 << size.dequant_shift());
            let want = (scale * (n as f64).sqrt() * 100.0).round() as i32;
            assert!(
                (coeffs[0] - want).abs() * 100 <= want,
                "{size:?} {}",
                coeffs[0]
            );
            assert!(coeffs[1..].iter().all(|&c| c.abs() <= 1), "{size:?}");
        }
    }

    #[test]
    fn a_wrong_length_is_left_alone() {
        let mut x = vec![5i32; 6];
        inverse_1d(Kernel::Dct, &mut x);
        forward_1d(Kernel::Adst, &mut x);
        let mut out = vec![7i32; 6];
        inverse(Size::S4, TxType::DctDct, &x, &mut out);
        forward(Size::S4, TxType::DctDct, &x, &mut out);
        assert_eq!(out, vec![7; 6]);
        assert_eq!(x, vec![5; 6]);
    }

    #[test]
    fn the_scans_walk_the_anti_diagonals_of_a_row_major_block() {
        for size in ALL {
            let coded = size.coded();
            let w = coded.width();
            let scan = size.scan();
            let mut seen = vec![false; coded.area()];
            let mut last = 0;
            for (c, &pos) in scan.iter().enumerate() {
                let pos = usize::from(pos);
                assert!(!seen[pos], "{size:?} {c}");
                seen[pos] = true;
                let diagonal = pos / w + pos % w;
                assert!(diagonal >= last, "{size:?} {c}");
                last = diagonal;
            }
            assert!(seen.iter().all(|s| *s));
            assert_eq!(scan[0], 0);
            // The squares and tall rectangles take the horizontal
            // frequency first, the wide ones the vertical.
            let second = if coded.width() > coded.height() { w } else { 1 };
            assert_eq!(usize::from(scan[1]), second, "{size:?}");
            assert_eq!(Size::of(size.width(), size.height()), Some(size));
        }
        assert_eq!(Size::of(64, 32), None);
        assert_eq!(Size::of(4, 16), None);
    }

    #[test]
    fn the_quantizer_steps_are_the_specs() {
        assert_eq!(dc_q(0), 4);
        assert_eq!(ac_q(0), 4);
        assert_eq!(dc_q(255), 1336);
        assert_eq!(ac_q(255), 1828);
        for q in 1..=255u8 {
            assert!(dc_q(q) >= dc_q(q - 1));
            assert!(ac_q(q) >= ac_q(q - 1));
        }
        assert_eq!(Size::S32.dequant_shift(), 1);
        assert_eq!(Size::S16x32.dequant_shift(), 1);
        assert_eq!(Size::S32x16.dequant_shift(), 1);
        assert_eq!(Size::S16.dequant_shift(), 0);
        assert_eq!(Size::S64.dequant_shift(), 2);
        assert_eq!(Size::S64.coded(), Size::S32);
        for size in [Size::S4x8, Size::S8x4, Size::S8x16, Size::S16x8] {
            assert_eq!(size.dequant_shift(), 0, "{size:?}");
        }
    }
}
