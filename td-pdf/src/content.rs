//! A page's content played into the caller's `Device` (DESIGN.md §6.1):
//! paths, their painting and clipping, the graphics state, device
//! colour (§6.2 the rest), form XObjects, images (§6.3), text (§6.4),
//! annotations (§6.5), transparency groups and shadings (§6.6).

use crate::colour::{self, Space};
use crate::device::{
    Area, Device, FillRule, Glyph, GlyphSource, Image, Line, LineCap, LineJoin, Matrix, Missing,
    Rgba, Segment, Shading,
};
use crate::function::{Context, MAX_COMPONENTS};
use crate::image::{self, Drawn, Fill, Inline, Source};
use crate::lex::{is_white, Lexer, Token};
use crate::shading;
use crate::store::{decode_hex, decode_literal, decode_name, Dict, Object, Value};
use crate::text::{self, Loaded, Text, Unusable};
use crate::{
    Document, Effort, Error, Page, MAX_FONTS, MAX_FORM_DEPTH, MAX_GROUPS, MAX_GSTATE, MAX_NESTING,
    MAX_OPERANDS, MAX_TILES,
};
use td_alloc::{Budget, BudgetVec};
use td_math::f64 as math;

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
    /// A literal string's raw bytes, or a hexadecimal one's (true).
    String(&'a [u8], bool),

    Array(u32),
    /// A dictionary, and how many flat operands its entries take.
    Dict(u32),
}

#[derive(Clone, Copy, Debug)]
struct Paint {
    space: Space,
    rgb: [f32; 3],
    /// False for a space whose colorants are all `/None`, which marks
    /// nothing.
    visible: bool,
    /// A shading or coloured tiling pattern, by the value `scn` named it
    /// with, and the transform its stream began at, which its matrix
    /// maps onto (§6.6).
    pattern: Option<(Value, Matrix)>,
}

const BLACK: Paint = Paint {
    space: Space::Gray,
    rgb: [0.0; 3],
    visible: true,
    pattern: None,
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
    /// Whether this state opened a transparency group, which ends when it
    /// is restored.
    group: bool,
    text: TextState,
    /// The dash pool's length when this state was saved, to truncate to.
    pool: usize,
}

/// The text state's parameters (ISO 32000-2 §9.3), part of the graphics
/// state; the text and line matrices are the interpreter's.
#[derive(Clone, Copy, Debug)]
struct TextState {
    /// The font, by its place among the page's read fonts.
    font: Option<usize>,
    size: f64,
    char_spacing: f64,
    word_spacing: f64,
    /// Horizontal scaling, as a factor.
    scale: f64,
    leading: f64,
    render: u8,
    rise: f64,
}

impl TextState {
    const INITIAL: TextState = TextState {
        font: None,
        size: 0.0,
        char_spacing: 0.0,
        word_spacing: 0.0,
        scale: 1.0,
        leading: 0.0,
        render: 0,
        rise: 0.0,
    };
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
            text: TextState::INITIAL,
            clips: 0,
            group: false,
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
            fonts: BudgetVec::new(budget)?,
            text_matrix: Matrix::IDENTITY,
            line_matrix: Matrix::IDENTITY,
            shown: BudgetVec::new(budget)?,
            text_clip: None,
            marked: 0,
            marked_base: 0,
            actual: None,
            actual_text: BudgetVec::new(budget)?,
            actual_pending: false,
            in_glyph: false,
            groups: 0,
            pattern_base: Matrix::IDENTITY,
            uncoloured: false,
        };
        let resources = run.doc.dict(page.resources, effort)?;
        let contents = run.doc.get(page.dict, b"Contents", effort)?;
        let content = run.contents(contents, effort)?;
        let result = run.play(content.as_slice(), resources, 0, effort);
        // The page's annotations, over its content.
        let result = result.and_then(|()| run.annotations(page.dict, resources, effort));
        // Whatever stopped the page, the device's clips are popped and its
        // groups ended.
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
    /// The page's fonts as read, each by the value that names it; none
    /// for one this reader cannot show.
    fonts: BudgetVec<(Value, Option<Loaded<'a>>)>,
    text_matrix: Matrix,
    line_matrix: Matrix,
    /// The depth of the stream whose text object has shown glyphs in a
    /// clipping mode, their clip not yet pushed.
    text_clip: Option<usize>,
    /// The transform at the start of the stream being played, which a
    /// pattern's matrix maps onto.
    pattern_base: Matrix,
    /// Transparency groups open.
    groups: usize,
    /// Whether a Type 3 glyph is being played, and whether it said `d1`.
    in_glyph: bool,
    uncoloured: bool,
    /// Marked content open, and the depth at which an `/ActualText` span
    /// began: its text, as UTF-8, goes to the first glyph shown in it,
    /// and none to the rest.
    marked: usize,
    /// The depth of marked content where the stream being played began.
    marked_base: usize,
    actual: Option<usize>,
    actual_text: BudgetVec<u8>,
    actual_pending: bool,
    /// A shown string's bytes, decoded.
    shown: BudgetVec<u8>,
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

    /// The flat operands after the one at top-level `index`: a
    /// dictionary's entries, nested ones and all.
    fn after(&self, index: usize) -> &[Operand<'a>] {
        self.tops
            .get(index)
            .and_then(|&at| self.all.get(at + 1..))
            .unwrap_or(&[])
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
        let outer = (self.base, self.marked_base, self.pattern_base);
        self.pattern_base = self.state.ctm;
        self.base = self.saved.len();
        self.marked_base = self.marked;
        let result = self.play_tokens(bytes, resources, depth, effort);
        // A text object the stream leaves open is closed at its end.
        let result = result.and_then(|()| self.end_text(depth));
        if self.text_clip == Some(depth) {
            self.text_clip = None;
        }
        // Marked content the stream leaves open is closed at its end.
        while self.marked > self.marked_base {
            self.end_marked();
        }
        // The stack is unwound at the end of each content stream and form;
        // an error the play met is the one returned.
        let unwound = self.unwind_to(self.base);
        (self.base, self.marked_base, self.pattern_base) = outer;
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
                Token::Literal(raw) => Operand::String(raw, false),
                Token::Hex(raw) => Operand::String(raw, true),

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
                        Operand::Dict(0)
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
                        // Each container keeps how many flat operands its
                        // entries take.
                        Some((at, was_dict)) if was_dict == dict => {
                            let len = ops.len().saturating_sub(at.saturating_add(1));
                            let len = u32::try_from(len).unwrap_or(u32::MAX);
                            if let Some(slot) = ops.get_mut(at) {
                                *slot = match dict {
                                    true => Operand::Dict(len),
                                    false => Operand::Array(len),
                                };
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
                    // Whether this is a Type 3 glyph's first operator, where
                    // alone `d1` marks it uncoloured: any keyword, run or
                    // not, takes it.
                    let first_in_glyph = core::mem::take(&mut self.in_glyph);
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
                            let known = self.operator(
                                word,
                                &operands,
                                resources,
                                depth,
                                effort,
                                first_in_glyph,
                            )?;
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
        first_in_glyph: bool,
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
                self.paint(word, depth, effort)?;
                true
            }
            b"W" => self.pending_clip(ops, FillRule::NonZero),
            b"W*" => self.pending_clip(ops, FillRule::EvenOdd),
            // Colour, which an uncoloured Type 3 glyph does not set (ISO
            // 32000-2 §9.6.4).
            b"g" | b"G" | b"rg" | b"RG" | b"k" | b"K" | b"cs" | b"CS" | b"sc" | b"scn" | b"SC"
            | b"SCN"
                if self.uncoloured =>
            {
                true
            }
            b"g" => self.device_colour(ops, Space::Gray, false),
            b"G" => self.device_colour(ops, Space::Gray, true),
            b"rg" => self.device_colour(ops, Space::Rgb, false),
            b"RG" => self.device_colour(ops, Space::Rgb, true),
            b"k" => self.device_colour(ops, Space::Cmyk, false),
            b"K" => self.device_colour(ops, Space::Cmyk, true),
            b"cs" => self.colour_space(ops, false, resources, effort)?,
            b"CS" => self.colour_space(ops, true, resources, effort)?,
            b"sc" => self.colour(ops, false, false, resources, effort)?,
            b"scn" => self.colour(ops, false, true, resources, effort)?,
            b"SC" => self.colour(ops, true, false, resources, effort)?,
            b"SCN" => self.colour(ops, true, true, resources, effort)?,
            // XObjects.
            b"Do" => match ops.name() {
                Some(name) => {
                    self.xobject(name, resources, depth, effort)?;
                    true
                }
                None => false,
            },
            // Text (§6.4).
            b"BT" => {
                if ops.len() == 0 {
                    // A text object left open is closed where the next
                    // begins.
                    self.end_text(depth)?;
                    self.text_matrix = Matrix::IDENTITY;
                    self.line_matrix = Matrix::IDENTITY;
                }
                ops.len() == 0
            }
            b"ET" => {
                if ops.len() == 0 {
                    self.end_text(depth)?;
                }
                ops.len() == 0
            }
            b"T*" => {
                if ops.len() == 0 {
                    self.next_line(0.0, -self.state.text.leading);
                }
                ops.len() == 0
            }
            b"Tc" => self.set(ops.numbers::<1>(), |s, [v]| s.text.char_spacing = v),
            b"Tw" => self.set(ops.numbers::<1>(), |s, [v]| s.text.word_spacing = v),
            b"Tz" => self.set(ops.numbers::<1>(), |s, [v]| s.text.scale = v / 100.0),
            b"TL" => self.set(ops.numbers::<1>(), |s, [v]| s.text.leading = v),
            b"Ts" => self.set(ops.numbers::<1>(), |s, [v]| s.text.rise = v),
            b"Tr" => self.set(ops.numbers::<1>(), |s, [v]| {
                if (0.0..=7.0).contains(&v) && v == f64::from(v as u8) {
                    s.text.render = v as u8;
                }
            }),
            b"Td" | b"TD" => match ops.numbers::<2>() {
                Some([x, y]) => {
                    if word == b"TD" {
                        self.state.text.leading = -y;
                    }
                    self.next_line(x, y);
                    true
                }
                None => false,
            },
            b"Tm" => match ops.numbers::<6>() {
                Some([a, b, c, d, e, f]) => {
                    let m = Matrix { a, b, c, d, e, f };
                    if m.is_finite() {
                        self.text_matrix = m;
                        self.line_matrix = m;
                    }
                    true
                }
                None => false,
            },
            b"Tf" => match (ops.len(), ops.get(0), ops.number(1)) {
                (2, Some(Operand::Name(raw)), Some(size)) => {
                    self.select_font(raw, size, resources, effort)?;
                    true
                }
                _ => false,
            },
            b"Tj" => match (ops.len(), ops.get(0)) {
                (1, Some(Operand::String(raw, hex))) => {
                    self.show(raw, hex, depth, resources, effort)?;
                    true
                }
                _ => false,
            },
            b"'" => match (ops.len(), ops.get(0)) {
                (1, Some(Operand::String(raw, hex))) => {
                    self.next_line(0.0, -self.state.text.leading);
                    self.show(raw, hex, depth, resources, effort)?;
                    true
                }
                _ => false,
            },
            b"\"" => match (ops.len(), ops.number(0), ops.number(1), ops.get(2)) {
                (3, Some(aw), Some(ac), Some(Operand::String(raw, hex))) => {
                    self.state.text.word_spacing = aw;
                    self.state.text.char_spacing = ac;
                    self.next_line(0.0, -self.state.text.leading);
                    self.show(raw, hex, depth, resources, effort)?;
                    true
                }
                _ => false,
            },
            b"TJ" => match (ops.len(), ops.array(0)) {
                // Strings and finite numbers only: a nested array or
                // dictionary is no operand of TJ (ISO 32000-2 Table 107).
                (1, Some(entries))
                    if entries.iter().all(|e| match e {
                        Operand::String(..) | Operand::Int(_) => true,
                        Operand::Real(r) => r.is_finite(),
                        _ => false,
                    }) =>
                {
                    for entry in entries {
                        match *entry {
                            Operand::String(raw, hex) => {
                                self.show(raw, hex, depth, resources, effort)?
                            }
                            Operand::Int(i) => self.adjust(i as f64),
                            Operand::Real(r) => self.adjust(r),
                            _ => {}
                        }
                    }
                    true
                }
                _ => false,
            },
            b"d0" => ops.numbers::<2>().is_some(),
            b"d1" => {
                let known = ops.numbers::<6>().is_some();
                // Only a glyph's first operator: the glyph is uncoloured,
                // a stencil in the colour it is shown with, its strokes
                // too.
                if known && first_in_glyph {
                    self.uncoloured = true;
                    self.state.stroke = self.state.fill;
                    self.state.stroke_alpha = self.state.fill_alpha;
                }
                known
            }
            // An uncoloured glyph paints no shading of its own.
            b"sh" if self.uncoloured => ops.name().is_some(),
            b"sh" => {
                let known = ops.name().is_some();
                if let Some(name) = ops.name() {
                    self.sh(name, resources, effort)?;
                }
                known
            }
            // Marked content, its depth kept for `/ActualText`.
            b"MP" => ops.name().is_some(),
            b"BMC" => {
                let known = ops.name().is_some();
                if known {
                    self.marked = self.marked.saturating_add(1);
                }
                known
            }
            b"DP" | b"BDC" => {
                let known = ops.len() == 2
                    && matches!(ops.get(0), Some(Operand::Name(_)))
                    && matches!(ops.get(1), Some(Operand::Name(_) | Operand::Dict(_)));
                if known && word == b"BDC" {
                    self.begin_marked(ops, resources, effort)?;
                }
                known
            }
            b"EMC" => {
                if ops.len() == 0 {
                    self.end_marked();
                }
                ops.len() == 0
            }
            _ => return Ok(false),
        };
        Ok(ok)
    }

    /// `Td`: the next line, offset from the start of this one.
    fn next_line(&mut self, x: f64, y: f64) {
        let m = translate(x, y).then(&self.line_matrix);
        if m.is_finite() {
            self.line_matrix = m;
            self.text_matrix = m;
        }
    }

    /// A `TJ` number: thousandths of the font size, moving back across,
    /// horizontally scaled, or in a vertical font down the column
    /// (§9.4.4).
    fn adjust(&mut self, n: f64) {
        let text = &self.state.text;
        let vertical = text
            .font
            .and_then(|at| self.fonts.get(at))
            .and_then(|(_, font)| font.as_ref())
            .is_some_and(Loaded::vertical);
        let by = -n / 1000.0 * text.size;
        let step = match vertical {
            true => translate(0.0, by),
            false => translate(by * text.scale, 0.0),
        };
        let m = step.then(&self.text_matrix);
        if m.is_finite() {
            self.text_matrix = m;
        }
    }

    /// `Tf`: the font a resource names, at `size`.
    fn select_font(
        &mut self,
        raw: &[u8],
        size: f64,
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        self.state.text.size = size;
        self.state.text.font = None;
        match self.resource(resources, b"Font", raw, effort)? {
            Some(value) => self.state.text.font = self.font(value, effort)?,
            None => self.missing.add(Missing::RESOURCE),
        }
        Ok(())
    }

    /// The place among the page's fonts of the font `value` names, read
    /// the first time it is used; none past `MAX_FONTS`.
    fn font(&mut self, value: Value, effort: &mut Effort) -> Result<Option<usize>, Error> {
        let value = self.doc.resolve(value, effort)?;
        effort.charge_len(self.fonts.len())?;
        if let Some(at) = self.fonts.iter().position(|(v, _)| *v == value) {
            return Ok(Some(at));
        }
        if self.fonts.len() >= MAX_FONTS {
            self.missing.add(Missing::BOUND);
            return Ok(None);
        }
        let mut cx = Context {
            doc: &mut *self.doc,
            budget: self.budget,
            limit: self.limit,
        };
        // A font that is not one this reader shows, or does not read, is
        // kept as none, so it is read once.
        let font = match text::load(&mut cx, &mut *self.device, value, effort) {
            Ok(Ok(font)) => Some(font),
            Ok(Err(Unusable::Kind)) => None,
            Err(error) if !error.stops() => None,
            Err(error) => return Err(error),
        };
        let at = self.fonts.len();
        self.fonts.try_push((value, font))?;
        Ok(Some(at))
    }

    /// `BDC`: one level of marked content deeper; with `/ActualText`
    /// (inline, or in the named `/Properties` list) and no span already
    /// open, a span begins whose text replaces its glyphs'.
    fn begin_marked(
        &mut self,
        ops: &Operands<'_, '_>,
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        self.marked = self.marked.saturating_add(1);
        if self.actual.is_some() {
            return Ok(());
        }
        let mut raw = BudgetVec::new(self.budget)?;
        let mut found = false;
        match ops.get(1) {
            // The dictionary's own entries, key and value in turn, a
            // nested container's skipped whole; its keys decoded.
            Some(Operand::Dict(len)) => {
                let entries = ops.after(1);
                let entries = entries.get(..len as usize).unwrap_or(entries);
                effort.charge_len(entries.len())?;
                let width = |o: &Operand<'_>| match o {
                    Operand::Array(n) | Operand::Dict(n) => 1 + *n as usize,
                    _ => 1,
                };
                let mut at = 0usize;
                let mut text = None;
                // As the store reads a dictionary: a stray item that is not a
                // name is passed over whole; the first `/ActualText` decides,
                // a value that is not a string giving none.
                while let Some(key) = entries.get(at) {
                    let Operand::Name(raw) = key else {
                        at += width(key);
                        continue;
                    };
                    let Some(value) = entries.get(at + 1) else {
                        break;
                    };
                    let mut buffer = [0u8; 256];
                    if decoded(raw, &mut buffer) == Some(b"ActualText") {
                        if let Operand::String(bytes, hex) = value {
                            text = Some((*bytes, *hex));
                        }
                        break;
                    }
                    at += 1 + width(value);
                }
                if let Some((bytes, hex)) = text {
                    effort.charge_len(bytes.len())?;
                    let mut refused = None;
                    let mut put = |b: u8| {
                        if refused.is_none() {
                            if let Err(error) = raw.try_push(b) {
                                refused = Some(error);
                            }
                        }
                    };
                    if hex {
                        decode_hex(bytes, &mut put);
                    } else {
                        decode_literal(bytes, &mut put);
                    }
                    if let Some(error) = refused {
                        return Err(error.into());
                    }
                    found = true;
                }
            }
            Some(Operand::Name(name)) => {
                if let Some(list) = self.resource(resources, b"Properties", name, effort)? {
                    if let Some(list) = self.doc.dict(list, effort)? {
                        let text = self.doc.get(list, b"ActualText", effort)?;
                        if let Object::String(bytes) = self.doc.object(text) {
                            effort.charge_len(bytes.len())?;
                            raw.try_extend_from_slice(bytes)?;
                            found = true;
                        }
                    }
                }
            }
            _ => {}
        }
        if !found {
            return Ok(());
        }
        self.actual_text.clear();
        let out = &mut self.actual_text;
        text::text_string(raw.as_slice(), &mut |c| {
            let mut buffer = [0u8; 4];
            out.try_extend_from_slice(c.encode_utf8(&mut buffer).as_bytes())?;
            Ok(())
        })?;
        self.actual = Some(self.marked);
        self.actual_pending = true;
        Ok(())
    }

    /// `EMC`: one level shallower, ending the span that began there.
    fn end_marked(&mut self) {
        // Marked content does not span streams (ISO 32000-2 §14.6.1): an
        // `EMC` closes nothing its stream did not open.
        if self.marked <= self.marked_base {
            return;
        }
        if self.actual == Some(self.marked) {
            self.actual = None;
            self.actual_pending = false;
            self.actual_text.clear();
        }
        self.marked -= 1;
    }

    /// Ends a text object of the stream at `depth`: the clip its glyphs
    /// in a clipping mode make is pushed, to be popped as any clip is.
    fn end_text(&mut self, depth: usize) -> Result<(), Error> {
        if self.text_clip == Some(depth) {
            self.text_clip = None;
            self.device.push_text_clip()?;
            self.state.clips += 1;
        }
        Ok(())
    }

    /// Shows a string in a Type 3 font: each code's glyph handed to the
    /// device for its text, then its procedure played, and the text
    /// matrix moved past it.
    fn show_type3(
        &mut self,
        depth: usize,
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        let text = self.state.text;
        let Some(index) = text.font else {
            return Ok(());
        };
        // A Type 3 glyph has no outline to clip by; a font whose base
        // encoding this reader lacks is approximate.
        let approximate = self
            .fonts
            .get(index)
            .and_then(|(_, font)| font.as_ref())
            .is_some_and(Loaded::approximate);
        if (text.render >= 4 || approximate) && !self.shown.is_empty() {
            self.missing.add(Missing::TEXT);
        }
        // The string's bytes are kept apart, as a glyph may show its own.
        let bytes = core::mem::replace(&mut self.shown, BudgetVec::new(self.budget)?);
        let result = self.type3_glyphs(&bytes, index, depth, resources, effort);
        self.shown = bytes;
        result
    }

    fn type3_glyphs(
        &mut self,
        bytes: &[u8],
        index: usize,
        depth: usize,
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        let text = self.state.text;
        let size = Matrix {
            a: text.size * text.scale,
            b: 0.0,
            c: 0.0,
            d: text.size,
            e: 0.0,
            f: text.rise,
        };
        let mut tm = self.text_matrix;
        for &code in bytes {
            effort.charge(1)?;
            let c = usize::from(code);
            let Some((_, Some(Loaded::Type3(font)))) = self.fonts.get(index) else {
                break;
            };
            let proc = font.procs.get(c).copied().unwrap_or(Value::NULL);
            let (matrix, own) = (font.matrix, font.resources);
            let shown = font.texts.get(c).copied().unwrap_or(Text::EMPTY);
            let width = font.widths.get(c).copied().unwrap_or(0.0);
            let em = size.then(&tm);
            if em.is_finite() {
                self.device.glyph(&Glyph {
                    source: GlyphSource::Played,
                    advance: (width, 0.0),
                    continuation: self.actual.is_some() && !self.actual_pending,
                    text: match (self.actual, core::mem::take(&mut self.actual_pending)) {
                        (None, _) => shown.as_str(),
                        (Some(_), true) => core::str::from_utf8(&self.actual_text).unwrap_or(""),
                        (Some(_), false) => "",
                    },
                    em,
                    ctm: self.state.ctm,
                    fill: None,
                    stroke: None,
                    clip: false,
                })?;
                // Invisible text plays nothing.
                if !matches!(text.render, 3 | 7) && proc != Value::NULL {
                    self.play_glyph(proc, matrix.then(&em), own.or(resources), depth, effort)?;
                }
            } else if !matches!(text.render, 3 | 7) && proc != Value::NULL {
                // A glyph that cannot be placed is not drawn.
                self.missing.add(Missing::TEXT);
            }
            let word = if code == b' ' { text.word_spacing } else { 0.0 };
            let moved = translate(
                (width * text.size + text.char_spacing + word) * text.scale,
                0.0,
            )
            .then(&tm);
            if moved.is_finite() {
                tm = moved;
            }
        }
        self.text_matrix = tm;
        Ok(())
    }

    /// Plays a Type 3 glyph's procedure as a form is played, under
    /// `matrix` (glyph space to user space), a level deeper; the text and
    /// line matrices and whether a glyph is uncoloured are the caller's
    /// again after it.
    fn play_glyph(
        &mut self,
        proc: Value,
        matrix: Matrix,
        resources: Option<Dict>,
        depth: usize,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        if depth >= MAX_FORM_DEPTH {
            self.missing.add(Missing::RESOURCE);
            return Ok(());
        }
        let Some(decoded) =
            crate::function::lenient(self.doc.stream(proc, self.limit, self.budget, effort))?
        else {
            self.missing.add(Missing::TEXT);
            return Ok(());
        };
        if decoded.image.is_some() {
            self.missing.add(Missing::TEXT);
            return Ok(());
        }
        // A glyph whose transform would not be finite is not played.
        let ctm = matrix.then(&self.state.ctm);
        if !ctm.is_finite() {
            self.missing.add(Missing::TEXT);
            return Ok(());
        }
        let base = self.saved.len();
        let mut saved = self.state;
        saved.pool = self.pool.len();
        self.saved.try_push(saved)?;
        self.state.clips = 0;
        self.state.group = false;
        self.state.ctm = ctm;
        let outer = (
            self.text_matrix,
            self.line_matrix,
            self.in_glyph,
            self.uncoloured,
        );
        // Its own text matrices; an uncoloured glyph's colour holds in
        // what it plays.
        self.text_matrix = Matrix::IDENTITY;
        self.line_matrix = Matrix::IDENTITY;
        self.in_glyph = true;
        self.clear_path();
        let result = self.play(decoded.bytes(), resources, depth + 1, effort);
        let unwound = self.unwind_to(base);
        (
            self.text_matrix,
            self.line_matrix,
            self.in_glyph,
            self.uncoloured,
        ) = outer;
        self.clear_path();
        result.and(unwound)
    }

    /// Shows a string: each code's glyph handed to the device and the
    /// text matrix moved past it (ISO 32000-2 §9.4.4).
    fn show(
        &mut self,
        raw: &[u8],
        hex: bool,
        depth: usize,
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        effort.charge_len(raw.len())?;
        self.shown.clear();
        let mut refused = None;
        let shown = &mut self.shown;
        let mut put = |b: u8| {
            if refused.is_none() {
                if let Err(error) = shown.try_push(b) {
                    refused = Some(error);
                }
            }
        };
        if hex {
            decode_hex(raw, &mut put);
        } else {
            decode_literal(raw, &mut put);
        }
        if let Some(error) = refused {
            return Err(error.into());
        }
        let text = self.state.text;
        let Some(Some(font)) = text
            .font
            .and_then(|at| self.fonts.get(at))
            .map(|(_, font)| font.as_ref())
        else {
            if !self.shown.is_empty() {
                self.missing.add(Missing::TEXT);
            }
            return Ok(());
        };
        if matches!(font, Loaded::Type3(_)) {
            return self.show_type3(depth, resources, effort);
        }
        if font.approximate() && !self.shown.is_empty() {
            self.missing.add(Missing::TEXT);
        }
        // The clipping modes' glyphs join the text object's clip; one
        // shown while another stream's text object holds a clip (a Type 3
        // glyph's, a form's inside an open text object) cannot join it,
        // and is drawn unclipped and reported.
        let clipping = text.render >= 4;
        let clip = clipping && self.text_clip.is_none_or(|d| d == depth);
        if clipping && !clip && !self.shown.is_empty() {
            self.missing.add(Missing::TEXT);
        }
        let fills = matches!(text.render, 0 | 2 | 4 | 6) && self.state.fill.visible;
        // Text in a pattern is drawn in black, and reported.
        let patterned = (fills && self.state.fill.pattern.is_some())
            || (matches!(text.render, 1 | 2 | 5 | 6) && self.state.stroke.pattern.is_some());
        if patterned && !self.shown.is_empty() {
            self.missing.add(Missing::SHADING);
        }
        let strokes = matches!(text.render, 1 | 2 | 5 | 6) && self.state.stroke.visible;
        let fill = fills.then(|| rgba(self.state.fill, self.state.fill_alpha));
        let (start, len) = self.state.dash;
        let line = Line {
            width: self.state.width,
            cap: self.state.cap,
            join: self.state.join,
            miter_limit: self.state.miter_limit,
            dash: self.pool.get(start..start + len).unwrap_or(&[]),
            dash_phase: self.state.dash_phase,
        };
        let stroke = strokes.then(|| (rgba(self.state.stroke, self.state.stroke_alpha), line));
        let size = Matrix {
            a: text.size * text.scale,
            b: 0.0,
            c: 0.0,
            d: text.size,
            e: 0.0,
            f: text.rise,
        };
        let mut tm = self.text_matrix;
        let mut rest = self.shown.as_slice();
        while !rest.is_empty() {
            let next = font.next(rest, effort)?;
            rest = rest.get(next.len..).unwrap_or(&[]);
            // A vertical glyph's origin is its position vector away
            // (ISO 32000-2 §9.7.4.3).
            let em = match next.vertical {
                Some(v) => translate(-v.vx / 1000.0, -v.vy / 1000.0)
                    .then(&size)
                    .then(&tm),
                None => size.then(&tm),
            };
            if em.is_finite() {
                self.device.glyph(&Glyph {
                    source: next.source,
                    advance: match next.vertical {
                        Some(v) => (0.0, v.w1y / 1000.0),
                        None => (next.width / 1000.0, 0.0),
                    },
                    continuation: self.actual.is_some() && !self.actual_pending,
                    text: match (self.actual, core::mem::take(&mut self.actual_pending)) {
                        (None, _) => next.text.as_str(),
                        // The span's first glyph takes its text, the rest none.
                        (Some(_), true) => core::str::from_utf8(&self.actual_text).unwrap_or(""),
                        (Some(_), false) => "",
                    },
                    clip,
                    em,
                    ctm: self.state.ctm,
                    fill,
                    stroke,
                })?;
                if clip && self.text_clip.is_none() {
                    self.text_clip = Some(depth);
                }
            }
            // The glyph's advance, then the spacing, a word's only after
            // the single-byte code 32; across, horizontally scaled, or
            // down.
            let word = if next.space { text.word_spacing } else { 0.0 };
            let moved = match next.vertical {
                Some(v) => translate(0.0, v.w1y / 1000.0 * text.size + text.char_spacing + word),
                None => translate(
                    (next.width / 1000.0 * text.size + text.char_spacing + word) * text.scale,
                    0.0,
                ),
            }
            .then(&tm);
            if moved.is_finite() {
                tm = moved;
            }
        }
        self.text_matrix = tm;
        Ok(())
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
        self.state.group = false;
        Ok(())
    }

    fn restore(&mut self) -> Result<(), Error> {
        if self.saved.is_empty() {
            return Ok(());
        }
        self.pop_clips()?;
        // The group this state opened ends once its clips are popped; a
        // refusal leaves it open, for the unwinding to end again.
        if self.state.group {
            self.device.end_group()?;
            self.state.group = false;
            self.groups = self.groups.saturating_sub(1);
        }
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

    /// Pops every state, ending the groups and popping the clips each
    /// opened, at the end of the page.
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
        // `/Font [font size]`, as `Tf` sets them.
        let font = self.doc.get(dict, b"Font", effort)?;
        if let Object::Array(pair) = self.doc.object(font) {
            if let (Some(font), Some(size)) = (pair.get(0), pair.get(1)) {
                let size = self.doc.resolve(size, effort)?;
                if let Some(size) = self.doc.number(size).filter(|s| s.is_finite()) {
                    self.state.text.size = size;
                    self.state.text.font = self.font(font, effort)?;
                }
            }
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

    fn paint(&mut self, word: &[u8], depth: usize, effort: &mut Effort) -> Result<(), Error> {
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
                let ctm = self.state.ctm;
                // A shading pattern is read when it paints, its stops at
                // the alpha.
                // A tiling pattern paints its cells under a clip of the path,
                // which they clear: the path and its pending clip are kept
                // aside for the stroke and clip that follow.
                let pattern = self.state.fill.pattern;
                let tiled = match pattern {
                    Some(pattern) if self.tiling(pattern.0) => {
                        let path = core::mem::replace(&mut self.path, BudgetVec::new(self.budget)?);
                        let kept = (self.current, self.start, self.clip);
                        let result = self.tile(pattern, path.as_slice(), rule, depth, effort);
                        self.path = path;
                        (self.current, self.start, self.clip) = kept;
                        result?;
                        true
                    }
                    _ => false,
                };
                let fill_shading = match (tiled, self.state.fill.pattern) {
                    (false, Some(pattern)) => {
                        self.pattern_shading(pattern, self.state.fill_alpha, effort)?
                    }
                    _ => None,
                };
                match (&fill_shading, self.state.fill.pattern) {
                    (Some((read, transform)), _) => {
                        let shading = Shading {
                            kind: read.kind,
                            extend: read.extend,
                            stops: read.stops.as_slice(),
                            transform: *transform,
                        };
                        let area = Area::Fill(self.path.as_slice(), rule, &ctm);
                        self.device.shade(area, &shading)?;
                    }
                    // A pattern that does not read paints nothing.
                    (None, Some(_)) => {}
                    (None, None) => {
                        let colour = rgba(self.state.fill, self.state.fill_alpha);
                        self.device.fill(self.path.as_slice(), rule, &ctm, colour)?;
                    }
                }
            }
            if stroke && self.state.stroke.visible {
                // A stroke in a tiling pattern is not painted (§6.6).
                let stroke_shading = match self.state.stroke.pattern {
                    Some(pattern) if self.tiling(pattern.0) => {
                        self.missing.add(Missing::SHADING);
                        None
                    }
                    Some(pattern) => {
                        self.pattern_shading(pattern, self.state.stroke_alpha, effort)?
                    }
                    None => None,
                };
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
                let ctm = self.state.ctm;
                match (&stroke_shading, self.state.stroke.pattern) {
                    (Some((read, transform)), _) => {
                        let shading = Shading {
                            kind: read.kind,
                            extend: read.extend,
                            stops: read.stops.as_slice(),
                            transform: *transform,
                        };
                        let area = Area::Stroke(self.path.as_slice(), &line, &ctm);
                        self.device.shade(area, &shading)?;
                    }
                    (None, Some(_)) => {}
                    (None, None) => {
                        self.device
                            .stroke(self.path.as_slice(), &line, &ctm, colour)?;
                    }
                }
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
            pattern: None,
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
        // A Pattern space begins with a pattern that paints nothing
        // (§8.7.3.1).
        let visible =
            space != Space::Pattern && colour::paints(&mut self.context(), space, effort)?;
        let paint = Paint {
            space,
            rgb,
            visible,
            pattern: None,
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

    /// The pattern a resource names: a shading pattern, or a coloured
    /// tiling pattern (§6.6). An uncoloured tiling pattern, or one that is
    /// not a pattern, is reported. Its content is read when it paints.
    fn pattern(
        &mut self,
        raw: &[u8],
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<Option<Value>, Error> {
        let Some(value) = self.resource(resources, b"Pattern", raw, effort)? else {
            self.missing.add(Missing::SHADING);
            return Ok(None);
        };
        let value = self.doc.resolve(value, effort)?;
        let painted = match self.doc.object(value) {
            Object::Dict(dict) => {
                matches!(self.doc.get_int(dict, b"PatternType", effort)?, Some(2))
            }
            Object::Stream(stream) => {
                let dict = stream.dict();
                matches!(self.doc.get_int(dict, b"PatternType", effort)?, Some(1))
                    && matches!(self.doc.get_int(dict, b"PaintType", effort)?, Some(1))
            }
            _ => false,
        };
        if !painted {
            self.missing.add(Missing::SHADING);
            return Ok(None);
        }
        Ok(Some(value))
    }

    /// Whether a pattern is a tiling one.
    fn tiling(&self, pattern: Value) -> bool {
        matches!(self.doc.object(pattern), Object::Stream(_))
    }

    /// Fills `path` with a coloured tiling pattern (§8.7.3.2): the path
    /// pushed as a clip, then each cell its box overlaps played, at most
    /// `MAX_TILES`, all counted and charged before any is painted.
    fn tile(
        &mut self,
        (pattern, base): (Value, Matrix),
        path: &[Segment],
        rule: FillRule,
        depth: usize,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        if depth >= MAX_FORM_DEPTH {
            self.missing.add(Missing::RESOURCE);
            return Ok(());
        }
        let Object::Stream(stream) = self.doc.object(pattern) else {
            return Ok(());
        };
        let dict = stream.dict();
        let xs = self.doc.get_number(dict, b"XStep", effort)?;
        let ys = self.doc.get_number(dict, b"YStep", effort)?;
        let bbox = self.rect(dict, b"BBox", effort)?;
        let matrix = self.matrix(dict, effort)?.then(&base);
        let det = matrix.a * matrix.d - matrix.b * matrix.c;
        let usable = matches!((xs, ys), (Some(x), Some(y)) if x != 0.0 && y != 0.0 && x.is_finite() && y.is_finite())
            && matrix.is_finite()
            && det != 0.0
            && det.is_finite();
        let (Some(xs), Some(ys), Some([bx0, by0, bx1, by1]), true) = (xs, ys, bbox, usable) else {
            self.missing.add(Missing::SHADING);
            return Ok(());
        };
        // The cell's content, decoded once.
        let own = self.doc.get(dict, b"Resources", effort)?;
        let resources = self.doc.dict(own, effort)?;
        let decoded =
            crate::function::lenient(self.doc.stream(pattern, self.limit, self.budget, effort))?;
        let Some(decoded) = decoded.filter(|d| d.image.is_none()) else {
            self.missing.add(Missing::SHADING);
            return Ok(());
        };
        // Each point of the path, its curves' control points counted, taken
        // into pattern space; a point past binary64 there bounds nothing.
        effort.charge_len(path.len())?;
        let inverse = |(x, y): (f64, f64)| {
            let (x, y) = (x - matrix.e, y - matrix.f);
            (
                (matrix.d * x - matrix.c * y) / det,
                (matrix.a * y - matrix.b * x) / det,
            )
        };
        let ctm = self.state.ctm;
        let (mut qx0, mut qy0, mut qx1, mut qy1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        let mut any = false;
        for segment in path {
            let points: [(f64, f64); 3] = match *segment {
                Segment::Move(x, y) | Segment::Line(x, y) => [(x, y); 3],
                Segment::Curve(x1, y1, x2, y2, x3, y3) => [(x1, y1), (x2, y2), (x3, y3)],
                Segment::Close => continue,
            };
            for p in points {
                let (x, y) = inverse(ctm.apply(p.0, p.1));
                if !(x.is_finite() && y.is_finite()) {
                    self.missing.add(Missing::BOUND);
                    return Ok(());
                }
                any = true;
                qx0 = qx0.min(x);
                qy0 = qy0.min(y);
                qx1 = qx1.max(x);
                qy1 = qy1.max(y);
            }
        }
        if !any {
            return Ok(());
        }
        // The cells whose boxes, stepped k times, meet that box.
        let (kx0, kx1, ky0, ky1) =
            match (cells(qx0, qx1, bx0, bx1, xs), cells(qy0, qy1, by0, by1, ys)) {
                (Cells::Empty, _) | (_, Cells::Empty) => return Ok(()),
                (Cells::Range(kx0, kx1), Cells::Range(ky0, ky1)) => (kx0, kx1, ky0, ky1),
                _ => {
                    self.missing.add(Missing::BOUND);
                    return Ok(());
                }
            };
        let count = (kx1 - kx0 + 1).saturating_mul(ky1 - ky0 + 1);
        if count > MAX_TILES as i64 {
            self.missing.add(Missing::BOUND);
            return Ok(());
        }
        effort.charge(u64::try_from(count).unwrap_or(u64::MAX))?;
        // Under a clip of the path, in a state of their own whatever bound
        // the stack is at, as a form's is.
        let base_len = self.saved.len();
        let mut saved = self.state;
        saved.pool = self.pool.len();
        self.saved.try_push(saved)?;
        self.state.clips = 0;
        self.state.group = false;
        let outer = (self.text_matrix, self.line_matrix, self.uncoloured);
        let result = self.cells_in(
            Tiling {
                bytes: decoded.bytes(),
                resources,
                bbox: [bx0, by0, bx1, by1],
                matrix,
                step: (xs, ys),
                range: (kx0, kx1, ky0, ky1),
            },
            path,
            rule,
            depth,
            effort,
        );
        let unwound = self.unwind_to(base_len);
        (self.text_matrix, self.line_matrix, self.uncoloured) = outer;
        result.and(unwound)
    }

    fn cells_in(
        &mut self,
        tiling: Tiling<'_>,
        path: &[Segment],
        rule: FillRule,
        depth: usize,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        self.device.push_clip(path, rule, &self.state.ctm)?;
        self.state.clips += 1;
        // A cell begins in the default state, its paints black, at the
        // fill's alpha, its colours its own (§8.7.3.2).
        let alpha = self.state.fill_alpha;
        let (kx0, kx1, ky0, ky1) = tiling.range;
        let [bx0, by0, bx1, by1] = tiling.bbox;
        let rect = [
            Segment::Move(bx0, by0),
            Segment::Line(bx1, by0),
            Segment::Line(bx1, by1),
            Segment::Line(bx0, by1),
            Segment::Close,
        ];
        for ky in ky0..=ky1 {
            for kx in kx0..=kx1 {
                let cell = translate(kx as f64 * tiling.step.0, ky as f64 * tiling.step.1)
                    .then(&tiling.matrix);
                if !cell.is_finite() {
                    // A cell past binary64 is not drawn, and reported.
                    self.missing.add(Missing::BOUND);
                    continue;
                }
                let base_len = self.saved.len();
                let mut saved = self.state;
                saved.pool = self.pool.len();
                self.saved.try_push(saved)?;
                let mut fresh = State::initial();
                fresh.ctm = cell;
                fresh.fill_alpha = alpha;
                fresh.stroke_alpha = alpha;
                fresh.pool = self.pool.len();
                self.state = fresh;
                self.text_matrix = Matrix::IDENTITY;
                self.line_matrix = Matrix::IDENTITY;
                self.uncoloured = false;
                self.clear_path();
                let pushed = self.device.push_clip(&rect, FillRule::NonZero, &cell);
                let result = pushed.and_then(|()| {
                    self.state.clips += 1;
                    self.play(tiling.bytes, tiling.resources, depth + 1, effort)
                });
                let unwound = self.unwind_to(base_len);
                self.clear_path();
                result.and(unwound)?;
            }
        }
        Ok(())
    }

    /// A shading pattern's shading, its stops at `alpha`, and its
    /// transform: the pattern's matrix onto the space its stream began in
    /// when it was set (§8.7.3.1); none where it marks nothing, and none,
    /// reported, where it does not read.
    fn pattern_shading(
        &mut self,
        (pattern, base): (Value, Matrix),
        alpha: f32,
        effort: &mut Effort,
    ) -> Result<Option<(shading::Read, Matrix)>, Error> {
        let Some(dict) = self.doc.dict(pattern, effort)? else {
            self.missing.add(Missing::SHADING);
            return Ok(None);
        };
        let matrix = self.matrix(dict, effort)?.then(&base);
        let value = self.doc.get(dict, b"Shading", effort)?;
        let read = shading::read(&mut self.context(), value, effort)?;
        match (read, matrix.is_finite()) {
            (Some(read), _) if !read.visible => Ok(None),
            (Some(mut read), true) => {
                for stop in read.stops.iter_mut() {
                    stop.a = alpha;
                }
                Ok(Some((read, matrix)))
            }
            _ => {
                self.missing.add(Missing::SHADING);
                Ok(None)
            }
        }
    }

    /// `sh`: a shading painted over the clip, in user space, at the fill
    /// alpha.
    fn sh(
        &mut self,
        raw: &[u8],
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        let Some(value) = self.resource(resources, b"Shading", raw, effort)? else {
            self.missing.add(Missing::SHADING);
            return Ok(());
        };
        let Some(mut read) = shading::read(&mut self.context(), value, effort)? else {
            self.missing.add(Missing::SHADING);
            return Ok(());
        };
        if !read.visible {
            return Ok(());
        }
        for stop in read.stops.iter_mut() {
            stop.a = self.state.fill_alpha;
        }
        let shading = Shading {
            kind: read.kind,
            extend: read.extend,
            stops: read.stops.as_slice(),
            transform: self.state.ctm,
        };
        self.device.shade(Area::Clip, &shading)
    }

    /// `sc` and `SC`, or with `named` `scn` and `SCN`, which alone take a
    /// pattern's name.
    fn colour(
        &mut self,
        ops: &Operands<'_, '_>,
        stroke: bool,
        named: bool,
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<bool, Error> {
        let space = if stroke {
            self.state.stroke.space
        } else {
            self.state.fill.space
        };
        let last = ops.len().checked_sub(1);
        // A pattern by name (§8.7.3), in a Pattern space alone, any
        // operands before it numbers: a shading or coloured tiling pattern,
        // which takes none, is painted; an uncoloured tiling pattern is
        // not yet, and is reported.
        if let (true, Some(Operand::Name(name))) = (named, last.and_then(|l| ops.get(l))) {
            let before = ops.len().saturating_sub(1);
            if space != Space::Pattern || !(0..before).all(|i| ops.number(i).is_some()) {
                return Ok(false);
            }
            let pattern = self.pattern(name, resources, effort)?;
            if pattern.is_some() && before != 0 {
                return Ok(false);
            }
            let paint = Paint {
                space: Space::Pattern,
                rgb: [0.0; 3],
                visible: pattern.is_some(),
                pattern: pattern.map(|p| (p, self.pattern_base)),
            };
            if stroke {
                self.state.stroke = paint;
            } else {
                self.state.fill = paint;
            }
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
            // A Pattern space takes a pattern's name, never numbers alone.
            Space::Pattern => return Ok(false),
            Space::Other => {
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
            pattern: None,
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
        self.form(value, dict, resources, depth, effort)
    }

    /// Draws a page's annotations (DESIGN.md §6.5): each one shown on
    /// screen by its normal appearance, mapped onto its rectangle, in a
    /// fresh graphics state with the content's clips popped.
    fn annotations(
        &mut self,
        page: Dict,
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        let annots = self.doc.get(page, b"Annots", effort)?;
        let Object::Array(annots) = self.doc.object(annots) else {
            return Ok(());
        };
        self.pop_clips()?;
        // The content's dash arrays are no annotation's.
        self.pool.clear();
        effort.charge_len(annots.len())?;
        for annot in annots.iter() {
            let Some(annot) = self.doc.dict(annot, effort)? else {
                continue;
            };
            self.annotation(annot, resources, effort)?;
        }
        Ok(())
    }

    fn annotation(
        &mut self,
        annot: Dict,
        resources: Option<Dict>,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        // Flags (ISO 32000-2 Table 167): Hidden and NoView are not shown;
        // Invisible hides only a type this reader does not know. A
        // Popup is shown by the viewer, not drawn; a Link without an
        // appearance is only an area.
        let flags = self.doc.get_int(annot, b"F", effort)?.unwrap_or(0);
        let subtype = self.doc.get(annot, b"Subtype", effort)?;
        let (known, drawn_without) = match self.doc.object(subtype) {
            Object::Name(b"Popup") => return Ok(()),
            Object::Name(b"Link") => (true, true),
            Object::Name(name) => (KNOWN_ANNOTATIONS.contains(&name), false),
            _ => (false, false),
        };
        if flags & (2 | 32) != 0 || (flags & 1 != 0 && !known) {
            return Ok(());
        }
        let Some(rect) = self.rect(annot, b"Rect", effort)? else {
            return Ok(());
        };
        // The normal appearance: a stream, or by `/AS` in a dictionary of
        // them.
        let ap = self.doc.get(annot, b"AP", effort)?;
        let mut appearance = Value::NULL;
        if let Some(ap) = self.doc.dict(ap, effort)? {
            let normal = self.doc.get(ap, b"N", effort)?;
            appearance = match self.doc.object(normal) {
                Object::Stream(_) => normal,
                Object::Dict(states) => {
                    let state = self.doc.get(annot, b"AS", effort)?;
                    let mut buffer = [0u8; 128];
                    let name = match self.doc.object(state) {
                        Object::Name(name) => buffer.get_mut(..name.len()).map(|b| {
                            b.copy_from_slice(name);
                            &*b
                        }),
                        _ => None,
                    };
                    match name {
                        Some(name) => self.doc.get(states, name, effort)?,
                        None => Value::NULL,
                    }
                }
                _ => Value::NULL,
            };
        }
        let Object::Stream(stream) = self.doc.object(appearance) else {
            if !drawn_without {
                self.missing.add(Missing::ANNOTATION);
            }
            return Ok(());
        };
        let dict = stream.dict();
        // The appearance's box through its matrix, onto the rectangle
        // (§12.5.5); a box of no area maps nowhere.
        let matrix = self.matrix(dict, effort)?;
        let Some([x0, y0, x1, y1]) = self.rect(dict, b"BBox", effort)? else {
            self.missing.add(Missing::ANNOTATION);
            return Ok(());
        };
        let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)].map(|(x, y)| matrix.apply(x, y));
        if !corners.iter().all(|(x, y)| x.is_finite() && y.is_finite()) {
            return Ok(());
        }
        let (mut bx0, mut by0, mut bx1, mut by1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for (x, y) in corners {
            bx0 = bx0.min(x);
            by0 = by0.min(y);
            bx1 = bx1.max(x);
            by1 = by1.max(y);
        }
        let [rx0, ry0, rx1, ry1] = rect;
        let (bw, bh) = (bx1 - bx0, by1 - by0);
        let (rw, rh) = (rx1 - rx0, ry1 - ry0);
        // Either box of no area, or past binary64, maps nowhere.
        let area = |w: f64, h: f64| w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0;
        if !area(bw, bh) || !area(rw, rh) {
            return Ok(());
        }
        let (sx, sy) = (rw / bw, rh / bh);
        let a = Matrix {
            a: sx,
            b: 0.0,
            c: 0.0,
            d: sy,
            e: rx0 - bx0 * sx,
            f: ry0 - by0 * sy,
        };
        // The form applies its own matrix within the mapping; neither may
        // overflow.
        if !a.is_finite() || !matrix.then(&a).is_finite() {
            return Ok(());
        }
        // A fresh state for each annotation, its text matrices too.
        self.state = State::initial();
        self.state.pool = self.pool.len();
        self.state.ctm = a;
        self.text_matrix = Matrix::IDENTITY;
        self.line_matrix = Matrix::IDENTITY;
        let result = self.form(appearance, dict, resources, 0, effort);
        self.state.ctm = Matrix::IDENTITY;
        result
    }

    /// Plays a form XObject (or an annotation's appearance) at `depth`, in
    /// a saved state of its own under the current transform.
    fn form(
        &mut self,
        value: Value,
        dict: Dict,
        resources: Option<Dict>,
        depth: usize,
        effort: &mut Effort,
    ) -> Result<(), Error> {
        if depth >= MAX_FORM_DEPTH {
            self.missing.add(Missing::RESOURCE);
            return Ok(());
        }
        let matrix = self.matrix(dict, effort)?;
        let bbox = self.rect(dict, b"BBox", effort)?;
        let own = self.doc.get(dict, b"Resources", effort)?;
        let form_resources = self.doc.dict(own, effort)?.or(resources);
        // A transparency group (ISO 32000-2 §11.6.6): its contents drawn
        // as one layer, composited at the current alpha. A knockout group
        // is drawn as a plain one.
        let group = self.doc.get(dict, b"Group", effort)?;
        let mut transparency = false;
        let mut knockout_group = false;
        if let Some(group) = self.doc.dict(group, effort)? {
            let kind = self.doc.get(group, b"S", effort)?;
            transparency = self.doc.object(kind) == Object::Name(b"Transparency");
            if transparency {
                let knockout = self.doc.get(group, b"K", effort)?;
                knockout_group = self.doc.object(knockout) == Object::Bool(true);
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
        self.state.group = false;
        let ctm = matrix.then(&self.state.ctm);
        if ctm.is_finite() {
            self.state.ctm = ctm;
        }
        // The group opens under the form's transform, its contents at full
        // opacity; past the bound it plays into its parent at the group's
        // alpha, strokes included. A knockout group is drawn as a plain one.
        if transparency && knockout_group {
            self.missing.add(Missing::TRANSPARENCY);
        }
        if transparency {
            if self.groups < MAX_GROUPS {
                let alpha = self.state.fill_alpha;
                if let Err(error) = self.device.begin_group(bbox, &self.state.ctm, alpha) {
                    let unwound = self.unwind_to(base);
                    return Err::<(), Error>(error).and(unwound);
                }
                self.groups += 1;
                self.state.group = true;
                self.state.fill_alpha = 1.0;
                self.state.stroke_alpha = 1.0;
            } else {
                self.missing.add(Missing::BOUND);
                self.state.stroke_alpha = self.state.fill_alpha;
            }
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

fn translate(x: f64, y: f64) -> Matrix {
    Matrix {
        e: x,
        f: y,
        ..Matrix::IDENTITY
    }
}

/// The annotation types ISO 32000-2 Table 171 defines, whose Invisible
/// flag does not hide them.
const KNOWN_ANNOTATIONS: &[&[u8]] = &[
    b"Text",
    b"Link",
    b"FreeText",
    b"Line",
    b"Square",
    b"Circle",
    b"Polygon",
    b"PolyLine",
    b"Highlight",
    b"Underline",
    b"Squiggly",
    b"StrikeOut",
    b"Caret",
    b"Stamp",
    b"Ink",
    b"Popup",
    b"FileAttachment",
    b"Sound",
    b"Movie",
    b"Screen",
    b"Widget",
    b"PrinterMark",
    b"TrapNet",
    b"Watermark",
    b"3D",
    b"Redact",
    b"Projection",
    b"RichMedia",
];

/// A tiling pattern ready to paint: its cell's content and resources, its
/// box, its matrix onto the page, its steps and the cells to play.
struct Tiling<'b> {
    bytes: &'b [u8],
    resources: Option<Dict>,
    bbox: [f64; 4],
    matrix: Matrix,
    step: (f64, f64),
    range: (i64, i64, i64, i64),
}

/// Which steps of a cell meet a box, in one direction.
enum Cells {
    /// None does.
    Empty,
    /// The first and last that do.
    Range(i64, i64),
    /// More than can be counted: past binary64, or `i64`'s exact floats.
    Over,
}

/// The steps `k` at which a cell `[b0, b1]` moved `k` times by `step`
/// meets `[q0, q1]` (§8.7.3.2).
fn cells(q0: f64, q1: f64, b0: f64, b1: f64, step: f64) -> Cells {
    // b0 + k step <= q1 and b1 + k step >= q0.
    let (lo, hi) = match step > 0.0 {
        true => ((q0 - b1) / step, (q1 - b0) / step),
        false => ((q1 - b0) / step, (q0 - b1) / step),
    };
    let (lo, hi) = (math::ceil(lo), math::floor(hi));
    if lo.is_finite() && hi.is_finite() && lo > hi {
        return Cells::Empty;
    }
    let fits = |v: f64| v.is_finite() && v.abs() < (1u64 << 53) as f64;
    match fits(lo) && fits(hi) {
        true => Cells::Range(lo as i64, hi as i64),
        false => Cells::Over,
    }
}
