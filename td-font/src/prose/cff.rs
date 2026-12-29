//! CFF 1 outlines in OpenType page fonts. The compositor's sfnt
//! mount supplies only metrics. No Type 2 interpreter runs there.
use super::PageFaces;
use crate::cff::{Cff, Sink};
use crate::sfnt::{Error, Font, Outline, Point};

fn checked<'a>(font: &Font<'a>) -> Result<Option<Cff<'a>>, Error> {
    let Some(table) = font.cff() else {
        return Ok(None);
    };
    let cff = Cff::parse(table)?;
    if cff.glyph_count() != font.glyph_count() {
        return Err(Error::Malformed("CFF glyph count"));
    }
    Ok(Some(cff))
}

impl PageFaces {
    /// Verify the directory and metrics before selecting a source.
    /// Both outline formats read a glyph only when it is drawn.
    pub fn validate(bytes: &[u8]) -> Result<(), Error> {
        checked(&Font::page_metrics(bytes)?).map(|_| ())
    }

    /// A caller charges READ_WORK before entry and the returned work
    /// even on a refusal. No retained scratch beyond the usual outline.
    pub fn cff_outline(
        font: &Font<'_>,
        glyph: u16,
        scale: f32,
        out: &mut Outline,
        work: &mut u32,
        limit: u32,
    ) -> Result<(), Error> {
        out.clear();
        if !scale.is_finite() || scale <= 0. {
            return Err(Error::Malformed("CFF scale"));
        }
        let cff = checked(font)?.ok_or(Error::Missing("CFF table"))?;
        let mut sink = Path::new(&cff, glyph, font.units_per_em(), out, scale)?;
        let result = cff.outline_limited(glyph, &mut sink, work, limit);
        *work = work.saturating_add(sink.pieces);
        if result.is_err() {
            out.clear();
        }
        result
    }
}

#[derive(Clone, Copy)]
struct At(f64, f64);
impl At {
    fn mid(self, b: Self) -> Self {
        Self((self.0 + b.0) * 0.5, (self.1 + b.1) * 0.5)
    }
    fn point(self, on: bool) -> Point {
        Point {
            x: self.0 as f32,
            y: self.1 as f32,
            on,
        }
    }
}

struct Path<'a> {
    matrix: [f64; 6],
    scale: f64,
    out: &'a mut Outline,
    last: At,
    pieces: u32,
}
impl<'a> Path<'a> {
    fn new(
        cff: &Cff<'_>,
        glyph: u16,
        em: u16,
        out: &'a mut Outline,
        scale: f32,
    ) -> Result<Self, Error> {
        let matrix = cff.glyph_matrix(glyph)?.map(|x| x * f64::from(em));
        if matrix.iter().any(|x| !x.is_finite()) {
            return Err(Error::Malformed("CFF matrix"));
        }
        Ok(Self {
            matrix,
            scale: f64::from(scale),
            out,
            last: At(0., 0.),
            pieces: 0,
        })
    }
    fn map(&self, x: f32, y: f32) -> Option<At> {
        let [a, b, c, d, e, f] = self.matrix;
        let (x, y) = (f64::from(x), f64::from(y));
        let p = At(a * x + c * y + e, b * x + d * y + f);
        (p.0.abs() <= 65536. && p.1.abs() <= 65536.).then_some(p)
    }
    fn line(&mut self, x: f32, y: f32, start: bool) -> bool {
        let Some(p) = self.map(x, y) else {
            return false;
        };
        self.last = p;
        let point = [p.point(true)];
        if start {
            self.out.push_contour(&point).is_ok()
        } else {
            self.out.extend_contour(&point).is_ok()
        }
    }
    fn cubic(&mut self, a: At, b: At, c: At, d: At, depth: u8) -> bool {
        // A quadratic through the endpoints and midpoint differs by
        // the third difference times t(t-1/2)(t-1), at most 1/20.
        self.pieces += 1;
        let error =
            |(a, b, c, d): (f64, f64, f64, f64)| (d - 3. * c + 3. * b - a).abs() * self.scale;
        if error((a.0, b.0, c.0, d.0)).max(error((a.1, b.1, c.1, d.1))) > 0.5 {
            if depth == 0 {
                return false;
            }
            let (ab, bc, cd) = (a.mid(b), b.mid(c), c.mid(d));
            let (abc, bcd) = (ab.mid(bc), bc.mid(cd));
            let mid = abc.mid(bcd);
            return self.cubic(a, ab, abc, mid, depth - 1)
                && self.cubic(mid, bcd, cd, d, depth - 1);
        }
        let q = At(
            (3. * (b.0 + c.0) - a.0 - d.0) * 0.25,
            (3. * (b.1 + c.1) - a.1 - d.1) * 0.25,
        );
        self.out
            .extend_contour(&[q.point(false), d.point(true)])
            .is_ok()
    }
}
impl Sink for Path<'_> {
    fn move_to(&mut self, x: f32, y: f32) -> bool {
        self.line(x, y, true)
    }
    fn line_to(&mut self, x: f32, y: f32) -> bool {
        self.line(x, y, false)
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) -> bool {
        let (Some(b), Some(c), Some(d)) = (self.map(x1, y1), self.map(x2, y2), self.map(x, y))
        else {
            return false;
        };
        let a = self.last;
        self.last = d;
        self.cubic(a, b, c, d, 10)
    }
    fn close(&mut self) -> bool {
        true
    }
}
