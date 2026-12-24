//! A page's display list (DESIGN.md §4): its content played once, each
//! call td-pdf makes of its device copied into storage the caller's
//! budget charges, so tiles of the page are painted from the copy
//! without decoding its content, fonts or images again.

use td_alloc::{Budget, BudgetError, BudgetVec};
use td_pdf::{
    Area, Device, Document, Effort, Face, FillRule, Glyph, GlyphSource, Image, Line, LineCap,
    LineJoin, Matrix, Missing, Page, Rgba, Segment, Shading, ShadingKind,
};

use crate::{begin, paint, Drawn, Error, Faces, Request};

/// A page's content as its device met it: every primitive in order,
/// with its paths, dashes, pixels, glyph programs, text and shading
/// stops, and what the page met and did not draw.
pub struct List {
    ops: BudgetVec<Op>,
    segments: BudgetVec<Segment>,
    dashes: BudgetVec<f64>,
    stops: BudgetVec<Rgba>,
    /// Images' pixels, glyph programs (each once) and glyphs' text.
    bytes: BudgetVec<u8>,
    missing: Missing,
}

/// Where a run of one of a list's stores is.
#[derive(Clone, Copy)]
struct Span {
    start: usize,
    len: usize,
}

impl Span {
    fn of<T>(self, store: &BudgetVec<T>) -> &[T] {
        let end = self.start.saturating_add(self.len);
        store.as_slice().get(self.start..end).unwrap_or(&[])
    }
}

/// A `Line` with its dashes in the list.
#[derive(Clone, Copy)]
struct Pen {
    width: f64,
    cap: LineCap,
    join: LineJoin,
    miter_limit: f64,
    dash: Span,
    dash_phase: f64,
}

#[derive(Clone, Copy)]
enum Source {
    TrueType { program: Span, glyph: u16 },
    Cff { program: Span, glyph: u16 },
    Face { face: Face, scalar: Option<char> },
    Played,
}

#[derive(Clone, Copy)]
enum Place {
    Clip,
    Fill(Span, FillRule, Matrix),
    Stroke(Span, Pen, Matrix),
}

enum Op {
    Fill {
        path: Span,
        rule: FillRule,
        transform: Matrix,
        colour: Rgba,
    },
    Stroke {
        path: Span,
        pen: Pen,
        transform: Matrix,
        colour: Rgba,
    },
    PushClip {
        path: Span,
        rule: FillRule,
        transform: Matrix,
    },
    PopClip,
    Image {
        width: usize,
        height: usize,
        rgba: Span,
        transform: Matrix,
    },
    Glyph {
        source: Source,
        text: Span,
        advance: (f64, f64),
        continuation: bool,
        em: Matrix,
        ctm: Matrix,
        fill: Option<Rgba>,
        stroke: Option<(Rgba, Pen)>,
        clip: bool,
    },
    PushTextClip,
    BeginGroup {
        bbox: Option<[f64; 4]>,
        transform: Matrix,
        alpha: f32,
    },
    EndGroup,
    Shade {
        place: Place,
        kind: ShadingKind,
        extend: [bool; 2],
        stops: Span,
        transform: Matrix,
    },
}

impl List {
    /// Plays `page` of `doc` once into a list charged to `budget`: the
    /// interpreter's storage and each content stream, decoded within
    /// `stream_limit`, are `scratch`'s, as a tile's are, and `faces`
    /// gives the advances of fonts that give none. None when `budget`
    /// refused the list, which leaves the page to be painted directly;
    /// td-pdf's refusal, work or cancel is its error.
    pub fn record(
        doc: &mut Document<'_>,
        page: &Page,
        faces: &Faces<'_>,
        budget: &Budget,
        scratch: &Budget,
        stream_limit: usize,
        effort: &mut Effort<'_>,
    ) -> Result<Option<List>, Error> {
        let stores = (|| -> Result<_, BudgetError> {
            Ok((
                List {
                    ops: BudgetVec::new(budget)?,
                    segments: BudgetVec::new(budget)?,
                    dashes: BudgetVec::new(budget)?,
                    stops: BudgetVec::new(budget)?,
                    bytes: BudgetVec::new(budget)?,
                    missing: Missing::NONE,
                },
                BudgetVec::new(budget)?,
            ))
        })();
        let Ok((list, programs)) = stores else {
            return Ok(None);
        };
        let mut recorder = Recorder {
            list,
            programs,
            faces,
            full: false,
        };
        let played = doc.draw_page(page, &mut recorder, scratch, stream_limit, effort);
        // A list its budget refused is incomplete, whatever td-pdf made
        // of the refusal.
        if recorder.full {
            return Ok(None);
        }
        recorder.list.missing = played?;
        Ok(Some(recorder.list))
    }

    /// What the page met and did not draw, as td-pdf told it.
    pub fn missing(&self) -> Missing {
        self.missing
    }

    /// Plays the list into `device`, stopping at its first error.
    pub fn play(&self, device: &mut dyn Device) -> Result<(), td_pdf::Error> {
        for op in self.ops.as_slice() {
            match *op {
                Op::Fill {
                    path,
                    rule,
                    transform,
                    colour,
                } => device.fill(path.of(&self.segments), rule, &transform, colour)?,
                Op::Stroke {
                    path,
                    pen,
                    transform,
                    colour,
                } => device.stroke(path.of(&self.segments), &self.line(pen), &transform, colour)?,
                Op::PushClip {
                    path,
                    rule,
                    transform,
                } => device.push_clip(path.of(&self.segments), rule, &transform)?,
                Op::PopClip => device.pop_clip()?,
                Op::Image {
                    width,
                    height,
                    rgba,
                    transform,
                } => device.image(
                    &Image {
                        width,
                        height,
                        rgba: rgba.of(&self.bytes),
                    },
                    &transform,
                )?,
                Op::Glyph {
                    source,
                    text,
                    advance,
                    continuation,
                    em,
                    ctm,
                    fill,
                    stroke,
                    clip,
                } => device.glyph(&Glyph {
                    source: match source {
                        Source::TrueType { program, glyph } => GlyphSource::TrueType {
                            program: program.of(&self.bytes),
                            glyph,
                        },
                        Source::Cff { program, glyph } => GlyphSource::Cff {
                            program: program.of(&self.bytes),
                            glyph,
                        },
                        Source::Face { face, scalar } => GlyphSource::Face { face, scalar },
                        Source::Played => GlyphSource::Played,
                    },
                    advance,
                    continuation,
                    text: core::str::from_utf8(text.of(&self.bytes)).unwrap_or(""),
                    em,
                    ctm,
                    fill,
                    stroke: stroke.map(|(colour, pen)| (colour, self.line(pen))),
                    clip,
                })?,
                Op::PushTextClip => device.push_text_clip()?,
                Op::BeginGroup {
                    bbox,
                    transform,
                    alpha,
                } => device.begin_group(bbox, &transform, alpha)?,
                Op::EndGroup => device.end_group()?,
                Op::Shade {
                    place,
                    kind,
                    extend,
                    stops,
                    transform,
                } => {
                    let shading = Shading {
                        kind,
                        extend,
                        stops: stops.of(&self.stops),
                        transform,
                    };
                    match place {
                        Place::Clip => device.shade(Area::Clip, &shading)?,
                        Place::Fill(path, rule, transform) => device.shade(
                            Area::Fill(path.of(&self.segments), rule, &transform),
                            &shading,
                        )?,
                        Place::Stroke(path, pen, transform) => device.shade(
                            Area::Stroke(path.of(&self.segments), &self.line(pen), &transform),
                            &shading,
                        )?,
                    }
                }
            }
        }
        Ok(())
    }

    fn line(&self, pen: Pen) -> Line<'_> {
        Line {
            width: pen.width,
            cap: pen.cap,
            join: pen.join,
            miter_limit: pen.miter_limit,
            dash: pen.dash.of(&self.dashes),
            dash_phase: pen.dash_phase,
        }
    }
}

/// Paints `request`'s tile of its page from `list`, as `draw_tile` paints
/// it from the document: the same pixels, and what the page met and did
/// not draw as the list holds it. The request's page must be the one the
/// list was recorded from; its budget takes only the painter's scratch,
/// and its stream limit is unused.
pub fn draw_list(list: &List, request: &Request<'_, '_>, out: &mut [u8]) -> Result<Drawn, Error> {
    let device = begin(request, out)?;
    let mut painter = paint::Painter::new(request, device, out)?;
    list.play(&mut painter)?;
    Ok(Drawn {
        missing: list.missing,
        skipped: painter.skipped(),
    })
}

/// The device a list is recorded through.
struct Recorder<'r, 'f> {
    list: List,
    /// Each glyph program copied, by where td-pdf holds it: a program
    /// lives in td-pdf's font table for the whole page, never let go
    /// before it ends (td-pdf/DESIGN.md §6.4), so one address and
    /// length name one program's bytes for as long as a page plays.
    programs: BudgetVec<(usize, usize, Span)>,
    faces: &'r Faces<'f>,
    /// Whether the list's budget refused it.
    full: bool,
}

impl Recorder<'_, '_> {
    /// `result`, its refusal noted as the list's.
    fn kept<T>(&mut self, result: Result<T, BudgetError>) -> Result<T, td_pdf::Error> {
        result.map_err(|_| {
            self.full = true;
            td_pdf::Error::Resources
        })
    }

    fn copy<T: Copy>(store: &mut BudgetVec<T>, items: &[T]) -> Result<Span, BudgetError> {
        let start = store.len();
        store.try_extend_from_slice(items)?;
        Ok(Span {
            start,
            len: items.len(),
        })
    }

    fn path(&mut self, path: &[Segment]) -> Result<Span, td_pdf::Error> {
        let copied = Self::copy(&mut self.list.segments, path);
        self.kept(copied)
    }

    fn pen(&mut self, line: &Line<'_>) -> Result<Pen, td_pdf::Error> {
        let copied = Self::copy(&mut self.list.dashes, line.dash);
        let dash = self.kept(copied)?;
        Ok(Pen {
            width: line.width,
            cap: line.cap,
            join: line.join,
            miter_limit: line.miter_limit,
            dash,
            dash_phase: line.dash_phase,
        })
    }

    fn bytes(&mut self, bytes: &[u8]) -> Result<Span, td_pdf::Error> {
        let copied = Self::copy(&mut self.list.bytes, bytes);
        self.kept(copied)
    }

    /// The program's bytes in the list, copied the first time it is met.
    fn program(&mut self, program: &[u8]) -> Result<Span, td_pdf::Error> {
        let key = (program.as_ptr() as usize, program.len());
        // The one copied last first: a run of text is often in the font
        // met last. At most `MAX_FONTS` entries are searched.
        let known = self
            .programs
            .as_slice()
            .iter()
            .rev()
            .find(|(at, len, _)| (*at, *len) == key);
        if let Some(&(_, _, span)) = known {
            return Ok(span);
        }
        let span = self.bytes(program)?;
        let noted = self.programs.try_push((key.0, key.1, span));
        self.kept(noted)?;
        Ok(span)
    }

    fn op(&mut self, op: Op) -> Result<(), td_pdf::Error> {
        let pushed = self.list.ops.try_push(op);
        self.kept(pushed)
    }
}

impl Device for Recorder<'_, '_> {
    fn fill(
        &mut self,
        path: &[Segment],
        rule: FillRule,
        transform: &Matrix,
        colour: Rgba,
    ) -> Result<(), td_pdf::Error> {
        let path = self.path(path)?;
        self.op(Op::Fill {
            path,
            rule,
            transform: *transform,
            colour,
        })
    }

    fn stroke(
        &mut self,
        path: &[Segment],
        line: &Line<'_>,
        transform: &Matrix,
        colour: Rgba,
    ) -> Result<(), td_pdf::Error> {
        let path = self.path(path)?;
        let pen = self.pen(line)?;
        self.op(Op::Stroke {
            path,
            pen,
            transform: *transform,
            colour,
        })
    }

    fn push_clip(
        &mut self,
        path: &[Segment],
        rule: FillRule,
        transform: &Matrix,
    ) -> Result<(), td_pdf::Error> {
        let path = self.path(path)?;
        self.op(Op::PushClip {
            path,
            rule,
            transform: *transform,
        })
    }

    fn pop_clip(&mut self) -> Result<(), td_pdf::Error> {
        self.op(Op::PopClip)
    }

    fn image(&mut self, image: &Image<'_>, transform: &Matrix) -> Result<(), td_pdf::Error> {
        let rgba = self.bytes(image.rgba)?;
        self.op(Op::Image {
            width: image.width,
            height: image.height,
            rgba,
            transform: *transform,
        })
    }

    fn glyph(&mut self, glyph: &Glyph<'_>) -> Result<(), td_pdf::Error> {
        let source = match glyph.source {
            GlyphSource::TrueType { program, glyph } => Source::TrueType {
                program: self.program(program)?,
                glyph,
            },
            GlyphSource::Cff { program, glyph } => Source::Cff {
                program: self.program(program)?,
                glyph,
            },
            GlyphSource::Face { face, scalar } => Source::Face { face, scalar },
            GlyphSource::Played => Source::Played,
        };
        let text = self.bytes(glyph.text.as_bytes())?;
        let stroke = match &glyph.stroke {
            Some((colour, line)) => Some((*colour, self.pen(line)?)),
            None => None,
        };
        self.op(Op::Glyph {
            source,
            text,
            advance: glyph.advance,
            continuation: glyph.continuation,
            em: glyph.em,
            ctm: glyph.ctm,
            fill: glyph.fill,
            stroke,
            clip: glyph.clip,
        })
    }

    fn push_text_clip(&mut self) -> Result<(), td_pdf::Error> {
        self.op(Op::PushTextClip)
    }

    fn begin_group(
        &mut self,
        bbox: Option<[f64; 4]>,
        transform: &Matrix,
        alpha: f32,
    ) -> Result<(), td_pdf::Error> {
        self.op(Op::BeginGroup {
            bbox,
            transform: *transform,
            alpha,
        })
    }

    fn shade(&mut self, area: Area<'_>, shading: &Shading<'_>) -> Result<(), td_pdf::Error> {
        let place = match area {
            Area::Clip => Place::Clip,
            Area::Fill(path, rule, transform) => Place::Fill(self.path(path)?, rule, *transform),
            Area::Stroke(path, line, transform) => {
                Place::Stroke(self.path(path)?, self.pen(line)?, *transform)
            }
        };
        let copied = Self::copy(&mut self.list.stops, shading.stops);
        let stops = self.kept(copied)?;
        self.op(Op::Shade {
            place,
            kind: shading.kind,
            extend: shading.extend,
            stops,
            transform: shading.transform,
        })
    }

    fn end_group(&mut self) -> Result<(), td_pdf::Error> {
        self.op(Op::EndGroup)
    }

    fn advance(&mut self, face: Face, scalar: char) -> f64 {
        self.faces.advance(face, scalar)
    }
}
