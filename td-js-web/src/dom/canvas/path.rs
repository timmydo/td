//! Device-space paths from the context. Rasterize privately because
//! coverage may refuse a drawing after reporting some of its rows.
use super::*;
use td_coverage::coverage::{Affine, FillError, Rasterizer, Region, Rule, Segment, Spans, Work};
use td_coverage::stroke::{Cap, Join, Stroke};

const WORDS: usize = 16384;
const DASHES: usize = 64;
const EDGES: usize = 16384;
const WORK: u64 = 1 << 24;

pub(super) struct Input<'a>(pub(super) &'a [u8]);

impl Input<'_> {
    pub(super) fn number(&mut self) -> Result<f64, BindingError> {
        let (n, rest) = self.0.split_first_chunk::<8>().ok_or(LIMIT)?;
        self.0 = rest;
        let n = f64::from_le_bytes(*n);
        if n.abs() <= 1e12 {
            Ok(n)
        } else {
            Err(LIMIT)
        }
    }
}

struct Pen {
    matrix: Affine,
    width: f64,
    cap: Cap,
    join: Join,
    limit: f64,
    offset: f64,
    dashes: BudgetVec<f32>,
}

impl Pen {
    fn read(budget: &Budget, data: &[u8]) -> Result<Self, BindingError> {
        if data.len() > 8 * (9 + DASHES) || !data.len().is_multiple_of(8) {
            return Err(LIMIT);
        }
        let mut input = Input(data);
        let matrix = Affine {
            a: input.number()?,
            b: input.number()?,
            c: input.number()?,
            d: input.number()?,
            ..Affine::IDENTITY
        };
        let width = input.number()?;
        let cap = match input.number()? {
            0. => Cap::Butt,
            1. => Cap::Round,
            2. => Cap::Square,
            _ => return Err(LIMIT),
        };
        let join = match input.number()? {
            0. => Join::Miter,
            1. => Join::Round,
            2. => Join::Bevel,
            _ => return Err(LIMIT),
        };
        let limit = input.number()?;
        let offset = input.number()?;
        if width <= 0. || limit <= 0. {
            return Err(LIMIT);
        }
        let mut dashes = td_alloc::BudgetVec::with_capacity(budget, input.0.len() / 8)
            .map_err(Termination::from)?;
        while !input.0.is_empty() {
            let value = input.number()?;
            if value < 0. {
                return Err(LIMIT);
            }
            dashes.try_push(value as f32).map_err(Termination::from)?;
        }
        Ok(Self {
            matrix,
            width,
            cap,
            join,
            limit,
            offset,
            dashes,
        })
    }
    fn stroke(&self) -> Stroke<'_> {
        Stroke {
            width: self.width,
            cap: self.cap,
            join: self.join,
            miter_limit: self.limit.max(1.),
            dashes: &self.dashes,
            dash_offset: self.offset,
        }
    }
}

// Points took the transform at insertion. Undo only the linear part
// active at stroke time so the rasterizer can transform the pen.
fn decode(
    mut poll: impl FnMut() -> Result<(), Termination>,
    budget: &Budget,
    data: &[u8],
    matrix: &Affine,
) -> Result<BudgetVec<Segment>, BindingError> {
    if data.len() > WORDS * 8 || !data.len().is_multiple_of(8) {
        return Err(LIMIT);
    }
    let mut path =
        td_alloc::BudgetVec::with_capacity(budget, data.len() / 24).map_err(Termination::from)?;
    let Affine { a, b, c, d, .. } = *matrix;
    let det = a * d - b * c;
    let mut input = Input(data);
    while !input.0.is_empty() {
        if path.len().is_multiple_of(256) {
            poll()?;
        }
        let op = input.number()?;
        if path.is_empty() && op != 0. {
            return Err(LIMIT);
        }
        let mut point = || -> Result<(f32, f32), BindingError> {
            let x = input.number()?;
            let y = input.number()?;
            let p = (d * x - c * y) / det;
            let q = (a * y - b * x) / det;
            if p.abs() <= 1e12 && q.abs() <= 1e12 {
                Ok((p as f32, q as f32))
            } else {
                Err(LIMIT)
            }
        };
        let segment = match op {
            0. => Segment::Move(point()?),
            1. => Segment::Line(point()?),
            2. => Segment::Quad(point()?, point()?),
            3. => Segment::Cubic(point()?, point()?, point()?),
            4. => Segment::Close,
            _ => return Err(LIMIT),
        };
        path.try_push(segment).map_err(Termination::from)?;
    }
    Ok(path)
}

struct Mask {
    width: usize,
    alpha: BudgetVec<u8>,
    invalid: bool,
}

impl Mask {
    fn row(&mut self, y: i32, x: i32, len: usize) -> Option<&mut [u8]> {
        let start = usize::try_from(y).ok()?.checked_mul(self.width)?;
        let x = usize::try_from(x).ok()?;
        self.alpha
            .get_mut(start..start.checked_add(self.width)?)?
            .get_mut(x..x.checked_add(len)?)
    }
}

impl Spans for Mask {
    fn span(&mut self, y: i32, x: i32, alpha: &[u8]) {
        if let Some(dst) = self.row(y, x, alpha.len()) {
            dst.copy_from_slice(alpha);
        } else {
            self.invalid = true;
        }
    }
    fn solid(&mut self, y: i32, x: i32, len: u32, alpha: u8) {
        if let Some(dst) = self.row(y, x, len as usize) {
            dst.fill(alpha);
        } else {
            self.invalid = true;
        }
    }
}

pub(super) fn paint(
    host: &mut dyn Host,
    call: &mut Binding<'_>,
    dst: &mut Bitmap,
    width: usize,
    height: usize,
) -> Result<bool, BindingError> {
    let mode = call.number(3)?;
    if !matches!(mode, 0. | 1. | 2. | 3.) {
        return Err(LIMIT);
    }
    let [r, g, b, a] = (call.number(4)? as u32).to_be_bytes();
    let budget = dst.pixels.budget();
    let pen = if mode == 2. {
        Some(Pen::read(budget, call.buffer_source(6)?.ok_or(LIMIT)?)?)
    } else {
        None
    };
    let matrix = pen.as_ref().map_or(Affine::IDENTITY, |pen| pen.matrix);
    if matrix.a * matrix.d == matrix.b * matrix.c || width == 0 || height == 0 {
        return Ok(false);
    }
    let size = call.buffer_source(5)?.ok_or(LIMIT)?.len();
    if size > WORDS * 8 {
        return Err(LIMIT);
    }
    call.charge((size + 2 * width * height) as u32);
    let path = decode(
        || check(host),
        budget,
        call.buffer_source(5)?.ok_or(LIMIT)?,
        &matrix,
    )?;
    let region = Region {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: height as i32,
    };
    let mut work = Work::new(WORK);
    let raster = Rasterizer::new().with_edge_limit(EDGES);
    let scratch = budget
        .charge(raster.scratch_bound(width))
        .map_err(Termination::from)?;
    let mut mask = Mask {
        width,
        alpha: cleared(host, call, width * height)?,
        invalid: false,
    };
    check(host)?;
    let mut raster = raster;
    let steps = path.iter().copied();
    let result = if let Some(pen) = pen {
        raster.stroke(
            budget,
            steps,
            &matrix,
            &pen.stroke(),
            region,
            &mut work,
            &mut mask,
        )
    } else {
        let rule = if mode == 1. {
            Rule::EvenOdd
        } else {
            Rule::NonZero
        };
        raster.fill(budget, steps, &matrix, rule, region, &mut work, &mut mask)
    };
    drop(raster);
    drop(scratch);
    call.charge((WORK - work.left()) as u32);
    check(host)?;
    result.map_err(|e| match e {
        FillError::Alloc => BindingError::Terminate(Termination::OutOfMemory),
        _ => LIMIT,
    })?;
    if mask.invalid || dst.pixels.len() != mask.alpha.len() * 4 {
        return Err(BAD.into());
    }
    let mut changed = false;
    for (i, (pixel, &coverage)) in dst
        .pixels
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(mask.alpha.iter())
        .enumerate()
    {
        if i.is_multiple_of(4096) {
            check(host)?;
        }
        if coverage == 0 {
            continue;
        }
        let scale =
            |alpha: u8, amount: u8| ((u16::from(alpha) * u16::from(amount) + 127) / 255) as u8;
        if mode == 3. {
            let alpha = pixel.last_mut().ok_or(BAD)?;
            *alpha = scale(*alpha, 255 - coverage);
            if *alpha == 0 {
                pixel.fill(0);
            }
        } else {
            blend(pixel, [r, g, b, scale(a, coverage)])?;
        }
        changed = true;
    }
    Ok(changed)
}

#[test]
#[allow(clippy::unwrap_used)]
fn canvas_rejects_malformed_transfers_and_polls() {
    let budget = Budget::new(1 << 20).unwrap();
    let mut input = td_alloc::BudgetVec::new(&budget).unwrap();
    for n in [0f64, 3., 4., 1., 5., 6., 4.] {
        input.try_extend_from_slice(&n.to_le_bytes()).unwrap();
    }
    let parse = |b: &[u8]| decode(|| Ok(()), &budget, b, &Affine::IDENTITY);
    assert_eq!(parse(&input).unwrap().len(), 3);
    for n in 1..input.len() {
        if n != 24 && n != 48 {
            assert!(parse(input.get(..n).unwrap()).is_err())
        }
    }
    assert!(parse(input.get(24..).unwrap()).is_err());
    input
        .try_extend_from_slice(&f64::NAN.to_le_bytes())
        .unwrap();
    assert!(parse(&input).is_err());
    assert!(Pen::read(&budget, &input).is_err());
    assert!(Pen::read(&budget, &[0; 8 * (9 + DASHES + 1)]).is_err());
    assert!(matches!(
        decode(
            || Err(Termination::Cancelled),
            &budget,
            &input,
            &Affine::IDENTITY
        ),
        Err(BindingError::Terminate(Termination::Cancelled))
    ));
}
