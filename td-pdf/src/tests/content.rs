//! Pages played into a recording device and a reference painter: each
//! operator's effect by the calls it makes, and pictures as ASCII
//! golden images, sampled at pixel centres.

use super::*;
use crate::{
    Area, Face, FillRule, Glyph, GlyphSource, Image, Line, LineCap, LineJoin, Matrix, Missing,
    Rgba, Segment, Shading, ShadingKind,
};

/// One page of `size` by `size` points whose content is `content`, with
/// `resources` and further objects from 5 on.
pub(super) fn page(size: u32, content: &[u8], resources: &str, extra: &[(u32, &str)]) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .obj(
            3,
            &format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {size} {size}] \
                 /Resources << {resources} >> /Contents 4 0 R >>"
            ),
        )
        .stream(4, "", content);
    for (num, body) in extra {
        if let Some(rest) = body.strip_prefix("stream:") {
            let (dict, data) = rest.split_once('|').unwrap();
            pdf.stream(*num, dict, data.as_bytes());
        } else {
            pdf.obj(*num, body);
        }
    }
    pdf.table("<< /Size 40 /Root 1 0 R >>", 0);
    pdf.out
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Call {
    Fill(Vec<Segment>, FillRule, Matrix, Rgba),
    Stroke(Vec<Segment>, f64, Vec<f64>, Matrix, Rgba),
    Push(Vec<Segment>, FillRule, Matrix),
    Image(usize, usize, Vec<u8>, Matrix),
    Glyph(Shown),
    Pop,
    TextClip,
    Group(Option<[f64; 4]>, Matrix, f32),
    EndGroup,
    Shade(&'static str, ShadingKind, [bool; 2], Vec<Rgba>, Matrix),
}

/// One glyph as the device was handed it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Shown {
    /// A TrueType glyph id, or a face and its character.
    pub(super) source: Source,
    pub(super) text: String,
    pub(super) em: Matrix,
    pub(super) ctm: Matrix,
    pub(super) fill: Option<Rgba>,
    /// The stroke's colour and width.
    pub(super) stroke: Option<(Rgba, f64)>,
    pub(super) clip: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Source {
    TrueType(u16),
    Cff(u16),
    Face(Face, Option<char>),
    Played,
}

impl Shown {
    fn of(glyph: &Glyph<'_>) -> Shown {
        Shown {
            source: match glyph.source {
                GlyphSource::TrueType { glyph, .. } => Source::TrueType(glyph),
                GlyphSource::Cff { glyph, .. } => Source::Cff(glyph),
                GlyphSource::Face { face, scalar } => Source::Face(face, scalar),
                GlyphSource::Played => Source::Played,
            },
            text: glyph.text.to_string(),
            em: glyph.em,
            ctm: glyph.ctm,
            fill: glyph.fill,
            stroke: glyph.stroke.map(|(c, line)| (c, line.width)),
            clip: glyph.clip,
        }
    }
}

/// Every substitute character half an em wide, a space a quarter.
pub(super) fn half_em(_face: Face, scalar: char) -> f64 {
    if scalar == ' ' {
        0.25
    } else {
        0.5
    }
}
#[derive(Default)]
pub(super) struct Recorder {
    pub(super) calls: Vec<Call>,
    /// Each stroke's cap, join, miter limit and dash phase.
    lines: Vec<(LineCap, LineJoin, f64, f64)>,
}

impl Device for Recorder {
    fn shade(&mut self, area: Area<'_>, shading: &Shading<'_>) -> Result<(), Error> {
        let area = match area {
            Area::Clip => "clip",
            Area::Fill(..) => "fill",
            Area::Stroke(..) => "stroke",
        };
        self.calls.push(Call::Shade(
            area,
            shading.kind,
            shading.extend,
            shading.stops.to_vec(),
            shading.transform,
        ));
        Ok(())
    }
    fn begin_group(&mut self, bbox: Option<[f64; 4]>, m: &Matrix, alpha: f32) -> Result<(), Error> {
        self.calls.push(Call::Group(bbox, *m, alpha));
        Ok(())
    }
    fn end_group(&mut self) -> Result<(), Error> {
        self.calls.push(Call::EndGroup);
        Ok(())
    }
    fn push_text_clip(&mut self) -> Result<(), Error> {
        self.calls.push(Call::TextClip);
        Ok(())
    }
    fn glyph(&mut self, glyph: &Glyph<'_>) -> Result<(), Error> {
        self.calls.push(Call::Glyph(Shown::of(glyph)));
        Ok(())
    }
    fn advance(&mut self, face: Face, scalar: char) -> f64 {
        half_em(face, scalar)
    }
    fn fill(&mut self, path: &[Segment], rule: FillRule, m: &Matrix, c: Rgba) -> Result<(), Error> {
        self.calls.push(Call::Fill(path.to_vec(), rule, *m, c));
        Ok(())
    }
    fn stroke(
        &mut self,
        path: &[Segment],
        line: &Line<'_>,
        m: &Matrix,
        c: Rgba,
    ) -> Result<(), Error> {
        self.lines
            .push((line.cap, line.join, line.miter_limit, line.dash_phase));
        self.calls.push(Call::Stroke(
            path.to_vec(),
            line.width,
            line.dash.to_vec(),
            *m,
            c,
        ));
        Ok(())
    }
    fn push_clip(&mut self, path: &[Segment], rule: FillRule, m: &Matrix) -> Result<(), Error> {
        self.calls.push(Call::Push(path.to_vec(), rule, *m));
        Ok(())
    }
    fn pop_clip(&mut self) -> Result<(), Error> {
        self.calls.push(Call::Pop);
        Ok(())
    }
    fn image(&mut self, image: &Image<'_>, m: &Matrix) -> Result<(), Error> {
        self.calls.push(Call::Image(
            image.width,
            image.height,
            image.rgba.to_vec(),
            *m,
        ));
        Ok(())
    }
}

/// Plays the document's first page into `device`.
pub(super) fn draw(data: &[u8], device: &mut dyn Device) -> Result<Missing, Error> {
    let mut doc = open(data)?;
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    doc.draw_page(&page, device, &scratch(), 1 << 20, &mut effort(&cancel))
}

pub(super) fn record(data: &[u8]) -> (Vec<Call>, Missing) {
    let mut recorder = Recorder::default();
    let missing = draw(data, &mut recorder).unwrap();
    (recorder.calls, missing)
}

/// Every push has its pop and every group its end, none before its
/// opening, each nested in the other.
pub(super) fn balanced(calls: &[Call]) -> bool {
    // Clips and groups each pair, and nest: a group ends with no clip it
    // opened left.
    let mut stack: Vec<bool> = Vec::new();
    for call in calls {
        match call {
            Call::Push(..) | Call::TextClip => stack.push(false),
            Call::Group(..) => stack.push(true),
            Call::Pop | Call::EndGroup if stack.pop() != Some(matches!(call, Call::EndGroup)) => {
                return false;
            }
            _ => {}
        }
    }
    stack.is_empty()
}

// ------------------------------------------------- the reference painter

/// Points along a path under its transform, curves in sixteen steps;
/// one polygon per subpath, closed.
fn polygons(path: &[Segment], m: &Matrix) -> Vec<Vec<(f64, f64)>> {
    let mut out: Vec<Vec<(f64, f64)>> = Vec::new();
    let mut at = (0.0, 0.0);
    let mut start = (0.0, 0.0);
    for s in path {
        match *s {
            Segment::Move(x, y) => {
                out.push(vec![m.apply(x, y)]);
                start = (x, y);
                at = (x, y);
            }
            Segment::Line(x, y) => {
                out.last_mut().unwrap().push(m.apply(x, y));
                at = (x, y);
            }
            Segment::Curve(x1, y1, x2, y2, x3, y3) => {
                for i in 1..=16 {
                    let t = f64::from(i) / 16.0;
                    let u = 1.0 - t;
                    let x = u * u * u * at.0
                        + 3.0 * u * u * t * x1
                        + 3.0 * u * t * t * x2
                        + t * t * t * x3;
                    let y = u * u * u * at.1
                        + 3.0 * u * u * t * y1
                        + 3.0 * u * t * t * y2
                        + t * t * t * y3;
                    out.last_mut().unwrap().push(m.apply(x, y));
                }
                at = (x3, y3);
            }
            Segment::Close => {
                let first = out.last().unwrap()[0];
                out.last_mut().unwrap().push(first);
                at = start;
            }
        }
    }
    out
}

fn inside(polys: &[Vec<(f64, f64)>], rule: FillRule, (px, py): (f64, f64)) -> bool {
    let mut winding = 0i32;
    for poly in polys {
        let mut closed = poly.clone();
        closed.push(poly[0]);
        for w in closed.windows(2) {
            let ((x0, y0), (x1, y1)) = (w[0], w[1]);
            if (y0 <= py) != (y1 <= py) {
                let x = x0 + (py - y0) / (y1 - y0) * (x1 - x0);
                if x > px {
                    winding += if y1 > y0 { 1 } else { -1 };
                }
            }
        }
    }
    match rule {
        FillRule::NonZero => winding != 0,
        FillRule::EvenOdd => winding % 2 != 0,
    }
}

fn near(polys: &[Vec<(f64, f64)>], half: f64, (px, py): (f64, f64)) -> bool {
    polys.iter().any(|poly| {
        poly.windows(2).any(|w| {
            let ((x0, y0), (x1, y1)) = (w[0], w[1]);
            let (dx, dy) = (x1 - x0, y1 - y0);
            let len = dx * dx + dy * dy;
            let t = if len == 0.0 {
                0.0
            } else {
                (((px - x0) * dx + (py - y0) * dy) / len).clamp(0.0, 1.0)
            };
            let (cx, cy) = (x0 + t * dx - px, y0 + t * dy - py);
            cx * cx + cy * cy <= half * half
        })
    })
}

/// A grid of `size` by `size` pixels over user space with y up, each
/// painted with a letter for its colour.
pub(super) struct Painter {
    size: usize,
    pixels: Vec<char>,
    clips: Vec<Vec<bool>>,
    /// The em boxes of glyphs handed with `clip`, in device space.
    text_clip: Vec<Vec<Segment>>,
}

impl Painter {
    pub(super) fn new(size: usize) -> Self {
        Painter {
            size,
            pixels: vec!['.'; size * size],
            clips: Vec::new(),
            text_clip: Vec::new(),
        }
    }

    fn centre(&self, i: usize) -> (f64, f64) {
        let (x, y) = (i % self.size, i / self.size);
        (x as f64 + 0.5, (self.size - y) as f64 - 0.5)
    }

    fn clipped(&self, i: usize) -> bool {
        self.clips.iter().any(|mask| !mask[i])
    }

    fn letter(c: Rgba) -> char {
        match (c.r, c.g, c.b) {
            (r, g, b) if r < 0.5 && g < 0.5 && b < 0.5 => '#',
            (r, g, b) if r >= 0.5 && g >= 0.5 && b >= 0.5 => 'w',
            (r, _, _) if r >= 0.5 => 'r',
            (_, g, _) if g >= 0.5 => 'g',
            _ => 'b',
        }
    }

    fn mark(&mut self, test: impl Fn((f64, f64)) -> bool, c: Rgba) {
        for i in 0..self.pixels.len() {
            if !self.clipped(i) && test(self.centre(i)) {
                self.pixels[i] = if c.a < 1.0 {
                    Self::letter(c).to_ascii_uppercase()
                } else {
                    Self::letter(c)
                };
            }
        }
    }

    pub(super) fn picture(&self) -> String {
        self.pixels
            .chunks(self.size)
            .map(|row| row.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Device for Painter {
    /// A shading's colour at each pixel centre its area covers: the
    /// centre taken back into shading space, its place along an axial
    /// shading's axis or between concentric circles found, clamped where
    /// extended and left unpainted where not.
    fn shade(&mut self, area: Area<'_>, shading: &Shading<'_>) -> Result<(), Error> {
        let m = shading.transform;
        let det = m.a * m.d - m.b * m.c;
        let place = |(x, y): (f64, f64)| -> Option<f64> {
            let (x, y) = (x - m.e, y - m.f);
            let (u, v) = ((m.d * x - m.c * y) / det, (m.a * y - m.b * x) / det);
            let s = match shading.kind {
                ShadingKind::Axial { x0, y0, x1, y1 } => {
                    let (dx, dy) = (x1 - x0, y1 - y0);
                    ((u - x0) * dx + (v - y0) * dy) / (dx * dx + dy * dy)
                }
                ShadingKind::Radial { x0, y0, r0, r1, .. } => {
                    (((u - x0).powi(2) + (v - y0).powi(2)).sqrt() - r0) / (r1 - r0)
                }
            };
            match s {
                s if s < 0.0 => shading.extend[0].then_some(0.0),
                s if s > 1.0 => shading.extend[1].then_some(1.0),
                s => Some(s),
            }
        };
        let polys = match area {
            Area::Clip => None,
            Area::Fill(path, rule, m) => Some((polygons(path, m), Some(rule), 0.0)),
            Area::Stroke(path, line, m) => {
                let scale = (m.a * m.a + m.b * m.b).sqrt();
                Some((polygons(path, m), None, (line.width * scale / 2.0).max(0.5)))
            }
        };
        let last = shading.stops.len().saturating_sub(1) as f64;
        for i in 0..self.pixels.len() {
            let p = self.centre(i);
            let covered = match &polys {
                None => true,
                Some((polys, Some(rule), _)) => inside(polys, *rule, p),
                Some((polys, None, half)) => near(polys, *half, p),
            };
            if self.clipped(i) || !covered {
                continue;
            }
            if let Some(s) = place(p) {
                let c = shading.stops[(s * last).round() as usize];
                self.pixels[i] = if c.a < 1.0 {
                    Self::letter(c).to_ascii_uppercase()
                } else {
                    Self::letter(c)
                };
            }
        }
        Ok(())
    }
    /// The reference painter draws a group's contents straight through:
    /// its pictures hold no partial cover.
    fn begin_group(&mut self, _: Option<[f64; 4]>, _: &Matrix, _: f32) -> Result<(), Error> {
        Ok(())
    }
    fn end_group(&mut self) -> Result<(), Error> {
        Ok(())
    }
    /// A glyph fills its em box's lower half, the size of a lowercase
    /// letter, where its mode fills, and joins the text clip with it
    /// where its mode clips.
    fn glyph(&mut self, glyph: &Glyph<'_>) -> Result<(), Error> {
        let m = glyph.em.then(&glyph.ctm);
        let corners = [(0.0, 0.0), (0.5, 0.0), (0.5, 0.5), (0.0, 0.5)];
        let path: Vec<Segment> = corners
            .iter()
            .enumerate()
            .map(|(i, &(x, y))| {
                let (x, y) = m.apply(x, y);
                if i == 0 {
                    Segment::Move(x, y)
                } else {
                    Segment::Line(x, y)
                }
            })
            .chain([Segment::Close])
            .collect();
        if let Some(colour) = glyph.fill {
            self.fill(&path, FillRule::NonZero, &Matrix::IDENTITY, colour)?;
        }
        if glyph.clip {
            self.text_clip.push(path);
        }
        Ok(())
    }
    fn push_text_clip(&mut self) -> Result<(), Error> {
        let path: Vec<Segment> = self.text_clip.drain(..).flatten().collect();
        self.push_clip(&path, FillRule::NonZero, &Matrix::IDENTITY)
    }
    fn advance(&mut self, face: Face, scalar: char) -> f64 {
        half_em(face, scalar)
    }
    fn fill(&mut self, path: &[Segment], rule: FillRule, m: &Matrix, c: Rgba) -> Result<(), Error> {
        let polys = polygons(path, m);
        self.mark(|p| inside(&polys, rule, p), c);
        Ok(())
    }
    fn stroke(
        &mut self,
        path: &[Segment],
        line: &Line<'_>,
        m: &Matrix,
        c: Rgba,
    ) -> Result<(), Error> {
        let polys = polygons(path, m);
        // The stroke's half width in device units, by the transform's
        // scale along x, at least half a pixel.
        let scale = (m.a * m.a + m.b * m.b).sqrt();
        let half = (line.width * scale / 2.0).max(0.5);
        self.mark(|p| near(&polys, half, p), c);
        Ok(())
    }
    fn push_clip(&mut self, path: &[Segment], rule: FillRule, m: &Matrix) -> Result<(), Error> {
        let polys = polygons(path, m);
        let mask = (0..self.pixels.len())
            .map(|i| inside(&polys, rule, self.centre(i)))
            .collect();
        self.clips.push(mask);
        Ok(())
    }
    fn pop_clip(&mut self) -> Result<(), Error> {
        self.clips.pop().unwrap();
        Ok(())
    }
    fn image(&mut self, image: &Image<'_>, m: &Matrix) -> Result<(), Error> {
        // Each pixel centre back into the unit square, the nearest image
        // pixel there, its row 0 at the top.
        let det = m.a * m.d - m.b * m.c;
        for i in 0..self.pixels.len() {
            let (x, y) = self.centre(i);
            let (dx, dy) = (x - m.e, y - m.f);
            let u = (m.d * dx - m.c * dy) / det;
            let v = (m.a * dy - m.b * dx) / det;
            if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) || self.clipped(i) {
                continue;
            }
            let col = ((u * image.width as f64) as usize).min(image.width - 1);
            let row = ((1.0 - v) * image.height as f64) as usize;
            let at = (row.min(image.height - 1) * image.width + col) * 4;
            let px = &image.rgba[at..at + 4];
            if px[3] >= 128 {
                let c = Rgba {
                    r: f32::from(px[0]) / 255.0,
                    g: f32::from(px[1]) / 255.0,
                    b: f32::from(px[2]) / 255.0,
                    a: f32::from(px[3]) / 255.0,
                };
                let letter = Self::letter(c);
                self.pixels[i] = if px[3] < 255 {
                    letter.to_ascii_uppercase()
                } else {
                    letter
                };
            }
        }
        Ok(())
    }
}

/// The page drawn by the reference painter at one pixel a point.
pub(super) fn picture(
    size: u32,
    content: &str,
    resources: &str,
    extra: &[(u32, &str)],
) -> (String, Missing) {
    let data = page(size, content.as_bytes(), resources, extra);
    let mut painter = Painter::new(size as usize);
    let missing = draw(&data, &mut painter).unwrap();
    assert!(painter.clips.is_empty(), "every clip popped");
    (painter.picture(), missing)
}

/// A picture written as an indented block, one row a line.
pub(super) fn golden(block: &str) -> String {
    block
        .lines()
        .map(str::trim)
        .filter(|row| !row.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------- tests

#[test]
fn rectangles_in_each_device_colour() {
    // Red and green below; CMYK black at the top left (the blue stroke
    // colour set beside it is not the fill's); grey and white squares.
    let (picture, missing) = picture(
        8,
        "1 0 0 rg 0 0 4 4 re f 0 1 0 rg 4 0 4 4 re f 0 0 1 RG 0 0 0 1 k 0 4 4 4 re f \
         0.5 g 4 4 2 2 re f 1 g 6 6 2 2 re f",
        "",
        &[],
    );
    let expected = golden(
        "
        ####..ww
        ####..ww
        ####ww..
        ####ww..
        rrrrgggg
        rrrrgggg
        rrrrgggg
        rrrrgggg
        ",
    );
    assert_eq!(picture, expected);
    assert!(missing.is_none(), "{missing:?}");
}

#[test]
fn the_transform_is_saved_and_restored() {
    // A unit square scaled by two; after Q, one at the top right; then
    // one rotated a quarter turn, scaled by two and moved 3 right, which
    // covers x 1..3, y 0..2.
    let (picture, _) = picture(
        8,
        "q 2 0 0 2 0 0 cm 0 0 1 1 re f Q 7 7 1 1 re f \
         q 1 0 0 1 3 0 cm q 0 2 -2 0 0 0 cm 0 0 1 1 re f Q Q",
        "",
        &[],
    );
    let expected = golden(
        "
        .......#
        ........
        ........
        ........
        ........
        ........
        ###.....
        ###.....
        ",
    );
    assert_eq!(picture, expected);
}

#[test]
fn clips_hold_until_their_state_is_restored() {
    // Red is clipped to the left half's top; blue to the left half; green
    // to nothing.
    let (picture, _) = picture(
        8,
        "q 0 0 4 8 re W n q 0 4 8 4 re W n 1 0 0 rg 0 0 8 8 re f Q \
         0 0 1 rg 0 0 8 2 re f Q 0 1 0 rg 6 0 2 1 re f",
        "",
        &[],
    );
    let expected = golden(
        "
        rrrr....
        rrrr....
        rrrr....
        rrrr....
        ........
        ........
        bbbb....
        bbbb..gg
        ",
    );
    assert_eq!(picture, expected);
}

#[test]
fn even_odd_and_nonzero_differ_on_a_hole() {
    let two = "0 0 8 8 re 2 2 4 4 re";
    let (nonzero, _) = picture(8, &format!("{two} f"), "", &[]);
    let (even_odd, _) = picture(8, &format!("{two} f*"), "", &[]);
    assert_eq!(nonzero, ["########"; 8].join("\n"));
    let expected = golden(
        "
        ########
        ########
        ##....##
        ##....##
        ##....##
        ##....##
        ########
        ########
        ",
    );
    assert_eq!(even_odd, expected);
}

#[test]
fn curves_and_their_shorthands() {
    // v takes the current point for its first control point, y the end
    // for its second.
    let (calls, _) = record(&page(
        16,
        b"0 0 m 16 0 16 16 v f 2 3 m 16 0 16 16 y f",
        "",
        &[],
    ));
    let curve = |path: &Call| match path {
        Call::Fill(segments, ..) => segments[1],
        other => panic!("{other:?}"),
    };
    assert_eq!(
        curve(&calls[0]),
        Segment::Curve(0.0, 0.0, 16.0, 0.0, 16.0, 16.0)
    );
    assert_eq!(
        curve(&calls[1]),
        Segment::Curve(16.0, 0.0, 16.0, 16.0, 16.0, 16.0)
    );
    // A quarter disc drawn by the reference painter.
    let (disc, _) = picture(8, "0 0 m 0 4.4 3.6 8 8 8 c 8 0 l h f", "", &[]);
    let expected = golden(
        "
        .....###
        ...#####
        ..######
        .#######
        .#######
        ########
        ########
        ########
        ",
    );
    assert_eq!(disc, expected);
}

#[test]
fn strokes_carry_width_dash_and_alpha() {
    let (calls, missing) = record(&page(
        8,
        b"2 w [3 1] 0.5 d 0 0 1 RG 1 1 m 7 1 l S /A gs 1 7 m 7 7 l S [] 0 d 1 4 m 7 4 l s",
        "/ExtGState << /A << /LW 3 /CA 0.5 /ca 0.25 /D [[2] 1] >> >>",
        &[],
    ));
    assert!(missing.is_none(), "{missing:?}");
    let blue = Rgba {
        r: 0.0,
        g: 0.0,
        b: 1.0,
        a: 1.0,
    };
    let half = Rgba { a: 0.5, ..blue };
    let line = |x0, y, x1| vec![Segment::Move(x0, y), Segment::Line(x1, y)];
    assert_eq!(
        calls,
        vec![
            Call::Stroke(
                line(1.0, 1.0, 7.0),
                2.0,
                vec![3.0, 1.0],
                Matrix::IDENTITY,
                blue
            ),
            Call::Stroke(line(1.0, 7.0, 7.0), 3.0, vec![2.0], Matrix::IDENTITY, half),
            Call::Stroke(
                vec![
                    Segment::Move(1.0, 4.0),
                    Segment::Line(7.0, 4.0),
                    Segment::Close
                ],
                3.0,
                vec![],
                Matrix::IDENTITY,
                half
            ),
        ]
    );
}

#[test]
fn a_form_draws_under_its_matrix_inside_its_box() {
    // The form fills far past its box, which keeps it to 2x2 of its own
    // space; its matrix scales that to 3x3, drawn at the origin and again
    // moved by (4, 4). It has no resources and inherits the page's, so its
    // `gs` reads the page's /A: half alpha, drawn upper case.
    let (picture, missing) = picture(
        8,
        "/F Do 1 0 0 1 4 4 cm /F Do",
        "/XObject << /F 5 0 R >> /ExtGState << /A << /ca 0.5 >> >>",
        &[(
            5,
            "stream:/Type /XObject /Subtype /Form /BBox [0 0 2 2] /Matrix [1.5 0 0 1.5 0 0]\
             |/A gs 1 0 0 rg 0 0 9 9 re f",
        )],
    );
    let expected = golden(
        "
        ........
        ....RRR.
        ....RRR.
        ....RRR.
        ........
        RRR.....
        RRR.....
        RRR.....
        ",
    );
    assert_eq!(picture, expected);
    assert!(missing.is_none(), "{missing:?}");
}

#[test]
fn forms_within_forms_end_at_their_bound() {
    // A form that draws itself: each level draws one pixel further right,
    // and the bound ends it.
    let (picture, missing) = picture(
        16,
        "/F Do",
        "/XObject << /F 5 0 R >>",
        &[(5, "stream:/Type /XObject /Subtype /Form /BBox [0 0 16 16]|0 0 1 1 re f 1 0 0 1 1 0 cm /F Do")],
    );
    let last = picture.lines().last().unwrap().to_string();
    assert_eq!(
        last,
        format!(
            "{}{}",
            "#".repeat(crate::MAX_FORM_DEPTH),
            ".".repeat(16 - crate::MAX_FORM_DEPTH)
        )
    );
    assert!(missing.contains(Missing::RESOURCE));
}

#[test]
fn what_is_not_drawn_is_reported() {
    for (content, resources, expected) in [
        ("BT /F1 12 Tf (hi) Tj ET", "", Missing::TEXT),
        ("/Im Do", "/XObject << /Im 5 0 R >>", Missing::IMAGE),
        ("/Sh sh", "", Missing::SHADING),
        ("/P cs /Pat scn", "", Missing::COLOUR),
        ("/Pattern cs /Pat scn", "", Missing::SHADING),
        ("1 2 3 xyz", "", Missing::OPERATOR),
        ("1 2 3 m", "", Missing::OPERATOR),
        ("/Nope Do", "", Missing::RESOURCE),
        ("/Nope gs", "", Missing::RESOURCE),
        (
            "/S gs",
            "/ExtGState << /S << /SMask << /S /Alpha >> >> >>",
            Missing::TRANSPARENCY,
        ),
        (
            "/M gs",
            "/ExtGState << /M << /BM /Multiply >> >>",
            Missing::TRANSPARENCY,
        ),
    ] {
        let (_, missing) = record(&page(
            8,
            content.as_bytes(),
            resources,
            &[(5, "stream:/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray /Filter /JPXDecode|x")],
        ));
        assert!(missing.contains(expected), "{content}: {missing:?}");
    }
    // Unknown operators inside BX ... EX are not reported; a normal blend
    // mode and no soft mask are drawn as they are.
    for content in ["BX 1 xyz EX", "/N gs"] {
        let (_, missing) = record(&page(
            8,
            content.as_bytes(),
            "/ExtGState << /N << /BM [/Normal /Multiply] /SMask /None >> >>",
            &[],
        ));
        assert!(missing.is_none(), "{content}: {missing:?}");
    }
}

#[test]
fn inline_image_data_is_read_past() {
    // Data holding `EI` without white space around it, and with it but
    // inside `/L`, is not taken for the end: the image is drawn from its
    // own bytes, then the fill after it.
    let grey = |bytes: &[u8]| -> Vec<u8> { bytes.iter().flat_map(|&b| [b, b, b, 255]).collect() };
    for (content, width, pixels) in [
        (
            &b"BI /W 2 /H 1 /BPC 8 /CS /G ID xEIyz EI 0 0 1 1 re f"[..],
            2,
            grey(b"xE"),
        ),
        (
            &b"BI /W 4 /H 1 /BPC 8 /CS /G /L 4 ID a EI EI 0 0 1 1 re f"[..],
            4,
            grey(b"a EI"),
        ),
        (
            &b"BI /W 1 /H 1 /BPC 8 /CS /G ID \x00\n EI\n0 0 1 1 re f"[..],
            1,
            grey(b"\x00"),
        ),
    ] {
        let (calls, missing) = record(&page(8, content, "", &[]));
        assert!(missing.is_none(), "{missing:?}");
        assert!(
            matches!(&calls[..], [Call::Image(w, 1, rgba, _), Call::Fill(..)] if *w == width && *rgba == pixels),
            "{}: {calls:?}",
            String::from_utf8_lossy(content)
        );
    }
}

#[test]
fn contents_arrays_join_at_token_boundaries() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .obj(
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 8 8] /Contents [4 0 R 5 0 R] >>",
        )
        .stream(4, "", b"0 0 4")
        .stream(5, "", b"4 re f");
    pdf.table("<< /Size 6 /Root 1 0 R >>", 0);
    let (calls, missing) = record(&pdf.out);
    assert!(missing.is_none());
    assert!(matches!(&calls[..], [Call::Fill(path, ..)] if path.len() == 5));
}

#[test]
fn the_state_stack_is_bounded_and_unwound() {
    let deep = "q 0 0 8 8 re W n ".repeat(crate::MAX_GSTATE + 3);
    let (calls, missing) = record(&page(8, deep.as_bytes(), "", &[]));
    assert!(missing.contains(Missing::BOUND));
    assert!(balanced(&calls));
    // Every clip pushed is popped, past the bound and at the page's end.
    let pushes = calls.iter().filter(|c| matches!(c, Call::Push(..))).count();
    assert_eq!(pushes, crate::MAX_GSTATE + 3);
    // A Q with no q is ignored.
    let (calls, missing) = record(&page(8, b"Q Q 0 0 1 1 re f", "", &[]));
    assert!(missing.is_none());
    assert_eq!(calls.len(), 1);
    // Too many operands lose the operator.
    let many = format!("{} m 0 0 1 1 re f", "1 ".repeat(crate::MAX_OPERANDS + 1));
    let (calls, missing) = record(&page(8, many.as_bytes(), "", &[]));
    assert!(missing.contains(Missing::BOUND));
    assert_eq!(calls.len(), 1);
}

/// A content stream using every operator this increment reads.
const RICH: &str = "q 1 0 0 1 2 2 cm 0.5 w 1 J 1 j 4 M [1 2] 0 d /G gs \
    0 0 m 4 0 l 4 4 4 8 0 8 c 0 4 2 2 v 1 1 2 2 y h S \
    1 0 0 rg 0 0 2 2 re f* 0 g 0 0 1 RG 0 0 0 1 K B b B* b* \
    q 0 0 4 4 re W* n /DeviceRGB cs 0 1 0 sc 1 1 2 2 re F Q \
    /F Do BT /F1 9 Tf 1 2 Td (x) Tj [(a) 2 (b)] TJ ET \
    BI /W 1 /H 1 /CS /G /BPC 8 ID z EI BI /W 1 /H 1 /L 1 ID y EI /MC BMC EMC Q";

#[test]
fn every_prefix_and_mutation_ends_balanced() {
    let resources = "/ExtGState << /G << /LW 2 /CA 0.5 >> >> /XObject << /F 5 0 R >>";
    let extra = [(
        5,
        "stream:/Type /XObject /Subtype /Form /BBox [0 0 4 4]|0 0 1 1 re f /F Do",
    )];
    let (calls, missing) = record(&page(8, RICH.as_bytes(), resources, &extra));
    assert!(balanced(&calls));
    assert!(missing.contains(Missing::TEXT) && missing.contains(Missing::IMAGE));
    for end in 0..RICH.len() {
        let (calls, _) = record(&page(8, &RICH.as_bytes()[..end], resources, &extra));
        assert!(balanced(&calls), "prefix {end}");
    }
    let mut seed = 0x2545_f491u64;
    for _ in 0..2000 {
        let mut bytes = RICH.as_bytes().to_vec();
        for _ in 0..3 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let at = (seed % bytes.len() as u64) as usize;
            let table = b"()[]<>{}/% \n0123456789.-qQWnfSBIDE#";
            bytes[at] = table[(seed >> 32) as usize % table.len()];
        }
        let mut recorder = Recorder::default();
        // Whatever ends it, every clip pushed is popped.
        let _ = draw(&page(8, &bytes, resources, &extra), &mut recorder);
        assert!(balanced(&recorder.calls));
    }
}

#[test]
fn budget_and_work_refuse_a_page_by_name() {
    let resources = "/ExtGState << /G << /LW 2 >> >> /XObject << /F 5 0 R >>";
    let extra = [(
        5,
        "stream:/Type /XObject /Subtype /Form /BBox [0 0 4 4]|0 0 1 1 re f",
    )];
    let data = page(8, RICH.as_bytes(), resources, &extra);
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    // Budget: every amount short of what the page needs is refused as
    // resources, with every clip popped.
    let mut bytes = 1;
    loop {
        let Ok(budget) = Budget::new(bytes) else {
            bytes += 1;
            continue;
        };
        let mut recorder = Recorder::default();
        match doc.draw_page(&page, &mut recorder, &budget, 1 << 20, &mut effort(&cancel)) {
            Ok(_) => break,
            Err(e) => {
                assert_eq!(e, Error::Resources, "at {bytes}");
                assert!(balanced(&recorder.calls), "at {bytes}");
            }
        }
        bytes += 1;
    }
    // Work: likewise.
    let mut work = 0;
    loop {
        let mut recorder = Recorder::default();
        let mut effort = Effort::new(work, &cancel);
        match doc.draw_page(&page, &mut recorder, &scratch(), 1 << 20, &mut effort) {
            Ok(_) => break,
            Err(e) => {
                assert_eq!(e, Error::Work, "at {work}");
                assert!(balanced(&recorder.calls), "at {work}");
            }
        }
        work += 1;
    }
    let cancelled = AtomicBool::new(true);
    let mut recorder = Recorder::default();
    assert_eq!(
        doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(1 << 32, &cancelled)
        ),
        Err(Error::Cancelled)
    );
}

/// A device that refuses its `fail`th call (counting from zero) with
/// `Error::Resources`, recording the calls it took.
struct Refusing {
    inner: Recorder,
    fail: usize,
    seen: usize,
}

impl Refusing {
    fn turn(&mut self) -> Result<(), Error> {
        self.seen += 1;
        if self.seen - 1 == self.fail {
            return Err(Error::Resources);
        }
        Ok(())
    }
}

impl Device for Refusing {
    fn shade(&mut self, area: Area<'_>, shading: &Shading<'_>) -> Result<(), Error> {
        self.turn()?;
        self.inner.shade(area, shading)
    }
    fn begin_group(&mut self, bbox: Option<[f64; 4]>, m: &Matrix, alpha: f32) -> Result<(), Error> {
        self.turn()?;
        self.inner.begin_group(bbox, m, alpha)
    }
    fn end_group(&mut self) -> Result<(), Error> {
        self.turn()?;
        self.inner.end_group()
    }
    fn push_text_clip(&mut self) -> Result<(), Error> {
        self.turn()?;
        self.inner.push_text_clip()
    }
    fn glyph(&mut self, glyph: &Glyph<'_>) -> Result<(), Error> {
        self.turn()?;
        self.inner.glyph(glyph)
    }
    fn advance(&mut self, face: Face, scalar: char) -> f64 {
        self.inner.advance(face, scalar)
    }
    fn fill(&mut self, path: &[Segment], rule: FillRule, m: &Matrix, c: Rgba) -> Result<(), Error> {
        self.turn()?;
        self.inner.fill(path, rule, m, c)
    }
    fn stroke(
        &mut self,
        path: &[Segment],
        line: &Line<'_>,
        m: &Matrix,
        c: Rgba,
    ) -> Result<(), Error> {
        self.turn()?;
        self.inner.stroke(path, line, m, c)
    }
    fn push_clip(&mut self, path: &[Segment], rule: FillRule, m: &Matrix) -> Result<(), Error> {
        self.turn()?;
        self.inner.push_clip(path, rule, m)
    }
    fn pop_clip(&mut self) -> Result<(), Error> {
        self.turn()?;
        self.inner.pop_clip()
    }
    fn image(&mut self, image: &Image<'_>, m: &Matrix) -> Result<(), Error> {
        self.turn()?;
        self.inner.image(image, m)
    }
}

#[test]
fn a_device_error_stops_the_page_and_its_clips_are_popped() {
    let resources = "/XObject << /F 5 0 R >>";
    let extra = [(
        5,
        "stream:/Type /XObject /Subtype /Form /BBox [0 0 4 4]|q 0 0 2 2 re W n 0 0 1 1 re f Q",
    )];
    let content = b"q 0 0 8 8 re W n /F Do 0 0 1 1 re f 0 0 m 1 1 l S q 0 0 4 4 re W n Q Q";
    let data = page(8, content, resources, &extra);
    let (all, _) = record(&data);
    for (fail, call) in all.iter().enumerate() {
        let mut device = Refusing {
            inner: Recorder::default(),
            fail,
            seen: 0,
        };
        assert_eq!(
            draw(&data, &mut device),
            Err(Error::Resources),
            "call {fail}"
        );
        // A refused paint or push leaves every clip popped. A refused pop
        // leaves its state and its count as they were, and the page's
        // unwinding pops it again, so every clip pushed is popped once.
        assert!(
            balanced(&device.inner.calls),
            "call {fail} ({:?}): {:?}",
            call,
            device.inner.calls
        );
    }
}

#[test]
fn a_form_restores_no_state_it_did_not_save() {
    // The form's unmatched Q's restore nothing of the page's: its fill is
    // held to its box and the page's clip, and the page's fill after it
    // to the page's clip still.
    let (picture, _) = picture(
        8,
        "q 0 0 4 4 re W n /F Do 0 0 8 1 re f Q",
        "/XObject << /F 5 0 R >>",
        &[(
            5,
            "stream:/Type /XObject /Subtype /Form /BBox [0 0 6 2]|Q Q 1 0 0 rg 0 0 8 8 re f",
        )],
    );
    let expected = golden(
        "
        ........
        ........
        ........
        ........
        ........
        ........
        rrrr....
        ####....
        ",
    );
    assert_eq!(picture, expected);
}

#[test]
fn a_form_leaves_no_path_or_clip_behind() {
    let (calls, _) = record(&page(
        8,
        b"/F Do 0 0 2 2 re f",
        "/XObject << /F 5 0 R >>",
        &[(
            5,
            "stream:/Type /XObject /Subtype /Form /BBox [0 0 8 8]|0 0 8 8 re W 0 0 1 1 re",
        )],
    ));
    let rect = |w: f64| {
        vec![
            Segment::Move(0.0, 0.0),
            Segment::Line(w, 0.0),
            Segment::Line(w, w),
            Segment::Line(0.0, w),
            Segment::Close,
        ]
    };
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(matches!(&calls[0], Call::Push(path, ..) if *path == rect(8.0)));
    assert_eq!(calls[1], Call::Pop);
    assert!(matches!(&calls[2], Call::Fill(path, ..) if *path == rect(2.0)));
}

#[test]
fn a_clip_takes_effect_after_its_paint() {
    let (calls, _) = record(&page(8, b"0 0 4 4 re W f 0 0 8 8 re f", "", &[]));
    assert!(matches!(
        &calls[..],
        [Call::Fill(..), Call::Push(..), Call::Fill(..), Call::Pop]
    ));
}

#[test]
fn subpaths_close_once_and_start_again_after() {
    let (calls, _) = record(&page(8, b"0 0 2 2 re h b 0 0 m 1 0 l h 2 2 l S", "", &[]));
    let path = |call: &Call| match call {
        Call::Fill(p, ..) | Call::Stroke(p, ..) => p.clone(),
        other => panic!("{other:?}"),
    };
    // `re` closed, `h` and `b` do nothing more.
    assert_eq!(
        path(&calls[0])
            .iter()
            .filter(|s| **s == Segment::Close)
            .count(),
        1
    );
    assert_eq!(path(&calls[0]), path(&calls[1]));
    // A line after `h` starts a new subpath at the closed one's start.
    assert_eq!(
        path(&calls[2]),
        vec![
            Segment::Move(0.0, 0.0),
            Segment::Line(1.0, 0.0),
            Segment::Close,
            Segment::Move(0.0, 0.0),
            Segment::Line(2.0, 2.0),
        ]
    );
}

#[test]
fn caps_joins_miters_and_phases_reach_the_device() {
    let mut recorder = Recorder::default();
    let data = page(
        8,
        b"1 J 2 j 5 M [1 1] 3 d 0 0 m 1 1 l S /L gs 0 0 m 1 1 l S 0 J 0 j 0.5 M 0 0 m 1 1 l S",
        "/ExtGState << /L << /LC 2 /LJ 1 /ML 7 /D [[2 1] 4] >> >>",
        &[],
    );
    draw(&data, &mut recorder).unwrap();
    assert_eq!(
        recorder.lines,
        vec![
            (LineCap::Round, LineJoin::Bevel, 5.0, 3.0),
            (LineCap::Square, LineJoin::Round, 7.0, 4.0),
            // A miter limit below one is one.
            (LineCap::Butt, LineJoin::Miter, 1.0, 4.0),
        ]
    );
}

/// A device that sets the cancel flag at its first fill.
struct Cancelling<'c> {
    inner: Recorder,
    cancel: &'c AtomicBool,
}

impl Device for Cancelling<'_> {
    fn shade(&mut self, area: Area<'_>, shading: &Shading<'_>) -> Result<(), Error> {
        self.inner.shade(area, shading)
    }
    fn begin_group(&mut self, bbox: Option<[f64; 4]>, m: &Matrix, alpha: f32) -> Result<(), Error> {
        self.inner.begin_group(bbox, m, alpha)
    }
    fn end_group(&mut self) -> Result<(), Error> {
        self.inner.end_group()
    }
    fn push_text_clip(&mut self) -> Result<(), Error> {
        self.inner.push_text_clip()
    }
    fn glyph(&mut self, glyph: &Glyph<'_>) -> Result<(), Error> {
        self.inner.glyph(glyph)
    }
    fn advance(&mut self, face: Face, scalar: char) -> f64 {
        self.inner.advance(face, scalar)
    }
    fn fill(&mut self, path: &[Segment], rule: FillRule, m: &Matrix, c: Rgba) -> Result<(), Error> {
        self.cancel
            .store(true, core::sync::atomic::Ordering::Relaxed);
        self.inner.fill(path, rule, m, c)
    }
    fn stroke(
        &mut self,
        path: &[Segment],
        line: &Line<'_>,
        m: &Matrix,
        c: Rgba,
    ) -> Result<(), Error> {
        self.inner.stroke(path, line, m, c)
    }
    fn push_clip(&mut self, path: &[Segment], rule: FillRule, m: &Matrix) -> Result<(), Error> {
        self.inner.push_clip(path, rule, m)
    }
    fn pop_clip(&mut self) -> Result<(), Error> {
        self.inner.pop_clip()
    }
    fn image(&mut self, image: &Image<'_>, m: &Matrix) -> Result<(), Error> {
        self.inner.image(image, m)
    }
}

#[test]
fn cancel_mid_page_pops_every_clip() {
    let mut content = String::from("q 0 0 8 8 re W n q 0 0 4 4 re W n 0 0 1 1 re f ");
    content += &"0 0 1 1 re f ".repeat(100);
    content += "BI /W 1 /H 1 ID x EI Q Q";
    let data = page(8, content.as_bytes(), "", &[]);
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut device = Cancelling {
        inner: Recorder::default(),
        cancel: &cancel,
    };
    let result = doc.draw_page(
        &page,
        &mut device,
        &scratch(),
        1 << 20,
        &mut effort(&cancel),
    );
    assert_eq!(result, Err(Error::Cancelled));
    assert!(balanced(&device.inner.calls));
    assert_eq!(
        device
            .inner
            .calls
            .iter()
            .filter(|c| matches!(c, Call::Fill(..)))
            .count(),
        1
    );
}

#[test]
fn nesting_and_syntax_lose_one_operator_only() {
    let deep = format!("{}1 2 m 0 0 1 1 re f", "[".repeat(crate::MAX_NESTING + 6));
    let (calls, missing) = record(&page(8, deep.as_bytes(), "", &[]));
    assert!(missing.contains(Missing::BOUND));
    assert_eq!(calls.len(), 1);
    for broken in ["1 ] 2 m", "<< 1 ] m", "{ 1 2 m", "[1 2 m] 3 m"] {
        let (calls, missing) = record(&page(
            8,
            format!("{broken} 0 0 1 1 re f").as_bytes(),
            "",
            &[],
        ));
        assert!(missing.contains(Missing::OPERATOR), "{broken}");
        assert_eq!(calls.len(), 1, "{broken}");
    }
}

#[test]
fn a_form_without_a_box_is_drawn_unclipped_and_reads_its_own_resources() {
    let (calls, missing) = record(&page(
        8,
        b"/F Do",
        "/XObject << /F 5 0 R >>",
        &[(5, "stream:/Type /XObject /Subtype /Form /Resources << /ExtGState << /H << /ca 0.5 >> >> >>|/H gs 0 0 1 1 re f")],
    ));
    assert!(missing.contains(Missing::RESOURCE));
    assert!(
        matches!(&calls[..], [Call::Fill(_, _, _, c)] if c.a == 0.5),
        "{calls:?}"
    );
}

#[test]
fn a_comment_ends_with_its_contents_part() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .obj(
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 8 8] /Contents [4 0 R 5 0 R] >>",
        )
        .stream(4, "", b"0 0 1 1 re f % a comment")
        .stream(5, "", b"0 0 2 2 re f");
    pdf.table("<< /Size 6 /Root 1 0 R >>", 0);
    let (calls, _) = record(&pdf.out);
    assert_eq!(calls.len(), 2);
}

#[test]
fn a_dash_set_again_and_again_keeps_one_dash() {
    // Twenty thousand dashes at one depth fit a budget that could not
    // hold them all.
    let content = format!("{}0 0 m 1 1 l S", "[1 2 3] 0 d ".repeat(20_000));
    let data = page(8, content.as_bytes(), "", &[]);
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let budget = Budget::new(400 << 10).unwrap();
    let mut recorder = Recorder::default();
    doc.draw_page(&page, &mut recorder, &budget, 1 << 20, &mut effort(&cancel))
        .unwrap();
    assert!(
        matches!(&recorder.calls[..], [Call::Stroke(_, _, dash, ..)] if *dash == vec![1.0, 2.0, 3.0])
    );
}

#[test]
fn groups_and_indirect_blend_modes_are_read() {
    let (_, missing) = record(&page(
        8,
        b"/F Do /B gs",
        "/XObject << /F 5 0 R >> /ExtGState << /B << /BM [6 0 R] >> >>",
        &[
            (5, "stream:/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Group << /S /Transparency >>|"),
            (6, "/Normal"),
        ],
    ));
    assert_eq!(missing, Missing::NONE);
    let (_, missing) = record(&page(
        8,
        b"/B gs",
        "/ExtGState << /B << /BM [6 0 R] >> >>",
        &[(6, "/Normal")],
    ));
    assert!(missing.is_none());
}

#[test]
fn text_operands_are_checked() {
    for (content, text) in [
        ("BT (x) Tj ET", true),
        ("BT [(x) 2 (y)] TJ ET", true),
        ("BT 1 2 (x) \" ET", true),
        ("BT 1 Tj ET", false),
        ("BT (x) 1 Tj ET", false),
        ("BT (x) TJ ET", false),
    ] {
        let (_, missing) = record(&page(8, content.as_bytes(), "", &[]));
        assert_eq!(missing.contains(Missing::TEXT), text, "{content}");
        assert_eq!(missing.contains(Missing::OPERATOR), !text, "{content}");
    }
}

#[test]
fn white_space_after_a_length_that_misses_is_paid_for() {
    // `/L` lands in a long run of white space that ends in no `EI`; the
    // search from the start then finds the real one. Both scans are paid.
    let content = format!(
        "BI /W 1 /H 1 /L 1 ID z{}Q EI 0 0 1 1 re f",
        " ".repeat(100_000)
    );
    let data = page(8, content.as_bytes(), "", &[]);
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut recorder = Recorder::default();
    // Decoding the stream charges its 100 000 bytes; the two scans charge
    // as much again each.
    let mut short = Effort::new(250_000, &cancel);
    assert_eq!(
        doc.draw_page(&page, &mut recorder, &scratch(), 1 << 20, &mut short),
        Err(Error::Work)
    );
    let mut recorder = Recorder::default();
    doc.draw_page(
        &page,
        &mut recorder,
        &scratch(),
        1 << 20,
        &mut effort(&cancel),
    )
    .unwrap();
    assert_eq!(recorder.calls.len(), 1);
}

#[test]
fn work_short_of_a_length_never_takes_an_ei_inside_the_data() {
    // The data holds ` EI ` and operators after it; `/L` passes over them
    // to the real `EI`. However little work there is, the operators inside
    // the data are never played.
    let inside = format!("a EI 0 0 9 9 re f {}", "b".repeat(200));
    let content = format!(
        "BI /W 1 /H 1 /L {} ID {inside} EI 0 0 1 1 re f",
        inside.len()
    );
    let data = page(8, content.as_bytes(), "", &[]);
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    for work in 0..400 {
        let mut recorder = Recorder::default();
        let mut effort = Effort::new(work, &cancel);
        let result = doc.draw_page(&page, &mut recorder, &scratch(), 1 << 20, &mut effort);
        for call in &recorder.calls {
            assert!(
                matches!(call, Call::Fill(path, ..) if path.contains(&Segment::Line(1.0, 1.0))),
                "work {work}: {call:?}"
            );
        }
        if result.is_ok() {
            assert_eq!(recorder.calls.len(), 1, "work {work}");
        }
    }
}

#[test]
fn broken_operands_before_bi_or_ex_leave_them_their_effect() {
    // The inline image is still read past, so its data is not operators;
    // EX still ends its section, so an unknown operator after it counts.
    let (calls, missing) = record(&page(
        8,
        b"1 ] BI /W 1 /H 1 ID 0 0 9 9 re f EI 0 0 1 1 re f",
        "",
        &[],
    ));
    assert!(missing.contains(Missing::IMAGE) && missing.contains(Missing::OPERATOR));
    assert!(
        matches!(&calls[..], [Call::Fill(path, ..)] if path.contains(&Segment::Line(1.0, 1.0)))
    );
    let (_, missing) = record(&page(8, b"BX 1 ] EX xyz", "", &[]));
    assert!(missing.contains(Missing::OPERATOR));
    let (_, missing) = record(&page(8, b"BX xyz EX", "", &[]));
    assert!(missing.is_none());
}

/// Refuses each of the page's device calls in turn: each refusal stops
/// the page with every clip it pushed popped.
pub(super) fn every_refusal_leaves_clips_balanced(data: &[u8]) {
    let (all, _) = record(data);
    for (fail, call) in all.iter().enumerate() {
        let mut device = Refusing {
            inner: Recorder::default(),
            fail,
            seen: 0,
        };
        assert_eq!(
            draw(data, &mut device),
            Err(Error::Resources),
            "call {fail}"
        );
        assert!(
            balanced(&device.inner.calls),
            "call {fail} ({:?}): {:?}",
            call,
            device.inner.calls
        );
    }
}

/// A page of `content` whose `/Annots` are `annots`, with further objects
/// from 5 on (`stream:dict|data` for a stream).
fn annotated(content: &[u8], annots: &str, extra: &[(u32, &str)]) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .obj(
            3,
            &format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << >> \
                 /Contents 4 0 R /Annots [{annots}] >>"
            ),
        )
        .stream(4, "", content);
    for (num, body) in extra {
        if let Some(rest) = body.strip_prefix("stream:") {
            let (dict, data) = rest.split_once('|').unwrap();
            pdf.stream(*num, dict, data.as_bytes());
        } else {
            pdf.obj(*num, body);
        }
    }
    pdf.table("<< /Size 40 /Root 1 0 R >>", 0);
    pdf.out
}

fn fills(calls: &[Call]) -> Vec<(Matrix, Rgba)> {
    calls
        .iter()
        .filter_map(|c| match c {
            Call::Fill(_, _, m, colour) => Some((*m, *colour)),
            _ => None,
        })
        .collect()
}

const BLACK_FILL: Rgba = Rgba {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 1.0,
};

#[test]
fn an_annotation_draws_its_appearance_onto_its_rectangle() {
    let square = "stream:/Type /XObject /Subtype /Form /BBox [0 0 10 10]|0 0 10 10 re f";
    let data = annotated(
        b"1 0 0 rg 0 0 1 1 re W n",
        "<< /Subtype /Square /Rect [40 40 20 20] /AP << /N 5 0 R >> >>",
        &[(5, square)],
    );
    let (calls, missing) = record(&data);
    assert_eq!(missing, Missing::NONE);
    // Scaled by two onto the rectangle (its corners put in order), in a
    // fresh state: black, the content's clip popped before it.
    let scaled = Matrix {
        a: 2.0,
        b: 0.0,
        c: 0.0,
        d: 2.0,
        e: 20.0,
        f: 20.0,
    };
    assert_eq!(fills(&calls), [(scaled, BLACK_FILL)]);
    let pop = calls.iter().position(|c| matches!(c, Call::Pop)).unwrap();
    let fill = calls
        .iter()
        .position(|c| matches!(c, Call::Fill(..)))
        .unwrap();
    assert!(pop < fill);
    assert!(balanced(&calls));
    // An appearance's own matrix: its box turned, then mapped.
    let turned = "stream:/Type /XObject /Subtype /Form /BBox [0 0 10 20] /Matrix [0 1 -1 0 0 0]|0 0 1 1 re f";
    let data = annotated(
        b"",
        "<< /Subtype /Stamp /Rect [0 0 20 10] /AP << /N 5 0 R >> >>",
        &[(5, turned)],
    );
    let (calls, _) = record(&data);
    let m = Matrix {
        a: 0.0,
        b: 1.0,
        c: -1.0,
        d: 0.0,
        e: 20.0,
        f: 0.0,
    };
    assert_eq!(fills(&calls), [(m, BLACK_FILL)]);
}

#[test]
fn appearance_states_and_flags_choose_what_is_drawn() {
    let on = "stream:/Type /XObject /Subtype /Form /BBox [0 0 1 1]|0 0 1 1 re f";
    let off = "stream:/Type /XObject /Subtype /Form /BBox [0 0 1 1]|0 1 0 rg 0 0 1 1 re f";
    let extra = [(5, on), (6, off)];
    let count = |annot: &str| {
        let data = annotated(b"", annot, &extra);
        let (calls, missing) = record(&data);
        (fills(&calls).len(), missing)
    };
    // /AS picks among states.
    let data = annotated(
        b"",
        "<< /Subtype /Widget /Rect [0 0 1 1] /AS /Off /AP << /N << /On 5 0 R /Off 6 0 R >> >> >>",
        &extra,
    );
    let (calls, _) = record(&data);
    let green = Rgba {
        r: 0.0,
        g: 1.0,
        b: 0.0,
        a: 1.0,
    };
    assert_eq!(fills(&calls)[0].1, green);
    // Hidden and NoView are not drawn; Invisible hides only an unknown
    // type; a Popup is the viewer's.
    for (annot, drawn) in [
        (
            "<< /Subtype /Square /F 2 /Rect [0 0 1 1] /AP << /N 5 0 R >> >>",
            0,
        ),
        (
            "<< /Subtype /Square /F 32 /Rect [0 0 1 1] /AP << /N 5 0 R >> >>",
            0,
        ),
        (
            "<< /Subtype /Unknown /F 1 /Rect [0 0 1 1] /AP << /N 5 0 R >> >>",
            0,
        ),
        (
            "<< /Subtype /Square /F 1 /Rect [0 0 1 1] /AP << /N 5 0 R >> >>",
            1,
        ),
        (
            "<< /Subtype /Popup /Rect [0 0 1 1] /AP << /N 5 0 R >> >>",
            0,
        ),
        (
            "<< /Subtype /Square /F 4 /Rect [0 0 1 1] /AP << /N 5 0 R >> >>",
            1,
        ),
    ] {
        assert_eq!(count(annot), (drawn, Missing::NONE), "{annot}");
    }
    // An annotation shown with nothing to draw is reported; a Link is an
    // area; a box of no area maps nowhere.
    assert_eq!(
        count("<< /Subtype /Highlight /Rect [0 0 1 1] >>"),
        (0, Missing::ANNOTATION)
    );
    assert_eq!(
        count("<< /Subtype /Link /Rect [0 0 1 1] >>"),
        (0, Missing::NONE)
    );
    assert_eq!(
        count("<< /Subtype /Widget /Rect [0 0 1 1] /AS /Gone /AP << /N << /On 5 0 R >> >> >>"),
        (0, Missing::ANNOTATION)
    );
    let flat = [(
        5,
        "stream:/Type /XObject /Subtype /Form /BBox [0 0 0 10]|0 0 1 1 re f",
    )];
    let data = annotated(
        b"",
        "<< /Subtype /Square /Rect [0 0 1 1] /AP << /N 5 0 R >> >>",
        &flat,
    );
    let (calls, missing) = record(&data);
    assert_eq!((fills(&calls).len(), missing), (0, Missing::NONE));
}

#[test]
fn annotations_hold_refusals_budget_and_work() {
    let square =
        "stream:/Type /XObject /Subtype /Form /BBox [0 0 10 10]|q 0 0 5 5 re W n 0 0 10 10 re f Q";
    let data = annotated(
        b"0 0 1 1 re W n 0 0 1 1 re f",
        "<< /Subtype /Square /Rect [0 0 20 20] /AP << /N 5 0 R >> >> 6 0 R",
        &[
            (5, square),
            (
                6,
                "<< /Subtype /Widget /Rect [0 0 9 9] /AS /On /AP << /N << /On 5 0 R >> >> >>",
            ),
        ],
    );
    every_refusal_leaves_clips_balanced(&data);
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut drawn = false;
    for bytes in 1..1 << 16 {
        let Ok(budget) = Budget::new(bytes) else {
            continue;
        };
        let mut recorder = Recorder::default();
        match doc.draw_page(&page, &mut recorder, &budget, 1 << 20, &mut effort(&cancel)) {
            Ok(_) => {
                assert_eq!(fills(&recorder.calls).len(), 3);
                drawn = true;
                break;
            }
            Err(e) => assert_eq!(e, Error::Resources, "at {bytes}"),
        }
        assert!(balanced(&recorder.calls), "at {bytes}");
    }
    assert!(drawn);
    let mut done = false;
    for work in 0..100_000u64 {
        let mut recorder = Recorder::default();
        match doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(work, &cancel),
        ) {
            Ok(_) => {
                done = true;
                break;
            }
            Err(e) => assert_eq!(e, Error::Work, "at {work}"),
        }
        assert!(balanced(&recorder.calls), "at {work}");
    }
    assert!(done);
}

#[test]
fn annotations_map_only_where_both_boxes_have_finite_area() {
    let count = |annot: &str, appearance: &str| {
        let stream = format!("stream:/Type /XObject /Subtype /Form {appearance}|0 0 1 1 re f");
        let data = annotated(b"", annot, &[(5, &stream)]);
        let (calls, missing) = record(&data);
        (fills(&calls).len(), missing)
    };
    let square = |rect: &str| format!("<< /Subtype /Square /Rect [{rect}] /AP << /N 5 0 R >> >>");
    let huge = format!("{}.0", "9".repeat(400));
    let big = format!("1{}.0", "0".repeat(300));
    let small = format!("0.{}1", "0".repeat(150));
    for (annot, appearance) in [
        // A box spanning past binary64.
        (square("0 0 1 1"), format!("/BBox [-{huge} 0 {huge} 10]")),
        // A rectangle of no area.
        (square("10 20 10 40"), "/BBox [0 0 1 1]".to_string()),
        // A mapping that overflows once the form's own matrix is applied.
        (
            square(&format!("0 0 {big} 1")),
            format!("/BBox [0 0 {small} 1] /Matrix [{big} 0 0 1 0 0]"),
        ),
    ] {
        assert_eq!(
            count(&annot, &appearance),
            (0, Missing::NONE),
            "{annot} {appearance}"
        );
    }
    // An appearance with no box is a gap.
    assert_eq!(count(&square("0 0 1 1"), ""), (0, Missing::ANNOTATION));
}

#[test]
fn annotation_types_states_and_resources() {
    let count = |annot: &str, extra: &[(u32, &str)]| {
        let data = annotated(b"", annot, extra);
        let (calls, missing) = record(&data);
        (fills(&calls), missing)
    };
    let plain = [(
        5,
        "stream:/Type /XObject /Subtype /Form /BBox [0 0 1 1]|0 0 1 1 re f",
    )];
    // A Link with an appearance, and a type not defined, are drawn.
    for subtype in ["Link", "Unknown"] {
        let annot = format!("<< /Subtype /{subtype} /Rect [0 0 1 1] /AP << /N 5 0 R >> >>");
        assert_eq!(count(&annot, &plain).0.len(), 1, "{subtype}");
    }
    // A state dictionary with no /AS names none.
    let annot = "<< /Subtype /Widget /Rect [0 0 1 1] /AP << /N << /On 5 0 R >> >> >>";
    assert_eq!(count(annot, &plain), (vec![], Missing::ANNOTATION));
    // An appearance's own resources, else the page's (none here).
    let own = [(
        5,
        "stream:/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Resources << /ExtGState << /G << /ca 0.5 >> >> >>|/G gs 0 0 1 1 re f",
    )];
    let annot = "<< /Subtype /Square /Rect [0 0 1 1] /AP << /N 5 0 R >> >>";
    let (drawn, missing) = count(annot, &own);
    assert_eq!((drawn[0].1.a, missing), (0.5, Missing::NONE));
    // An appearance leaves nothing to the next: each starts black.
    let red = [(
        5,
        "stream:/Type /XObject /Subtype /Form /BBox [0 0 1 1]|1 0 0 rg 0 0 1 1 re W n 0 0 1 1 re f",
    )];
    let two = "<< /Subtype /Square /Rect [0 0 1 1] /AP << /N 5 0 R >> >> \
               << /Subtype /Square /Rect [0 0 1 1] /AP << /N 6 0 R >> >>";
    let mut extra = red.to_vec();
    extra.push((
        6,
        "stream:/Type /XObject /Subtype /Form /BBox [0 0 1 1]|0 0 1 1 re f",
    ));
    let data = annotated(b"", two, &extra);
    let (calls, missing) = record(&data);
    assert_eq!(missing, Missing::NONE);
    assert_eq!(fills(&calls)[1].1, BLACK_FILL);
    // The first's box clip and its own are both popped before the second
    // fills.
    let mut depth = 0i32;
    let mut at_fills = Vec::new();
    for call in &calls {
        match call {
            Call::Push(..) => depth += 1,
            Call::Pop => depth -= 1,
            Call::Fill(..) => at_fills.push(depth),
            _ => {}
        }
    }
    assert_eq!(at_fills, [2, 1]);
    assert!(balanced(&calls));
}

fn groups(calls: &[Call]) -> Vec<(Option<[f64; 4]>, Matrix, f32)> {
    calls
        .iter()
        .filter_map(|c| match c {
            Call::Group(bbox, m, alpha) => Some((*bbox, *m, *alpha)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_transparency_group_is_one_layer_at_the_current_alpha() {
    let resources = "/XObject << /F 5 0 R >> /ExtGState << /H << /ca 0.5 >> >>";
    let form = "stream:/Type /XObject /Subtype /Form /BBox [0 0 4 4] /Matrix [2 0 0 2 1 1] \
                /Group << /S /Transparency >>|0 0 1 1 re f";
    let (calls, missing) = record(&page(
        8,
        b"/H gs /F Do 0 0 1 1 re f",
        resources,
        &[(5, form)],
    ));
    assert_eq!(missing, Missing::NONE);
    let scaled = Matrix {
        a: 2.0,
        b: 0.0,
        c: 0.0,
        d: 2.0,
        e: 1.0,
        f: 1.0,
    };
    assert_eq!(groups(&calls), [(Some([0.0, 0.0, 4.0, 4.0]), scaled, 0.5)]);
    // Inside, full opacity; outside, the state's alpha again.
    let alphas: Vec<f32> = calls
        .iter()
        .filter_map(|c| match c {
            Call::Fill(_, _, _, colour) => Some(colour.a),
            _ => None,
        })
        .collect();
    assert_eq!(alphas, [1.0, 0.5]);
    // The group opens before its box clip and ends after it is popped.
    let kinds: Vec<&str> = calls
        .iter()
        .map(|c| match c {
            Call::Group(..) => "group",
            Call::EndGroup => "end",
            Call::Push(..) => "push",
            Call::Pop => "pop",
            _ => "paint",
        })
        .collect();
    assert_eq!(kinds, ["group", "push", "paint", "pop", "end", "paint"]);
    // Not a transparency group: no layer. A knockout group: a plain one,
    // reported.
    let plain = "stream:/Type /XObject /Subtype /Form /BBox [0 0 4 4] /Group << /S /Other >>|";
    let (calls, _) = record(&page(8, b"/F Do", resources, &[(5, plain)]));
    assert!(groups(&calls).is_empty());
    let knockout = "stream:/Type /XObject /Subtype /Form /BBox [0 0 4 4] /Group << /S /Transparency /K true >>|";
    let (calls, missing) = record(&page(8, b"/F Do", resources, &[(5, knockout)]));
    assert_eq!((groups(&calls).len(), missing), (1, Missing::TRANSPARENCY));
}

#[test]
fn groups_past_their_bound_play_into_their_parent() {
    // Each form a group drawing the next, six deep.
    let mut extra = Vec::new();
    for i in 0..6u32 {
        let next = if i < 5 {
            format!("/F{} Do", i + 1)
        } else {
            "0 0 1 1 re f".to_string()
        };
        extra.push((
            10 + i,
            format!(
                "stream:/Type /XObject /Subtype /Form /BBox [0 0 4 4] /Group << /S /Transparency >> \
                 /Resources << /XObject << /F{} {} 0 R >> >>|{next}",
                i + 1,
                11 + i
            ),
        ));
    }
    let extra: Vec<(u32, &str)> = extra.iter().map(|(n, s)| (*n, s.as_str())).collect();
    let data = page(8, b"/F0 Do", "/XObject << /F0 10 0 R >>", &extra);
    let (calls, missing) = record(&data);
    assert_eq!(groups(&calls).len(), crate::MAX_GROUPS);
    assert!(missing.contains(Missing::BOUND));
    assert!(balanced(&calls));
    every_refusal_leaves_clips_balanced(&data);
}

#[test]
fn a_group_takes_the_fill_alpha_and_ends_only_with_its_form() {
    let resources = "/XObject << /F 5 0 R >> /ExtGState << /H << /ca 0.5 /CA 0.25 >> >> \
                     /Font << /T 6 0 R >>";
    let type3 = "<< /Type /Font /Subtype /Type3 /FontMatrix [0.001 0 0 0.001 0 0] \
                 /CharProcs << /a 7 0 R >> /Encoding << /Differences [65 /a] >> /FirstChar 65 \
                 /LastChar 65 /Widths [600] >>";
    // Inside: a q ... Q, an unclosed q with a clip, a Type 3 glyph; a
    // stroke; none of them ends the group.
    let form =
        "stream:/Type /XObject /Subtype /Form /Group << /S /Transparency /I true /K false >>|\
                q 0 0 1 1 re f Q BT /T 1 Tf (A) Tj ET 0 0 m 1 1 l S q 0 0 1 1 re W n";
    let data = page(
        8,
        b"/H gs /F Do 0 0 m 1 1 l S /F Do",
        resources,
        &[(5, form), (6, type3), (7, "stream:|600 0 d0 0 0 1 1 re f")],
    );
    let (calls, missing) = record(&data);
    // No box: the group is given none, and the form is a gap for it.
    assert_eq!(missing, Missing::RESOURCE);
    let opened = groups(&calls);
    assert_eq!(opened.len(), 2);
    assert_eq!((opened[0].0, opened[0].2), (None, 0.5));
    // Each group ends once, after the last thing its form draws, and two
    // in turn are both opened: the count returns to none.
    let mut depth = 0i32;
    let mut alphas = Vec::new();
    for call in &calls {
        match call {
            Call::Group(..) => depth += 1,
            Call::EndGroup => depth -= 1,
            Call::Stroke(_, _, _, _, colour) => alphas.push((depth, colour.a)),
            _ => {}
        }
    }
    assert_eq!(alphas, [(1, 1.0), (0, 0.25), (1, 1.0)]);
    assert!(balanced(&calls));
    every_refusal_leaves_clips_balanced(&data);
}

#[test]
fn a_group_past_the_bound_draws_at_the_fill_alpha_and_appearances_group_too() {
    // Five nested groups: the fifth draws its fill and stroke at /ca.
    let mut extra = Vec::new();
    for i in 0..5u32 {
        let next = if i < 4 {
            format!("/F{} Do", i + 1)
        } else {
            "0 0 1 1 re f 0 0 m 1 1 l S".to_string()
        };
        extra.push((
            10 + i,
            format!(
                "stream:/Type /XObject /Subtype /Form /BBox [0 0 4 4] /Group << /S /Transparency >> \
                 /Resources << /XObject << /F{} {} 0 R >> /ExtGState << /H << /ca 0.5 /CA 0.25 >> >> >>|\
                 {} {next}",
                i + 1,
                11 + i,
                if i == 3 { "/H gs" } else { "" }
            ),
        ));
    }
    let extra: Vec<(u32, &str)> = extra.iter().map(|(n, s)| (*n, s.as_str())).collect();
    let (calls, missing) = record(&page(8, b"/F0 Do", "/XObject << /F0 10 0 R >>", &extra));
    assert!(missing.contains(Missing::BOUND));
    let drawn: Vec<f32> = calls
        .iter()
        .filter_map(|c| match c {
            Call::Fill(_, _, _, colour) | Call::Stroke(_, _, _, _, colour) => Some(colour.a),
            _ => None,
        })
        .collect();
    assert_eq!(drawn, [0.5, 0.5]);
    // An annotation's appearance may be a group; a page's own /Group is
    // not read.
    let square = "stream:/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Group << /S /Transparency >>|0 0 1 1 re f";
    let data = annotated(
        b"",
        "<< /Subtype /Square /Rect [0 0 1 1] /AP << /N 5 0 R >> >>",
        &[(5, square)],
    );
    let (calls, _) = record(&data);
    assert_eq!(groups(&calls).len(), 1);
    every_refusal_leaves_clips_balanced(&data);
}

#[test]
fn a_pages_own_group_is_not_read() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .obj(
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 8 8] /Resources << >> \
             /Contents 4 0 R /Group << /S /Transparency /CS /DeviceRGB >> >>",
        )
        .stream(4, "", b"0 0 1 1 re f");
    pdf.table("<< /Size 5 /Root 1 0 R >>", 0);
    let (calls, missing) = record(&pdf.out);
    assert_eq!(missing, Missing::NONE);
    assert!(groups(&calls).is_empty());
    assert_eq!(fills(&calls).len(), 1);
}

const RED_TO_BLUE: &str = "/FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1";

/// A recorded shading: its area, kind, extends, first and last stops,
/// stop count and transform.
type Shaded = (
    &'static str,
    ShadingKind,
    [bool; 2],
    Rgba,
    Rgba,
    usize,
    Matrix,
);

fn shades(calls: &[Call]) -> Vec<Shaded> {
    calls
        .iter()
        .filter_map(|c| match c {
            Call::Shade(area, kind, extend, stops, m) => Some((
                *area,
                *kind,
                *extend,
                stops[0],
                *stops.last().unwrap(),
                stops.len(),
                *m,
            )),
            _ => None,
        })
        .collect()
}

#[test]
fn sh_paints_axial_and_radial_shadings_over_the_clip() {
    let axial = format!(
        "/Shading << /S << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 8 0] \
         /Function << {RED_TO_BLUE} >> /Extend [true true] >> >>"
    );
    let (calls, missing) = record(&page(8, b"/S sh", &axial, &[]));
    assert_eq!(missing, Missing::NONE);
    let red = Rgba {
        r: 1.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    let blue = Rgba {
        r: 0.0,
        g: 0.0,
        b: 1.0,
        a: 1.0,
    };
    assert_eq!(
        shades(&calls),
        [(
            "clip",
            ShadingKind::Axial {
                x0: 0.0,
                y0: 0.0,
                x1: 8.0,
                y1: 0.0
            },
            [true, true],
            red,
            blue,
            256,
            Matrix::IDENTITY
        )]
    );
    let (axial_picture, _) = picture(8, "/S sh", &axial, &[]);
    assert_eq!(axial_picture, golden(&"            rrrrbbbb\n".repeat(8)));
    // Radial, not extended: nothing past the outer circle; clipped.
    let radial = format!(
        "/Shading << /S << /ShadingType 3 /ColorSpace /DeviceRGB /Coords [4 4 0 4 4 4] \
         /Function << {RED_TO_BLUE} >> >> >>"
    );
    let (radial_picture, _) = picture(8, "0 0 8 4 re W n /S sh", &radial, &[]);
    assert_eq!(
        radial_picture,
        golden(
            "
            ........
            ........
            ........
            ........
            bbrrrrbb
            bbbrrbbb
            .bbbbbb.
            ..bbbb..
            "
        )
    );
}

#[test]
fn shading_patterns_fill_and_stroke_in_their_own_space() {
    let pattern = format!(
        "/Pattern << /P << /PatternType 2 /Matrix [1 0 0 1 2 0] /Shading << /ShadingType 2 \
         /ColorSpace /DeviceRGB /Coords [0 0 4 0] /Function << {RED_TO_BLUE} >> >> >> >> \
         /ExtGState << /H << /ca 0.5 /CA 0.25 >> >> /XObject << /F 5 0 R >>"
    );
    let form = "stream:/Type /XObject /Subtype /Form /BBox [0 0 8 8] /Matrix [2 0 0 2 0 0]|\
                /Pattern cs /P scn 0 0 1 1 re f";
    let (calls, missing) = record(&page(
        8,
        b"/H gs /Pattern cs /P scn /Pattern CS /P SCN 0 0 4 4 re B /F Do",
        &pattern,
        &[(5, form)],
    ));
    assert_eq!(missing, Missing::NONE);
    let got = shades(&calls);
    let shifted = Matrix {
        e: 2.0,
        ..Matrix::IDENTITY
    };
    // The fill at /ca, the stroke at /CA, in the page's space shifted by
    // the pattern's matrix; in the form, the form's space is the base.
    assert_eq!((got[0].0, got[0].3.a, got[0].6), ("fill", 0.5, shifted));
    assert_eq!((got[1].0, got[1].3.a, got[1].6), ("stroke", 0.25, shifted));
    let in_form = Matrix {
        a: 2.0,
        d: 2.0,
        e: 4.0,
        ..Matrix::IDENTITY
    };
    assert_eq!((got[2].0, got[2].6), ("fill", in_form));
    assert!(fills(&calls).is_empty());
}

#[test]
fn shadings_this_reader_does_not_paint_are_reported() {
    let shading = |s: &str| format!("/Shading << /S {s} >>");
    for s in [
        format!("<< /ShadingType 1 /ColorSpace /DeviceRGB /Function << {RED_TO_BLUE} >> >>"),
        "5 0 R".to_string(),
        format!("<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 1] /Function << {RED_TO_BLUE} >> >>"),
        "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 1 0] /Function 9 0 R >>".to_string(),
        format!("<< /ShadingType 3 /ColorSpace /DeviceRGB /Coords [0 0 -1 0 0 1] /Function << {RED_TO_BLUE} >> >>"),
        format!("<< /ShadingType 2 /ColorSpace /Pattern /Coords [0 0 1 0] /Function << {RED_TO_BLUE} >> >>"),
    ] {
        let extra = [(5, "stream:/ShadingType 4 /ColorSpace /DeviceRGB /BitsPerCoordinate 8|")];
        let (calls, missing) = record(&page(8, b"/S sh", &shading(&s), &extra));
        assert!(shades(&calls).is_empty(), "{s}");
        assert_eq!(missing, Missing::SHADING, "{s}");
    }
    // An uncoloured tiling pattern, not yet painted: the fill paints nothing.
    let tiling = "/Pattern << /T 5 0 R >>";
    let extra = [(5, "stream:/PatternType 1 /PaintType 2 /TilingType 1 /BBox [0 0 1 1] /XStep 1 /YStep 1|0 0 1 1 re f")];
    let (calls, missing) = record(&page(8, b"/Pattern cs /T scn 0 0 4 4 re f", tiling, &extra));
    assert!(fills(&calls).is_empty() && shades(&calls).is_empty());
    assert_eq!(missing, Missing::SHADING);
    // Text in a shading pattern is drawn in black, and reported.
    let pattern = format!(
        "/Pattern << /P << /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceRGB \
         /Coords [0 0 4 0] /Function << {RED_TO_BLUE} >> >> >> >> \
         /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>"
    );
    let (_, missing) = record(&page(
        8,
        b"/Pattern cs /P scn BT /F1 4 Tf (A) Tj ET",
        &pattern,
        &[],
    ));
    assert_eq!(missing, Missing::SHADING);
}

#[test]
fn shadings_hold_refusals_budget_and_work() {
    let resources = format!(
        "/Shading << /S << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 8 0] \
         /Function << {RED_TO_BLUE} >> >> >> /Pattern << /P << /PatternType 2 /Shading << \
         /ShadingType 3 /ColorSpace /DeviceGray /Coords [4 4 0 4 4 4] /Function << \
         /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 1 >> >> >> >>"
    );
    let data = page(
        8,
        b"q 0 0 4 4 re W n /S sh Q /Pattern cs /P scn 0 0 8 8 re f",
        &resources,
        &[],
    );
    every_refusal_leaves_clips_balanced(&data);
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut drawn = false;
    for bytes in (1..1 << 20).step_by(13) {
        let Ok(budget) = Budget::new(bytes) else {
            continue;
        };
        let mut recorder = Recorder::default();
        match doc.draw_page(&page, &mut recorder, &budget, 1 << 20, &mut effort(&cancel)) {
            Ok(_) => {
                assert_eq!(shades(&recorder.calls).len(), 2);
                drawn = true;
                break;
            }
            Err(e) => assert_eq!(e, Error::Resources, "at {bytes}"),
        }
        assert!(balanced(&recorder.calls), "at {bytes}");
    }
    assert!(drawn);
    let mut done = false;
    for work in (0..1u64 << 24).step_by(97) {
        let mut recorder = Recorder::default();
        match doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(work, &cancel),
        ) {
            Ok(_) => {
                done = true;
                break;
            }
            Err(e) => assert_eq!(e, Error::Work, "at {work}"),
        }
        assert!(balanced(&recorder.calls), "at {work}");
    }
    assert!(done);
}

fn shading_resources(extra: &str) -> String {
    format!(
        "/Pattern << /P << /PatternType 2 /Matrix [1 0 0 1 3 0] /Shading << /ShadingType 2 \
         /ColorSpace /DeviceRGB /Coords [0 0 4 0] /Function << {RED_TO_BLUE} >> >> >> >> {extra}"
    )
}

#[test]
fn a_pattern_keeps_the_space_its_stream_began_in() {
    let shifted = Matrix {
        e: 3.0,
        ..Matrix::IDENTITY
    };
    // Set on the page, painted in a transformed form: the page's space.
    let resources = shading_resources("/XObject << /F 5 0 R >>");
    let form =
        "stream:/Type /XObject /Subtype /Form /BBox [0 0 9 9] /Matrix [3 0 0 3 0 0]|0 0 1 1 re f";
    let (calls, _) = record(&page(
        8,
        b"/Pattern cs /P scn 2 0 0 2 0 0 cm /F Do",
        &resources,
        &[(5, form)],
    ));
    assert_eq!(shades(&calls)[0].6, shifted);
    // And in an uncoloured Type 3 glyph.
    let resources = shading_resources(
        "/Font << /T << /Type /Font /Subtype /Type3 /FontMatrix [0.001 0 0 0.001 0 0] \
         /CharProcs << /a 5 0 R >> /Encoding << /Differences [65 /a] >> /FirstChar 65 \
         /LastChar 65 /Widths [600] >> >>",
    );
    let glyph = "stream:|600 0 0 0 1000 1000 d1 0 0 1000 1000 re f";
    let (calls, _) = record(&page(
        8,
        b"/Pattern cs /P scn BT /T 10 Tf (A) Tj ET",
        &resources,
        &[(5, glyph)],
    ));
    assert_eq!(shades(&calls)[0].6, shifted);
    // Under cm, the shading stays in the stream's space; the path moves.
    let (calls, _) = record(&page(
        8,
        b"/Pattern cs /P scn 2 0 0 2 0 0 cm 0 0 1 1 re f",
        &shading_resources(""),
        &[],
    ));
    assert_eq!(shades(&calls)[0].6, shifted);
    // sh, though, is in user space.
    let sh = format!(
        "/Shading << /S << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 4 0] \
         /Function << {RED_TO_BLUE} >> >> >>"
    );
    let (calls, _) = record(&page(8, b"2 0 0 2 0 0 cm /S sh", &sh, &[]));
    assert_eq!(
        shades(&calls)[0].6,
        Matrix {
            a: 2.0,
            d: 2.0,
            ..Matrix::IDENTITY
        }
    );
}

#[test]
fn scn_takes_a_pattern_name_only_where_it_belongs() {
    let resources = shading_resources("");
    for (content, missing) in [
        ("/DeviceRGB cs /P scn 0 0 1 1 re f", Missing::OPERATOR),
        ("/Pattern cs (x) /P scn 0 0 1 1 re f", Missing::OPERATOR),
        ("/Pattern cs 1 /P scn 0 0 1 1 re f", Missing::OPERATOR),
    ] {
        let (calls, got) = record(&page(8, content.as_bytes(), &resources, &[]));
        assert_eq!(got, missing, "{content}");
        assert!(shades(&calls).is_empty(), "{content}");
    }
    // A Pattern space before scn paints nothing; q ... Q takes the
    // pattern back.
    let (calls, missing) = record(&page(8, b"/Pattern cs 0 0 1 1 re f", &resources, &[]));
    assert!(fills(&calls).is_empty() && shades(&calls).is_empty());
    assert_eq!(missing, Missing::NONE);
    let (calls, _) = record(&page(
        8,
        b"q /Pattern cs /P scn Q 0 0 1 1 re f",
        &resources,
        &[],
    ));
    assert_eq!(fills(&calls), [(Matrix::IDENTITY, BLACK_FILL)]);
}

#[test]
fn a_shadings_function_space_and_domain_must_agree() {
    let sh = |s: &str| {
        let resources = format!("/Shading << /S << /ShadingType 2 /Coords [0 0 4 0] {s} >> >>");
        let (calls, missing) = record(&page(8, b"/S sh", &resources, &[]));
        (shades(&calls).len(), missing)
    };
    let gray = "/FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 1";
    let big = format!("{}.0", "9".repeat(320));
    for (s, expected) in [
        // One output for three components.
        (format!("/ColorSpace /DeviceRGB /Function << {gray} >>"), (0, Missing::SHADING)),
        // An array of one-output functions, one a component.
        (
            format!("/ColorSpace /DeviceRGB /Function [<< {gray} >> << {gray} >> << {gray} >>]"),
            (1, Missing::NONE),
        ),
        // A space other than the device ones.
        (
            format!("/ColorSpace [/Separation /Ink /DeviceGray << {gray} >>] /Function << {gray} >>"),
            (1, Missing::NONE),
        ),
        // A /None space marks nothing, quietly.
        (
            format!("/ColorSpace [/Separation /None /DeviceGray << {gray} >>] /Function << {gray} >>"),
            (0, Missing::NONE),
        ),
        // Domains reversed and past binary64's span; one malformed.
        (
            "/ColorSpace /DeviceGray /Domain [1 0] /Function << /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 1 >>"
                .to_string(),
            (1, Missing::NONE),
        ),
        (
            format!(
                "/ColorSpace /DeviceGray /Domain [-{big} {big}] /Function << /FunctionType 2 \
                 /Domain [-{big} {big}] /C0 [0] /C1 [1] /N 1 >>"
            ),
            (1, Missing::NONE),
        ),
        (format!("/ColorSpace /DeviceGray /Domain [0] /Function << {gray} >>"), (0, Missing::SHADING)),
    ] {
        assert_eq!(sh(&s), expected, "{s}");
    }
}

#[test]
fn numbers_alone_in_a_pattern_space_are_no_operand() {
    // A Pattern space takes a name: numbers alone are no operand.
    for content in [
        "/Pattern cs 0.5 sc",
        "/Pattern cs 0.5 scn",
        "/Pattern CS 0.5 SCN",
    ] {
        let (_, missing) = record(&page(8, content.as_bytes(), "", &[]));
        assert_eq!(missing, Missing::OPERATOR, "{content}");
    }
}

#[test]
fn a_lopsided_domain_samples_its_ends_exactly() {
    // A domain whose ends differ wildly in size samples its ends exactly:
    // missed, 0.5 rounded away to 0, would give the function at 0, its C0,
    // white.
    let resources = "/Shading << /S << /ShadingType 2 /ColorSpace /DeviceGray /Coords [0 0 1 0] \
                     /Domain [10000000000000000 0.5] /Function << /FunctionType 2 \
                     /Domain [0 10000000000000000] /C0 [1] /C1 [0] /N 1 >> >> >>";
    let (calls, missing) = record(&page(8, b"/S sh", resources, &[]));
    assert_eq!(missing, Missing::NONE);
    let shaded = shades(&calls);
    // The last stop is the function at 0.5: half way, grey.
    let grey = Rgba {
        r: 0.5,
        g: 0.5,
        b: 0.5,
        a: 1.0,
    };
    assert_eq!(shaded[0].4, grey);
}

fn tiling(step: &str, paint: u32) -> String {
    format!(
        "stream:/PatternType 1 /PaintType {paint} /TilingType 1 /BBox [0 0 2 2] /XStep {step} \
         /YStep {step}|1 0 0 rg 0 0 2 2 re f"
    )
}

#[test]
fn a_tiling_pattern_fills_its_path_cell_by_cell() {
    let resources = "/Pattern << /T 5 0 R >>";
    let (picture, missing) = picture(
        8,
        "/Pattern cs /T scn 0 0 8 8 re f",
        resources,
        &[(5, &tiling("4", 1))],
    );
    assert_eq!(missing, Missing::NONE);
    assert_eq!(
        picture,
        golden(
            "
            ........
            ........
            rr..rr..
            rr..rr..
            ........
            ........
            rr..rr..
            rr..rr..
            "
        )
    );
    // Each cell under the path's clip and its own box, every clip popped;
    // B strokes the same path after.
    let data = page(
        8,
        b"/Pattern cs /T scn 0 0 3 3 re B",
        resources,
        &[(5, &tiling("4", 1))],
    );
    let (calls, _) = record(&data);
    assert!(balanced(&calls));
    let strokes: Vec<&Call> = calls
        .iter()
        .filter(|c| matches!(c, Call::Stroke(..)))
        .collect();
    assert_eq!(strokes.len(), 1);
    let Call::Stroke(path, ..) = strokes[0] else {
        panic!("{strokes:?}")
    };
    assert_eq!(path.len(), 5);
    // One cell meets the 3 by 3 square: its fill, in red.
    let red = Rgba {
        r: 1.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    assert_eq!(fills(&calls).iter().map(|f| f.1).collect::<Vec<_>>(), [red]);
    every_refusal_leaves_clips_balanced(&data);
}

#[test]
fn tiling_past_its_bound_and_what_it_does_not_paint_are_reported() {
    let resources = "/Pattern << /T 5 0 R >>";
    // A step so fine the cells pass MAX_TILES: nothing painted.
    let (calls, missing) = record(&page(
        8,
        b"/Pattern cs /T scn 0 0 8 8 re f",
        resources,
        &[(5, &tiling("0.01", 1))],
    ));
    assert!(fills(&calls).is_empty());
    assert_eq!(missing, Missing::BOUND);
    // An uncoloured pattern, and a stroke in a tiling one.
    let (calls, missing) = record(&page(
        8,
        b"/Pattern cs /T scn 0 0 8 8 re f",
        resources,
        &[(5, &tiling("4", 2))],
    ));
    assert!(fills(&calls).is_empty());
    assert_eq!(missing, Missing::SHADING);
    let (calls, missing) = record(&page(
        8,
        b"/Pattern CS /T SCN 0 0 8 8 re S",
        resources,
        &[(5, &tiling("4", 1))],
    ));
    assert!(calls.iter().all(|c| !matches!(c, Call::Stroke(..))));
    assert_eq!(missing, Missing::SHADING);
}

#[test]
fn tiling_holds_budget_and_work() {
    let resources = "/Pattern << /T 5 0 R >>";
    let data = page(
        8,
        b"/Pattern cs /T scn 0 0 8 8 re f",
        resources,
        &[(5, &tiling("1", 1))],
    );
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut done = false;
    for work in (0..1u64 << 24).step_by(31) {
        let mut recorder = Recorder::default();
        match doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(work, &cancel),
        ) {
            Ok(_) => {
                done = true;
                break;
            }
            Err(e) => assert_eq!(e, Error::Work, "at {work}"),
        }
        assert!(balanced(&recorder.calls), "at {work}");
    }
    assert!(done);
    let mut drawn = false;
    for bytes in (1..1 << 20).step_by(13) {
        let Ok(budget) = Budget::new(bytes) else {
            continue;
        };
        let mut recorder = Recorder::default();
        match doc.draw_page(&page, &mut recorder, &budget, 1 << 20, &mut effort(&cancel)) {
            Ok(_) => {
                drawn = true;
                break;
            }
            Err(e) => assert_eq!(e, Error::Resources, "at {bytes}"),
        }
        assert!(balanced(&recorder.calls), "at {bytes}");
    }
    assert!(drawn);
}

fn tiling_with(dict: &str, content: &str) -> String {
    format!("stream:/PatternType 1 /PaintType 1 /TilingType 1 {dict}|{content}")
}

#[test]
fn a_tiled_fill_keeps_its_clip_and_its_cells_their_own_state() {
    let resources = "/Pattern << /T 5 0 R >> /ExtGState << /H << /ca 0.5 /CA 0.25 >> >>";
    let cell = tiling_with(
        "/BBox [0 0 2 2] /XStep 4 /YStep 4",
        "1 0 0 rg 0 0 2 2 re f 0 0 m 2 2 l S",
    );
    // W f: the clip the fill's path makes is still pushed after the cells.
    let (calls, missing) = record(&page(
        8,
        b"/Pattern cs /T scn 0 0 3 3 re W f",
        resources,
        &[(5, &cell)],
    ));
    assert_eq!(missing, Missing::NONE);
    let pushes: Vec<&Call> = calls
        .iter()
        .filter(|c| matches!(c, Call::Push(..)))
        .collect();
    // The path's clip for the cells, the cell's box, and the W clip.
    assert_eq!(pushes.len(), 3);
    let Call::Push(path, FillRule::NonZero, m) = pushes[2] else {
        panic!("{pushes:?}")
    };
    assert_eq!((path.len(), *m), (5, Matrix::IDENTITY));
    assert!(balanced(&calls));
    // A cell's state is the default one at the fill's alpha: the caller's
    // width, dash and stroke alpha do not reach it.
    let (calls, _) = record(&page(
        8,
        b"10 w [2 2] 0 d /H gs /Pattern cs /T scn 0 0 3 3 re f",
        resources,
        &[(5, &cell)],
    ));
    let strokes: Vec<(f64, Vec<f64>, f32)> = calls
        .iter()
        .filter_map(|c| match c {
            Call::Stroke(_, width, dash, _, colour) => Some((*width, dash.clone(), colour.a)),
            _ => None,
        })
        .collect();
    assert_eq!(strokes, [(1.0, vec![], 0.5)]);
    // In an uncoloured Type 3 glyph, the pattern's cells keep their colours.
    let resources = "/Pattern << /T 5 0 R >> /Font << /G << /Type /Font /Subtype /Type3 \
                     /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs << /a 6 0 R >> \
                     /Encoding << /Differences [65 /a] >> /FirstChar 65 /LastChar 65 /Widths [600] >> >>";
    let glyph = "stream:|600 0 0 0 1000 1000 d1 0 0 1000 1000 re f";
    let (calls, _) = record(&page(
        8,
        b"/Pattern cs /T scn BT /G 8 Tf (A) Tj ET",
        resources,
        &[(5, &cell), (6, glyph)],
    ));
    let red = Rgba {
        r: 1.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    assert!(fills(&calls).iter().any(|f| f.1 == red), "{calls:?}");
}

#[test]
fn tiling_cells_are_placed_in_the_patterns_space() {
    let resources = "/Pattern << /T 5 0 R >>";
    // The pattern's matrix moves the cells; cm before the fill does not.
    let shifted = tiling_with(
        "/BBox [0 0 2 2] /XStep 4 /YStep 4 /Matrix [1 0 0 1 1 0]",
        "0 0 2 2 re f",
    );
    let (calls, _) = record(&page(
        8,
        b"/Pattern cs /T scn 2 0 0 2 0 0 cm 0 0 1 1 re f",
        resources,
        &[(5, &shifted)],
    ));
    let cells: Vec<Matrix> = fills(&calls).iter().map(|f| f.0).collect();
    assert_eq!(
        cells,
        [Matrix {
            e: 1.0,
            ..Matrix::IDENTITY
        }]
    );
    // A negative step paints the same cells as a positive one.
    let positive = picture(
        8,
        "/Pattern cs /T scn 0 0 8 8 re f",
        resources,
        &[(5, &tiling("4", 1))],
    )
    .0;
    let negative = picture(
        8,
        "/Pattern cs /T scn 0 0 8 8 re f",
        resources,
        &[(5, &tiling("-4", 1))],
    )
    .0;
    assert_eq!(positive, negative);
}

#[test]
fn tiling_patterns_that_do_not_read_are_reported() {
    let resources = "/Pattern << /T 5 0 R >>";
    let content = b"/Pattern cs /T scn 0 0 8 8 re f";
    let tiny = format!("0.{}1", "0".repeat(299));
    for (dict, missing) in [
        ("/XStep 4 /YStep 4".to_string(), Missing::SHADING),
        (
            "/BBox [0 0 2 2] /XStep 0 /YStep 4".to_string(),
            Missing::SHADING,
        ),
        (
            "/BBox [0 0 2 2] /XStep 4 /YStep 4 /Matrix [1 0 2 0 0 0]".to_string(),
            Missing::SHADING,
        ),
        (
            "/BBox [0 0 2 2] /XStep 4 /YStep 4 /Filter /Unknown".to_string(),
            Missing::SHADING,
        ),
        // Steps so fine the cells cannot be counted.
        (
            format!("/BBox [0 0 2 2] /XStep {tiny} /YStep {tiny}"),
            Missing::BOUND,
        ),
    ] {
        let stream = tiling_with(&dict, "0 0 2 2 re f");
        let (calls, got) = record(&page(8, content, resources, &[(5, &stream)]));
        assert!(fills(&calls).is_empty(), "{dict}");
        assert_eq!(got, missing, "{dict}");
    }
    // A pattern drawing itself ends at the depth bound; one with its own
    // resources uses them.
    let itself = tiling_with(
        "/BBox [0 0 2 2] /XStep 4 /YStep 4 /Resources << /Pattern << /T 5 0 R >> >>",
        "/Pattern cs /T scn 0 0 2 2 re f",
    );
    let (calls, missing) = record(&page(8, content, resources, &[(5, &itself)]));
    assert!(missing.contains(Missing::RESOURCE));
    assert!(balanced(&calls));
    let own = tiling_with(
        "/BBox [0 0 2 2] /XStep 4 /YStep 4 /Resources << /ExtGState << /G << /ca 0.5 >> >> >>",
        "/G gs 0 0 2 2 re f",
    );
    let (calls, missing) = record(&page(
        8,
        b"/Pattern cs /T scn 0 0 3 3 re f",
        resources,
        &[(5, &own)],
    ));
    assert_eq!((fills(&calls)[0].1.a, missing), (0.5, Missing::NONE));
}

#[test]
fn a_cell_past_binary64_is_reported() {
    let resources = "/Pattern << /T 5 0 R >>";
    let big = format!("1{}.0", "0".repeat(150));
    let step = format!("1{}.0", "0".repeat(159));
    let stream = tiling_with(
        &format!("/BBox [-{step} 0 0 1] /XStep {step} /YStep 4 /Matrix [{big} 0 0 {big} 0 0]"),
        "0 0 1 1 re f",
    );
    let (calls, missing) = record(&page(
        8,
        b"/Pattern cs /T scn 0 0 1 1 re f",
        resources,
        &[(5, &stream)],
    ));
    assert!(missing.contains(Missing::BOUND));
    assert!(balanced(&calls));
}
