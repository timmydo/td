//! The chrome bands td-owned windows share, over `td-draw`: the menu bar
//! with its panel, a wrapped text block, a tab strip, a button strip, a
//! slider, a status row (one line, or segments), a scrolling list and a
//! single-line text entry.
//! Each is a geometry over a `Surface` in the reference renderer's units
//! (24-pixel rows of 8x16 cells, scaled by the surface) and a painter
//! that streams the complete band inside a damage rectangle. Nothing
//! here reads a clock, a file or the environment.

use td_draw::palette::{
    BORDER, CHROME, INACTIVE_SELECTION, INK, LINE_NUMBER, MISSPELLED, PAPER, SELECTED, WARNING,
};
use td_draw::{hint, hint_run, text_run, Draw, GlyphStyle, Primitive, Rect, Scrollbar, Surface};
use td_font::prose::{Scale, CELL_HEIGHT, CELL_WIDTH};

/// A chrome row in font pixels: the bar's, a tab's, a panel row's and the
/// status row's.
pub const ROW: usize = 24;
/// A panel's width in font pixels.
pub const PANEL_WIDTH: usize = 320;
/// The rows a panel may have.
pub const PANEL_ROWS: usize = 13;
/// A tab's width in font pixels, and its close mark's.
pub const TAB_WIDTH: usize = 160;
pub const CLOSE_WIDTH: usize = 24;
/// Edge of a tab's optional leading icon, before surface scaling.
pub const TAB_ICON: usize = 16;
/// The cells a status line shows at most.
pub const STATUS_COLUMNS: usize = 512;
/// The rows a text block may reserve, and the scalars its painter visits
/// at most.
pub const BLOCK_ROWS: usize = 15;
pub const BLOCK_SCALARS: usize = BLOCK_ROWS * 73;
pub use td_draw::palette::{DISABLED, SELECTED_ROW};

/// The text inset inside a chrome row: one cell in, four pixels down.
const INSET: (i64, i64) = (8, 4);

/// A hinted button's caption sits this much higher than a plain one's,
/// and its hint's rows begin this far above its foot, in font pixels: on
/// a strip's button (`ROW` less the margins) the caption's capitals then
/// end a row above the hint, which ends a row above the bezel, and the
/// first of a descender's two rows shows.
const HINT_LIFT: i64 = 4;
const HINT_FOOT: i64 = 7;

/// The band above and below a button strip's buttons, in font pixels,
/// so two strips stacked keep their bezels apart.
pub const BUTTON_MARGIN: usize = 2;

/// A `List`'s scrollbar: the gutter reserved at its right and the track's
/// width within it, in font pixels, matching the editor's document bar.
const SCROLL_GUTTER: usize = 16;
const SCROLL_TRACK: usize = 12;

fn fill(rect: Rect, color: u32, damage: Rect, sink: &mut dyn FnMut(Draw)) {
    if let Some(area) = rect.intersection(damage) {
        sink(Draw {
            clip: area,
            primitive: Primitive::Fill { rect: area, color },
        });
    }
}

/// Fills `rect` with a `BORDER` bezel one scaled pixel wide round a `face`
/// and answers the face, the rectangle less the bezel; on a side shorter
/// than two bezels each is at most half the side. The bezel is four bands
/// and the face one fill, so damage inside the face streams no `BORDER`.
fn bezel(rect: Rect, scale: Scale, face: u32, damage: Rect, sink: &mut dyn FnMut(Draw)) -> Rect {
    ringed(rect, scale, BORDER, face, damage, sink)
}

/// `bezel` with the ring in `ring`.
fn ringed(
    rect: Rect,
    scale: Scale,
    ring: u32,
    face: u32,
    damage: Rect,
    sink: &mut dyn FnMut(Draw),
) -> Rect {
    let s = scale.value() as u32;
    let inset_x = s.min(rect.width / 2);
    let inset_y = s.min(rect.height / 2);
    let inner = Rect {
        x: rect.x + i64::from(inset_x),
        y: rect.y + i64::from(inset_y),
        width: rect.width.saturating_sub(2 * inset_x),
        height: rect.height.saturating_sub(2 * inset_y),
    };
    let sides = Rect {
        y: inner.y,
        height: inner.height,
        ..rect
    };
    for band in [
        Rect {
            height: inset_y,
            ..rect
        },
        Rect {
            y: inner.y + i64::from(inner.height),
            height: inset_y,
            ..rect
        },
        Rect {
            width: inset_x,
            ..sides
        },
        Rect {
            x: inner.x + i64::from(inner.width),
            width: inset_x,
            ..sides
        },
    ] {
        fill(band, ring, damage, sink);
    }
    fill(inner, face, damage, sink);
    inner
}

/// Logical pixels between a well's rectangle and its bezel.
pub const WELL_MARGIN: usize = 6;
/// Logical pixels between a well's bezel and what it holds.
pub const WELL_PADDING: usize = 4;

/// A well: a paper field framed by a bezel a scaled pixel wide, set
/// `WELL_MARGIN` in from its rectangle on the paper around it, holding
/// something its owner draws, such as an editor pane, `WELL_PADDING` in
/// from the bezel. The bezel is `BORDER`, or `SELECTED` while what it
/// holds has the focus, so the field shows where typing goes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Well {
    rect: Rect,
    scale: Scale,
}

impl Well {
    pub fn new(rect: Rect, scale: Scale) -> Self {
        Self { rect, scale }
    }

    /// The height of a well holding `inner` pixels.
    pub fn height(inner: u32, scale: Scale) -> u32 {
        inner.saturating_add(2 * Self::inset(scale))
    }

    fn inset(scale: Scale) -> u32 {
        ((WELL_MARGIN + 1 + WELL_PADDING) * scale.value()) as u32
    }

    /// The bezel's rectangle: the well's less its margin, at most half
    /// each side.
    fn frame(self) -> Rect {
        let m = (WELL_MARGIN * self.scale.value()) as u32;
        let (mx, my) = (m.min(self.rect.width / 2), m.min(self.rect.height / 2));
        Rect {
            x: self.rect.x + i64::from(mx),
            y: self.rect.y + i64::from(my),
            width: self.rect.width - 2 * mx,
            height: self.rect.height - 2 * my,
        }
    }

    /// Where what the well holds lies: the rectangle less the margin,
    /// bezel and padding, empty when the well is too small for them.
    pub fn inner(self) -> Rect {
        let inset = Self::inset(self.scale);
        let (ix, iy) = (
            inset.min(self.rect.width / 2),
            inset.min(self.rect.height / 2),
        );
        Rect {
            x: self.rect.x + i64::from(ix),
            y: self.rect.y + i64::from(iy),
            width: self.rect.width - 2 * ix,
            height: self.rect.height - 2 * iy,
        }
    }

    /// Paints the paper margin, the bezel, `SELECTED` when `focused`, and
    /// the paper face; the owner draws what the well holds over `inner`.
    pub fn emit(self, focused: bool, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let frame = self.frame();
        // The margin, four bands, so damage inside the frame streams none.
        let sides = Rect {
            y: frame.y,
            height: frame.height,
            ..self.rect
        };
        for band in [
            Rect {
                height: (frame.y - self.rect.y) as u32,
                ..self.rect
            },
            Rect {
                y: frame.y + i64::from(frame.height),
                height: (self.rect.y + i64::from(self.rect.height)
                    - frame.y
                    - i64::from(frame.height)) as u32,
                ..self.rect
            },
            Rect {
                width: (frame.x - self.rect.x) as u32,
                ..sides
            },
            Rect {
                x: frame.x + i64::from(frame.width),
                width: (self.rect.x + i64::from(self.rect.width) - frame.x - i64::from(frame.width))
                    as u32,
                ..sides
            },
        ] {
            fill(band, PAPER, damage, sink);
        }
        let ring = if focused { SELECTED } else { BORDER };
        ringed(frame, self.scale, ring, PAPER, damage, sink);
    }
}

/// The most scalars a tooltip shows; a longer text is cut to it.
pub const TOOLTIP_CHARS: usize = 80;

/// A tooltip: one line of text in a bezelled box beside what it names,
/// `PAPER` on `INK` so it reads apart from the chrome under it. The
/// caller places it, owns when it shows (a hover's delay is the caller's
/// clock) and paints it last, over everything else.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Tooltip {
    surface: Surface,
    rect: Rect,
}

impl Tooltip {
    /// A tooltip of `text` for `anchor`, inside `bounds` and the surface:
    /// a scaled pixel below the anchor when it fits inside there, else as
    /// far above, else none, so an anchor scrolled out of the bounds has
    /// none; its left edge at the anchor's, moved left to stay inside. Its
    /// scalars, at most `TOOLTIP_CHARS`, and a cell each side set its
    /// width; a cell and three pixels each way, its height. `None` for an
    /// empty text or one `bounds` cannot hold.
    pub fn place(surface: Surface, text: &str, anchor: Rect, bounds: Rect) -> Option<Self> {
        surface.check().ok()?;
        let bounds = bounds.intersection(surface.bounds())?;
        let s = surface.scale.value();
        let chars = text.chars().take(TOOLTIP_CHARS).count();
        if chars == 0 {
            return None;
        }
        let width = u32::try_from((chars + 2) * CELL_WIDTH * s).ok()?;
        let height = u32::try_from((CELL_HEIGHT + 6) * s).ok()?;
        if width > bounds.width || height > bounds.height {
            return None;
        }
        let gap = s as i64;
        let below = anchor
            .y
            .checked_add(i64::from(anchor.height))?
            .checked_add(gap)?;
        let above = anchor.y.checked_sub(gap)?.checked_sub(i64::from(height))?;
        let bottom = bounds.y + i64::from(bounds.height);
        let inside = |y: i64| {
            y >= bounds.y
                && y.checked_add(i64::from(height))
                    .is_some_and(|end| end <= bottom)
        };
        let y = if inside(below) {
            below
        } else if inside(above) {
            above
        } else {
            return None;
        };
        let right = bounds.x + i64::from(bounds.width);
        let x = anchor.x.min(right - i64::from(width)).max(bounds.x);
        Some(Self {
            surface,
            rect: Rect {
                x,
                y,
                width,
                height,
            },
        })
    }

    /// Where it is placed.
    pub fn rect(self) -> Rect {
        self.rect
    }

    /// Paints the tooltip of `text`, the text it was placed for (a longer
    /// one is clipped to the box), as placed: a `BORDER` bezel round an
    /// `INK` face, the text, cut to `TOOLTIP_CHARS`, a cell in and three
    /// pixels down in `PAPER`, all clipped to damage.
    pub fn emit(self, text: &str, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let s = self.surface.scale.value() as i64;
        let inner = bezel(self.rect, self.surface.scale, INK, damage, sink);
        text_run(
            self.surface.scale,
            text.chars().take(TOOLTIP_CHARS),
            (self.rect.x + CELL_WIDTH as i64 * s, self.rect.y + 3 * s),
            inner,
            GlyphStyle::medium(PAPER, INK),
            damage,
            sink,
        );
    }
}

/// A bordered action with shared text, focus and disabled styling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Button {
    surface: Surface,
    rect: Rect,
}
impl Button {
    pub fn new(surface: Surface, rect: Rect) -> Option<Self> {
        surface.check().ok()?;
        (rect.width > 0 && rect.height > 0 && rect.intersection(surface.bounds()) == Some(rect))
            .then_some(Self { surface, rect })
    }
    pub fn hit(self, x: i64, y: i64) -> bool {
        self.rect.contains(x, y)
    }
    pub fn rect(self) -> Rect {
        self.rect
    }
    pub fn emit(
        self,
        text: &str,
        selected: bool,
        enabled: bool,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        self.emit_hinted(text, None, selected, enabled, damage, sink);
    }

    /// `emit` with a hint under the caption when one is given (an empty
    /// one is none): the caption lifted `HINT_LIFT`, and the hint in the
    /// small face centred under it (from the face's left when the caption
    /// is narrower, a mark the bezel would cut left off) on a band of the
    /// button's background over the caption's descenders, in the lighter
    /// `LINE_NUMBER` ink, or the caption's own when the button is selected
    /// or disabled. A button too short for both shows the hint over the
    /// caption's foot.
    pub fn emit_hinted(
        self,
        text: &str,
        hint: Option<&str>,
        selected: bool,
        enabled: bool,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        let hint = hint.filter(|hint| !hint.is_empty());
        let s = self.surface.scale.value() as u32;
        let outer = self.rect;
        let background = if selected && enabled { SELECTED } else { PAPER };
        let inner = bezel(outer, self.surface.scale, background, damage, sink);
        // The text sits centred in the button's height: `INSET.1` down in
        // a `ROW`-tall one, nearer the top in a shorter one.
        let text_y = (i64::from(outer.height) - (CELL_HEIGHT * s as usize) as i64).max(0) / 2;
        let text_y = if hint.is_some() {
            text_y - HINT_LIFT * i64::from(s)
        } else {
            text_y
        };
        let ink = if !enabled {
            DISABLED
        } else if selected {
            PAPER
        } else {
            INK
        };
        let text_x = outer.x + INSET.0 * i64::from(s);
        text_run(
            self.surface.scale,
            text.chars(),
            (text_x, outer.y + text_y),
            inner,
            GlyphStyle::medium(ink, background),
            damage,
            sink,
        );
        let Some(hint) = hint else {
            return;
        };
        let hint_y = outer.y + i64::from(outer.height) - HINT_FOOT * i64::from(s);
        let band = Rect {
            y: hint_y,
            height: (hint::HEIGHT * s as usize) as u32,
            ..inner
        };
        if let Some(band) = band.intersection(inner) {
            fill(band, background, damage, sink);
        }
        let caption = (text.chars().count() * CELL_WIDTH * s as usize) as i64;
        let width = (hint::width(hint) * s as usize) as i64;
        let hint_x = text_x.saturating_add((caption - width) / 2).max(inner.x);
        hint_run(
            self.surface.scale,
            hint.chars(),
            (hint_x, hint_y),
            inner,
            if enabled && !selected {
                LINE_NUMBER
            } else {
                ink
            },
            damage,
            sink,
        );
    }
}

/// A strip of bordered buttons on a band at `y`, the surface's width
/// from its left (`new`) or a given left and width (`in_band`): the
/// buttons from cell one, each its label's cells and a cell each side
/// (so the first label starts at cell two), one cell between, and
/// `BUTTON_MARGIN` of each `ROW` above and below. A button the row cannot
/// hold whole starts the next row, so a narrow band wraps rather than
/// cuts and is as many `ROW`s tall as that takes (one at least); one
/// wider than a whole row is neither painted nor a target and takes no
/// room. The rows are the labels' on the band's width, whether or not
/// the surface holds them: a button on a row past the surface's foot has
/// its place but is neither painted nor a target either.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Buttons<'a> {
    surface: Surface,
    x: i64,
    y: i64,
    width: u32,
    labels: &'a [&'a str],
}

/// Where a label's button goes: its rectangle when its row holds it
/// whole, the row it is on (from 0), and the x after it.
#[derive(Clone, Copy, Debug)]
struct Place {
    rect: Option<Rect>,
    row: usize,
    after: i64,
}

impl<'a> Buttons<'a> {
    /// The strip across the surface at `y`.
    pub fn new(surface: Surface, y: i64, labels: &'a [&'a str]) -> Self {
        Self::in_band(surface, 0, y, surface.width as u32, labels)
    }

    /// The strip on the band `width` wide from `x` at `y`.
    pub fn in_band(surface: Surface, x: i64, y: i64, width: u32, labels: &'a [&'a str]) -> Self {
        Self {
            surface,
            x,
            y,
            width,
            labels,
        }
    }

    fn scale(self) -> usize {
        self.surface.scale.value()
    }

    /// The rows the labels take: one, and one more each time a button
    /// starts a new row.
    pub fn rows(self) -> usize {
        self.places().last().map_or(1, |place| place.row + 1)
    }

    /// The strip's band: `rows` `ROW`s tall.
    pub fn rect(self) -> Rect {
        Rect {
            x: self.x,
            y: self.y,
            width: self.width,
            height: u32::try_from(self.rows().saturating_mul(ROW * self.scale()))
                .unwrap_or(u32::MAX),
        }
    }

    /// The x after the last button placed on the last row and that row's
    /// band top, for what a consumer lays after the buttons (the place is
    /// the row's, whether or not the surface holds the button: a consumer
    /// laying past the last button checks it was held); cell one and the
    /// strip's top without labels.
    pub fn end(self) -> (i64, i64) {
        let s = self.scale();
        let cell = (CELL_WIDTH * s) as i64;
        match self.places().last() {
            Some(place) => (
                place.after,
                self.y.saturating_add((place.row * ROW * s) as i64),
            ),
            None => (self.x.saturating_add(cell), self.y),
        }
    }

    /// Each label's place in one pass over the labels, wrapping.
    fn places(self) -> impl Iterator<Item = Place> + 'a {
        let s = self.scale();
        let cell = (CELL_WIDTH * s) as i64;
        let band = (ROW * s) as i64;
        let margin = (BUTTON_MARGIN * s) as i64;
        let height = ((ROW - 2 * BUTTON_MARGIN) * s) as u32;
        let start = self.x.saturating_add(cell);
        let right = self.x.saturating_add(i64::from(self.width));
        let y = self.y;
        let mut x = start;
        let mut row = 0usize;
        self.labels.iter().map(move |label| {
            let columns = label.chars().count().saturating_add(2);
            let width = i64::try_from(columns.saturating_mul(CELL_WIDTH * s)).unwrap_or(i64::MAX);
            let whole = start.saturating_add(width) <= right;
            if whole && x.saturating_add(width) > right {
                row = row.saturating_add(1);
                x = start;
            }
            let end = x.saturating_add(width);
            let fits = whole && end <= right;
            let rect = fits
                .then(|| {
                    Some(Rect {
                        x,
                        y: y.checked_add((row as i64).checked_mul(band)?)?
                            .checked_add(margin)?,
                        width: u32::try_from(width).ok()?,
                        height,
                    })
                })
                .flatten();
            if fits {
                x = end.saturating_add(cell);
            }
            Place {
                rect,
                row,
                after: x,
            }
        })
    }

    /// Each label's button in label order, `None` for one its row does not
    /// hold whole or the surface does not (or whose geometry leaves the
    /// integer range, which no surface holds either).
    pub fn buttons(self) -> impl Iterator<Item = Option<Button>> + 'a {
        let surface = self.surface;
        self.places()
            .map(move |place| place.rect.and_then(|rect| Button::new(surface, rect)))
    }

    /// Button `index`, when its row and the surface hold it whole.
    pub fn button(self, index: usize) -> Option<Button> {
        self.buttons().nth(index)?
    }

    /// The button holding the point.
    pub fn hit(self, x: i64, y: i64) -> Option<usize> {
        self.buttons()
            .position(|button| button.is_some_and(|b| b.hit(x, y)))
    }

    /// Paints the band chrome, then each button the surface holds whole
    /// with its `(selected, enabled)` from `states`, in label order; a
    /// label `states` runs out before is painted neither selected nor
    /// disabled.
    pub fn emit(
        &self,
        states: impl IntoIterator<Item = (bool, bool)>,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        self.emit_hinted(states, core::iter::empty(), damage, sink);
    }

    /// `emit` with a hint under each button's caption from `hints`, in
    /// label order (`Button::emit_hinted`); a label `hints` runs out
    /// before, or names `None` for, has none.
    pub fn emit_hinted<'h>(
        &self,
        states: impl IntoIterator<Item = (bool, bool)>,
        hints: impl IntoIterator<Item = Option<&'h str>>,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        let Some(damage) = damage.intersection(self.surface.bounds()) else {
            return;
        };
        fill(self.rect(), CHROME, damage, sink);
        let mut states = states.into_iter();
        let mut hints = hints.into_iter();
        for (label, button) in self.labels.iter().zip(self.buttons()) {
            let (selected, enabled) = states.next().unwrap_or((false, true));
            let hint = hints.next().flatten();
            if let Some(button) = button {
                button.emit_hinted(label, hint, selected, enabled, damage, sink);
            }
        }
    }
}

/// A slider's knob width in font pixels: a cell and a half, wide enough
/// to grab, narrow enough that a short track keeps its travel.
pub const KNOB_WIDTH: usize = 12;

/// A horizontal slider in a rectangle: a `BORDER` track through the
/// middle and a bezelled knob in a button's shape at one of `steps + 1`
/// positions, the knob a button's height (the rectangle inset
/// `BUTTON_MARGIN` above and below, so one on a `ROW`-tall band lines up
/// with a strip's buttons). The consumer owns the value and what it
/// means; `value_at` maps a press or drag to the nearest position, so a
/// drag is a sequence of values the consumer commits as it likes. Both
/// directions round to nearest, so `value_at` of a knob's centre is that
/// knob's value whenever the travel has at least `steps` pixels; more
/// steps than pixels cannot all be reached, and a consumer wanting every
/// step gives the slider the width.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Slider {
    surface: Surface,
    rect: Rect,
}

impl Slider {
    /// The slider in `rect`; `None` when `rect` lies outside the surface,
    /// is narrower than two knobs or shorter than the margins and a knob
    /// of a bezel, a scaled pixel of face and a bezel between them.
    pub fn new(surface: Surface, rect: Rect) -> Option<Self> {
        surface.check().ok()?;
        let s = surface.scale.value();
        if rect.intersection(surface.bounds()) != Some(rect) {
            return None;
        }
        if (rect.width as usize) < 2 * KNOB_WIDTH * s
            || (rect.height as usize) < (2 * BUTTON_MARGIN + 3) * s
        {
            return None;
        }
        Some(Self { surface, rect })
    }

    fn scale(self) -> usize {
        self.surface.scale.value()
    }

    pub fn rect(self) -> Rect {
        self.rect
    }

    pub fn hit(self, x: i64, y: i64) -> bool {
        self.rect.contains(x, y)
    }

    /// The knob's width and the travel its left edge has: from the
    /// rectangle's left to a knob's width short of its right. `new` held
    /// the width to two knobs, so the travel is at least one.
    fn span(self) -> (i64, i64) {
        let knob = (KNOB_WIDTH * self.scale()) as i64;
        (knob, (i64::from(self.rect.width) - knob).max(0))
    }

    /// The travel in pixels: how many steps are all reachable, and what a
    /// consumer sizes its `steps` or its rectangle by.
    pub fn travel(self) -> u32 {
        self.span().1 as u32
    }

    /// The knob at `value` among `steps + 1` positions, clamped: at the
    /// left for a value of zero (and for any value when `steps` is zero,
    /// the one position there is), at the right for `steps`, the ones
    /// between at the nearest pixel.
    pub fn knob(self, value: usize, steps: usize) -> Rect {
        let s = self.scale();
        let (knob, span) = self.span();
        let offset = if steps == 0 {
            0
        } else {
            let value = value.min(steps) as i128;
            let steps = steps as i128;
            ((span as i128 * value + steps / 2) / steps) as i64
        };
        let margin = (BUTTON_MARGIN * s) as i64;
        Rect {
            x: self.rect.x + offset,
            y: self.rect.y + margin,
            width: knob as u32,
            height: self.rect.height.saturating_sub(2 * margin as u32),
        }
    }

    /// The position nearest a pointer at `x`, among `steps + 1`: the knob's
    /// centre put under the pointer and clamped to the travel, so a press
    /// past either end is that end.
    pub fn value_at(self, x: i64, steps: usize) -> usize {
        let (knob, span) = self.span();
        if steps == 0 {
            return 0;
        }
        let along = x
            .saturating_sub(self.rect.x)
            .saturating_sub(knob / 2)
            .clamp(0, span) as i128;
        let steps_wide = steps as i128;
        ((along * steps_wide + span as i128 / 2) / span as i128) as usize
    }

    /// Paints the rectangle chrome, the track through the knob's middle
    /// row across the travel (from the first knob's centre to the pixel
    /// before the last's, so each end is under a knob), and the knob at
    /// `value`: a `BORDER` bezel round a `PAPER` face, or round the chrome
    /// itself when disabled, so a slider nothing moves reads flat.
    pub fn emit(
        &self,
        value: usize,
        steps: usize,
        enabled: bool,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        let Some(damage) = damage.intersection(self.surface.bounds()) else {
            return;
        };
        let s = self.scale() as u32;
        fill(self.rect, CHROME, damage, sink);
        let knob = self.knob(value, steps);
        let (width, span) = self.span();
        let middle = knob.y + i64::from(knob.height) / 2;
        fill(
            Rect {
                x: self.rect.x + width / 2,
                y: middle - i64::from(s) / 2,
                width: span as u32,
                height: s,
            },
            BORDER,
            damage,
            sink,
        );
        // `new` held the knob to a bezel, a pixel and a bezel each way.
        let inset = s.min(knob.width / 2).min(knob.height / 2);
        let face = Rect {
            x: knob.x + i64::from(inset),
            y: knob.y + i64::from(inset),
            width: knob.width.saturating_sub(2 * inset),
            height: knob.height.saturating_sub(2 * inset),
        };
        fill(knob, BORDER, damage, sink);
        fill(face, if enabled { PAPER } else { CHROME }, damage, sink);
    }
}

/// One list row as painted, the shared model behind `Panel` and `List`:
/// its background chosen by `selected`, its ink by `enabled`, `prefix`
/// then `label` from the row's first cell and `trailing` at its right.
struct RowPaint<'a> {
    rect: Rect,
    selected: bool,
    enabled: bool,
    prefix: &'a str,
    label: &'a str,
    trailing: &'a str,
}

fn paint_row(scale: Scale, row: RowPaint, damage: Rect, sink: &mut dyn FnMut(Draw)) {
    let s = scale.value() as i64;
    let background = if row.selected { SELECTED_ROW } else { CHROME };
    let ink = if row.enabled { INK } else { DISABLED };
    let style = GlyphStyle::medium(ink, background);
    fill(row.rect, background, damage, sink);
    let cells = row.trailing.chars().count() as i64;
    let start = row.rect.x + i64::from(row.rect.width) - (INSET.0 + cells * CELL_WIDTH as i64) * s;
    // The label stops at the trailing column so a long label cannot
    // overpaint it; the menu's labels never reach it, so its pixels hold.
    let label_bounds = Rect {
        width: (start - row.rect.x).max(0) as u32,
        ..row.rect
    };
    text_run(
        scale,
        row.prefix.chars().chain(row.label.chars()),
        (row.rect.x + INSET.0 * s, row.rect.y + INSET.1 * s),
        label_bounds,
        style,
        damage,
        sink,
    );
    text_run(
        scale,
        row.trailing.chars(),
        (start, row.rect.y + INSET.1 * s),
        row.rect,
        style,
        damage,
        sink,
    );
}

/// The menu bar: `labels` on the first row from cell column one, three
/// cells between them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Bar<'a> {
    labels: &'a [&'a str],
    surface: Surface,
}

impl<'a> Bar<'a> {
    pub fn new(surface: Surface, labels: &'a [&'a str]) -> Self {
        Self { labels, surface }
    }

    fn scale(self) -> usize {
        self.surface.scale.value()
    }

    /// The bar's row.
    pub fn rect(self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: self.surface.width as u32,
            height: (ROW * self.scale()) as u32,
        }
    }

    /// The header of label `index`: its cells and the three after it,
    /// none after the last.
    pub fn header(self, index: usize) -> Option<Rect> {
        let s = self.scale();
        let last = self.labels.len().checked_sub(1)?;
        let mut column = 1;
        for (i, label) in self.labels.iter().enumerate() {
            let columns = label.chars().count() + if i == last { 0 } else { 3 };
            if i == index {
                return Some(Rect {
                    x: (column * CELL_WIDTH * s) as i64,
                    y: 0,
                    width: (columns * CELL_WIDTH * s) as u32,
                    height: (ROW * s) as u32,
                });
            }
            column += columns;
        }
        None
    }

    /// The label whose header holds the point.
    pub fn hit(self, x: i64, y: i64) -> Option<usize> {
        (0..self.labels.len()).find(|&index| self.header(index).is_some_and(|r| r.contains(x, y)))
    }

    /// Paints the row: chrome, then the labels joined by three spaces.
    pub fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let Some(damage) = damage.intersection(self.surface.bounds()) else {
            return;
        };
        let s = self.scale() as i64;
        let rect = self.rect();
        fill(rect, CHROME, damage, sink);
        let last = self.labels.len().saturating_sub(1);
        let chars = self.labels.iter().enumerate().flat_map(|(i, label)| {
            label
                .chars()
                .chain(if i == last { "" } else { "   " }.chars())
        });
        text_run(
            self.surface.scale,
            chars,
            (INSET.0 * s, INSET.1 * s),
            rect,
            GlyphStyle::medium(INK, CHROME),
            damage,
            sink,
        );
    }
}

/// One panel row as painted: its label, the shortcut shown at its right,
/// whether it can be chosen and whether it carries the check mark.
#[derive(Clone, Copy, Debug)]
pub struct Row<'a> {
    pub label: &'a str,
    pub shortcut: &'a str,
    pub enabled: bool,
    pub checked: bool,
}

/// A menu panel under its header: `PANEL_WIDTH` wide, one `ROW` per
/// entry, complete inside the surface with a status row below it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Panel {
    rect: Rect,
    scale: Scale,
}

impl Panel {
    /// The panel of `rows` under `header`, its left edge clamped to the
    /// surface's right edge; `None` when there are no rows or too many,
    /// or the surface cannot hold the panel whole above a status row.
    pub fn new(surface: Surface, header: Rect, rows: usize) -> Option<Self> {
        if rows == 0 || rows > PANEL_ROWS {
            return None;
        }
        let s = surface.scale.value();
        let width = PANEL_WIDTH * s;
        let height = rows * ROW * s;
        let y = header.y.checked_add(i64::from(header.height))?;
        let bottom = y
            .checked_add(height as i64)?
            .checked_add((ROW * s) as i64)?;
        if y < 0 || surface.width < width || bottom > surface.height as i64 {
            return None;
        }
        Some(Self {
            rect: Rect {
                x: header.x.min((surface.width - width) as i64).max(0),
                y,
                width: width as u32,
                height: height as u32,
            },
            scale: surface.scale,
        })
    }

    /// A panel in caller-selected, fully visible geometry. Menus use this
    /// after fitting or scrolling; the legacy header constructor stays strict.
    pub fn within(surface: Surface, rect: Rect) -> Option<Self> {
        let row = ROW * surface.scale.value();
        if rect.intersection(surface.bounds()) != Some(rect)
            || rect.width == 0
            || rect.height == 0
            || !(rect.height as usize).is_multiple_of(row)
            || rect.height as usize / row > PANEL_ROWS
        {
            return None;
        }
        Some(Self {
            rect,
            scale: surface.scale,
        })
    }

    pub fn rect(self) -> Rect {
        self.rect
    }

    pub fn rows(self) -> usize {
        self.rect.height as usize / (ROW * self.scale.value())
    }

    /// The row holding the point.
    pub fn hit(self, x: i64, y: i64) -> Option<usize> {
        self.rect
            .contains(x, y)
            .then(|| (y - self.rect.y) as usize / (ROW * self.scale.value()))
    }

    /// Row `index`'s rectangle.
    pub fn row(self, index: usize) -> Option<Rect> {
        if index >= self.rows() {
            return None;
        }
        let height = (ROW * self.scale.value()) as i64;
        Some(Rect {
            y: self.rect.y + index as i64 * height,
            height: height as u32,
            ..self.rect
        })
    }

    /// Paints the rows in order, the selected one highlighted, a disabled
    /// one dim, a checked one prefixed with a plus, each shortcut at the
    /// row's right edge; rows beyond the panel's are not painted.
    pub fn emit<'a>(
        &self,
        rows: impl IntoIterator<Item = Row<'a>>,
        selected: usize,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        for (index, row) in rows.into_iter().enumerate() {
            let Some(rect) = self.row(index) else {
                break;
            };
            paint_row(
                self.scale,
                RowPaint {
                    rect,
                    selected: index == selected,
                    enabled: row.enabled,
                    prefix: if row.checked { "+ " } else { "  " },
                    label: row.label,
                    trailing: row.shortcut,
                },
                damage,
                sink,
            );
        }
    }
}

/// One list row: its label, an optional right-aligned column, whether it
/// can be chosen and whether it carries the multi-select mark.
#[derive(Clone, Copy, Debug)]
pub struct Item<'a> {
    pub label: &'a str,
    pub meta: &'a str,
    pub enabled: bool,
    pub marked: bool,
}

/// A scrolling list filling a rectangle: `ROW`-tall rows painted by the
/// panel's row painter, a marked row prefixed, an optional right-aligned
/// column, and a scrollbar in the gutter at its right, all inside a
/// `BORDER` bezel one scaled pixel wide that the rows' geometry keeps
/// (a row's outermost pixels are the bezel's). The caller owns the
/// selection and the first shown item; the list holds no state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct List {
    rect: Rect,
    scale: Scale,
}

impl List {
    /// The list filling `rect`; `None` when `rect` lies outside the surface
    /// or cannot hold one `ROW` beside the scrollbar gutter.
    pub fn new(surface: Surface, rect: Rect) -> Option<Self> {
        let s = surface.scale.value();
        if rect.intersection(surface.bounds()) != Some(rect) {
            return None;
        }
        if rect.width as usize <= SCROLL_GUTTER * s || (rect.height as usize) < ROW * s {
            return None;
        }
        Some(Self {
            rect,
            scale: surface.scale,
        })
    }

    pub fn rect(self) -> Rect {
        self.rect
    }

    /// The rows the list shows at once.
    pub fn rows(self) -> usize {
        self.rect.height as usize / (ROW * self.scale.value())
    }

    /// The row area: the rect less the scrollbar gutter and any remainder
    /// below the last whole row, for a caller clipping its own content to
    /// the rows. It keeps the bezel's top and left pixels, and its bottom
    /// ones under a remainder narrower than the bezel, where `emit` paints
    /// the bezel and clips the rows.
    pub fn body(self) -> Rect {
        let s = self.scale.value();
        let gutter = (SCROLL_GUTTER * s) as u32;
        Rect {
            width: self.rect.width.saturating_sub(gutter),
            height: (self.rows() * ROW * s) as u32,
            ..self.rect
        }
    }

    /// Visible row `index`'s rectangle.
    pub fn row(self, index: usize) -> Option<Rect> {
        if index >= self.rows() {
            return None;
        }
        let height = (ROW * self.scale.value()) as i64;
        let body = self.body();
        Some(Rect {
            y: body.y + index as i64 * height,
            height: height as u32,
            ..body
        })
    }

    /// The visible row holding the point, among the shown rows.
    pub fn hit(self, x: i64, y: i64) -> Option<usize> {
        let body = self.body();
        if !body.contains(x, y) {
            return None;
        }
        let row = (y - body.y) as usize / (ROW * self.scale.value());
        (row < self.rows()).then_some(row)
    }

    /// The scrollbar for `total` items scrolled to `first`.
    pub fn scrollbar(self, total: usize, first: usize) -> Scrollbar {
        let s = self.scale.value();
        let track = Rect {
            x: self.rect.x + i64::from(self.rect.width) - (SCROLL_GUTTER * s) as i64,
            y: self.rect.y,
            width: (SCROLL_TRACK * s) as u32,
            height: (self.rows() * ROW * s) as u32,
        };
        Scrollbar::new(track, self.rows(), total, first, self.scale, false)
    }

    /// `first` moved as little as possible so `selected` is a shown row.
    pub fn reveal(self, total: usize, selected: usize, first: usize) -> usize {
        self.reveal_within(total, selected, first, 0)
    }

    /// `first` moved as little as possible so `selected` is a shown row
    /// with `margin` rows shown on each side of it, where the list has
    /// them: at its ends the window stops, so the first and last items are
    /// still shown at the top and bottom rows. The margin is clamped to
    /// the whole number below half the rows, `(rows - 1) / 2`, so a
    /// selection inside it is always possible and a large margin keeps
    /// the selection centred, as an editor's `scrolloff` does.
    pub fn reveal_within(
        self,
        total: usize,
        selected: usize,
        first: usize,
        margin: usize,
    ) -> usize {
        let rows = self.rows();
        if rows == 0 || total == 0 {
            return 0;
        }
        let last_page = total.saturating_sub(rows);
        let selected = selected.min(total - 1);
        let first = first.min(last_page);
        let margin = margin.min((rows - 1) / 2);
        let first = if selected < first.saturating_add(margin) {
            selected.saturating_sub(margin)
        } else if selected.saturating_add(margin) >= first.saturating_add(rows) {
            selected.saturating_add(margin + 1).saturating_sub(rows)
        } else {
            first
        };
        first.min(last_page)
    }

    /// Paints the window `first..` given by `items`, the item at `selected`
    /// highlighted, a marked one prefixed, empty rows below left chrome, and
    /// the scrollbar for `total` items; items past the shown rows are not
    /// painted.
    pub fn emit<'a>(
        &self,
        items: impl IntoIterator<Item = Item<'a>>,
        first: usize,
        selected: usize,
        total: usize,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        // The whole rect is a bezel round chrome first, so the gutter, its
        // margin and any remainder below the last row are painted; the
        // rows and thumb draw over the chrome, clipped inside the bezel.
        let face = bezel(self.rect, self.scale, CHROME, damage, sink);
        let Some(damage) = damage.intersection(face) else {
            return;
        };
        for (i, item) in items.into_iter().enumerate() {
            let Some(rect) = self.row(i) else {
                break;
            };
            paint_row(
                self.scale,
                RowPaint {
                    rect,
                    selected: selected.checked_sub(first) == Some(i),
                    enabled: item.enabled,
                    prefix: if item.marked { "* " } else { "  " },
                    label: item.label,
                    trailing: item.meta,
                },
                damage,
                sink,
            );
        }
        let bar = self.scrollbar(total, first);
        fill(
            bar.thumb,
            if bar.enabled() { LINE_NUMBER } else { BORDER },
            damage,
            sink,
        );
    }
}

/// The glyph a masked field shows in place of each of its characters.
const MASK: char = '\u{2022}';

/// What a `TextEntry` paints: the plaintext, the caret and an optional
/// selection anchor in character columns, the first shown column, and the
/// display options. Masking is a display choice the caller makes; the
/// widget draws `MASK` for each character and asserts nothing about the
/// field's trust, which is the consumer's to establish (see DESIGN.md).
#[derive(Clone, Copy, Debug)]
pub struct Field<'a> {
    /// The field's whole value; the caller owns and clamps it.
    pub text: &'a str,
    /// Shown dim when `text` is empty; `""` for none. Never masked.
    pub placeholder: &'a str,
    /// The caret's character column, `0..=text.chars().count()`.
    pub caret: usize,
    /// The selection's other end; the range is `anchor..caret`. `None`, or
    /// equal to `caret`, is no selection.
    pub anchor: Option<usize>,
    /// The first shown character column; `reveal` keeps the caret in view.
    pub first: usize,
    /// Draw `MASK` for each character instead of the character itself.
    pub masked: bool,
    /// The active-window selection colour and caret; the caller's focus.
    pub focused: bool,
    /// Whether the caret shows; the caller owns the blink and hides it
    /// when unfocused.
    pub caret_visible: bool,
}

/// A single-line text field over one chrome row: a paper ground inside a
/// `BORDER` bezel one scaled pixel wide, so the field's bounds show, the text
/// from the first shown column, an optional selection and a one-pixel
/// caret. The caller owns the text, the caret, the selection and the first
/// shown column; the field holds no state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextEntry {
    rect: Rect,
    scale: Scale,
}

impl TextEntry {
    /// The field filling `rect`; `None` when `rect` lies outside the
    /// surface or cannot hold a text cell between the insets on one `ROW`.
    pub fn new(surface: Surface, rect: Rect) -> Option<Self> {
        let s = surface.scale.value();
        if rect.intersection(surface.bounds()) != Some(rect) {
            return None;
        }
        if (rect.width as usize) < (2 * INSET.0 as usize + CELL_WIDTH) * s
            || (rect.height as usize) < ROW * s
        {
            return None;
        }
        Some(Self {
            rect,
            scale: surface.scale,
        })
    }

    pub fn rect(self) -> Rect {
        self.rect
    }

    /// The text cells the field shows at once, the width less a cell inset
    /// each side.
    pub fn columns(self) -> usize {
        let s = self.scale.value();
        (self.rect.width as usize).saturating_sub(2 * INSET.0 as usize * s) / (CELL_WIDTH * s)
    }

    fn cell(self) -> i64 {
        (CELL_WIDTH * self.scale.value()) as i64
    }

    fn text_x(self) -> i64 {
        self.rect.x + INSET.0 * self.scale.value() as i64
    }

    fn text_y(self) -> i64 {
        self.rect.y + INSET.1 * self.scale.value() as i64
    }

    fn glyph_h(self) -> u32 {
        (CELL_HEIGHT * self.scale.value()) as u32
    }

    /// `first` moved as little as possible so column `caret` shows, given
    /// the text length.
    pub fn reveal(self, len: usize, caret: usize, first: usize) -> usize {
        let cols = self.columns();
        if cols == 0 {
            return 0;
        }
        let caret = caret.min(len);
        // The caret is a boundary between cells with `cols + 1` shown
        // positions, `first..=first + cols`; the last sits in the right
        // inset, so `caret == first + cols` is shown and does not scroll.
        let first = first.min(len.saturating_sub(cols));
        if caret < first {
            caret
        } else if caret > first + cols {
            caret - cols
        } else {
            first
        }
    }

    /// The caret column a point falls on, clamped to the text, given the
    /// first shown column and the text length; `None` outside the field.
    pub fn hit(self, x: i64, y: i64, first: usize, len: usize) -> Option<usize> {
        if !self.rect.contains(x, y) {
            return None;
        }
        // Clamp to the last shown column so the right inset maps to the
        // rightmost visible caret, not an off-window one, then to the text.
        let column = ((x - self.text_x()).max(0) / self.cell()) as usize;
        Some(first.saturating_add(column.min(self.columns())).min(len))
    }

    /// Paints the field: a bezel round the paper ground, the selection, the
    /// visible text or the placeholder, and the caret, all inside the
    /// bezel.
    pub fn emit(&self, field: Field, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let face = bezel(self.rect, self.scale, PAPER, damage, sink);
        let Some(damage) = damage.intersection(face) else {
            return;
        };
        let len = field.text.chars().count();
        // A stale caret, anchor or first is clamped to the text so the
        // field renders and cannot overflow; the caller drives `first`
        // with `reveal`.
        let field = Field {
            caret: field.caret.min(len),
            anchor: field.anchor.map(|a| a.min(len)),
            first: field.first.min(len),
            ..field
        };
        if len == 0 {
            if !field.placeholder.is_empty() {
                text_run(
                    self.scale,
                    field.placeholder.chars().take(self.columns()),
                    (self.text_x(), self.text_y()),
                    self.rect,
                    GlyphStyle::medium(LINE_NUMBER, PAPER),
                    damage,
                    sink,
                );
            }
            self.caret(field, damage, sink);
            return;
        }
        let cols = self.columns();
        let end = field.first.saturating_add(cols).min(len);
        let start = field.first.min(end);
        // The selection's visible columns; no selection is no split.
        let (lo, hi) = match field.anchor {
            Some(anchor) if anchor != field.caret => (
                anchor.min(field.caret).clamp(start, end),
                anchor.max(field.caret).clamp(start, end),
            ),
            _ => (start, start),
        };
        if hi > lo {
            fill(
                Rect {
                    x: self.text_x() + (lo - field.first) as i64 * self.cell(),
                    y: self.text_y(),
                    width: ((hi - lo) as i64 * self.cell()) as u32,
                    height: self.glyph_h(),
                },
                self.selection(field.focused).0,
                damage,
                sink,
            );
        }
        self.run(field, start, lo, false, damage, sink);
        self.run(field, lo, hi, true, damage, sink);
        self.run(field, hi, end, false, damage, sink);
        self.caret(field, damage, sink);
    }

    /// A selection's background and its ink, by focus.
    fn selection(self, focused: bool) -> (u32, u32) {
        if focused {
            (SELECTED, PAPER)
        } else {
            (INACTIVE_SELECTION, INK)
        }
    }

    /// One glyph run of columns `from..to`, selected or not.
    fn run(
        self,
        field: Field,
        from: usize,
        to: usize,
        selected: bool,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        if to <= from {
            return;
        }
        let (background, ink) = if selected {
            self.selection(field.focused)
        } else {
            (PAPER, INK)
        };
        let style = GlyphStyle::medium(ink, background);
        let at = (
            self.text_x() + (from - field.first) as i64 * self.cell(),
            self.text_y(),
        );
        let chars = field.text.chars().skip(from).take(to - from);
        if field.masked {
            text_run(
                self.scale,
                chars.map(|_| MASK),
                at,
                self.rect,
                style,
                damage,
                sink,
            );
        } else {
            text_run(self.scale, chars, at, self.rect, style, damage, sink);
        }
    }

    /// The one-pixel caret, when shown and inside the window.
    fn caret(self, field: Field, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        if !field.caret_visible
            || field.caret < field.first
            || field.caret > field.first + self.columns()
        {
            return;
        }
        fill(
            Rect {
                x: self.text_x() + (field.caret - field.first) as i64 * self.cell(),
                y: self.text_y(),
                width: self.scale.value() as u32,
                height: self.glyph_h(),
            },
            INK,
            damage,
            sink,
        );
    }
}

/// The next row from `selected` among `count`, forward or backward with
/// wrap, skipping rows `enabled` refuses; `selected` again after a full
/// turn finds none.
pub fn step(
    count: usize,
    selected: usize,
    backward: bool,
    enabled: impl Fn(usize) -> bool,
) -> usize {
    let mut next = selected;
    for _ in 0..count {
        next = if backward {
            (next + count - 1) % count
        } else {
            (next + 1) % count
        };
        if enabled(next) {
            break;
        }
    }
    next
}

/// Keyboard selection among tabs, independent of document key bindings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TabNavigation {
    Previous,
    Next,
    First,
    Last,
}

/// A visible tab selection or its optional close control.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TabHit {
    Select(usize),
    Close(usize),
}

/// A tab strip on one row: `count` tabs `TAB_WIDTH` wide from the left,
/// the active one always in the strip; a surface narrower than one tab
/// clips that tab.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Strip {
    surface: Surface,
    y: i64,
    active: usize,
    count: usize,
    closable: bool,
}

impl Strip {
    /// The strip always fills its row; `None` only when there are tabs but
    /// `active` is not one of them.
    pub fn new(surface: Surface, y: i64, active: usize, count: usize) -> Option<Self> {
        (count == 0 || active < count).then_some(Self {
            surface,
            y,
            active,
            count,
            closable: true,
        })
    }

    /// Document tabs show close buttons by default. Resource tabs opt out;
    /// their labels use that space and cannot produce a Close hit.
    pub fn with_close_buttons(mut self, closable: bool) -> Self {
        self.closable = closable;
        self
    }

    pub fn selection(self, navigation: TabNavigation) -> Option<usize> {
        if self.count == 0 {
            return None;
        }
        Some(match navigation {
            TabNavigation::First => 0,
            TabNavigation::Last => self.count - 1,
            TabNavigation::Previous => {
                if self.active == 0 {
                    self.count - 1
                } else {
                    self.active - 1
                }
            }
            TabNavigation::Next => self
                .active
                .checked_add(1)
                .filter(|index| *index < self.count)
                .unwrap_or(0),
        })
    }

    /// A hit in the visible part of this row. A clipped tab has no hit
    /// outside the surface, including its off-screen close button.
    pub fn hit(self, x: i64, y: i64) -> Option<TabHit> {
        self.surface.check().ok()?;
        if !self.surface.bounds().contains(x, y) || !self.rect().contains(x, y) {
            return None;
        }
        let (width, _, first) = self.visible_layout();
        let index = first.checked_add(x as usize / width)?;
        self.tab(index)?;
        Some(
            if self.close(index).is_some_and(|rect| rect.contains(x, y)) {
                TabHit::Close(index)
            } else {
                TabHit::Select(index)
            },
        )
    }

    fn visible_layout(self) -> (usize, usize, usize) {
        let width = TAB_WIDTH * self.scale();
        let visible = (self.surface.width / width).max(1);
        (width, visible, self.active.saturating_sub(visible - 1))
    }

    fn scale(self) -> usize {
        self.surface.scale.value()
    }

    /// The strip's row.
    pub fn rect(self) -> Rect {
        Rect {
            x: 0,
            y: self.y,
            width: self.surface.width as u32,
            height: (ROW * self.scale()) as u32,
        }
    }

    /// Tab `index`'s rectangle, `None` when it is not a tab or is scrolled
    /// out of the strip to keep the active one in.
    pub fn tab(self, index: usize) -> Option<Rect> {
        if index >= self.count {
            return None;
        }
        let s = self.scale();
        let (width, visible, first) = self.visible_layout();
        let slot = index.checked_sub(first)?;
        if slot >= visible {
            return None;
        }
        Some(Rect {
            x: (slot * width) as i64,
            y: self.y,
            width: width as u32,
            height: (ROW * s) as u32,
        })
    }

    /// Tab `index`'s close mark, its rightmost `CLOSE_WIDTH`.
    pub fn close(self, index: usize) -> Option<Rect> {
        if !self.closable {
            return None;
        }
        let tab = self.tab(index)?;
        let width = (CLOSE_WIDTH * self.scale()) as u32;
        Some(Rect {
            x: tab.x + i64::from(tab.width - width),
            width,
            ..tab
        })
    }

    /// Where the caller paints a tab's leading icon. Keep room for at
    /// least a star and a title cell even on a clipped tab.
    pub fn icon(self, index: usize) -> Option<Rect> {
        let tab = self.tab(index)?;
        let scale = self.scale();
        let visible = tab.intersection(self.surface.bounds())?;
        let minimum = INSET.0 as usize + TAB_ICON + 4 + CELL_WIDTH * 2;
        if (visible.width as usize) < minimum * scale {
            return None;
        }
        let side = TAB_ICON * scale;
        Some(Rect {
            x: tab.x + INSET.0 * scale as i64,
            y: tab.y + ((ROW * scale - side) / 2) as i64,
            width: side as u32,
            height: side as u32,
        })
    }

    fn title_inset(self, index: usize, icon: bool) -> u32 {
        if icon && self.icon(index).is_some() {
            ((TAB_ICON + 4) * self.scale()) as u32
        } else {
            0
        }
    }

    /// Whole visible cells including the star, for a vertically complete row.
    pub fn title_columns(self, index: usize, icon: bool) -> Option<usize> {
        let tab = self.tab(index)?;
        if tab.y < 0 || tab.y.saturating_add(i64::from(tab.height)) > self.surface.height as i64 {
            return None;
        }
        let s = self.scale();
        let right = self
            .close(index)
            .map_or(tab.x + i64::from(tab.width) - s as i64, |r| r.x)
            .min(self.surface.width as i64);
        let width = usize::try_from(right.saturating_sub(tab.x)).ok()?;
        Some(
            width.saturating_sub(self.title_inset(index, icon) as usize + INSET.0 as usize * s)
                / (CELL_WIDTH * s),
        )
    }

    /// Paints the row: chrome, then each visible tab in order from
    /// `tabs` (its title and whether it is dirty): paper for the active
    /// tab and chrome otherwise, a top and a right border, the title
    /// prefixed with a star when dirty and clipped short of the close
    /// mark, and the mark.
    pub fn emit<'a>(
        &self,
        tabs: impl IntoIterator<Item = (&'a str, bool)>,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        self.emit_with_icons(
            tabs.into_iter().map(|(t, dirty)| (t, dirty, false)),
            damage,
            sink,
        );
    }

    /// As `emit`, with a third flag reserving the square returned by
    /// `icon`. The caller paints each image over that square afterwards.
    pub fn emit_with_icons<'a>(
        &self,
        tabs: impl IntoIterator<Item = (&'a str, bool, bool)>,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        let Some(damage) = damage.intersection(self.surface.bounds()) else {
            return;
        };
        let s = self.scale() as i64;
        fill(self.rect(), CHROME, damage, sink);
        for (index, (title, dirty, icon)) in tabs.into_iter().enumerate() {
            let Some(rect) = self.tab(index) else {
                continue;
            };
            let close = self.close(index);
            let background = if index == self.active { PAPER } else { CHROME };
            let style = GlyphStyle::medium(INK, background);
            fill(rect, background, damage, sink);
            fill(
                Rect {
                    height: s as u32,
                    ..rect
                },
                BORDER,
                damage,
                sink,
            );
            fill(
                Rect {
                    x: rect.x + i64::from(rect.width) - s,
                    width: s as u32,
                    ..rect
                },
                BORDER,
                damage,
                sink,
            );
            let inset = self.title_inset(index, icon);
            let title_rect = Rect {
                x: rect.x + i64::from(inset),
                width: rect
                    .width
                    .saturating_sub(close.map_or(s as u32, |close| close.width))
                    .saturating_sub(inset),
                ..rect
            };
            text_run(
                self.surface.scale,
                if dirty { "*" } else { "" }.chars().chain(title.chars()),
                (title_rect.x + INSET.0 * s, rect.y + INSET.1 * s),
                title_rect,
                style,
                damage,
                sink,
            );
            if let Some(close) = close {
                text_run(
                    self.surface.scale,
                    "x".chars(),
                    (close.x + INSET.0 * s, close.y + INSET.1 * s),
                    close,
                    style,
                    damage,
                    sink,
                );
            }
        }
    }
}

/// A wrapped text block: `rows` cell rows across the surface at `y`, its
/// text wrapped at the block's columns.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Block {
    surface: Surface,
    y: i64,
    rows: usize,
}

impl Block {
    /// `None` beyond `BLOCK_ROWS`.
    pub fn new(surface: Surface, y: i64, rows: usize) -> Option<Self> {
        (rows <= BLOCK_ROWS).then_some(Self { surface, y, rows })
    }

    fn scale(self) -> usize {
        self.surface.scale.value()
    }

    pub fn rows(self) -> usize {
        self.rows
    }

    /// The block's area: full width, its rows tall.
    pub fn rect(self) -> Rect {
        Rect {
            x: 0,
            y: self.y,
            width: self.surface.width as u32,
            height: (self.rows * CELL_HEIGHT * self.scale()) as u32,
        }
    }

    /// The cells a row holds: the width less a cell each side, at least
    /// one.
    pub fn columns(self) -> usize {
        let s = self.scale();
        (self.surface.width.saturating_sub(2 * CELL_WIDTH * s) / (CELL_WIDTH * s)).max(1)
    }

    /// Paints the block: chrome, then `text` from its top-left cell,
    /// wrapping at the columns, a newline starting the next row, at most
    /// `BLOCK_SCALARS` scalars visited and the rows that fit painted.
    pub fn emit(&self, text: &str, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        self.emit_selected(text, 0..0, damage, sink);
    }

    /// `emit`, the scalars at the places `selected` painted as a focused
    /// `TextEntry`'s selection.
    pub fn emit_selected(
        &self,
        text: &str,
        selected: core::ops::Range<usize>,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        let Some(damage) = damage.intersection(self.surface.bounds()) else {
            return;
        };
        let s = self.scale();
        let rect = self.rect();
        fill(rect, CHROME, damage, sink);
        let Some(clip) = rect.intersection(damage) else {
            return;
        };
        let columns = self.columns();
        let style = GlyphStyle::medium(INK, CHROME);
        let marked = GlyphStyle::medium(PAPER, SELECTED);
        let (mut column, mut row) = (0, 0);
        for (place, scalar) in text.chars().take(BLOCK_SCALARS).enumerate() {
            if scalar == '\n' || column == columns {
                row += 1;
                column = 0;
            }
            if row >= self.rows {
                break;
            }
            if scalar == '\n' {
                continue;
            }
            let x = ((INSET.0 as usize + column * CELL_WIDTH) * s) as i64;
            let y = rect.y + (row * CELL_HEIGHT * s) as i64;
            let is_selected = selected.contains(&place);
            if is_selected {
                let cell = Rect {
                    x,
                    y,
                    width: (CELL_WIDTH * s) as u32,
                    height: (CELL_HEIGHT * s) as u32,
                };
                fill(cell, SELECTED, clip, sink);
            }
            sink(Draw {
                clip,
                primitive: Primitive::Glyph {
                    x,
                    y,
                    scalar,
                    style: if is_selected { marked } else { style },
                },
            });
            column += 1;
        }
    }
}

/// The status row: the surface's bottom `ROW`, one line of text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Status {
    surface: Surface,
}

impl Status {
    pub fn new(surface: Surface) -> Self {
        Self { surface }
    }

    fn scale(self) -> usize {
        self.surface.scale.value()
    }

    /// The bottom row, `ROW` scaled tall; a shorter surface clips it on
    /// emit, not here.
    pub fn rect(self) -> Rect {
        let height = ROW * self.scale();
        Rect {
            x: 0,
            y: self.surface.height.saturating_sub(height) as i64,
            width: self.surface.width as u32,
            height: height as u32,
        }
    }

    /// The cells a line shows: the width less a cell each side, at most
    /// `STATUS_COLUMNS`.
    pub fn columns(self) -> usize {
        let s = self.scale();
        (self.surface.width.saturating_sub(2 * CELL_WIDTH * s) / (CELL_WIDTH * s))
            .min(STATUS_COLUMNS)
    }

    /// Fills the row chrome under a one-pixel top border, without a line;
    /// a consumer that lays out its own status text frames it with this.
    pub fn frame(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let Some(damage) = damage.intersection(self.surface.bounds()) else {
            return;
        };
        let s = self.scale() as i64;
        let rect = self.rect();
        fill(rect, CHROME, damage, sink);
        fill(
            Rect {
                height: s as u32,
                ..rect
            },
            BORDER,
            damage,
            sink,
        );
    }

    /// Paints the row: its `frame`, then `line` in whole cells from the
    /// first, a control scalar blank, and the last cell an ellipsis when
    /// the line is longer than the row shows.
    pub fn emit(&self, line: impl Iterator<Item = char>, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        self.frame(damage, sink);
        let Some(damage) = damage.intersection(self.surface.bounds()) else {
            return;
        };
        let s = self.scale() as i64;
        let rect = self.rect();
        let columns = self.columns();
        let mut chars = line.peekable();
        let shown = (0..columns).map_while(|column| {
            let scalar = chars.next()?;
            Some(if column + 1 == columns && chars.peek().is_some() {
                '…'
            } else if scalar.is_control() {
                ' '
            } else {
                scalar
            })
        });
        text_run(
            self.surface.scale,
            shown,
            (INSET.0 * s, rect.y + INSET.1 * s),
            rect,
            GlyphStyle::medium(INK, CHROME),
            damage,
            sink,
        );
    }

    /// Paints the row: its `frame`, then `segments` laid on it (the free
    /// function `segments`), fitted by the consumer to `columns`.
    pub fn emit_segments(
        &self,
        segments: &[Segment<'_>],
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        self.frame(damage, sink);
        let Some(damage) = damage.intersection(self.surface.bounds()) else {
            return;
        };
        self::segments(self.rect(), self.surface.scale, segments, damage, sink);
    }
}

/// The cells between two segments of a status row: a space, a rule and a
/// space, as wide as the ` | ` a one-line status puts between its items.
pub const SEGMENT_GAP: usize = 3;
/// A segment's meter, under its value: its height and its rise above the
/// row's foot, in font pixels.
const METER_HEIGHT: i64 = 2;
const METER_RISE: i64 = 2;
/// The rule between two segments stands this far in from the row's top
/// and foot, in font pixels.
const SEGMENT_RULE_INSET: i64 = 5;

/// How a status segment's value is inked.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Emphasis {
    /// The row's ink.
    #[default]
    Plain,
    /// `WARNING`: something to keep in mind, such as what runs unasked.
    Warning,
    /// `MISSPELLED`: something that went wrong.
    Alert,
}

impl Emphasis {
    fn ink(self) -> u32 {
        match self {
            Self::Plain => INK,
            Self::Warning => WARNING,
            Self::Alert => MISSPELLED,
        }
    }

    /// A meter's fill: the selection's ground for plain, else the ink.
    fn meter(self) -> u32 {
        match self {
            Self::Plain => SELECTED,
            other => other.ink(),
        }
    }
}

/// One item of a segmented status row (`segments`): a label in quiet ink,
/// empty for none, and its value; at the row's end when `end`, else from
/// its start; and a meter under its value when it measures a share,
/// `used` of `whole`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Segment<'a> {
    pub label: &'a str,
    pub value: &'a str,
    pub emphasis: Emphasis,
    pub end: bool,
    pub meter: Option<(u64, u64)>,
}

impl Segment<'_> {
    /// The cells it takes: its label, a space when it has a value too,
    /// and its value. A meter takes none: it lies under the value.
    pub fn cells(&self) -> usize {
        let label = self.label.chars().count();
        let value = self.value.chars().count();
        label + usize::from(label > 0 && value > 0) + value
    }
}

/// The cells `segments` take on a status row: each one's, and
/// `SEGMENT_GAP` between any two, so a row is as wide as its items joined
/// by ` | ` and a consumer fits it to its columns (`Status::columns`, or
/// its own row's width less a cell each side) as it would that line.
pub fn segments_cells<'s>(segments: impl IntoIterator<Item = Segment<'s>>) -> usize {
    let (cells, count) = segments
        .into_iter()
        .fold((0, 0usize), |(cells, count), segment| {
            (cells + segment.cells(), count + 1)
        });
    cells + count.saturating_sub(1) * SEGMENT_GAP
}

/// Paints `segments` on the status row `rect`, over the ground its owner
/// painted (`CHROME`, as `Status::frame` paints it): those not at the end
/// from a cell in, in order, and those at the end so the last ends a cell
/// short of the right, in order, the start ones stopping `SEGMENT_GAP`
/// short of the first end one and cut there, with no rule after the
/// last they hold and none started with less than a cell left; an end
/// group wider than the row lies from a cell in, cut at its right, and
/// no start segment is drawn. Each segment draws its
/// label in `LINE_NUMBER` ink and a space, then its value in its
/// emphasis's ink, on `CHROME`; a meter is a `BORDER` track
/// `METER_HEIGHT` pixels high under its value's cells, `METER_RISE`
/// above the row's foot, filled from its left to its share (`used` past
/// `whole` full, a `whole` of 0 empty) in `SELECTED`, or the value's ink
/// when it is emphasised. A `BORDER` rule a scaled pixel wide, inset
/// `SEGMENT_RULE_INSET` from the row's top and foot, stands in the middle
/// cell of the gap between two segments of one group.
pub fn segments(
    rect: Rect,
    scale: Scale,
    segments: &[Segment<'_>],
    damage: Rect,
    sink: &mut dyn FnMut(Draw),
) {
    let Some(damage) = rect.intersection(damage) else {
        return;
    };
    let s = scale.value() as i64;
    let cw = (CELL_WIDTH * scale.value()) as i64;
    let left = rect.x + INSET.0 * s;
    let right = rect.x + i64::from(rect.width) - INSET.0 * s;
    let ends = |end: bool| segments.iter().filter(move |segment| segment.end == end);
    let end_cells = segments_cells(ends(true).copied());
    let has_end = ends(true).next().is_some();
    let end_x = (right - end_cells as i64 * cw).max(left);
    let start_limit = if has_end {
        end_x - SEGMENT_GAP as i64 * cw
    } else {
        right
    };
    let group = |items: &mut dyn Iterator<Item = &Segment<'_>>,
                 from: i64,
                 limit: i64,
                 sink: &mut dyn FnMut(Draw)| {
        if limit <= from {
            return;
        }
        let bounds = Rect {
            x: from,
            width: (limit - from) as u32,
            ..rect
        };
        let Some(clip) = bounds.intersection(damage) else {
            return;
        };
        let mut x = from;
        for (at, segment) in items.enumerate() {
            // A segment with not a cell left before the limit, and the
            // rule before it, are not drawn.
            let gap = if at > 0 { SEGMENT_GAP as i64 * cw } else { 0 };
            if x + gap + cw > limit {
                return;
            }
            if at > 0 {
                fill(
                    Rect {
                        x: x + cw + cw / 2,
                        y: rect.y + SEGMENT_RULE_INSET * s,
                        width: s as u32,
                        height: (i64::from(rect.height) - 2 * SEGMENT_RULE_INSET * s).max(0) as u32,
                    },
                    BORDER,
                    clip,
                    sink,
                );
                x += gap;
            }
            let y = rect.y + INSET.1 * s;
            if !segment.label.is_empty() {
                text_run(
                    scale,
                    segment.label.chars(),
                    (x, y),
                    bounds,
                    GlyphStyle::medium(LINE_NUMBER, CHROME),
                    clip,
                    sink,
                );
                x += segment.label.chars().count() as i64 * cw;
                if !segment.value.is_empty() {
                    x += cw;
                }
            }
            let value = segment.value.chars().count() as i64 * cw;
            text_run(
                scale,
                segment.value.chars(),
                (x, y),
                bounds,
                GlyphStyle::medium(segment.emphasis.ink(), CHROME),
                clip,
                sink,
            );
            if let Some((used, whole)) = segment.meter {
                let track = Rect {
                    x,
                    y: rect.y + i64::from(rect.height) - (METER_RISE + METER_HEIGHT) * s,
                    width: value.max(0) as u32,
                    height: (METER_HEIGHT * s) as u32,
                };
                fill(track, BORDER, clip, sink);
                let share = if whole == 0 {
                    0
                } else {
                    u128::from(used.min(whole)) * u128::from(track.width) / u128::from(whole)
                };
                fill(
                    Rect {
                        width: u32::try_from(share).unwrap_or(track.width),
                        ..track
                    },
                    segment.emphasis.meter(),
                    clip,
                    sink,
                );
            }
            x += value;
        }
    };
    group(&mut ends(false), left, start_limit, sink);
    if has_end {
        group(&mut ends(true), end_x, right, sink);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn surface(width: usize, height: usize, scale: u8) -> Surface {
        Surface::new(width, height, Scale::new(scale).unwrap()).unwrap()
    }

    #[test]
    fn a_panel_needs_two_rows_of_headroom_and_clamps_to_the_right_edge() {
        for scale in 1..=4u8 {
            let s = scale as usize;
            let header = Bar::new(surface(320 * s, 600, scale), &["A", "B"])
                .header(1)
                .unwrap();
            for rows in [1, 7, 13] {
                let height = (rows + 2) * ROW * s;
                assert!(Panel::new(surface(320 * s, height - 1, scale), header, rows).is_none());
                assert!(Panel::new(surface(320 * s - 1, height, scale), header, rows).is_none());
                let panel = Panel::new(surface(320 * s, height, scale), header, rows).unwrap();
                assert_eq!(panel.rows(), rows);
                assert_eq!(panel.rect().x, 0, "clamped");
                assert_eq!(panel.rect().y, (ROW * s) as i64);
            }
            let ample = surface(320 * s, 600, scale);
            assert!(Panel::new(ample, header, 0).is_none());
            assert!(Panel::new(ample, header, PANEL_ROWS + 1).is_none());
        }
    }

    /// The glyphs drawn, each with its x and ink, and the fills, in order.
    type Drawn = (Vec<(i64, char, u32)>, Vec<(Rect, u32)>);

    fn drawn(draw: impl FnOnce(&mut dyn FnMut(Draw))) -> Drawn {
        let (mut glyphs, mut fills) = (Vec::new(), Vec::new());
        draw(&mut |draw| match draw.primitive {
            Primitive::Glyph {
                x, scalar, style, ..
            } => glyphs.push((x, scalar, style.ink)),
            Primitive::Fill { rect, color } => fills.push((rect, color)),
            _ => {}
        });
        (glyphs, fills)
    }

    /// A well: what it holds lies inside its margin, bezel and padding,
    /// its height that plus those twice; its margin and face paper, its
    /// bezel a scaled pixel of BORDER, or SELECTED while focused; and a
    /// rectangle too small for it holds nothing past its middle.
    #[test]
    fn a_well_frames_what_it_holds() {
        for scale in 1..=4u8 {
            let sc = Scale::new(scale).unwrap();
            let s = i64::from(scale);
            let rect = Rect {
                x: 10 * s,
                y: 20 * s,
                width: 300 * u32::from(scale),
                height: 60 * u32::from(scale),
            };
            let well = Well::new(rect, sc);
            let inset = (WELL_MARGIN + 1 + WELL_PADDING) as i64 * s;
            assert_eq!(
                well.inner(),
                Rect {
                    x: rect.x + inset,
                    y: rect.y + inset,
                    width: rect.width - 2 * inset as u32,
                    height: rect.height - 2 * inset as u32,
                }
            );
            assert_eq!(Well::height(32, sc), 32 + 2 * inset as u32);
            let frame = Rect {
                x: rect.x + WELL_MARGIN as i64 * s,
                y: rect.y + WELL_MARGIN as i64 * s,
                width: rect.width - 2 * (WELL_MARGIN as u32 * u32::from(scale)),
                height: rect.height - 2 * (WELL_MARGIN as u32 * u32::from(scale)),
            };
            for (focused, ring) in [(false, BORDER), (true, SELECTED)] {
                let (glyphs, fills) = drawn(|sink| well.emit(focused, rect, sink));
                assert!(glyphs.is_empty());
                // The top band of the bezel, a scaled pixel high.
                assert!(fills.contains(&(
                    Rect {
                        height: u32::from(scale),
                        ..frame
                    },
                    ring
                )));
                assert_eq!(fills.iter().filter(|f| f.1 == ring).count(), 4);
                // The fills tile the rectangle: the margin's four bands,
                // the ring's four and the face, with no gap or overlap.
                let area: u64 = fills
                    .iter()
                    .map(|f| u64::from(f.0.width) * u64::from(f.0.height))
                    .sum();
                assert_eq!(area, u64::from(rect.width) * u64::from(rect.height));
                for (at, a) in fills.iter().enumerate() {
                    for b in fills.iter().skip(at + 1) {
                        assert_eq!(a.0.intersection(b.0), None, "{scale}");
                    }
                }
                // Everything else paper, and inside the rectangle.
                assert!(fills.iter().all(|f| f.1 == ring || f.1 == PAPER));
                assert!(fills.iter().all(|f| f.0.intersection(rect) == Some(f.0)
                    || f.0.width == 0
                    || f.0.height == 0));
                // Damage inside the face streams no ring.
                let (_, inside) = drawn(|sink| well.emit(focused, well.inner(), sink));
                assert!(inside.iter().all(|f| f.1 == PAPER), "{scale}");
            }
            let tiny = Well::new(
                Rect {
                    width: 5,
                    height: 3,
                    ..rect
                },
                sc,
            );
            let inner = tiny.inner();
            assert!(inner.width <= 1 && inner.height <= 1);
            let _ = drawn(|sink| tiny.emit(true, rect, sink));
        }
    }

    /// A row's segments are as wide as their items joined by ` | `: each
    /// its label, a space and its value, a meter taking no cells.
    #[test]
    fn segments_are_as_wide_as_their_line() {
        let segments = [
            Segment {
                value: "idle",
                ..Segment::default()
            },
            Segment {
                label: "mode",
                value: "ask",
                ..Segment::default()
            },
            Segment {
                label: "ctx",
                value: "12k/200k",
                end: true,
                meter: Some((12, 200)),
                ..Segment::default()
            },
            Segment {
                label: "lonely",
                ..Segment::default()
            },
        ];
        let line = "idle | mode ask | ctx 12k/200k | lonely";
        assert_eq!(segments_cells(segments), line.chars().count());
        assert_eq!(segments_cells([]), 0);
    }

    /// The start group from a cell in, the end group ending a cell short
    /// of the right; labels quiet, values in their emphasis's ink; a rule
    /// in the middle cell of the gap between two segments of a group and
    /// none between the groups; a meter under its value filled to its
    /// share; the start group cut short of the end group.
    #[test]
    fn segments_lay_their_groups_at_either_end() {
        for scale in 1..=4u8 {
            let s = i64::from(scale);
            let cw = CELL_WIDTH as i64 * s;
            let rect = Rect {
                x: 100 * s,
                y: 10 * s,
                width: (60 * CELL_WIDTH as u32 + 16) * s as u32,
                height: (ROW as u32) * s as u32,
            };
            let bounds = Rect {
                x: 0,
                y: 0,
                width: 2000 * s as u32,
                height: 200 * s as u32,
            };
            let segments = [
                Segment {
                    value: "idle",
                    emphasis: Emphasis::Alert,
                    ..Segment::default()
                },
                Segment {
                    label: "mode",
                    value: "ask",
                    ..Segment::default()
                },
                Segment {
                    label: "ctx",
                    value: "50/200",
                    end: true,
                    meter: Some((50, 200)),
                    ..Segment::default()
                },
                Segment {
                    value: "jail",
                    emphasis: Emphasis::Warning,
                    end: true,
                    meter: Some((300, 200)),
                    ..Segment::default()
                },
            ];
            let (glyphs, fills) = drawn(|sink| {
                super::segments(rect, Scale::new(scale).unwrap(), &segments, bounds, sink)
            });
            let left = rect.x + 8 * s;
            let right = rect.x + i64::from(rect.width) - 8 * s;
            let at = |x: i64| glyphs.iter().find(|(gx, _, _)| *gx == x).copied();
            // idle, a gap, `mode` quiet, a space, `ask`.
            assert_eq!(at(left), Some((left, 'i', MISSPELLED)));
            assert_eq!(at(left + 7 * cw), Some((left + 7 * cw, 'm', LINE_NUMBER)));
            assert_eq!(at(left + 12 * cw), Some((left + 12 * cw, 'a', INK)));
            // The end group: `ctx 50/200`, a gap, `jail`, ending a cell in.
            let end = right - (10 + 3 + 4) * cw;
            assert_eq!(at(end), Some((end, 'c', LINE_NUMBER)));
            assert_eq!(at(end + 4 * cw), Some((end + 4 * cw, '5', INK)));
            assert_eq!(at(right - 4 * cw), Some((right - 4 * cw, 'j', WARNING)));
            assert!(glyphs.iter().all(|(x, _, _)| *x < right));
            // A rule in each group's gap, none between the groups.
            let rules: Vec<i64> = fills
                .iter()
                .filter(|(r, c)| *c == BORDER && r.width == s as u32)
                .map(|(r, _)| r.x)
                .collect();
            assert_eq!(
                rules,
                [left + 4 * cw + cw + cw / 2, end + 10 * cw + cw + cw / 2]
            );
            // The meter: a track under `50/200`, a quarter filled; one of
            // nothing is empty.
            let value = end + 4 * cw;
            let foot = rect.y + i64::from(rect.height) - 2 * s;
            // Clear of the glyph cell, four pixels down and sixteen tall.
            assert!(foot - 2 * s >= rect.y + 20 * s);
            let track = (
                Rect {
                    x: value,
                    y: foot - 2 * s,
                    width: (6 * cw) as u32,
                    height: 2 * s as u32,
                },
                BORDER,
            );
            assert!(fills.contains(&track), "{scale}");
            assert!(fills.contains(&(
                Rect {
                    width: (6 * cw / 4) as u32,
                    ..track.0
                },
                SELECTED
            )));
            // An emphasised meter in its ink, past its whole full.
            let jail = right - 4 * cw;
            assert!(fills.contains(&(
                Rect {
                    x: jail,
                    width: (4 * cw) as u32,
                    ..track.0
                },
                WARNING
            )));
            // Of nothing, a meter is its track alone.
            let empty = [Segment {
                value: "none",
                meter: Some((5, 0)),
                ..Segment::default()
            }];
            let (_, fills) = drawn(|sink| {
                super::segments(rect, Scale::new(scale).unwrap(), &empty, bounds, sink)
            });
            assert_eq!(
                fills.iter().map(|(_, c)| *c).collect::<Vec<_>>(),
                [BORDER],
                "{scale}"
            );
            // A start group too long for the room is cut a gap short of
            // the end group.
            let long = "x".repeat(80);
            let crowded = [
                Segment {
                    value: &long,
                    ..Segment::default()
                },
                Segment {
                    value: "end",
                    end: true,
                    ..Segment::default()
                },
            ];
            let (glyphs, _) = drawn(|sink| {
                super::segments(rect, Scale::new(scale).unwrap(), &crowded, bounds, sink)
            });
            let end = right - 3 * cw;
            let xs: Vec<i64> = glyphs
                .iter()
                .filter(|(_, c, _)| *c == 'x')
                .map(|(x, _, _)| *x)
                .collect();
            assert_eq!(xs.len(), 60 - 3 - 3, "{scale}");
            assert!(xs.iter().all(|x| x + cw <= end - 3 * cw));
            assert!(glyphs.iter().any(|(x, c, _)| *x == end && *c == 'e'));
            // A start segment with no cell left is not drawn, nor the
            // rule before it.
            let crowded_start = "x".repeat(51);
            let cut = [
                Segment {
                    value: &crowded_start,
                    ..Segment::default()
                },
                Segment {
                    value: "late",
                    ..Segment::default()
                },
                Segment {
                    value: "end",
                    end: true,
                    ..Segment::default()
                },
            ];
            let (glyphs, fills) =
                drawn(|sink| super::segments(rect, Scale::new(scale).unwrap(), &cut, bounds, sink));
            assert!(!glyphs.iter().any(|(_, c, _)| *c == 'l'), "{scale}");
            assert!(!fills.iter().any(|(_, c)| *c == BORDER), "{scale}");
            // An end group wider than the row: from a cell in, cut at
            // the right, and no start segment drawn.
            let wide = "y".repeat(80);
            let over = [
                Segment {
                    value: "start",
                    ..Segment::default()
                },
                Segment {
                    value: &wide,
                    end: true,
                    ..Segment::default()
                },
            ];
            let (glyphs, _) = drawn(|sink| {
                super::segments(rect, Scale::new(scale).unwrap(), &over, bounds, sink)
            });
            assert!(!glyphs.iter().any(|(_, c, _)| *c == 's'), "{scale}");
            assert_eq!(glyphs.first().map(|g| g.0), Some(left));
            assert!(glyphs.iter().all(|(x, _, _)| x + cw <= right));
        }
    }

    /// The status row's segments: its frame, then the segments on it.
    #[test]
    fn the_status_row_frames_its_segments() {
        let surface = surface(640, 400, 1);
        let status = Status::new(surface);
        let segments = [Segment {
            label: "mode",
            value: "ask",
            ..Segment::default()
        }];
        let (glyphs, fills) = drawn(|sink| status.emit_segments(&segments, surface.bounds(), sink));
        assert_eq!(fills.first(), Some(&(status.rect(), CHROME)));
        assert_eq!(glyphs.first().map(|g| (g.0, g.1)), Some((8, 'm')));
    }

    #[test]
    fn stepping_skips_disabled_rows_and_wraps() {
        let enabled = |i: usize| i != 1 && i != 3;
        assert_eq!(step(4, 0, false, enabled), 2);
        assert_eq!(step(4, 2, false, enabled), 0);
        assert_eq!(step(4, 0, true, enabled), 2);
        assert_eq!(step(4, 0, false, |_| false), 0, "a full turn finds none");
        assert_eq!(step(0, 5, false, |_| true), 5, "no rows");
    }
}
