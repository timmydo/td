//! A page's content played into the caller's `Device` (DESIGN.md §6.1):
//! paths, their painting and clipping, the graphics state, device
//! colour (§6.2 the rest), form XObjects and images (§6.3). Text and
//! shadings are read past and reported `Missing` until they are drawn.

use crate::colour::{self, Space};
use crate::device::{
    Device, FillRule, Image, Line, LineCap, LineJoin, Matrix, Missing, Rgba, Segment,
};
use crate::function::{Context, MAX_COMPONENTS};
use crate::image::{self, Drawn, Fill, Inline, Source};
use crate::lex::{is_white, Lexer, Token};
use crate::store::{decode_name, Dict, Object, Value};
use crate::{Document, Effort, Error, Page, MAX_FORM_DEPTH, MAX_GSTATE, MAX_NESTING, MAX_OPERANDS};
use td_alloc::{Budget, BudgetVec};

/// One operand as lexed. Arrays and dictionaries are flat: the entries
/// that follow are theirs, nested ones counted whole.
#[derive(Clone, Copy, Debug)]
enum Operand<'a> {
    Null,
    Bool,
    Int(i64),
    Real(f64),
    /// A name's raw bytes after `/`, `#` escapes undecoded.
    Name(&'a [u8]),
    /// A literal or hexadecimal string.
    String,

    Array(u32),
    Dict,
}

#[derive(Clone, Copy, Debug)]
struct Paint {
    space: Space,
    rgb: [f32; 3],
    /// False for a space whose colorants are all `/None`, which marks
    /// nothing.
    visible: bool,
}

const BLACK: Paint = Paint {
    space: Space::Gray,
    rgb: [0.0; 3],
    visible: true,
};

#[derive(Clone, Copy, Debug)]
struct State {
    ctm: Matrix,
    fill: Paint,
    stroke: Paint,
    width: f64,
    cap: LineCap,
    join: LineJoin,
    miter_limit: f64,
    /// The dash in the interpreter's pool: start and length.
    dash: (usize, usize),
    dash_phase: f64,
    fill_alpha: f32,
    stroke_alpha: f32,
    /// Clips pushed to the device while this state was current.
    clips: usize,
    /// The dash pool's length when this state was saved, to truncate to.
    pool: usize,
}

impl State {
    fn initial() -> Self {
        State {
            ctm: Matrix::IDENTITY,
            fill: BLACK,
            stroke: BLACK,
            width: 1.0,
            cap: LineCap::Butt,
            join: LineJoin::Miter,
            miter_limit: 10.0,
            dash: (0, 0),
            dash_phase: 0.0,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            clips: 0,
            pool: 0,
        }
    }
}

impl<'a> Document<'a> {
    /// Plays `page`'s content into `device` in default user space (the
    /// device maps the page's boxes, rotation and unit to its own), and
    /// gives what it met and did not draw. The interpreter's storage and
    /// each content stream, decoded within `limit`, are charged to
    /// `budget`. Only a resource or work refusal, cancel, a document
    /// error or the device's own error stops the page.
    pub fn draw_page(
        &mut self,
        page: &Page,
        device: &mut dyn Device,
        budget: &Budget,
        limit: usize,
        effort: &mut Effort,
    ) -> Result<Missing, Error> {
        let mut run = Interpreter {
            doc: self,
            device,
            budget,
            limit,
            missing: Missing::NONE,
            state: State::initial(),
            saved: BudgetVec::new(budget)?,
            pool: BudgetVec::new(budget)?,
            path: BudgetVec::new(budget)?,
            current: None,
            start: (0.0, 0.0),
            clip: None,
            base: 0,
        };
        let resources = run.doc.dict(page.resources, effort)?;
        let contents = run.doc.get(page.dict, b"Contents", effort)?;
        let content = run.contents(contents, effort)?;
        let result = run.play(content.as_slice(), resources, 0, effort);
        // Whatever stopped the page, the device's clips are popped.
        let unwound = run.unwind();
        result?;
        unwound?;
        Ok(run.missing)
    }
}

struct Interpreter<'i, 'a> {
    doc: &'i mut Document<'a>,
    device: &'i mut dyn Device,
    budget: &'i Budget,
    limit: usize,
    missing: Missing,
    state: State,
    saved: BudgetVec<State>,
    /// Every dash array a state names, truncated as states are restored.
    pool: BudgetVec<f64>,
    path: BudgetVec<Segment>,
    current: Option<(f64, f64)>,
    start: (f64, f64),
    /// A `W` or `W*` waiting for the path's painting operator.
    clip: Option<FillRule>,
    /// The state stack's depth where the stream being played began: a
    /// `Q` restores no state saved before it.
    base: usize,
}

/// The top-level operands of one operator, over the flat list.
struct Operands<'o, 'a> {
    all: &'o [Operand<'a>],
    tops: &'o [usize],
}

impl<'a> Operands<'_, 'a> {
    fn len(&self) -> usize {
        self.tops.len()
    }

    fn get(&self, index: usize) -> Option<Operand<'a>> {
        self.tops
            .get(index)
            .and_then(|&at| self.all.get(at))
            .copied()
    }

    fn number(&self, index: usize) -> Option<f64> {
        match self.get(index)? {
            Operand::Int(i) => Some(i as f64),
            Operand::Real(r) if r.is_finite() => Some(r),
            _ => None,
        }
    }

    /// Exactly `N` numeric operands.
    fn numbers<const N: usize>(&self) -> Option<[f64; N]> {
        if self.len() != N {
            return None;
        }
        let mut out = [0.0; N];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = self.number(i)?;
        }
        Some(out)
    }

    /// Exactly one name operand.
    fn name(&self) -> Option<&'a [u8]> {
        match (self.len(), self.get(0)?) {
            (1, Operand::Name(raw)) => Some(raw),
            _ => None,
        }
    }

    /// The entries of the array at top-level `index`, nested ones whole.
    fn array(&self, index: usize) -> Option<&[Operand<'a>]> {
        let at = *self.tops.get(index)?;
        match self.all.get(at)? {
            Operand::Array(len) => self.all.get(at + 1..at + 1 + *len as usize),
            _ => None,
        }
    }
}

/// A name decoded into `buffer`; none past its length.
fn decoded<'b>(raw: &[u8], buffer: &'b mut [u8; 256]) -> Option<&'b [u8]> {
    let mut len = 0;
    let mut fits = true;
    decode_name(raw, &mut |b| match buffer.get_mut(len) {
        Some(slot) => {
            *slot = b;
            len += 1;
        }
        None => fits = false,
    });
    if fits {
        buffer.get(..len)
    } else {
        None
    }
}

fn clamp(v: f64) -> f32 {
    v.clamp(0.0, 1.0) as f32
}

impl<'i, 'a> Interpreter<'i, 'a> {
    /// `/Contents`: one stream, or an array of them joined at token
    /// boundaries, decoded and copied into one buffer.
    fn contents(&mut self, contents: Value, effort: &mut Effort) -> Result<BudgetVec<u8>, Error> {
        let mut out = BudgetVec::new(self.budget)?;
        let parts = match self.doc.object(contents) {
            Object::Array(array) => array,
            _ => {
                self.append_stream(contents, &mut out, effort)?;
                return Ok(out);
            }
        };
        for part in parts.iter() {
            effort.charge(1)?;
            let part = self.doc.resolve(part, effort)?;
            self.append_stream(part, &mut out, effort)?;
            // A newline, which also ends a comment the part ends in.
            out.try_push(b'\n')?;
        }
        Ok(out)
    }

    fn append_stream(
        &mut self,
        value: Value,
        out: &mut BudgetVec<u8>,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        match self.doc.stream(value, self.limit, self.budget, effort)? {
            Some(decoded) if decoded.image.is_none() => {
                out.try_extend_from_slice(decoded.bytes())?;
            }
            // A content stream that is not one, or ends at an image filter.
            Some(_) => self.missing.add(Missing::RESOURCE),
            None => {
                if self.doc.object(value) != Object::Null {
                    self.missing.add(Missing::RESOURCE);
                }
            }
        }
        Ok(())
    }

    /// Plays one content stream: the page's, or a form's at `depth`.
    fn play(
        &mut self,
        bytes: &[u8],
        resources: Option<Dict>,
        depth: usize,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        let outer = self.base;
        self.base = self.saved.len();
        let result = self.play_tokens(bytes, resources, depth, effort);
        // The stack is unwound at the end of each content stream and form;
        // an error the play met is the one returned.
        let unwound = self.unwind_to(self.base);
        self.base = outer;
        result.and(unwound)
    }

    /// Restores every state saved above `base`.
    fn unwind_to(&mut self, base: usize) -> Result<(), Error> {
        while self.saved.len() > base {
            self.restore()?;
        }
        Ok(())
    }

    fn play_tokens(
        &mut self,
        bytes: &[u8],
        resources: Option<Dict>,
        depth: usize,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        let mut lexer = Lexer::new(bytes, 0);
        let mut ops: BudgetVec<Operand<'_>> = BudgetVec::new(self.budget)?;
        let mut tops = [0usize; MAX_OPERANDS];
        let mut count = 0usize;
        // Arrays and dictionaries open: where each starts, and which.
        let mut open = [(0usize, false); MAX_NESTING];
        let mut nesting = 0usize;
        // Operands lost to a bound (`overflow`) or to syntax (`broken`):
        // the operator they belong to is skipped.
        let mut overflow = false;
        let mut broken = false;
        let mut compatibility = 0usize;
        loop {
            let token = lexer.next(effort)?;
            let top = nesting == 0;
            let operand = match token {
                Token::Eof => return Ok(()),
                Token::Int(i) => Operand::Int(i),
                Token::Real(r) => Operand::Real(r),
                Token::Name(raw) => Operand::Name(raw),
                Token::Literal(_) | Token::Hex(_) => Operand::String,

                Token::ArrayOpen | Token::DictOpen => {
                    let dict = token == Token::DictOpen;
                    match open.get_mut(nesting) {
                        Some(slot) => *slot = (ops.len(), dict),
                        None => {
                            overflow = true;
                            nesting += 1;
                            continue;
                        }
                    }
                    nesting += 1;
                    if dict {
                        Operand::Dict
                    } else {
                        Operand::Array(0)
                    }
                }
                Token::ArrayClose | Token::DictClose => {
                    let dict = token == Token::DictClose;
                    let Some(inner) = nesting.checked_sub(1) else {
                        broken = true;
                        continue;
                    };
                    nesting = inner;
                    match open.get(inner).copied() {
                        // A dictionary's entries are never read by index:
                        // only an array's length is kept.
                        Some((at, was_dict)) if was_dict == dict => {
                            let len = ops.len().saturating_sub(at.saturating_add(1));
                            let len = u32::try_from(len).unwrap_or(u32::MAX);
                            if let (Some(slot), false) = (ops.get_mut(at), dict) {
                                *slot = Operand::Array(len);
                            }
                        }
                        Some(_) => broken = true,
                        // Past the nesting bound, where nothing was kept.
                        None => {}
                    }
                    continue;
                }
                Token::BraceOpen | Token::BraceClose => {
                    broken = true;
                    continue;
                }
                Token::Keyword(b"true" | b"false") => Operand::Bool,

                Token::Keyword(b"null") => Operand::Null,
                Token::Keyword(word) => {
                    // An operator inside an array: what was open is not an
                    // operand.
                    if nesting > 0 {
                        broken = true;
                        nesting = 0;
                    }
                    // The lost operands are reported; the operators that
                    // take none and govern how what follows is read run
                    // whatever came before them.
                    let lost = overflow || broken;
                    if overflow {
                        self.missing.add(Missing::BOUND);
                    } else if broken {
                        self.missing.add(Missing::OPERATOR);
                    }
                    match word {
                        b"BX" => compatibility += 1,
                        b"EX" => compatibility = compatibility.saturating_sub(1),
                        b"BI" => self.inline_image(&mut lexer, resources, effort)?,
                        _ if lost => {}
                        _ => {
                            let operands = Operands {
                                all: ops.as_slice(),
                                tops: tops.get(..count).unwrap_or(&[]),
                            };
                            let known = self.operator(word, &operands, resources, depth, effort)?;
                            if !known && compatibility == 0 {
                                self.missing.add(Missing::OPERATOR);
                            }
                        }
                    }
                    ops.clear();
                    count = 0;
                    overflow = false;
                    broken = false;
                    continue;
                }
            };
            if overflow || broken {
                continue;
            }
            if top {
                match tops.get_mut(count) {
                    Some(slot) => {
                        *slot = ops.len();
                        count += 1;
                    }
                    None => {
                        overflow = true;
                        continue;
                    }
                }
            }
            ops.try_push(operand)?;
        }
    }

    /// An inline image (`BI` dictionary `ID` data `EI`): its dictionary,
    /// its data found past `ID`, drawn as §6.3 draws one.
    fn inline_image(
        &mut self,
        lexer: &mut Lexer<'_>,
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        let Some(dict) = Inline::read(lexer, effort)? else {
            // The content ends before `ID`: an image cut short.
            self.missing.add(Missing::IMAGE);
            return Ok(());
        };
        let data = lexer.data();
        // One white-space byte ends `ID`; the data follows it.
        let start = lexer.pos().saturating_add(1).min(data.len());
        let (end, resume) = self.image_end(data, start, dict.length(), effort)?;
        lexer.seek(resume);
        let bytes = data.get(start..end.max(start)).unwrap_or(&[]);
        self.draw_image(
            Source::Inline {
                dict: &dict,
                data: bytes,
            },
            resources,
            effort,
        )
    }

    /// An image, inline or an XObject, drawn under the current transform;
    /// a gap where it cannot be.
    fn draw_image(
        &mut self,
        source: Source<'_, '_>,
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        let fill = Fill {
            rgb: self.state.fill.rgb,
            alpha: self.state.fill_alpha,
            visible: self.state.fill.visible,
        };
        match image::read(&mut self.context(), source, resources, fill, effort)? {
            Drawn::Pixels(pixels) => {
                let image = Image {
                    width: pixels.width,
                    height: pixels.height,
                    rgba: pixels.rgba.as_slice(),
                };
                self.device.image(&image, &self.state.ctm)
            }
            Drawn::Nothing => Ok(()),
            Drawn::Gap => {
                self.missing.add(Missing::IMAGE);
                Ok(())
            }
        }
    }

    /// Where an inline image's data ends, and where its `EI` does: `/L`
    /// where it lands on `EI`, else the first `EI` with white space
    /// before it and white space or the end after it. The search is
    /// charged as work.
    fn image_end(
        &mut self,
        data: &[u8],
        start: usize,
        length: Option<usize>,
        effort: &mut Effort,
    ) -> Result<(usize, usize), Error> {
        // Cancel is read before any scan.
        effort.charge(0)?;
        // `ID` may end the stream, leaving nothing after it.
        let start = start.min(data.len());
        let at_ei = |p: usize| -> bool {
            data.get(p..p.saturating_add(2)) == Some(b"EI")
                && data.get(p + 2).is_none_or(|&b| is_white(b))
        };
        const STEP: usize = 1 << 20;
        if let Some(len) = length {
            let target = start.saturating_add(len);
            if target < data.len() {
                // The data `/L` passes over is charged first, so work that
                // runs out before it is a refusal, not a search that could
                // take an `EI` inside the data; then the white space after
                // it, a mebibyte at a time.
                effort.charge_len(len)?;
                // No further than the work left pays for.
                let left = usize::try_from(effort.left()).unwrap_or(usize::MAX);
                let stop = target.saturating_add(left).min(data.len());
                let (mut p, mut charged) = (target, target);
                while p < stop && data.get(p).is_some_and(|&b| is_white(b)) {
                    p += 1;
                    if p - charged >= STEP {
                        effort.charge_len(p - charged)?;
                        charged = p;
                    }
                }
                effort.charge_len(p - charged)?;
                if p == stop && data.get(p).is_some_and(|&b| is_white(b)) {
                    return Err(Error::Work);
                }
                if at_ei(p) {
                    effort.charge(2)?;
                    // `/L` bytes of data, then white space and `EI`.
                    return Ok((target, p + 2));
                }
            }
        }
        // The search, charged a mebibyte at a time so cancel is read again,
        // no further than the work left.
        let left = usize::try_from(effort.left()).unwrap_or(usize::MAX);
        let end = start.saturating_add(left).min(data.len());
        let mut charged = start;
        let mut p = start;
        while p < end {
            if data.get(p.wrapping_sub(1)).is_some_and(|&b| is_white(b)) && at_ei(p) {
                effort.charge_len(p + 2 - charged)?;
                // The data ends before the white space ahead of `EI`.
                return Ok((p.saturating_sub(1).max(start), p + 2));
            }
            p += 1;
            if p - charged >= STEP {
                effort.charge_len(p - charged)?;
                charged = p;
            }
        }
        effort.charge_len(end - charged)?;
        if end < data.len() {
            return Err(Error::Work);
        }
        Ok((data.len(), data.len()))
    }

    /// One operator; whether it is one this reader knows.
    fn operator(
        &mut self,
        word: &[u8],
        ops: &Operands<'_, '_>,
        resources: Option<Dict>,
        depth: usize,
        effort: &mut Effort,
    ) -> Result<bool, Error> {
        let ok = match word {
            // Graphics state.
            b"q" => {
                if ops.len() == 0 {
                    self.save()?;
                }
                ops.len() == 0
            }
            b"Q" => {
                if ops.len() == 0 && self.saved.len() > self.base {
                    self.restore()?;
                }
                ops.len() == 0
            }
            b"cm" => match ops.numbers::<6>() {
                Some([a, b, c, d, e, f]) => {
                    let m = Matrix { a, b, c, d, e, f }.then(&self.state.ctm);
                    if m.is_finite() {
                        self.state.ctm = m;
                    }
                    true
                }
                None => false,
            },
            b"w" => self.set(ops.numbers::<1>(), |s, [w]| s.width = w.abs()),
            b"J" => match ops.numbers::<1>() {
                Some([cap]) => {
                    self.state.cap = match cap as i64 {
                        1 => LineCap::Round,
                        2 => LineCap::Square,
                        _ => LineCap::Butt,
                    };
                    true
                }
                None => false,
            },
            b"j" => match ops.numbers::<1>() {
                Some([join]) => {
                    self.state.join = match join as i64 {
                        1 => LineJoin::Round,
                        2 => LineJoin::Bevel,
                        _ => LineJoin::Miter,
                    };
                    true
                }
                None => false,
            },
            b"M" => self.set(ops.numbers::<1>(), |s, [m]| s.miter_limit = m.max(1.0)),
            b"d" => self.dash_operator(ops)?,
            b"ri" => ops.name().is_some(),
            b"i" => ops.numbers::<1>().is_some(),
            b"gs" => match ops.name() {
                Some(name) => {
                    self.ext_gstate(name, resources, effort)?;
                    true
                }
                None => false,
            },
            // Path construction.
            b"m" => match ops.numbers::<2>() {
                Some([x, y]) => {
                    self.segment(Segment::Move(x, y))?;
                    true
                }
                None => false,
            },
            b"l" => match ops.numbers::<2>() {
                Some([x, y]) => {
                    let segment = if self.current.is_some() {
                        Segment::Line(x, y)
                    } else {
                        Segment::Move(x, y)
                    };
                    self.segment(segment)?;
                    true
                }
                None => false,
            },
            b"c" => match ops.numbers::<6>() {
                Some([x1, y1, x2, y2, x3, y3]) => {
                    self.curve(x1, y1, x2, y2, x3, y3)?;
                    true
                }
                None => false,
            },
            b"v" => match (ops.numbers::<4>(), self.current) {
                (Some([x2, y2, x3, y3]), Some((x1, y1))) => {
                    self.curve(x1, y1, x2, y2, x3, y3)?;
                    true
                }
                (Some(_), None) => true,
                (None, _) => false,
            },
            b"y" => match ops.numbers::<4>() {
                Some([x1, y1, x3, y3]) => {
                    self.curve(x1, y1, x3, y3, x3, y3)?;
                    true
                }
                None => false,
            },
            b"h" => {
                if ops.len() == 0 && self.current.is_some() {
                    self.segment(Segment::Close)?;
                }
                ops.len() == 0
            }
            b"re" => match ops.numbers::<4>() {
                // Corners past the finite are no rectangle.
                Some([x, y, w, h]) if !(x + w).is_finite() || !(y + h).is_finite() => false,
                Some([x, y, w, h]) => {
                    for segment in [
                        Segment::Move(x, y),
                        Segment::Line(x + w, y),
                        Segment::Line(x + w, y + h),
                        Segment::Line(x, y + h),
                        Segment::Close,
                    ] {
                        self.segment(segment)?;
                    }
                    true
                }
                None => false,
            },
            // Path painting.
            b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"n" => {
                if ops.len() != 0 {
                    self.clear_path();
                    return Ok(false);
                }
                self.paint(word)?;
                true
            }
            b"W" => self.pending_clip(ops, FillRule::NonZero),
            b"W*" => self.pending_clip(ops, FillRule::EvenOdd),
            // Colour.
            b"g" => self.device_colour(ops, Space::Gray, false),
            b"G" => self.device_colour(ops, Space::Gray, true),
            b"rg" => self.device_colour(ops, Space::Rgb, false),
            b"RG" => self.device_colour(ops, Space::Rgb, true),
            b"k" => self.device_colour(ops, Space::Cmyk, false),
            b"K" => self.device_colour(ops, Space::Cmyk, true),
            b"cs" => self.colour_space(ops, false, resources, effort)?,
            b"CS" => self.colour_space(ops, true, resources, effort)?,
            b"sc" => self.colour(ops, false, false, effort)?,
            b"scn" => self.colour(ops, false, true, effort)?,
            b"SC" => self.colour(ops, true, false, effort)?,
            b"SCN" => self.colour(ops, true, true, effort)?,
            // XObjects.
            b"Do" => match ops.name() {
                Some(name) => {
                    self.xobject(name, resources, depth, effort)?;
                    true
                }
                None => false,
            },
            // Text, read past until it is drawn.
            b"BT" | b"ET" | b"T*" => ops.len() == 0,
            b"Tc" | b"Tw" | b"Tz" | b"TL" | b"Tr" | b"Ts" => ops.numbers::<1>().is_some(),
            b"Td" | b"TD" => ops.numbers::<2>().is_some(),
            b"Tm" => ops.numbers::<6>().is_some(),
            b"Tf" => {
                matches!(ops.get(0), Some(Operand::Name(_)))
                    && ops.len() == 2
                    && ops.number(1).is_some()
            }
            b"Tj" | b"'" | b"\"" | b"TJ" => {
                let shown = match word {
                    b"TJ" => ops.len() == 1 && ops.array(0).is_some(),
                    b"\"" => {
                        ops.len() == 3
                            && ops.number(0).is_some()
                            && ops.number(1).is_some()
                            && matches!(ops.get(2), Some(Operand::String))
                    }
                    _ => ops.len() == 1 && matches!(ops.get(0), Some(Operand::String)),
                };
                if shown {
                    self.missing.add(Missing::TEXT);
                }
                shown
            }
            b"d0" => ops.numbers::<2>().is_some(),
            b"d1" => ops.numbers::<6>().is_some(),
            b"sh" => {
                self.missing.add(Missing::SHADING);
                ops.name().is_some()
            }
            // Marked content.
            b"MP" | b"BMC" => ops.name().is_some(),
            b"DP" | b"BDC" => {
                ops.len() == 2
                    && matches!(ops.get(0), Some(Operand::Name(_)))
                    && matches!(ops.get(1), Some(Operand::Name(_) | Operand::Dict))
            }
            b"EMC" => ops.len() == 0,
            _ => return Ok(false),
        };
        Ok(ok)
    }

    fn set<const N: usize>(
        &mut self,
        values: Option<[f64; N]>,
        f: impl FnOnce(&mut State, [f64; N]),
    ) -> bool {
        match values {
            Some(values) => {
                f(&mut self.state, values);
                true
            }
            None => false,
        }
    }

    fn save(&mut self) -> Result<(), Error> {
        if self.saved.len() >= MAX_GSTATE {
            self.missing.add(Missing::BOUND);
            return Ok(());
        }
        let mut saved = self.state;
        saved.pool = self.pool.len();
        self.saved.try_push(saved)?;
        self.state.clips = 0;
        Ok(())
    }

    fn restore(&mut self) -> Result<(), Error> {
        if self.saved.is_empty() {
            return Ok(());
        }
        self.pop_clips()?;
        if let Some(saved) = self.saved.pop() {
            self.pool.truncate(saved.pool);
            self.state = saved;
        }
        Ok(())
    }

    /// Pops the clips the current state pushed, counting each as it goes,
    /// so a device that refuses one leaves the count true for a retry.
    fn pop_clips(&mut self) -> Result<(), Error> {
        while self.state.clips > 0 {
            self.device.pop_clip()?;
            self.state.clips -= 1;
        }
        Ok(())
    }

    /// Pops every state and every clip, at the end of the page.
    fn unwind(&mut self) -> Result<(), Error> {
        self.unwind_to(0)?;
        self.pop_clips()
    }

    fn dash_operator(&mut self, ops: &Operands<'_, '_>) -> Result<bool, Error> {
        let (Some(entries), Some(phase), 2) = (ops.array(0), ops.number(1), ops.len()) else {
            return Ok(false);
        };
        let start = self.pool.len();
        for entry in entries {
            let length = match *entry {
                Operand::Int(i) => i as f64,
                Operand::Real(r) if r.is_finite() => r,
                _ => {
                    self.pool.truncate(start);
                    return Ok(false);
                }
            };
            if length < 0.0 {
                self.pool.truncate(start);
                return Ok(false);
            }
            self.pool.try_push(length)?;
        }
        self.dash_from(start, phase);
        Ok(true)
    }

    /// The dash pushed at `start` becomes the state's; all zero is solid.
    /// It is moved down over what the current state alone held, the
    /// pool past the last saved state's mark, so a page that sets its
    /// dash again and again at one depth keeps one dash there.
    fn dash_from(&mut self, start: usize, phase: f64) {
        let floor = self.saved.last().map_or(0, |s| s.pool).min(start);
        let len = self.pool.len().saturating_sub(start);
        if let Some(tail) = self.pool.get_mut(floor..) {
            tail.copy_within(start - floor.., 0);
        }
        self.pool.truncate(floor + len);
        let solid = self
            .pool
            .get(floor..)
            .is_none_or(|d| d.iter().all(|&v| v == 0.0));
        if solid {
            self.pool.truncate(floor);
        }
        self.state.dash = if solid { (floor, 0) } else { (floor, len) };
        self.state.dash_phase = phase;
    }

    fn ext_gstate(
        &mut self,
        name: &[u8],
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        let Some(value) = self.resource(resources, b"ExtGState", name, effort)? else {
            self.missing.add(Missing::RESOURCE);
            return Ok(());
        };
        let Some(dict) = self.doc.dict(value, effort)? else {
            self.missing.add(Missing::RESOURCE);
            return Ok(());
        };
        if let Some(w) = self.doc.get_number(dict, b"LW", effort)? {
            self.state.width = w.abs();
        }
        if let Some(cap) = self.doc.get_int(dict, b"LC", effort)? {
            self.state.cap = match cap {
                1 => LineCap::Round,
                2 => LineCap::Square,
                _ => LineCap::Butt,
            };
        }
        if let Some(join) = self.doc.get_int(dict, b"LJ", effort)? {
            self.state.join = match join {
                1 => LineJoin::Round,
                2 => LineJoin::Bevel,
                _ => LineJoin::Miter,
            };
        }
        if let Some(m) = self.doc.get_number(dict, b"ML", effort)? {
            self.state.miter_limit = m.max(1.0);
        }
        if let Some(a) = self.doc.get_number(dict, b"CA", effort)? {
            self.state.stroke_alpha = clamp(a);
        }
        if let Some(a) = self.doc.get_number(dict, b"ca", effort)? {
            self.state.fill_alpha = clamp(a);
        }
        let dash = self.doc.get(dict, b"D", effort)?;
        if let Object::Array(pair) = self.doc.object(dash) {
            self.ext_dash(pair, effort)?;
        }
        let mask = self.doc.get(dict, b"SMask", effort)?;
        if !matches!(self.doc.object(mask), Object::Null | Object::Name(b"None")) {
            self.missing.add(Missing::TRANSPARENCY);
        }
        let blend = self.doc.get(dict, b"BM", effort)?;
        let normal = |object: Object<'_>| {
            matches!(
                object,
                Object::Null | Object::Name(b"Normal" | b"Compatible")
            )
        };
        let plain = match self.doc.object(blend) {
            Object::Array(modes) => match modes.get(0) {
                Some(first) => {
                    let first = self.doc.resolve(first, effort)?;
                    normal(self.doc.object(first))
                }
                None => true,
            },
            object => normal(object),
        };
        if !plain {
            self.missing.add(Missing::TRANSPARENCY);
        }
        Ok(())
    }

    /// An ExtGState's `/D`: `[[lengths] phase]`.
    fn ext_dash(&mut self, pair: crate::store::Array, effort: &mut Effort) -> Result<(), Error> {
        let (Some(lengths), Some(phase)) = (pair.get(0), pair.get(1)) else {
            return Ok(());
        };
        let lengths = self.doc.resolve(lengths, effort)?;
        let phase = self.doc.resolve(phase, effort)?;
        let (Object::Array(lengths), Some(phase)) =
            (self.doc.object(lengths), self.doc.number(phase))
        else {
            return Ok(());
        };
        let start = self.pool.len();
        effort.charge_len(lengths.len())?;
        for length in lengths.iter() {
            let length = self.doc.resolve(length, effort)?;
            match self.doc.number(length) {
                Some(v) if v >= 0.0 && v.is_finite() => self.pool.try_push(v)?,
                _ => {
                    self.pool.truncate(start);
                    return Ok(());
                }
            }
        }
        self.dash_from(start, phase);
        Ok(())
    }

    /// A named resource of `category`; none if absent.
    fn resource(
        &mut self,
        resources: Option<Dict>,
        category: &[u8],
        raw: &[u8],
        effort: &mut Effort,
    ) -> Result<Option<Value>, Error> {
        let Some(resources) = resources else {
            return Ok(None);
        };
        let mut buffer = [0u8; 256];
        let Some(name) = decoded(raw, &mut buffer) else {
            return Ok(None);
        };
        let category = self.doc.get(resources, category, effort)?;
        let Some(category) = self.doc.dict(category, effort)? else {
            return Ok(None);
        };
        let value = self.doc.get(category, name, effort)?;
        Ok((value != Value::NULL).then_some(value))
    }

    fn segment(&mut self, segment: Segment) -> Result<(), Error> {
        match segment {
            Segment::Move(x, y) => {
                // A move after a move replaces it.
                if let Some(Segment::Move(..)) = self.path.last() {
                    self.path.pop();
                }
                self.current = Some((x, y));
                self.start = (x, y);
            }
            Segment::Line(x, y) | Segment::Curve(_, _, _, _, x, y) => {
                // A segment after a closed subpath begins a new one at
                // the closed one's start (ISO 32000-2 §8.5.2.1).
                if let Some(Segment::Close) = self.path.last() {
                    self.path
                        .try_push(Segment::Move(self.start.0, self.start.1))?;
                }
                self.current = Some((x, y));
            }
            Segment::Close => {
                // A closed subpath closed again is unchanged.
                if let Some(Segment::Close) = self.path.last() {
                    return Ok(());
                }
                self.current = Some(self.start);
            }
        }
        self.path.try_push(segment)?;
        Ok(())
    }

    fn curve(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, x3: f64, y3: f64) -> Result<(), Error> {
        if self.current.is_none() {
            self.segment(Segment::Move(x1, y1))?;
        }
        self.segment(Segment::Curve(x1, y1, x2, y2, x3, y3))
    }

    fn clear_path(&mut self) {
        self.path.clear();
        self.current = None;
        self.clip = None;
    }

    fn pending_clip(&mut self, ops: &Operands<'_, '_>, rule: FillRule) -> bool {
        if ops.len() == 0 {
            self.clip = Some(rule);
        }
        ops.len() == 0
    }

    fn paint(&mut self, word: &[u8]) -> Result<(), Error> {
        if matches!(word, b"s" | b"b" | b"b*") && self.current.is_some() {
            self.segment(Segment::Close)?;
        }
        let fill = match word {
            b"f" | b"F" | b"B" | b"b" => Some(FillRule::NonZero),
            b"f*" | b"B*" | b"b*" => Some(FillRule::EvenOdd),
            _ => None,
        };
        let stroke = matches!(word, b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*");
        let drawn = self.path.iter().any(|s| !matches!(s, Segment::Move(..)));
        if drawn {
            // A paint of `/None` colorants marks nothing; a clip still clips.
            if let (Some(rule), true) = (fill, self.state.fill.visible) {
                let colour = rgba(self.state.fill, self.state.fill_alpha);
                self.device
                    .fill(self.path.as_slice(), rule, &self.state.ctm, colour)?;
            }
            if stroke && self.state.stroke.visible {
                let colour = rgba(self.state.stroke, self.state.stroke_alpha);
                let (start, len) = self.state.dash;
                let dash = self.pool.get(start..start + len).unwrap_or(&[]);
                let line = Line {
                    width: self.state.width,
                    cap: self.state.cap,
                    join: self.state.join,
                    miter_limit: self.state.miter_limit,
                    dash,
                    dash_phase: self.state.dash_phase,
                };
                self.device
                    .stroke(self.path.as_slice(), &line, &self.state.ctm, colour)?;
            }
        }
        if let Some(rule) = self.clip {
            // A clip of nothing clips everything: an empty path is pushed.
            self.device
                .push_clip(self.path.as_slice(), rule, &self.state.ctm)?;
            self.state.clips += 1;
        }
        self.clear_path();
        Ok(())
    }

    fn device_colour(&mut self, ops: &Operands<'_, '_>, space: Space, stroke: bool) -> bool {
        let rgb = match space {
            Space::Gray => ops.numbers::<1>().map(|[g]| [clamp(g); 3]),
            Space::Rgb => ops
                .numbers::<3>()
                .map(|[r, g, b]| [clamp(r), clamp(g), clamp(b)]),
            Space::Cmyk => ops.numbers::<4>().map(cmyk),
            _ => None,
        };
        let Some(rgb) = rgb else {
            return false;
        };
        let paint = Paint {
            space,
            rgb,
            visible: true,
        };
        if stroke {
            self.state.stroke = paint;
        } else {
            self.state.fill = paint;
        }
        true
    }

    /// `cs` and `CS`: a device space or `/Pattern` by name, else a space
    /// from the resources' `/ColorSpace`, its initial colour converted.
    fn colour_space(
        &mut self,
        ops: &Operands<'_, '_>,
        stroke: bool,
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<bool, Error> {
        let Some(raw) = ops.name() else {
            return Ok(false);
        };
        let mut buffer = [0u8; 256];
        let named = match decoded(raw, &mut buffer) {
            Some(b"DeviceGray") => Some(Space::Gray),
            Some(b"DeviceRGB") => Some(Space::Rgb),
            Some(b"DeviceCMYK") => Some(Space::Cmyk),
            Some(b"Pattern") => Some(Space::Pattern),
            _ => None,
        };
        let (space, initial) = match named {
            Some(space) => {
                let mut initial = [0.0; MAX_COMPONENTS];
                if space == Space::Cmyk {
                    initial[3] = 1.0;
                }
                (space, initial)
            }
            None => {
                let found = match self.resource(resources, b"ColorSpace", raw, effort)? {
                    Some(value) => colour::parse_space(&mut self.context(), value, 0, effort)?,
                    None => None,
                };
                match found {
                    Some(found) => found,
                    None => {
                        self.missing.add(Missing::COLOUR);
                        (Space::Other, [0.0; MAX_COMPONENTS])
                    }
                }
            }
        };
        let n = space.components().unwrap_or(0);
        let rgb = self.converted(space, initial.get(..n).unwrap_or(&[]), effort)?;
        let visible = colour::paints(&mut self.context(), space, effort)?;
        let paint = Paint {
            space,
            rgb,
            visible,
        };
        if stroke {
            self.state.stroke = paint;
        } else {
            self.state.fill = paint;
        }
        Ok(true)
    }

    fn context(&mut self) -> Context<'_, 'a> {
        Context {
            doc: &mut *self.doc,
            budget: self.budget,
            limit: self.limit,
        }
    }

    /// A colour in `space` to sRGB; black, and a gap, where it cannot be.
    fn converted(
        &mut self,
        space: Space,
        components: &[f64],
        effort: &mut Effort,
    ) -> Result<[f32; 3], Error> {
        if matches!(space, Space::Pattern | Space::Other) {
            return Ok([0.0; 3]);
        }
        match colour::convert(&mut self.context(), space, components, 0, effort)? {
            Some(rgb) => Ok(rgb),
            None => {
                self.missing.add(Missing::COLOUR);
                Ok([0.0; 3])
            }
        }
    }

    /// `sc` and `SC`, or with `named` `scn` and `SCN`, which alone take a
    /// pattern's name.
    fn colour(
        &mut self,
        ops: &Operands<'_, '_>,
        stroke: bool,
        named: bool,
        effort: &mut Effort,
    ) -> Result<bool, Error> {
        let space = if stroke {
            self.state.stroke.space
        } else {
            self.state.fill.space
        };
        let last = ops.len().checked_sub(1);
        if named && matches!(last.and_then(|l| ops.get(l)), Some(Operand::Name(_))) {
            self.missing.add(Missing::SHADING);
            return Ok(true);
        }
        let numbers = ops.len() > 0 && (0..ops.len()).all(|i| ops.number(i).is_some());
        let n = match space {
            Space::Gray | Space::Rgb | Space::Cmyk => {
                return Ok(self.device_colour(ops, space, stroke))
            }
            Space::Array { n, .. } => n,
            // A space not converted: its components are numbers, at least
            // one, whatever their count.
            Space::Other | Space::Pattern => {
                if numbers {
                    self.missing.add(Missing::COLOUR);
                }
                return Ok(numbers);
            }
        };
        if !numbers || ops.len() != n {
            return Ok(false);
        }
        let mut components = [0.0; MAX_COMPONENTS];
        for (i, slot) in components.iter_mut().enumerate().take(n) {
            *slot = ops.number(i).unwrap_or(0.0);
        }
        let rgb = self.converted(space, components.get(..n).unwrap_or(&[]), effort)?;
        let visible = if stroke {
            self.state.stroke.visible
        } else {
            self.state.fill.visible
        };
        let paint = Paint {
            space,
            rgb,
            visible,
        };
        if stroke {
            self.state.stroke = paint;
        } else {
            self.state.fill = paint;
        }
        Ok(true)
    }

    fn xobject(
        &mut self,
        name: &[u8],
        resources: Option<Dict>,
        depth: usize,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        let Some(value) = self.resource(resources, b"XObject", name, effort)? else {
            self.missing.add(Missing::RESOURCE);
            return Ok(());
        };
        let Object::Stream(stream) = self.doc.object(value) else {
            self.missing.add(Missing::RESOURCE);
            return Ok(());
        };
        let dict = stream.dict();
        let subtype = self.doc.get(dict, b"Subtype", effort)?;
        match self.doc.object(subtype) {
            Object::Name(b"Form") => {}
            Object::Name(b"Image") => {
                return self.draw_image(Source::XObject(value), resources, effort);
            }
            // PostScript XObjects are not drawn by any reader.
            Object::Name(b"PS") => return Ok(()),
            _ => {
                self.missing.add(Missing::RESOURCE);
                return Ok(());
            }
        }
        if depth >= MAX_FORM_DEPTH {
            self.missing.add(Missing::RESOURCE);
            return Ok(());
        }
        let matrix = self.matrix(dict, effort)?;
        let bbox = self.rect(dict, b"BBox", effort)?;
        let own = self.doc.get(dict, b"Resources", effort)?;
        let form_resources = self.doc.dict(own, effort)?.or(resources);
        // A transparency group is drawn as its contents, without the group.
        let group = self.doc.get(dict, b"Group", effort)?;
        if let Some(group) = self.doc.dict(group, effort)? {
            let kind = self.doc.get(group, b"S", effort)?;
            if self.doc.object(kind) == Object::Name(b"Transparency") {
                self.missing.add(Missing::TRANSPARENCY);
            }
        }
        // A form whose stream does not decode is a gap.
        let Some(decoded) =
            crate::function::lenient(self.doc.stream(value, self.limit, self.budget, effort))?
        else {
            self.missing.add(Missing::RESOURCE);
            return Ok(());
        };
        if decoded.image.is_some() {
            self.missing.add(Missing::RESOURCE);
            return Ok(());
        }
        // A form is drawn inside its own `q` ... `Q`, whatever bound the
        // page's stack is at.
        let base = self.saved.len();
        let mut saved = self.state;
        saved.pool = self.pool.len();
        self.saved.try_push(saved)?;
        self.state.clips = 0;
        let ctm = matrix.then(&self.state.ctm);
        if ctm.is_finite() {
            self.state.ctm = ctm;
        }
        // The current path is not the form's.
        self.clear_path();
        let result = match bbox {
            Some([x0, y0, x1, y1]) => {
                let rect = [
                    Segment::Move(x0, y0),
                    Segment::Line(x1, y0),
                    Segment::Line(x1, y1),
                    Segment::Line(x0, y1),
                    Segment::Close,
                ];
                self.device
                    .push_clip(&rect, FillRule::NonZero, &self.state.ctm)
                    .map(|()| self.state.clips += 1)
            }
            None => {
                self.missing.add(Missing::RESOURCE);
                Ok(())
            }
        };
        let result =
            result.and_then(|()| self.play(decoded.bytes(), form_resources, depth + 1, effort));
        let unwound = self.unwind_to(base);
        // Neither the form's unpainted path nor its pending clip is the
        // caller's.
        self.clear_path();
        result.and(unwound)
    }

    /// A dictionary's `/Matrix`: six numbers, else the identity.
    fn matrix(&mut self, dict: Dict, effort: &mut Effort) -> Result<Matrix, Error> {
        let mut numbers = [0.0; 6];
        if self.numbers(dict, b"Matrix", &mut numbers, effort)? {
            let [a, b, c, d, e, f] = numbers;
            let m = Matrix { a, b, c, d, e, f };
            if m.is_finite() {
                return Ok(m);
            }
        }
        Ok(Matrix::IDENTITY)
    }

    /// A rectangle at `key`, its corners ordered.
    fn rect(
        &mut self,
        dict: Dict,
        key: &[u8],
        effort: &mut Effort,
    ) -> Result<Option<[f64; 4]>, Error> {
        let mut numbers = [0.0; 4];
        if !self.numbers(dict, key, &mut numbers, effort)? {
            return Ok(None);
        }
        let [a, b, c, d] = numbers;
        Ok(Some([a.min(c), b.min(d), a.max(c), b.max(d)]))
    }

    /// Exactly `out.len()` finite numbers at `key`.
    fn numbers(
        &mut self,
        dict: Dict,
        key: &[u8],
        out: &mut [f64],
        effort: &mut Effort,
    ) -> Result<bool, Error> {
        let value = self.doc.get(dict, key, effort)?;
        let Object::Array(array) = self.doc.object(value) else {
            return Ok(false);
        };
        if array.len() != out.len() {
            return Ok(false);
        }
        for (slot, item) in out.iter_mut().zip(array.iter()) {
            let item = self.doc.resolve(item, effort)?;
            match self.doc.number(item) {
                Some(v) if v.is_finite() => *slot = v,
                _ => return Ok(false),
            }
        }
        Ok(true)
    }
}

/// CMYK to RGB by the naive complement (DESIGN.md §6.1, Colour).
fn cmyk([c, m, y, k]: [f64; 4]) -> [f32; 3] {
    let k = k.clamp(0.0, 1.0);
    [
        clamp(1.0 - (c.clamp(0.0, 1.0) + k)),
        clamp(1.0 - (m.clamp(0.0, 1.0) + k)),
        clamp(1.0 - (y.clamp(0.0, 1.0) + k)),
    ]
}

fn rgba(paint: Paint, alpha: f32) -> Rgba {
    let [r, g, b] = paint.rgb;
    Rgba { r, g, b, a: alpha }
}
