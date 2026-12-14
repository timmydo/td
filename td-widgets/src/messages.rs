//! A chat transcript: a scrolling list of messages, each a header over
//! wrapped sections of caller-supplied text, with collapsing, text
//! selection across messages and whole-message copy (see td-ui/DESIGN.md,
//! "Shared message list"). The controller owns the messages and their
//! layout; adding or changing a message allocates fallibly under fixed
//! budgets, and input and painting allocate nothing but the text a copy
//! hands the clipboard. Nothing here reads a clock, a file or the
//! environment: the caller passes the clock with each press.

use crate::picture::{Fitted, Picture};
use core::fmt::Debug;
use core::ops::DerefMut;
use td_std::{prelude::*, sync::Arc};

use crate::chrome::{Button, BUTTON_MARGIN, ROW, SELECTED_ROW};
use crate::clipboard::{Clipboard, Refusal};
use crate::prose::{self, Faces, Metrics, Size, UNIT};
use crate::raster::{
    text_run, Draw, GlyphStyle, Primitive, Rect, Scale, Scrollbar, Surface, TextFamily, ACCENT,
    BORDER, BUBBLE, CHROME, INACTIVE_SELECTION, INK, LINE_NUMBER, MISSPELLED, PAPER, SELECTED,
};
use crate::rich::{Look, Rich};
use crate::{CELL_HEIGHT, CELL_WIDTH};

/// The caller supplies interior mutability for measurement and picture reuse.
/// Image slots start empty. An unavailable slot omits just the picture.
pub trait Caches: Clone + Debug {
    type Measures: Debug;
    type Image: Debug + Default;

    fn measures(value: Metrics) -> Self::Measures;
    fn measurements(cache: &Self::Measures) -> impl DerefMut<Target = Metrics>;
    fn measures_mut(cache: &mut Self::Measures) -> &mut Metrics;
    fn fitted(cache: &Self::Image) -> Option<impl DerefMut<Target = Option<Arc<Fitted>>>>;
}

/// The messages a list holds.
pub const MAX_MESSAGES: usize = 65_536;
/// The sections one message holds.
pub const MAX_SECTIONS: usize = 16;
/// A section's text, and a message's copy source, in bytes: the
/// clipboard's ceiling.
pub const MAX_TEXT_BYTES: usize = crate::clipboard::MAX_BYTES;
/// Every label, title and text a list holds together, in bytes.
pub const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
/// A header label, a status, a verdict or a section title, in bytes.
pub const MAX_LABEL_BYTES: usize = 128;
/// The rows a layout may hold, chrome rows included.
pub const MAX_LINES: usize = 1 << 20;
/// The text rows an excerpt section shows.
pub const EXCERPT_ROWS: usize = 8;
/// The most rows a picture section's picture takes; a taller one is
/// shrunk to them.
pub const MAX_PICTURE_ROWS: usize = 20;
/// The most picture bytes the list holds, apart from its text.
pub const MAX_PICTURE_BYTES: usize = 256 << 20;
/// The text columns a layout needs, besides a cell each side.
pub const MIN_COLUMNS: usize = 16;
/// The space below each message, in font pixels.
pub const GAP: usize = 16;
/// The longest wait between a click's release and the next press that
/// makes the two a double click.
pub const MULTI_CLICK_MS: u64 = 500;
/// The copy button's caption.
pub const COPY_LABEL: &str = "Copy";
/// The copy button's icon where the face has icons: two squares, one over
/// the other (Nerd Fonts' `fa-copy`).
pub const COPY_ICON: char = '\u{f0c5}';
/// What the copy button's tooltip says.
pub const COPY_TIP: &str = "Copy message (C-S-c)";
/// The cells an icon button takes: its icon and half a cell each side.
pub const ICON_CELLS: usize = 2;
/// The most characters an action button's caption has.
pub const MAX_ACTION_CHARS: usize = 12;
/// The most characters a message's time shows.
pub const MAX_TIME_CHARS: usize = 12;
/// What an excerpt cut short shows below its last row.
pub const MORE: &str = "\u{2026} excerpt; Copy takes the whole";

/// The scrollbar gutter and its track, in font pixels, as `chrome::List`'s.
const GUTTER: usize = 16;
const TRACK: usize = 12;
/// A double click's second press lies within this many font pixels of the
/// first's release on each axis.
const NEAR: i64 = 4;
/// A bubble leaves this share of the list's text columns free on its far
/// side, as a divisor (a fifth), where its time goes.
const ROOM_DIVISOR: usize = 5;
/// A bubble's corner radius, in font pixels.
const CORNER: i64 = 8;
/// How far a bubble stands in from its side of the view, in font pixels,
/// where the view holds it beside the bubble.
const MARGIN: i64 = 8;
/// The ground a bubble takes from the gap below its last row, in font
/// pixels, so its text clears its foot: as tall as a corner is round.
const FOOT: i64 = CORNER;
const OPEN: char = '\u{25be}';
const SHUT: char = '\u{25b8}';

/// Why a message, an edit or a geometry was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// A label, status, verdict or title is empty.
    Empty,
    /// A label, status, verdict or title holds a control character.
    Control,
    /// A bound above was reached, or an allocation failed.
    Limit,
    /// No message at that index.
    NoMessage,
    /// No section at that index.
    NoSection,
    /// The surface is past the raster's ceilings.
    InvalidSurface,
    /// The rectangle lies outside the surface.
    InvalidRect,
    /// Text was appended to a styled section, which is replaced whole.
    Styled,
    /// Text was appended to, or styled text set on, a picture section.
    Picture,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Empty => "empty message label",
            Self::Control => "control character in a message label",
            Self::Limit => "message list limit",
            Self::NoMessage => "no such message",
            Self::NoSection => "no such message section",
            Self::InvalidSurface => "invalid message list surface",
            Self::InvalidRect => "message list rectangle lies outside the surface",
            Self::Styled => "a styled message section is replaced, not appended to",
            Self::Picture => "a picture message section holds no text to change",
        })
    }
}

impl core::error::Error for Error {}

/// How a status or a verdict reads: its ink, and a verdict's mark.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Tone {
    Neutral,
    Good,
    Bad,
}

impl Tone {
    fn ink(self) -> u32 {
        match self {
            Self::Neutral => LINE_NUMBER,
            Self::Good => SELECTED,
            Self::Bad => MISSPELLED,
        }
    }
    fn mark(self) -> char {
        match self {
            Self::Neutral => '\u{2022}',
            Self::Good => '\u{2713}',
            Self::Bad => '\u{2717}',
        }
    }
}

#[derive(Clone, Debug)]
struct Section<C: Caches> {
    title: Option<String>,
    /// Its text, or nothing when it is styled.
    text: String,
    collapsed: bool,
    excerpt: bool,
    /// Its styled text, which it shows in place of `text`.
    rich: Option<Box<Rich>>,
    /// Its picture, which it shows in place of `text`; `text` is what a
    /// copy of it takes.
    picture: Option<Arc<Framed<C>>>,
}

/// A picture section's picture and its fit to the size it was last drawn
/// at, made on first draw and again when that size changes.
#[derive(Debug)]
struct Framed<C: Caches> {
    picture: Picture,
    fitted: C::Image,
}

/// The size `picture` is drawn at in `columns` cells at `scale`: its own,
/// or shrunk to the columns and to `MAX_PICTURE_ROWS` rows.
fn picture_size(picture: &Picture, columns: usize, scale: usize) -> (usize, usize) {
    picture.fit_size(
        columns.max(1) * CELL_WIDTH * scale,
        MAX_PICTURE_ROWS * CELL_HEIGHT * scale,
    )
}

/// The rows a picture `height` pixels tall takes at `scale`.
fn picture_rows(height: usize, scale: usize) -> usize {
    height.div_ceil(CELL_HEIGHT * scale.max(1)).max(1)
}

/// Where message `message`'s section `section`'s picture is named in the
/// draw stream of a list tagged `tag` (`Controller::set_picture_tag`).
fn picture_id(tag: u16, message: usize, section: usize) -> u64 {
    (u64::from(tag) << 48) | ((message as u64 & 0xffff_ffff) << 16) | (section as u64 & 0xffff)
}

impl<C: Caches> Section<C> {
    /// The text its rows are laid out over.
    fn shown(&self) -> &str {
        self.rich.as_ref().map_or(&self.text, |rich| rich.shown())
    }

    /// The text a copy of shown bytes `from..to` takes: a styled section's
    /// source they stand for.
    fn copied(&self, from: usize, to: usize) -> &str {
        match &self.rich {
            Some(rich) => rich.source_slice(from, to),
            None => self.text.get(from..to).unwrap_or(""),
        }
    }

    /// Its text as supplied: a styled section's source.
    fn supplied(&self) -> &str {
        self.rich.as_ref().map_or(&self.text, |rich| rich.source())
    }

    fn bytes(&self) -> usize {
        self.text.len()
            + self.title.as_ref().map_or(0, String::len)
            + self
                .rich
                .as_ref()
                .map_or(0, |rich| rich.shown().len() + rich.extra_bytes())
    }
}

/// Where a message sits: across the list, or as a bubble on one side as
/// wide as its text and header need, up to the list's less a fifth.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Side {
    /// Across the list, its header a `CHROME` band under a rule.
    #[default]
    Full,
    /// The others' side: a `CHROME` bubble.
    Left,
    /// The person's own: a `BUBBLE` bubble.
    Right,
    /// Across the list on the paper, its header quiet and unbanded: a
    /// reply that reads as the page's own text.
    Plain,
    /// Across the list on the paper, its header a quiet label followed by
    /// a rule: a notice between the others.
    Divider,
}

impl Side {
    /// Whether it lies across the list rather than as a bubble.
    fn across(self) -> bool {
        matches!(self, Self::Full | Self::Plain | Self::Divider)
    }

    /// Whether its header is drawn on the paper, with no band of its own.
    fn on_paper(self) -> bool {
        matches!(self, Self::Plain | Self::Divider)
    }
}

/// What a tooltip names (`Tip`): a header's copy button, its action, a
/// message's time, or a link in a styled section, whose tip is its
/// target.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target {
    Copy,
    Action,
    Time,
    Link { section: usize, link: usize },
}

/// One message: a header label (its role or source), an optional status
/// and verdict shown in the header, and its sections in order. A section
/// is untitled body text, or titled, which collapses to its title row; an
/// excerpt section shows at most `EXCERPT_ROWS` rows. A tool block is a
/// message whose sections are its arguments and the excerpt of its
/// result, with the whole result as its `source`.
#[derive(Clone, Debug)]
pub struct Message<C: Caches> {
    label: String,
    status: Option<(String, Tone)>,
    verdict: Option<(String, Tone)>,
    sections: Vec<Section<C>>,
    source: Option<Arc<str>>,
    collapsed: bool,
    /// The caption of the button before the copy button, when the
    /// message has an action of its owner's.
    action: Option<String>,
    /// That button's icon and tooltip, where the list shows icons.
    action_icon: Option<(char, String)>,
    side: Side,
    /// The time it shows, and its tooltip's text.
    time: Option<(String, String)>,
    /// The columns its laid rows take, which a bubble is as wide as.
    columns: usize,
}

fn copied(text: &str, bound: usize) -> Result<String, Error> {
    if text.len() > bound {
        return Err(Error::Limit);
    }
    let mut out = String::new();
    out.try_reserve_exact(text.len())
        .map_err(|_| Error::Limit)?;
    out.push_str(text);
    Ok(out)
}

/// An action button's caption: a label of at most `MAX_ACTION_CHARS`.
fn caption_of(text: &str) -> Result<String, Error> {
    if text.chars().count() > MAX_ACTION_CHARS {
        return Err(Error::Limit);
    }
    label(text)
}

fn label(text: &str) -> Result<String, Error> {
    if text.is_empty() {
        return Err(Error::Empty);
    }
    if text.chars().any(char::is_control) {
        return Err(Error::Control);
    }
    copied(text, MAX_LABEL_BYTES)
}

impl<C: Caches> Message<C> {
    /// A message under `header`, with no sections yet.
    pub fn new(header: &str) -> Result<Self, Error> {
        Ok(Self {
            label: label(header)?,
            status: None,
            verdict: None,
            sections: Vec::new(),
            source: None,
            collapsed: false,
            action: None,
            action_icon: None,
            side: Side::Full,
            time: None,
            columns: 0,
        })
    }

    /// Shown on `side`: a bubble left or right, or across the list.
    pub fn side(mut self, side: Side) -> Self {
        self.side = side;
        self
    }

    /// The time it was written: `text`, at most `MAX_TIME_CHARS`, beside
    /// a bubble's header or in a header across the list after its status,
    /// and `tip` its tooltip (the whole date).
    pub fn time(mut self, text: &str, tip: &str) -> Result<Self, Error> {
        if text.chars().count() > MAX_TIME_CHARS {
            return Err(Error::Limit);
        }
        self.time = Some((label(text)?, label(tip)?));
        Ok(self)
    }

    /// A button captioned `caption` before the copy button, whose press
    /// the list reports as `Outcome::Action` for its owner to act on.
    pub fn action(mut self, caption: &str) -> Result<Self, Error> {
        self.action = Some(caption_of(caption)?);
        Ok(self)
    }

    fn with(mut self, section: Section<C>) -> Result<Self, Error> {
        if self.sections.len() >= MAX_SECTIONS {
            return Err(Error::Limit);
        }
        self.sections.try_reserve(1).map_err(|_| Error::Limit)?;
        self.sections.push(section);
        Ok(self)
    }

    /// Adds an untitled section of body text.
    pub fn text(self, text: &str) -> Result<Self, Error> {
        let text = copied(text, MAX_TEXT_BYTES)?;
        self.with(Section {
            title: None,
            text,
            collapsed: false,
            excerpt: false,
            rich: None,
            picture: None,
        })
    }

    /// Adds an untitled picture section: its rows show `picture`, as wide
    /// as the text and at most `MAX_PICTURE_ROWS` rows tall, and a copy
    /// takes `text` (its alternative text, or a reference to it).
    pub fn picture(self, picture: Picture, text: &str) -> Result<Self, Error> {
        let text = copied(text, MAX_TEXT_BYTES)?;
        self.with(Section {
            title: None,
            text,
            collapsed: false,
            excerpt: false,
            rich: None,
            picture: Some(Arc::new(Framed {
                picture,
                fitted: C::Image::default(),
            })),
        })
    }

    /// Adds an untitled section of styled text: its rows show `rich`'s
    /// shown text, and a copy takes its source.
    pub fn rich(self, rich: Rich) -> Result<Self, Error> {
        self.with(Section {
            title: None,
            text: String::new(),
            collapsed: false,
            excerpt: false,
            rich: Some(Box::new(rich)),
            picture: None,
        })
    }

    /// Adds a titled section (reasoning, a tool's arguments), shown
    /// collapsed to its title row when `collapsed`.
    pub fn section(self, title: &str, text: &str, collapsed: bool) -> Result<Self, Error> {
        let title = label(title)?;
        let text = copied(text, MAX_TEXT_BYTES)?;
        self.with(Section {
            title: Some(title),
            text,
            collapsed,
            excerpt: false,
            rich: None,
            picture: None,
        })
    }

    /// Adds a titled excerpt section, which shows at most `EXCERPT_ROWS`
    /// rows of its text and `MORE` below them when there are more.
    pub fn excerpt(self, title: &str, text: &str) -> Result<Self, Error> {
        let title = label(title)?;
        let text = copied(text, MAX_TEXT_BYTES)?;
        self.with(Section {
            title: Some(title),
            text,
            collapsed: false,
            excerpt: true,
            rich: None,
            picture: None,
        })
    }

    /// The status the header shows after the label, in the tone's ink.
    pub fn status(mut self, text: &str, tone: Tone) -> Result<Self, Error> {
        self.status = Some((label(text)?, tone));
        Ok(self)
    }

    /// The verdict mark the header shows before its copy button.
    pub fn verdict(mut self, text: &str, tone: Tone) -> Result<Self, Error> {
        self.verdict = Some((label(text)?, tone));
        Ok(self)
    }

    /// The text the message's copy action copies in place of its
    /// sections' text: a tool block's whole result.
    pub fn source(mut self, source: Arc<str>) -> Result<Self, Error> {
        if source.len() > MAX_TEXT_BYTES {
            return Err(Error::Limit);
        }
        self.source = Some(source);
        Ok(self)
    }

    /// Shown collapsed to its header when `collapsed`.
    pub fn collapsed(mut self, collapsed: bool) -> Self {
        self.collapsed = collapsed;
        self
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn sections(&self) -> usize {
        self.sections.len()
    }

    /// Section `index`'s text as supplied: a styled section's source.
    pub fn section_text(&self, index: usize) -> Option<&str> {
        self.sections.get(index).map(Section::supplied)
    }

    pub fn is_collapsed(&self) -> bool {
        self.collapsed
    }

    /// The picture bytes its sections hold.
    fn picture_bytes(&self) -> usize {
        self.sections
            .iter()
            .filter_map(|section| section.picture.as_ref())
            .map(|framed| framed.picture.bytes())
            .sum()
    }

    /// The bytes the message counts against `MAX_TOTAL_BYTES`.
    fn bytes(&self) -> usize {
        let marks = [&self.status, &self.verdict]
            .iter()
            .filter_map(|mark| mark.as_ref())
            .map(|(text, _)| text.len())
            .sum::<usize>();
        self.sections.iter().map(Section::bytes).sum::<usize>()
            + self.label.len()
            + marks
            + self.action.as_ref().map_or(0, String::len)
            + self.action_icon.as_ref().map_or(0, |(_, tip)| tip.len())
            + self
                .time
                .as_ref()
                .map_or(0, |(text, tip)| text.len() + tip.len())
            + self.source.as_ref().map_or(0, |source| source.len())
    }

    /// Every section's text, collapsed or excerpted ones whole, a blank
    /// line between two: the message's source text when it has no
    /// `source`.
    fn copy_pieces(&self, f: &mut dyn FnMut(&str)) {
        for (index, section) in self.sections.iter().enumerate() {
            if index > 0 {
                f("\n\n");
            }
            f(section.supplied());
        }
    }
}

/// A place in the text: a byte of a section of a message. Points order as
/// the text reads; a chrome row maps to the nearest place (a header to
/// its message's start, the space below a message to past its last
/// section), so a selection's ends are always points.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Point {
    pub message: usize,
    pub section: usize,
    pub byte: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Header,
    Title,
    Text,
    /// A row of a styled section's text, measured in its faces.
    Styled,
    /// A cell-high slice of a picture: `start` is which, `end` how many.
    Image,
    More,
    Gap,
}

/// One laid-out row: a byte range of a section's text for `Text` and
/// `Styled`, and the cells a styled block's prefix takes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Line {
    message: u32,
    /// Within `MAX_SECTIONS`, so a byte, leaving one for `size`.
    section: u8,
    kind: Kind,
    indent: u8,
    /// A styled row's size class, its largest text's (`size_class`).
    size: u8,
    start: u32,
    end: u32,
}

// A laid-out row is sixteen bytes: there may be `MAX_LINES` of them.
const _: () = assert!(core::mem::size_of::<Line>() == 16);
const _: () = assert!(MAX_SECTIONS <= u8::MAX as usize + 1);

impl Line {
    /// The row's height in font pixels, a styled row's by its size class.
    fn height(self, styled: Rows) -> u64 {
        (match self.kind {
            Kind::Header => ROW,
            Kind::Gap => GAP,
            Kind::Styled => return styled.height(self.size),
            Kind::Title | Kind::Text | Kind::Image | Kind::More => CELL_HEIGHT,
        }) as u64
    }
    /// A row of a section's text, plain or styled.
    fn is_text(self) -> bool {
        matches!(self.kind, Kind::Text | Kind::Styled)
    }
    /// The order rows read in, by which an anchor survives a relayout.
    fn key(self) -> (u32, u32, u32) {
        let section = 3 * u32::from(self.section);
        match self.kind {
            Kind::Header => (self.message, 0, 0),
            Kind::Title => (self.message, section + 1, 0),
            Kind::Text | Kind::Styled | Kind::Image => (self.message, section + 2, self.start),
            Kind::More => (self.message, section + 3, 0),
            Kind::Gap => (self.message, u32::MAX, 0),
        }
    }
    fn point(self, byte: usize) -> Point {
        let message = self.message as usize;
        let section = usize::from(self.section);
        match self.kind {
            Kind::Header => Point {
                message,
                section: 0,
                byte: 0,
            },
            Kind::Title => Point {
                message,
                section,
                byte: 0,
            },
            // A picture's row stands at its text's start or end
            // (`Controller::byte_at`), so a selection takes its text whole
            // or not at all.
            Kind::Image => Point {
                message,
                section,
                byte,
            },
            Kind::Text | Kind::Styled => Point {
                message,
                section,
                byte,
            },
            Kind::More => Point {
                message,
                section,
                byte: usize::MAX,
            },
            Kind::Gap => Point {
                message,
                section: usize::MAX,
                byte: 0,
            },
        }
    }
}

/// What a shown row is, for a consumer reading the list back (its driven
/// text) and for tests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shown<'a> {
    Header {
        message: usize,
    },
    Title {
        message: usize,
        section: usize,
        collapsed: bool,
    },
    Text {
        message: usize,
        section: usize,
        text: &'a str,
    },
    /// Row `row` of `rows` of a picture section's picture.
    Image {
        message: usize,
        section: usize,
        row: usize,
        rows: usize,
    },
    More {
        message: usize,
        section: usize,
    },
    Gap {
        message: usize,
    },
}

/// The list's keys; `from_chord` is the default binding set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    PreviousMessage,
    NextMessage,
    /// Collapses or expands the focused message.
    Toggle,
    /// Copies the selection.
    Copy,
    /// Copies the focused message whole.
    CopyMessage,
    SelectAll,
}

impl Key {
    pub fn from_chord(chord: &str) -> Option<Self> {
        Some(match chord {
            "Up" => Self::Up,
            "Down" => Self::Down,
            "PageUp" => Self::PageUp,
            "PageDown" => Self::PageDown,
            "Home" | "C-Home" => Self::Home,
            "End" | "C-End" => Self::End,
            "M-Up" => Self::PreviousMessage,
            "M-Down" => Self::NextMessage,
            "Return" => Self::Toggle,
            "C-c" => Self::Copy,
            "C-S-c" => Self::CopyMessage,
            "C-a" => Self::SelectAll,
            _ => return None,
        })
    }
}

/// The input a list reads, in surface pixels; `at_ms` is the caller's
/// clock, which pairs a release with the next press as a double click.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    Key {
        key: Key,
        repeat: bool,
    },
    Press {
        x: i64,
        y: i64,
        extend: bool,
        at_ms: u64,
    },
    Move {
        x: i64,
        y: i64,
    },
    Release {
        x: i64,
        y: i64,
        at_ms: u64,
    },
    /// The button's drag ended without a release.
    Cancel,
    /// Wheel travel in rows, down positive.
    Wheel {
        rows: isize,
    },
    Focus(bool),
}

/// What an event did. Everything but `Ignored` and `Consumed` may have
/// changed what the list shows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Not the list's: off its rectangle, or nothing to act on.
    Ignored,
    /// The list's, changing nothing.
    Consumed,
    Changed,
    /// Text was offered to the clipboard.
    Copied,
    /// The clipboard refused the copy.
    Refused(Refusal),
    /// Nothing is selected or focused to copy.
    NothingToCopy,
    /// The action button of the message at this index was pressed.
    Action(usize),
    /// A link in a styled section was clicked: its message, its section
    /// and its link, whose target `Controller::link` names.
    Link {
        message: usize,
        section: usize,
        link: usize,
    },
}

/// The message list over one rectangle of a surface.
#[derive(Debug)]
pub struct Controller<C: Caches> {
    surface: Surface,
    rect: Rect,
    laid: bool,
    messages: Vec<Message<C>>,
    bytes: usize,
    /// The picture bytes its messages hold, at most `MAX_PICTURE_BYTES`.
    pictures: usize,
    /// The top bits of its picture ids, so one composition can tell two
    /// lists' pictures apart.
    picture_tag: u16,
    lines: Vec<Line>,
    /// Each message's first row.
    first_line: Vec<usize>,
    scratch: Vec<Line>,
    top: usize,
    /// The font-pixel offset of `top` and of the whole layout's end.
    top_y: u64,
    total_y: u64,
    /// Whether the view stays at the end as the list grows.
    follow: bool,
    /// The first shown row's place while there is no layout, so a resize
    /// that gives the list room again shows it.
    kept: Option<(u32, u32, u32)>,
    focused: bool,
    focus: Option<usize>,
    /// The selection's anchor and head.
    selection: Option<(Point, Point)>,
    dragging: bool,
    /// Where on its thumb the scrollbar was grabbed, while a press in
    /// the gutter holds it.
    scrolling: Option<i64>,
    /// A click's release time and place, for the next press to pair with.
    click: Option<(u64, i64, i64)>,
    /// Whether the held press selected a word, so its release is no click.
    word: bool,
    /// Where the held press on text was, while the pointer stays near it
    /// and it paired with no click before: its release may follow a link.
    pressed: Option<(i64, i64)>,
    /// Whether the face draws icons, so the header's buttons are icons.
    icons: bool,
    /// The prose faces styled text is measured and drawn in, if loaded,
    /// and their measures at the surface's scale: the cell's without them.
    faces: Option<Faces>,
    metrics: C::Measures,
    /// A styled row's height and baseline by its size class, and whether
    /// faces measure it: the cell's on the cell. Kept outside `metrics`,
    /// so asking takes no lock.
    styled: Rows,
    prose: bool,
    /// Where the pointer hovers with no button held, for the button under
    /// it: lit, and its tooltip `tip`.
    hover_at: Option<(i64, i64)>,
}

/// What the pointer hovers over that has a tooltip (`Controller::tip`):
/// its message, what it is, where it is, and what its tooltip says.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Tip<'a> {
    pub message: usize,
    pub target: Target,
    pub rect: Rect,
    pub text: &'a str,
}

impl<C: Caches> Controller<C> {
    /// An empty list over `rect`; a rectangle too small for its rows lays
    /// nothing out until a resize gives it room (`has_layout`).
    pub fn new(surface: Surface, rect: Rect) -> Result<Self, Error> {
        let mut list = Self {
            surface,
            rect,
            laid: false,
            messages: Vec::new(),
            bytes: 0,
            pictures: 0,
            picture_tag: 0,
            lines: Vec::new(),
            first_line: Vec::new(),
            scratch: Vec::new(),
            top: 0,
            top_y: 0,
            total_y: 0,
            follow: true,
            kept: None,
            focused: false,
            focus: None,
            selection: None,
            dragging: false,
            scrolling: None,
            click: None,
            word: false,
            pressed: None,
            icons: false,
            faces: None,
            metrics: C::measures(Metrics::new(None, surface.scale)),
            styled: Rows::cell(surface.scale.value()),
            prose: false,
            hover_at: None,
        };
        list.resize(surface, rect)?;
        Ok(list)
    }

    /// Lays the list out over a new rectangle, keeping the first shown
    /// row's place in the text, or the end when the view was at it. A
    /// refusal leaves no layout, and so no hit targets.
    pub fn resize(&mut self, surface: Surface, rect: Rect) -> Result<(), Error> {
        let anchor = self.top_key();
        self.relayout_all(surface, rect, anchor)
    }

    /// The first shown row's place, laid out or kept.
    fn top_key(&self) -> Option<(u32, u32, u32)> {
        self.lines
            .get(self.top)
            .map(|line| line.key())
            .or(self.kept)
    }

    fn relayout_all(
        &mut self,
        surface: Surface,
        rect: Rect,
        anchor: Option<(u32, u32, u32)>,
    ) -> Result<(), Error> {
        self.dragging = false;
        // A resize lets a held scrollbar go, as the editor's does.
        self.scrolling = None;
        self.click = None;
        self.laid = false;
        self.lines.clear();
        self.first_line.clear();
        // Until a layout holds again the place is kept, not a row.
        self.kept = anchor.filter(|_| !self.follow);
        self.top = 0;
        self.top_y = 0;
        self.total_y = 0;
        surface.check().map_err(|_| Error::InvalidSurface)?;
        let inside = rect.x >= 0
            && rect.y >= 0
            && i128::from(rect.x) + i128::from(rect.width) <= surface.width as i128
            && i128::from(rect.y) + i128::from(rect.height) <= surface.height as i128;
        if !inside {
            return Err(Error::InvalidRect);
        }
        self.surface = surface;
        self.rect = rect;
        let measured = C::measures_mut(&mut self.metrics).scale();
        if measured != surface.scale {
            self.measure(surface.scale);
        }
        if !self.roomy() {
            return Ok(());
        }
        self.first_line
            .try_reserve(self.messages.len())
            .map_err(|_| Error::Limit)?;
        let mut lines = core::mem::take(&mut self.lines);
        let mut result = Ok(());
        let scale = self.surface.scale.value();
        let mut metrics = C::measurements(&self.metrics);
        for index in 0..self.messages.len() {
            let Some(message) = self.messages.get(index) else {
                break;
            };
            let start = lines.len();
            self.first_line.push(start);
            let budget = MAX_LINES.saturating_sub(start);
            let columns = self.wrap_columns(message);
            if let Err(error) = layout(
                index,
                message,
                columns,
                scale,
                budget,
                &mut metrics,
                &mut lines,
            ) {
                result = Err(error);
                break;
            }
            let rows = lines.get(start..).unwrap_or(&[]);
            let laid = laid_columns(message, rows, columns, scale, &mut metrics);
            if let Some(message) = self.messages.get_mut(index) {
                message.columns = laid;
            }
        }
        drop(metrics);
        self.lines = lines;
        if let Err(error) = result {
            self.lines.clear();
            self.first_line.clear();
            return Err(error);
        }
        self.laid = true;
        self.kept = None;
        let styled = self.styled;
        self.total_y = self.lines.iter().map(|line| line.height(styled)).sum();
        self.settle(anchor);
        Ok(())
    }

    pub fn has_layout(&self) -> bool {
        self.laid
    }

    pub fn rect(&self) -> Rect {
        self.rect
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn message(&self, index: usize) -> Option<&Message<C>> {
        self.messages.get(index)
    }

    /// The message the copy key and `Toggle` act on.
    pub fn focused_message(&self) -> Option<usize> {
        self.focus
    }

    /// The selection's anchor and head, in that order.
    pub fn selection(&self) -> Option<(Point, Point)> {
        self.selection
    }

    pub fn clear_selection(&mut self) -> bool {
        self.selection.take().is_some()
    }

    /// Whether the view is at the end and stays there as the list grows.
    pub fn following(&self) -> bool {
        self.follow
    }

    /// The bytes the messages hold against `MAX_TOTAL_BYTES`.
    pub fn storage_bytes(&self) -> usize {
        self.bytes
    }

    /// Appends a message and returns its index.
    pub fn push(&mut self, mut message: Message<C>) -> Result<usize, Error> {
        let index = self.messages.len();
        if index >= MAX_MESSAGES {
            return Err(Error::Limit);
        }
        let bytes = self.admit(message.bytes(), 0)?;
        let pictures = self.admit_pictures(message.picture_bytes(), 0)?;
        self.messages.try_reserve(1).map_err(|_| Error::Limit)?;
        self.first_line.try_reserve(1).map_err(|_| Error::Limit)?;
        if self.laid {
            let mut scratch = core::mem::take(&mut self.scratch);
            scratch.clear();
            let budget = MAX_LINES.saturating_sub(self.lines.len());
            let columns = self.wrap_columns(&message);
            let scale = self.surface.scale.value();
            let mut metrics = C::measurements(&self.metrics);
            let laid = layout(
                index,
                &message,
                columns,
                scale,
                budget,
                &mut metrics,
                &mut scratch,
            )
            .and_then(|()| {
                self.lines
                    .try_reserve(scratch.len())
                    .map_err(|_| Error::Limit)
            });
            if let Err(error) = laid {
                drop(metrics);
                self.scratch = scratch;
                return Err(error);
            }
            message.columns = laid_columns(&message, &scratch, columns, scale, &mut metrics);
            drop(metrics);
            let anchor = self.anchor();
            self.first_line.push(self.lines.len());
            let styled = self.styled;
            self.total_y += scratch.iter().map(|line| line.height(styled)).sum::<u64>();
            self.lines.extend_from_slice(&scratch);
            self.scratch = scratch;
            self.settle(anchor);
        }
        self.messages.push(message);
        self.bytes = bytes;
        self.pictures = pictures;
        Ok(index)
    }

    /// Appends `text` to a section of a message, as a reply streams in;
    /// the selection stays where it was.
    pub fn append(&mut self, index: usize, section: usize, text: &str) -> Result<(), Error> {
        let current = self
            .messages
            .get(index)
            .ok_or(Error::NoMessage)?
            .sections
            .get(section)
            .ok_or(Error::NoSection)?;
        if current.rich.is_some() {
            return Err(Error::Styled);
        }
        if current.picture.is_some() {
            return Err(Error::Picture);
        }
        let current = current.text.len();
        if current.saturating_add(text.len()) > MAX_TEXT_BYTES {
            return Err(Error::Limit);
        }
        let bytes = self.admit(text.len(), 0)?;
        let target = self
            .messages
            .get_mut(index)
            .and_then(|message| message.sections.get_mut(section))
            .ok_or(Error::NoSection)?;
        target
            .text
            .try_reserve(text.len())
            .map_err(|_| Error::Limit)?;
        target.text.push_str(text);
        if let Err(error) = self.relayout_tail(index, section) {
            if let Some(target) = self
                .messages
                .get_mut(index)
                .and_then(|message| message.sections.get_mut(section))
            {
                target.text.truncate(current);
            }
            return Err(error);
        }
        self.bytes = bytes;
        Ok(())
    }

    /// Replaces a message whole; a selection reaching into it is cleared.
    pub fn replace(&mut self, index: usize, message: Message<C>) -> Result<(), Error> {
        let current = self.messages.get(index).ok_or(Error::NoMessage)?;
        let (old, old_pictures) = (current.bytes(), current.picture_bytes());
        let bytes = self.admit(message.bytes(), old)?;
        let pictures = self.admit_pictures(message.picture_bytes(), old_pictures)?;
        let previous = core::mem::replace(
            self.messages.get_mut(index).ok_or(Error::NoMessage)?,
            message,
        );
        if let Err(error) = self.relayout(index) {
            if let Some(slot) = self.messages.get_mut(index) {
                *slot = previous;
            }
            return Err(error);
        }
        self.bytes = bytes;
        self.pictures = pictures;
        if self
            .ordered()
            .is_some_and(|(lo, hi)| lo.message <= index && index <= hi.message)
        {
            self.selection = None;
        }
        Ok(())
    }

    /// Replaces a section's text with styled text, as a styled reply
    /// streams in and its owner renders it whole again. The selection
    /// stays where its text in the section is unchanged, else is cleared.
    pub fn set_rich(&mut self, index: usize, section: usize, rich: Rich) -> Result<(), Error> {
        let current = self
            .messages
            .get(index)
            .ok_or(Error::NoMessage)?
            .sections
            .get(section)
            .ok_or(Error::NoSection)?;
        if current.picture.is_some() {
            return Err(Error::Picture);
        }
        let same = common_prefix(current.shown(), rich.shown());
        let old = current.bytes();
        let incoming = rich.shown().len() + rich.extra_bytes();
        let kept = current.title.as_ref().map_or(0, String::len);
        let bytes = self.admit(incoming + kept, old)?;
        let target = self
            .messages
            .get_mut(index)
            .and_then(|message| message.sections.get_mut(section))
            .ok_or(Error::NoSection)?;
        let text = core::mem::take(&mut target.text);
        let previous = target.rich.replace(Box::new(rich));
        if let Err(error) = self.relayout(index) {
            if let Some(target) = self
                .messages
                .get_mut(index)
                .and_then(|message| message.sections.get_mut(section))
            {
                target.text = text;
                target.rich = previous;
            }
            return Err(error);
        }
        self.bytes = bytes;
        let changed =
            |point: Point| point.message == index && point.section == section && point.byte > same;
        if self
            .selection
            .is_some_and(|(anchor, head)| changed(anchor) || changed(head))
        {
            self.selection = None;
        }
        Ok(())
    }

    /// The target of link `link` of a styled section, as `Outcome::Link`
    /// names it.
    pub fn link(&self, message: usize, section: usize, link: usize) -> Option<&str> {
        self.messages
            .get(message)?
            .sections
            .get(section)?
            .rich
            .as_ref()?
            .target(link)
    }

    /// Sets or clears a message's status; the header alone changes.
    pub fn set_status(&mut self, index: usize, status: Option<(&str, Tone)>) -> Result<(), Error> {
        let status = status
            .map(|(text, tone)| label(text).map(|text| (text, tone)))
            .transpose()?;
        self.set_mark(index, status, false)
    }

    /// Sets or clears a message's verdict mark.
    pub fn set_verdict(
        &mut self,
        index: usize,
        verdict: Option<(&str, Tone)>,
    ) -> Result<(), Error> {
        let verdict = verdict
            .map(|(text, tone)| label(text).map(|text| (text, tone)))
            .transpose()?;
        self.set_mark(index, verdict, true)
    }

    fn set_mark(
        &mut self,
        index: usize,
        mark: Option<(String, Tone)>,
        verdict: bool,
    ) -> Result<(), Error> {
        let message = self.messages.get(index).ok_or(Error::NoMessage)?;
        let slot = if verdict {
            &message.verdict
        } else {
            &message.status
        };
        let old = slot.as_ref().map_or(0, |(text, _)| text.len());
        let new = mark.as_ref().map_or(0, |(text, _)| text.len());
        let bytes = self.admit(new, old)?;
        let message = self.messages.get_mut(index).ok_or(Error::NoMessage)?;
        if verdict {
            message.verdict = mark;
        } else {
            message.status = mark;
        }
        self.bytes = bytes;
        Ok(())
    }

    /// Sets or removes a message's action button (`Message::action`).
    pub fn set_action(&mut self, index: usize, caption: Option<&str>) -> Result<(), Error> {
        let caption = caption.map(caption_of).transpose()?;
        let message = self.messages.get(index).ok_or(Error::NoMessage)?;
        let old = message.action.as_ref().map_or(0, String::len);
        let bytes = self.admit(caption.as_ref().map_or(0, String::len), old)?;
        // Taking the action off takes its icon with it.
        let bytes = match (&caption, &message.action_icon) {
            (None, Some((_, tip))) => bytes.saturating_sub(tip.len()),
            _ => bytes,
        };
        if let Some(message) = self.messages.get_mut(index) {
            if caption.is_none() {
                message.action_icon = None;
            }
            message.action = caption;
        }
        self.bytes = bytes;
        Ok(())
    }

    /// Sets message `index`'s time and its tip, as `Message::time`; `None`
    /// takes it off. A time is beside or in the header, so nothing is laid
    /// out again.
    pub fn set_time(&mut self, index: usize, time: Option<(&str, &str)>) -> Result<(), Error> {
        let time = match time {
            Some((text, _)) if text.chars().count() > MAX_TIME_CHARS => return Err(Error::Limit),
            Some((text, tip)) => Some((label(text)?, label(tip)?)),
            None => None,
        };
        let message = self.messages.get(index).ok_or(Error::NoMessage)?;
        let size = |time: &Option<(String, String)>| {
            time.as_ref()
                .map_or(0, |(text, tip)| text.len() + tip.len())
        };
        let bytes = self.admit(size(&time), size(&message.time))?;
        if let Some(message) = self.messages.get_mut(index) {
            message.time = time;
        }
        self.bytes = bytes;
        Ok(())
    }

    /// Sets the icon and tooltip of message `index`'s action button, which
    /// shows as that icon where the list shows icons (`set_icons`), and as
    /// its caption otherwise; `None` takes them off.
    pub fn set_action_icon(
        &mut self,
        index: usize,
        icon: Option<(char, &str)>,
    ) -> Result<(), Error> {
        let icon = match icon {
            Some((scalar, _)) if scalar.is_control() => return Err(Error::Control),
            Some((scalar, tip)) => Some((scalar, label(tip)?)),
            None => None,
        };
        let message = self.messages.get(index).ok_or(Error::NoMessage)?;
        let old = message.action_icon.as_ref().map_or(0, |(_, tip)| tip.len());
        let bytes = self.admit(icon.as_ref().map_or(0, |(_, tip)| tip.len()), old)?;
        if let Some(message) = self.messages.get_mut(index) {
            message.action_icon = icon;
        }
        self.bytes = bytes;
        Ok(())
    }

    /// Whether the face draws icons: the header's buttons are then icons,
    /// `COPY_ICON` and each action's own, `ICON_CELLS` wide and flat. A
    /// change answers true.
    pub fn set_icons(&mut self, icons: bool) -> bool {
        let changed = self.icons != icons;
        self.icons = icons;
        changed
    }

    /// The prose faces styled sections are measured and drawn in, or
    /// none for the cell; the list is laid out again in them, keeping the
    /// first shown row's place.
    pub fn set_prose(&mut self, faces: Option<Faces>) -> Result<(), Error> {
        self.faces = faces;
        self.measure(self.surface.scale);
        let anchor = self.top_key();
        self.relayout_all(self.surface, self.rect, anchor)
    }

    /// Whether styled text is measured and drawn in prose faces.
    pub fn proportional(&self) -> bool {
        self.prose
    }

    /// Measures in the faces at `scale`: a styled row as tall as the prose
    /// line of its size class, on its baseline.
    fn measure(&mut self, scale: Scale) {
        let metrics = Metrics::new(self.faces.as_ref(), scale);
        let s = scale.value();
        self.prose = metrics.proportional();
        let mut rows = Rows::cell(s);
        if self.prose {
            let classes = rows.height.iter_mut().zip(rows.baseline.iter_mut());
            for (class, (height, baseline)) in (0u8..).zip(classes) {
                let line = metrics.line_at(class_size(class, scale));
                *height = u64::from(line.height)
                    .div_ceil(s as u64)
                    .max(CELL_HEIGHT as u64);
                *baseline = i64::from(line.baseline);
            }
        }
        self.styled = rows;
        *C::measures_mut(&mut self.metrics) = metrics;
    }

    /// Walks a styled row's scalars, measured as its layout measured them
    /// (`styled_walk`); nothing for another row.
    fn walk(&self, line: Line, each: &mut dyn FnMut(Walked) -> bool) {
        if line.kind != Kind::Styled {
            return;
        }
        let Some(rich) = self
            .section(line)
            .and_then(|section| section.rich.as_deref())
        else {
            return;
        };
        let mut metrics = C::measurements(&self.metrics);
        styled_walk(
            rich,
            line.start as usize,
            line.end as usize,
            &mut metrics,
            each,
        );
    }

    /// Where the pointer hovers with no button held, or `None`: answers
    /// whether what is under it with a tooltip, a header button, a time
    /// or a link, changed; a button there is lit, and `tip` names each.
    pub fn hover(&mut self, at: Option<(i64, i64)>) -> bool {
        let before = self.tip().map(|tip| (tip.message, tip.target));
        self.hover_at = at;
        before != self.tip().map(|tip| (tip.message, tip.target))
    }

    /// What the pointer hovers over that has a tooltip, with its text: a
    /// header button, `COPY_TIP`, an action's tip or its caption when it
    /// has none; a message's time, its tip; or a styled section's link,
    /// its target, so where a link leads shows before it is followed.
    pub fn tip(&self) -> Option<Tip<'_>> {
        let (x, y) = self.hovered()?;
        if let Some(tip) = self.link_tip(x, y) {
            return Some(tip);
        }
        let (_, line, row) = self
            .rows()
            .find(|(_, line, rect)| line.kind == Kind::Header && rect.contains(x, y))?;
        let index = line.message as usize;
        let message = self.messages.get(index)?;
        let header = self.frame(index, row);
        if let (Some(time), Some((_, tip))) = (self.time_rect(index, header), &message.time) {
            if time.contains(x, y) {
                return Some(Tip {
                    message: index,
                    target: Target::Time,
                    rect: time,
                    text: tip,
                });
            }
        }
        let copy = self.button(header);
        if copy.contains(x, y) {
            return Some(Tip {
                message: index,
                target: Target::Copy,
                rect: copy,
                text: COPY_TIP,
            });
        }
        let action = self.action_rect(header, index)?;
        let text = match &message.action_icon {
            Some((_, tip)) => tip.as_str(),
            None => message.action.as_deref()?,
        };
        action.contains(x, y).then_some(Tip {
            message: index,
            target: Target::Action,
            rect: action,
            text,
        })
    }

    /// Where the pointer hovers, inside the view only: a header cut off at
    /// the view's foot has no button below it.
    fn hovered(&self) -> Option<(i64, i64)> {
        self.hover_at.filter(|&(x, y)| self.view().contains(x, y))
    }

    /// Sets the text a message's copy action copies (a tool block's whole
    /// result as it arrives).
    pub fn set_source(&mut self, index: usize, source: Option<Arc<str>>) -> Result<(), Error> {
        if source
            .as_ref()
            .is_some_and(|source| source.len() > MAX_TEXT_BYTES)
        {
            return Err(Error::Limit);
        }
        let message = self.messages.get(index).ok_or(Error::NoMessage)?;
        let old = message.source.as_ref().map_or(0, |source| source.len());
        let bytes = self.admit(source.as_ref().map_or(0, |source| source.len()), old)?;
        if let Some(message) = self.messages.get_mut(index) {
            message.source = source;
        }
        self.bytes = bytes;
        Ok(())
    }

    /// Collapses a message to its header, or expands it.
    pub fn set_collapsed(&mut self, index: usize, collapsed: bool) -> Result<bool, Error> {
        let message = self.messages.get_mut(index).ok_or(Error::NoMessage)?;
        if message.collapsed == collapsed {
            return Ok(false);
        }
        message.collapsed = collapsed;
        self.relayout_or_restore(index, |message| message.collapsed = !collapsed)?;
        Ok(true)
    }

    /// Collapses a titled section to its title row, or expands it; an
    /// untitled section is `NoSection`.
    pub fn set_section_collapsed(
        &mut self,
        index: usize,
        section: usize,
        collapsed: bool,
    ) -> Result<bool, Error> {
        let target = self
            .messages
            .get_mut(index)
            .ok_or(Error::NoMessage)?
            .sections
            .get_mut(section)
            .filter(|section| section.title.is_some())
            .ok_or(Error::NoSection)?;
        if target.collapsed == collapsed {
            return Ok(false);
        }
        target.collapsed = collapsed;
        self.relayout_or_restore(index, |message| {
            if let Some(target) = message.sections.get_mut(section) {
                target.collapsed = !collapsed;
            }
        })?;
        Ok(true)
    }

    fn relayout_or_restore(
        &mut self,
        index: usize,
        restore: impl FnOnce(&mut Message<C>),
    ) -> Result<(), Error> {
        let result = self.relayout(index);
        if result.is_err() {
            if let Some(message) = self.messages.get_mut(index) {
                restore(message);
            }
        }
        result
    }

    /// Drops the oldest `count` messages, as a long transcript trims; the
    /// selection and focus follow the messages that stay, or go with them.
    /// A trim is never refused. It cannot grow a layout, so one that held
    /// still holds; a list with none (too many rows for `MAX_LINES` at this
    /// width) is laid out again, and `has_layout` says whether it now fits.
    pub fn remove_first(&mut self, count: usize) {
        let count = count.min(self.messages.len());
        if count == 0 {
            return;
        }
        let freed: usize = self.messages.iter().take(count).map(Message::bytes).sum();
        let pictures: usize = self
            .messages
            .iter()
            .take(count)
            .map(Message::picture_bytes)
            .sum();
        self.messages.drain(..count);
        self.bytes = self.bytes.saturating_sub(freed);
        self.pictures = self.pictures.saturating_sub(pictures);
        self.selection = self
            .selection
            .and_then(|(anchor, head)| Some((shifted(anchor, count)?, shifted(head, count)?)));
        self.focus = self.focus.and_then(|focus| focus.checked_sub(count));
        // The first shown row keeps its place when its message stays, and
        // the list's start is shown when it went.
        let anchor = self.top_key().map(|(message, slot, start)| {
            message
                .checked_sub(u32::try_from(count).unwrap_or(u32::MAX))
                .map_or((0, 0, 0), |message| (message, slot, start))
        });
        // The surface and rectangle were admitted before, so only the row
        // budget can refuse, which leaves no layout until there is room.
        let _ = self.relayout_all(self.surface, self.rect, anchor);
    }

    fn admit(&self, add: usize, remove: usize) -> Result<usize, Error> {
        let bytes = self
            .bytes
            .saturating_sub(remove)
            .checked_add(add)
            .ok_or(Error::Limit)?;
        if bytes > MAX_TOTAL_BYTES {
            return Err(Error::Limit);
        }
        Ok(bytes)
    }

    /// The picture total after `add` bytes come and `remove` go, within
    /// `MAX_PICTURE_BYTES`.
    fn admit_pictures(&self, add: usize, remove: usize) -> Result<usize, Error> {
        let bytes = self
            .pictures
            .saturating_sub(remove)
            .checked_add(add)
            .ok_or(Error::Limit)?;
        if bytes > MAX_PICTURE_BYTES {
            return Err(Error::Limit);
        }
        Ok(bytes)
    }

    fn scale(&self) -> u64 {
        self.surface.scale.value() as u64
    }

    fn cell(&self) -> i64 {
        (CELL_WIDTH * self.surface.scale.value()) as i64
    }

    /// The scrollbar as the list draws it now: its track down the
    /// gutter, its thumb over the view's share of the rows, in font
    /// pixels.
    fn scrollbar(&self) -> Scrollbar {
        let s = self.surface.scale.value();
        let track = Rect {
            x: self.rect.x + i64::from(self.rect.width) - (GUTTER * s) as i64,
            y: self.rect.y,
            width: (TRACK * s) as u32,
            height: self.rect.height,
        };
        Scrollbar::new(
            track,
            self.view_height() as usize,
            self.total_y as usize,
            self.top_y as usize,
            self.surface.scale,
            false,
        )
    }

    /// A press in the gutter: on the thumb it grabs it where pressed,
    /// elsewhere the thumb's middle jumps to it; either holds the bar
    /// until the release, each motion scrolling the view to the thumb.
    fn press_scrollbar(&mut self, y: i64) -> Outcome {
        let bar = self.scrollbar();
        if !bar.enabled() {
            return Outcome::Consumed;
        }
        let on_thumb = y >= bar.thumb.y && y < bar.thumb.y + i64::from(bar.thumb.height);
        let grab = if on_thumb {
            y - bar.thumb.y
        } else {
            i64::from(bar.thumb.height / 2)
        };
        self.scrolling = Some(grab);
        self.drag_scrollbar(y)
    }

    /// The held thumb's leading edge moved to `y` less its grab: the
    /// view follows, from the bar as the list stands now, so rows that
    /// came or a resize meanwhile are reached.
    fn drag_scrollbar(&mut self, y: i64) -> Outcome {
        let Some(grab) = self.scrolling else {
            return Outcome::Ignored;
        };
        let bar = self.scrollbar();
        // A thumb drawn at the track's start may stand for an offset
        // past it: an edge there is the top, whatever the delta.
        let offset = if y.saturating_sub(grab) <= bar.track.y {
            0
        } else {
            bar.position_at(y, grab, self.top_y as usize)
        };
        self.scroll_to(offset)
    }

    /// Scrolls so the row at font-pixel offset `y` is the first shown;
    /// the bar's end, which may fall short of the last page's row, is
    /// the last page.
    fn scroll_to(&mut self, y: usize) -> Outcome {
        if y as u64 >= self.total_y.saturating_sub(self.view_height()) {
            return Self::changed(self.set_top(self.max_top()));
        }
        let mut start = 0u64;
        let mut row = self.lines.len().saturating_sub(1);
        for (index, line) in self.lines.iter().enumerate() {
            let end = start + line.height(self.styled);
            if (y as u64) < end {
                row = index;
                break;
            }
            start = end;
        }
        Self::changed(self.set_top(row))
    }

    /// The rows' area: the rectangle less the scrollbar gutter.
    fn view(&self) -> Rect {
        Rect {
            width: self
                .rect
                .width
                .saturating_sub((GUTTER * self.surface.scale.value()) as u32),
            ..self.rect
        }
    }

    fn view_height(&self) -> u64 {
        u64::from(self.rect.height) / self.scale()
    }

    fn columns(&self) -> usize {
        (i64::from(self.view().width) / self.cell()).saturating_sub(2) as usize
    }

    /// The columns a bubble leaves free on its far side, for its time.
    fn room(&self) -> usize {
        self.columns() / ROOM_DIVISOR
    }

    /// The columns `message`'s text wraps to: the list's, or a bubble's,
    /// less the room.
    fn wrap_columns(&self, message: &Message<C>) -> usize {
        if message.side.across() {
            self.columns()
        } else {
            self.columns().saturating_sub(self.room())
        }
    }

    /// The text columns a bubble's header needs for what it shows: the
    /// fold mark, the label, the status, the verdict and the buttons, as
    /// `paint_header` spaces them.
    fn header_columns(&self, message: &Message<C>) -> usize {
        let copy = if self.icons {
            ICON_CELLS
        } else {
            COPY_LABEL.chars().count() + 2
        };
        let action = message.action.as_ref().map_or(0, |caption| {
            1 + if self.icons && message.action_icon.is_some() {
                ICON_CELLS
            } else {
                caption.chars().count() + 2
            }
        });
        let mark = |mark: &Option<(String, Tone)>| {
            mark.as_ref()
                .map_or(0, |(text, _)| text.chars().count() + 2)
        };
        let cells = 3
            + message.label.chars().count()
            + mark(&message.status)
            + 1
            + mark(&message.verdict)
            + 1
            + action
            + copy
            + 1;
        cells.saturating_sub(2)
    }

    /// Where message `index`'s row at `row` (the view's width) is drawn:
    /// across the view, or its bubble's part of it, `MARGIN` in from its
    /// side as far as the view holds that beside it: as wide as its rows,
    /// which wrap short of the far side's room, or as its header needs, up
    /// to the whole view, so a long status is not cut.
    fn frame(&self, index: usize, row: Rect) -> Rect {
        let Some(message) = self.messages.get(index) else {
            return row;
        };
        if message.side.across() {
            return row;
        }
        let view = self.view();
        let cell = self.cell();
        let columns = message
            .columns
            .min(self.wrap_columns(message))
            .max(self.header_columns(message))
            .min(self.columns());
        let width = ((columns + 2) as i64 * cell).min(i64::from(view.width)) as u32;
        let s = self.surface.scale.value() as i64;
        let margin = (MARGIN * s)
            .min(i64::from(view.width) - i64::from(width))
            .max(0);
        let x = match message.side {
            Side::Right => view.x + i64::from(view.width) - i64::from(width) - margin,
            _ => view.x + margin,
        };
        Rect { x, width, ..row }
    }

    /// The x the header's label and status stop before: a cell short of
    /// its verdict, which ends a cell before its buttons.
    fn header_limit(&self, index: usize, header: Rect) -> i64 {
        let cell = self.cell();
        let buttons = self
            .action_rect(header, index)
            .map_or(self.button(header).x, |action| action.x);
        let right = buttons - cell;
        let verdict_x = self
            .messages
            .get(index)
            .and_then(|message| message.verdict.as_ref())
            .map_or(right, |(text, _)| {
                (right - (text.chars().count() as i64 + 2) * cell).max(header.x + 3 * cell)
            });
        verdict_x - cell
    }

    /// Where message `index`'s time shows, given its header's frame:
    /// beside a bubble when the view on its far side holds it and a cell
    /// each side, or in a header across the list after the label and
    /// status when it ends before the header's limit.
    fn time_rect(&self, index: usize, header: Rect) -> Option<Rect> {
        let message = self.messages.get(index)?;
        let (text, _) = message.time.as_ref()?;
        let cell = self.cell();
        let s = self.surface.scale.value() as i64;
        let chars = text.chars().count();
        let width = chars as i64 * cell;
        let x = match message.side {
            side if side.across() => {
                let status = message
                    .status
                    .as_ref()
                    .map_or(0, |(text, _)| text.chars().count() as i64 + 2);
                let x = header.x + (3 + message.label.chars().count() as i64 + 2 + status) * cell;
                if x + width > self.header_limit(index, header) {
                    return None;
                }
                x
            }
            side => {
                // The view's room on the bubble's far side.
                let view = self.view();
                let beside = match side {
                    Side::Right => header.x - view.x,
                    _ => view.x + i64::from(view.width) - (header.x + i64::from(header.width)),
                };
                if beside < width + 2 * cell {
                    return None;
                }
                match side {
                    Side::Right => header.x - cell - width,
                    _ => header.x + i64::from(header.width) + cell,
                }
            }
        };
        Some(Rect {
            x,
            y: header.y + 4 * s,
            width: width as u32,
            height: (CELL_HEIGHT as i64 * s) as u32,
        })
    }

    fn roomy(&self) -> bool {
        let s = self.surface.scale.value();
        self.rect.width as usize >= (GUTTER + (MIN_COLUMNS + 2) * CELL_WIDTH) * s
            && self.rect.height as usize >= ROW * s
    }

    fn anchor(&self) -> Option<(u32, u32, u32)> {
        if self.follow {
            return None;
        }
        self.lines.get(self.top).map(|line| line.key())
    }

    /// Message `index`'s rows.
    fn span(&self, index: usize) -> Result<(usize, usize), Error> {
        let start = *self.first_line.get(index).ok_or(Error::NoMessage)?;
        let end = self
            .first_line
            .get(index + 1)
            .copied()
            .unwrap_or(self.lines.len());
        if start > end || end > self.lines.len() {
            return Err(Error::Limit);
        }
        Ok((start, end))
    }

    /// Re-lays one message's rows, keeping the first shown row's place.
    fn relayout(&mut self, index: usize) -> Result<(), Error> {
        if !self.laid {
            return Ok(());
        }
        let message = self.messages.get(index).ok_or(Error::NoMessage)?;
        let (start, end) = self.span(index)?;
        let mut scratch = core::mem::take(&mut self.scratch);
        scratch.clear();
        let budget = MAX_LINES.saturating_sub(self.lines.len().saturating_sub(end - start));
        let columns = self.wrap_columns(message);
        let scale = self.surface.scale.value();
        let mut metrics = C::measurements(&self.metrics);
        let laid = layout(
            index,
            message,
            columns,
            scale,
            budget,
            &mut metrics,
            &mut scratch,
        )
        .map(|()| laid_columns(message, &scratch, columns, scale, &mut metrics));
        drop(metrics);
        let laid = match laid {
            Ok(laid) => laid,
            Err(error) => {
                self.scratch = scratch;
                return Err(error);
            }
        };
        if let Some(message) = self.messages.get_mut(index) {
            message.columns = laid;
        }
        self.splice_rows(index, start, end, scratch)
    }

    /// Re-wraps one section from its last shown text row on, as text
    /// appended to it streams in: rows before that one cannot change,
    /// since a row starts with nothing carried from the one before. A
    /// folded section, or an excerpt already cut short, shows no more.
    fn relayout_tail(&mut self, index: usize, section: usize) -> Result<(), Error> {
        if !self.laid {
            return Ok(());
        }
        let (start, end) = self.span(index)?;
        let wanted = u8::try_from(section).map_err(|_| Error::NoSection)?;
        let rows = self.lines.get(start..end).unwrap_or(&[]);
        // Backward from the message's end, past later sections only, so
        // streaming into the last section finds its last row at once.
        let mut last = None;
        for (at, line) in rows.iter().enumerate().rev() {
            match line.kind {
                Kind::Header => return Ok(()),
                _ if line.section != wanted => {}
                Kind::Text => {
                    last = Some(at);
                    break;
                }
                Kind::More | Kind::Title | Kind::Image | Kind::Styled => return Ok(()),
                Kind::Gap => {}
            }
        }
        let Some(last) = last else {
            return Ok(());
        };
        let message = self.messages.get(index).ok_or(Error::NoMessage)?;
        let target = message.sections.get(section).ok_or(Error::NoSection)?;
        let columns = self.wrap_columns(message);
        // Only an excerpt counts the rows it already shows, at most its
        // bound of them.
        let first = if target.excerpt {
            let before = rows.get(..last).unwrap_or(&[]);
            last - before
                .iter()
                .rev()
                .take(EXCERPT_ROWS)
                .take_while(|line| line.kind == Kind::Text && line.section == wanted)
                .count()
        } else {
            last
        };
        let from = rows.get(last).map_or(0, |line| line.start as usize);
        let mut scratch = core::mem::take(&mut self.scratch);
        scratch.clear();
        let budget = MAX_LINES.saturating_sub(self.lines.len().saturating_sub(1));
        let wrap = Wrap {
            message: index,
            section,
            target,
            columns,
            budget,
        };
        let laid = wrap_section(wrap, from, last.saturating_sub(first), &mut scratch);
        if let Err(error) = laid {
            self.scratch = scratch;
            return Err(error);
        }
        // Rows before the re-wrapped one keep their widths.
        let scale = self.surface.scale.value();
        let mut metrics = C::measurements(&self.metrics);
        let laid = laid_columns(message, &scratch, columns, scale, &mut metrics);
        drop(metrics);
        if let Some(message) = self.messages.get_mut(index) {
            message.columns = message.columns.max(laid);
        }
        self.splice_rows(index, start + last, start + last + 1, scratch)
    }

    /// Puts `scratch` in place of rows `start..end`, which lie in message
    /// `index`'s, and keeps the first shown row's place: a row before them
    /// keeps its offset too, so streaming below the view costs no walk.
    fn splice_rows(
        &mut self,
        index: usize,
        start: usize,
        end: usize,
        mut scratch: Vec<Line>,
    ) -> Result<(), Error> {
        let removed = end.saturating_sub(start);
        let fits = end <= self.lines.len()
            && self
                .lines
                .try_reserve(scratch.len().saturating_sub(removed))
                .is_ok();
        if !fits {
            self.scratch = scratch;
            return Err(Error::Limit);
        }
        let anchor = self.anchor();
        let (top, top_y) = (self.top, self.top_y);
        let old: u64 = self.lines.get(start..end).map_or(0, |lines| {
            lines.iter().map(|line| line.height(self.styled)).sum()
        });
        let new: u64 = scratch.iter().map(|line| line.height(self.styled)).sum();
        self.total_y = self.total_y.saturating_sub(old) + new;
        let added = scratch.len();
        self.lines.splice(start..end, scratch.drain(..));
        self.scratch = scratch;
        for first in self.first_line.iter_mut().skip(index + 1) {
            *first = first.saturating_sub(removed) + added;
        }
        let last = self.max_top();
        if anchor.is_some() && top < start && top <= last {
            self.top = top;
            self.top_y = top_y;
            self.follow = top == last;
        } else {
            self.settle(anchor);
        }
        Ok(())
    }

    /// Puts the first shown row at `anchor`'s place (the row holding it:
    /// the last that reads at or before it, so a rewrapped row's start
    /// stays shown and a collapsed section's text gives its title), or at
    /// the end when there is none, clamped to the last page.
    fn settle(&mut self, anchor: Option<(u32, u32, u32)>) {
        let last = self.max_top();
        self.top = match anchor {
            Some(key) if !self.follow => self
                .lines
                .partition_point(|line| line.key() <= key)
                .saturating_sub(1)
                .min(last),
            _ => last,
        };
        self.follow = self.top == last;
        self.top_y = self.y_of(self.top);
    }

    /// The font-pixel offset of row `index`, summed from the nearer end.
    fn y_of(&self, index: usize) -> u64 {
        let index = index.min(self.lines.len());
        if index <= self.lines.len() / 2 {
            self.lines
                .iter()
                .take(index)
                .map(|line| line.height(self.styled))
                .sum()
        } else {
            let after: u64 = self
                .lines
                .iter()
                .skip(index)
                .map(|line| line.height(self.styled))
                .sum();
            self.total_y.saturating_sub(after)
        }
    }

    /// The first shown row of the last page: the earliest from which the
    /// rest fit whole, but never past the last message's header, title,
    /// text or more row, so a view too short for it and its gap shows the
    /// gap cut and not alone.
    fn max_top(&self) -> usize {
        let room = self.view_height();
        let mut used = 0u64;
        let mut top = self.lines.len();
        for line in self.lines.iter().rev() {
            used += line.height(self.styled);
            if used > room {
                break;
            }
            top = top.saturating_sub(1);
        }
        let content = self
            .lines
            .iter()
            .rposition(|line| line.kind != Kind::Gap)
            .unwrap_or(0);
        top.min(content)
    }

    fn set_top(&mut self, top: usize) -> bool {
        let top = top.min(self.max_top());
        let changed = top != self.top;
        self.top = top;
        self.top_y = self.y_of(top);
        self.follow = top == self.max_top();
        changed
    }

    fn page_down(&self) -> usize {
        let room = self.view_height();
        let mut used = 0u64;
        let mut index = self.top;
        while let Some(line) = self.lines.get(index) {
            if used + line.height(self.styled) > room {
                break;
            }
            used += line.height(self.styled);
            index += 1;
        }
        index.max(self.top + 1)
    }

    fn page_up(&self) -> usize {
        let room = self.view_height();
        let mut used = 0u64;
        let mut index = self.top;
        while let Some(line) = index.checked_sub(1).and_then(|i| self.lines.get(i)) {
            if used + line.height(self.styled) > room {
                break;
            }
            used += line.height(self.styled);
            index -= 1;
        }
        index.min(self.top.saturating_sub(1))
    }

    /// The shown rows from the first, each with its rectangle (its height
    /// whole; the last may run past the view, which clips it).
    fn rows(&self) -> impl Iterator<Item = (usize, Line, Rect)> + '_ {
        let view = self.view();
        let bottom = view.y.saturating_add(i64::from(view.height));
        let scale = self.scale();
        let mut y = view.y;
        let mut index = self.top;
        core::iter::from_fn(move || {
            if !self.laid || y >= bottom {
                return None;
            }
            let line = *self.lines.get(index)?;
            let height = (line.height(self.styled) * scale) as u32;
            let rect = Rect { y, height, ..view };
            y = y.saturating_add(i64::from(height));
            index += 1;
            Some((index - 1, line, rect))
        })
    }

    /// The shown rows, for a consumer reading the list back.
    pub fn shown(&self) -> impl Iterator<Item = (Rect, Shown<'_>)> + '_ {
        self.rows().map(|(_, line, rect)| {
            let message = line.message as usize;
            // A bubble's rows as drawn; the gap below is the view's width.
            let rect = match line.kind {
                Kind::Gap => rect,
                _ => self.frame(message, rect),
            };
            let section = usize::from(line.section);
            let shown = match line.kind {
                Kind::Header => Shown::Header { message },
                Kind::Title => Shown::Title {
                    message,
                    section,
                    collapsed: self.section(line).is_some_and(|section| section.collapsed),
                },
                Kind::Text | Kind::Styled => Shown::Text {
                    message,
                    section,
                    text: self.text(line),
                },
                Kind::Image => Shown::Image {
                    message,
                    section,
                    row: line.start as usize,
                    rows: line.end as usize,
                },
                Kind::More => Shown::More { message, section },
                Kind::Gap => Shown::Gap { message },
            };
            (rect, shown)
        })
    }

    fn section(&self, line: Line) -> Option<&Section<C>> {
        self.messages
            .get(line.message as usize)?
            .sections
            .get(usize::from(line.section))
    }

    fn text(&self, line: Line) -> &str {
        if !line.is_text() {
            return "";
        }
        self.section(line)
            .and_then(|section| section.shown().get(line.start as usize..line.end as usize))
            .unwrap_or("")
    }

    /// The cells a row's text stands right of its text area's start: a
    /// styled block's prefix, as the layout fitted it.
    fn indent(&self, line: Line) -> usize {
        usize::from(line.indent)
    }

    /// The copy button on a shown header's right, inset like a strip's:
    /// `ICON_CELLS` wide where the list shows icons.
    fn button(&self, header: Rect) -> Rect {
        let s = self.surface.scale.value();
        let cells = if self.icons {
            ICON_CELLS
        } else {
            COPY_LABEL.chars().count() + 2
        };
        let width = (cells * CELL_WIDTH * s) as u32;
        Rect {
            x: header.x + i64::from(header.width) - self.cell() - i64::from(width),
            y: header.y + (BUTTON_MARGIN * s) as i64,
            width,
            height: ((ROW - 2 * BUTTON_MARGIN) * s) as u32,
        }
    }

    /// The copy button of a message whose header is shown.
    pub fn copy_button(&self, index: usize) -> Option<Rect> {
        self.rows()
            .find(|(_, line, _)| line.kind == Kind::Header && line.message as usize == index)
            .map(|(_, _, rect)| self.button(self.frame(index, rect)))
    }

    /// The action button of message `message` on a header at `header`,
    /// a cell before its copy button, when it has one and the header has
    /// room for it past the fold mark's three cells: a header too narrow
    /// neither draws it nor takes a press for it.
    fn action_rect(&self, header: Rect, message: usize) -> Option<Rect> {
        let message = self.messages.get(message)?;
        let caption = message.action.as_ref()?;
        let copy = self.button(header);
        let s = self.surface.scale.value();
        let cells = if self.icons && message.action_icon.is_some() {
            ICON_CELLS
        } else {
            caption.chars().count() + 2
        };
        let width = (cells * CELL_WIDTH * s) as u32;
        let x = copy.x - self.cell() - i64::from(width);
        (x >= header.x + 3 * self.cell()).then_some(Rect { x, width, ..copy })
    }

    /// The action button of a message whose header is shown, when it has
    /// one.
    pub fn action_button(&self, index: usize) -> Option<Rect> {
        self.rows()
            .find(|(_, line, _)| line.kind == Kind::Header && line.message as usize == index)
            .and_then(|(_, _, rect)| self.action_rect(self.frame(index, rect), index))
    }

    /// The column a pointer at `x` falls before, rounded to the nearer
    /// cell edge, as a byte of the row; on a styled row, the scalar it
    /// falls before as its layout measured them, a mark of no width going
    /// with the scalar it follows.
    fn byte_at(&self, line: Line, x: i64, round: bool) -> usize {
        if line.kind == Kind::Image {
            return 0;
        }
        let cell = self.cell();
        let left = self.frame(line.message as usize, self.view()).x
            + cell
            + self.indent(line) as i64 * cell;
        let offset = x.saturating_sub(left);
        if line.kind == Kind::Styled {
            let mut byte = line.end as usize;
            self.walk(line, &mut |glyph| {
                let edge = if round {
                    (glyph.x0 + glyph.x1) / 2
                } else {
                    glyph.x1
                };
                if glyph.x1 > glyph.x0 && offset < edge {
                    byte = glyph.byte;
                    return false;
                }
                true
            });
            return byte;
        }
        let offset = if round {
            offset.saturating_add(cell / 2)
        } else {
            offset
        };
        let column = offset.div_euclid(cell).max(0) as usize;
        let text = self.text(line);
        line.start as usize
            + text
                .char_indices()
                .nth(column)
                .map_or(text.len(), |(at, _)| at)
    }

    /// The point under (x, y) on `line`, shown at `rect`: a text row's
    /// byte under `x`, and a picture's text's start in the picture's
    /// upper half and its end in its lower.
    fn point_on(&self, line: Line, rect: Rect, x: i64, y: i64) -> Point {
        if line.kind != Kind::Image {
            return line.point(self.byte_at(line, x, true));
        }
        let lower = self.picture_rect(line, rect).is_some_and(|placed| {
            y.saturating_sub(placed.y).saturating_mul(2) >= i64::from(placed.height)
        });
        line.point(if lower {
            self.picture_text_len(line)
        } else {
            0
        })
    }

    /// The first and last point a row shows: a picture's its text's
    /// start and end, since its rows count slices, not bytes.
    fn line_start(&self, line: Line) -> Point {
        line.point(if line.kind == Kind::Image {
            0
        } else {
            line.start as usize
        })
    }

    fn line_end(&self, line: Line) -> Point {
        line.point(if line.kind == Kind::Image {
            self.picture_text_len(line)
        } else {
            line.end as usize
        })
    }

    /// The length of the text a picture row's section copies as.
    fn picture_text_len(&self, line: Line) -> usize {
        self.section(line).map_or(0, |section| section.text.len())
    }

    /// The point under (x, y), above the view the first shown row's start
    /// and below the shown rows the last one's end.
    fn point_at(&self, x: i64, y: i64) -> Option<Point> {
        let view = self.view();
        let mut last = None;
        for (_, line, rect) in self.rows() {
            if y < rect.y || (y >= rect.y && y < rect.y + i64::from(rect.height)) {
                let (x, y) = if y < view.y {
                    (i64::MIN, i64::MIN)
                } else {
                    (x, y)
                };
                return Some(self.point_on(line, rect, x, y));
            }
            last = Some(line);
        }
        last.map(|line| self.line_end(line))
    }

    /// The selection's ends in reading order.
    fn ordered(&self) -> Option<(Point, Point)> {
        let (anchor, head) = self.selection?;
        Some((anchor.min(head), anchor.max(head)))
    }

    /// The selected bytes of a text row, if any.
    fn selected(&self, line: Line, lo: Point, hi: Point) -> Option<(usize, usize)> {
        if !line.is_text() {
            return None;
        }
        let from = line.point(line.start as usize).max(lo);
        let to = line.point(line.end as usize).min(hi);
        (from < to).then_some((from.byte, to.byte))
    }

    /// Visits the selected text in order. Each section's shown text is
    /// the source from its first shown row's start to its last's end, its
    /// newlines and empty rows included; the selection's part of that is
    /// one piece, and a blank line goes between two sections' pieces.
    /// Hidden text (a collapsed section, an excerpt's rest) and chrome
    /// rows are not visited.
    fn selected_pieces(&self, f: &mut dyn FnMut(&str)) {
        let Some((lo, hi)) = self.ordered().filter(|(lo, hi)| lo < hi) else {
            return;
        };
        let from = self.first_line.get(lo.message).copied().unwrap_or(0);
        let to = self
            .first_line
            .get(hi.message.saturating_add(1))
            .copied()
            .unwrap_or(self.lines.len());
        let mut any = false;
        let mut group: Option<Line> = None;
        for &line in self.lines.get(from..to).unwrap_or(&[]) {
            let line = match line.kind {
                Kind::Text | Kind::Styled => line,
                // A picture's rows stand for its section's text whole.
                Kind::Image => Line {
                    kind: Kind::Text,
                    start: 0,
                    end: u32::try_from(self.picture_text_len(line)).unwrap_or(u32::MAX),
                    ..line
                },
                _ => continue,
            };
            match &mut group {
                Some(shown) if (shown.message, shown.section) == (line.message, line.section) => {
                    shown.end = line.end;
                }
                _ => {
                    if let Some(shown) = group.replace(line) {
                        self.selected_piece(shown, lo, hi, &mut any, f);
                    }
                }
            }
        }
        if let Some(shown) = group {
            self.selected_piece(shown, lo, hi, &mut any, f);
        }
    }

    /// The selection's part of a section's shown text `shown` (its first
    /// row's start to its last's end). A section the selection only
    /// touches at an end gives nothing; one it holds whole is a piece
    /// even when empty, as a whole-message copy keeps it.
    fn selected_piece(
        &self,
        shown: Line,
        lo: Point,
        hi: Point,
        any: &mut bool,
        f: &mut dyn FnMut(&str),
    ) {
        let start = shown.point(shown.start as usize);
        let end = shown.point(shown.end as usize);
        let (from, to) = (start.max(lo), end.min(hi));
        if from > to || (from == to && !(lo < start && end < hi)) {
            return;
        }
        let Some(section) = self.section(shown) else {
            return;
        };
        if core::mem::replace(any, true) {
            f("\n\n");
        }
        f(section.copied(from.byte, to.byte));
    }

    /// The selected text, without chrome; `None` when nothing is.
    pub fn selected_text(&self) -> Result<Option<Arc<str>>, Error> {
        gather(&mut |f| self.selected_pieces(f))
    }

    /// A message's whole source text, as its copy action copies it.
    pub fn message_text(&self, index: usize) -> Result<Arc<str>, Error> {
        let message = self.messages.get(index).ok_or(Error::NoMessage)?;
        if let Some(source) = &message.source {
            return Ok(source.clone());
        }
        Ok(gather(&mut |f| message.copy_pieces(f))?.unwrap_or_else(|| Arc::from("")))
    }

    /// Selects every shown text row.
    pub fn select_all(&mut self) -> bool {
        let shown = |line: &&Line| matches!(line.kind, Kind::Text | Kind::Styled | Kind::Image);
        let first = self.lines.iter().find(shown);
        let last = self.lines.iter().rev().find(shown);
        let (Some(&first), Some(&last)) = (first, last) else {
            return false;
        };
        let selection = Some((self.line_start(first), self.line_end(last)));
        let changed = selection != self.selection;
        self.selection = selection;
        changed
    }

    fn offer(text: Result<Option<Arc<str>>, Error>, clipboard: &mut dyn Clipboard) -> Outcome {
        match text {
            Ok(Some(text)) if !text.is_empty() => match clipboard.copy(text) {
                Ok(()) => Outcome::Copied,
                Err(refusal) => Outcome::Refused(refusal),
            },
            Ok(_) => Outcome::NothingToCopy,
            Err(_) => Outcome::Refused(Refusal::TooLong),
        }
    }

    fn copy_message(&self, index: usize, clipboard: &mut dyn Clipboard) -> Outcome {
        Self::offer(self.message_text(index).map(Some), clipboard)
    }

    /// Focuses message `index` and scrolls so its header is shown, as
    /// `NextMessage` and `PreviousMessage` do; false when there is no
    /// such message, or nothing changed.
    pub fn focus_on(&mut self, index: usize) -> bool {
        if index >= self.messages.len() {
            return false;
        }
        let changed = self.focus != Some(index);
        self.focus = Some(index);
        let top = self.top;
        self.reveal(index);
        changed || top != self.top
    }

    /// Scrolls so a message's header is shown.
    fn reveal(&mut self, index: usize) {
        let Some(&header) = self.first_line.get(index) else {
            return;
        };
        let shown = self.rows().any(|(row, _, rect)| {
            row == header && rect.y + i64::from(rect.height) <= self.bottom()
        });
        if !shown {
            self.set_top(header);
        }
    }

    fn bottom(&self) -> i64 {
        self.rect.y.saturating_add(i64::from(self.rect.height))
    }

    fn changed(changed: bool) -> Outcome {
        if changed {
            Outcome::Changed
        } else {
            Outcome::Consumed
        }
    }

    /// Reads one event; a copy is offered through `clipboard` while the
    /// event is delivered, so it is made at its key's or press's serial.
    pub fn event(&mut self, event: Event, clipboard: &mut dyn Clipboard) -> Outcome {
        match event {
            Event::Focus(focused) => {
                self.dragging &= focused;
                if !focused {
                    self.scrolling = None;
                }
                let changed = self.focused != focused;
                self.focused = focused;
                Self::changed(changed)
            }
            Event::Cancel => {
                self.click = None;
                if self.scrolling.take().is_some() | core::mem::take(&mut self.dragging) {
                    Outcome::Consumed
                } else {
                    Outcome::Ignored
                }
            }
            _ if !self.laid => {
                self.dragging = false;
                self.scrolling = None;
                Outcome::Ignored
            }
            Event::Key { key, repeat } => self.key(key, repeat, clipboard),
            Event::Wheel { rows } => {
                let top = if rows < 0 {
                    self.top.saturating_sub(rows.unsigned_abs())
                } else {
                    self.top.saturating_add(rows.unsigned_abs())
                };
                Self::changed(self.set_top(top))
            }
            Event::Press {
                x,
                y,
                extend,
                at_ms,
            } => self.press(x, y, extend, at_ms, clipboard),
            Event::Move { y, .. } if self.scrolling.is_some() => self.drag_scrollbar(y),
            Event::Release { y, .. } if self.scrolling.is_some() => {
                let outcome = self.drag_scrollbar(y);
                self.scrolling = None;
                outcome
            }
            Event::Move { x, y } => {
                if !self.dragging {
                    return Outcome::Ignored;
                }
                let near = NEAR * self.surface.scale.value() as i64;
                if self.pressed.is_some_and(|(px, py)| {
                    px.abs_diff(x) > near as u64 || py.abs_diff(y) > near as u64
                }) {
                    self.pressed = None;
                }
                // Dragging past the view scrolls a row a motion.
                let view = self.view();
                let scrolled = if y < view.y {
                    self.set_top(self.top.saturating_sub(1))
                } else if y >= self.bottom() {
                    self.set_top(self.top + 1)
                } else {
                    false
                };
                match self.extend_to(x, y) {
                    Outcome::Consumed if scrolled => Outcome::Changed,
                    outcome => outcome,
                }
            }
            Event::Release { x, y, at_ms } => {
                if !core::mem::take(&mut self.dragging) {
                    return Outcome::Ignored;
                }
                let outcome = self.extend_to(x, y);
                let word = core::mem::take(&mut self.word);
                self.click = (!word).then_some((at_ms, x, y));
                // A click, not a drag nor a second click, on a link
                // follows it, leaving no selection a jitter made.
                let near = NEAR * self.surface.scale.value() as i64;
                let clicked = !word
                    && core::mem::take(&mut self.pressed).is_some_and(|(px, py)| {
                        px.abs_diff(x) <= near as u64 && py.abs_diff(y) <= near as u64
                    });
                match self.link_at(x, y).filter(|_| clicked) {
                    Some(link) => {
                        if let Some((anchor, _)) = self.selection {
                            self.selection = Some((anchor, anchor));
                        }
                        link
                    }
                    None => outcome,
                }
            }
        }
    }

    /// The link under (x, y), on a styled section's text.
    fn link_at(&self, x: i64, y: i64) -> Option<Outcome> {
        let (line, _, _, link) = self.link_under(x, y)?;
        Some(Outcome::Link {
            message: line.message as usize,
            section: usize::from(line.section),
            link,
        })
    }

    /// The styled row under (x, y) and its rectangle, with the shown byte
    /// and link there.
    fn link_under(&self, x: i64, y: i64) -> Option<(Line, Rect, usize, usize)> {
        let (_, line, rect) = self
            .rows()
            .find(|(_, line, rect)| line.kind == Kind::Styled && rect.contains(x, y))?;
        let frame = self.frame(line.message as usize, rect);
        let left = frame.x + self.cell() + self.indent(line) as i64 * self.cell();
        if !frame.contains(x, y) || x < left {
            return None;
        }
        let rich = self.section(line)?.rich.as_deref()?;
        let byte = self.byte_at(line, x, false);
        if byte >= line.end as usize {
            return None;
        }
        let (_, link) = rich.look(byte);
        Some((line, frame, byte, link?))
    }

    /// The tooltip of the link under (x, y): its target, under the link's
    /// cells on that row.
    fn link_tip(&self, x: i64, y: i64) -> Option<Tip<'_>> {
        let (line, frame, byte, link) = self.link_under(x, y)?;
        let rich = self.section(line)?.rich.as_deref()?;
        let text = rich.target(link)?;
        // The link's span on the row around the scalar under the pointer.
        let mut span: Option<(i64, i64)> = None;
        self.walk(line, &mut |glyph| {
            if glyph.link == Some(link) {
                span = Some(span.map_or((glyph.x0, glyph.x1), |(first, _)| (first, glyph.x1)));
            } else if glyph.byte > byte {
                return false;
            } else {
                span = None;
            }
            true
        });
        let (first, last) = span?;
        let cell = self.cell();
        let left = frame.x + cell + self.indent(line) as i64 * cell + first;
        Some(Tip {
            message: line.message as usize,
            target: Target::Link {
                section: usize::from(line.section),
                link,
            },
            rect: Rect {
                x: left,
                width: (last - first).max(0) as u32,
                ..frame
            },
            text,
        })
    }

    fn extend_to(&mut self, x: i64, y: i64) -> Outcome {
        let (Some(head), Some((anchor, old))) = (self.point_at(x, y), self.selection) else {
            return Outcome::Consumed;
        };
        if self.word {
            return Outcome::Consumed;
        }
        self.selection = Some((anchor, head));
        Self::changed(head != old)
    }

    fn key(&mut self, key: Key, repeat: bool, clipboard: &mut dyn Clipboard) -> Outcome {
        self.dragging = false;
        self.click = None;
        match key {
            Key::Up => Self::changed(self.set_top(self.top.saturating_sub(1))),
            Key::Down => Self::changed(self.set_top(self.top + 1)),
            Key::PageUp => Self::changed(self.set_top(self.page_up())),
            Key::PageDown => Self::changed(self.set_top(self.page_down())),
            Key::Home => Self::changed(self.set_top(0)),
            Key::End => Self::changed(self.set_top(usize::MAX)),
            Key::PreviousMessage | Key::NextMessage => {
                if self.messages.is_empty() {
                    return Outcome::Consumed;
                }
                let shown = self
                    .lines
                    .get(self.top)
                    .map_or(0, |line| line.message as usize);
                let last = self.messages.len() - 1;
                let focus = match (key, self.focus) {
                    (Key::NextMessage, Some(focus)) => (focus + 1).min(last),
                    (_, Some(focus)) => focus.saturating_sub(1),
                    (_, None) => shown.min(last),
                };
                let changed = self.focus != Some(focus);
                self.focus = Some(focus);
                let top = self.top;
                self.reveal(focus);
                Self::changed(changed || top != self.top)
            }
            _ if repeat => Outcome::Consumed,
            Key::Toggle => match self.focus {
                Some(focus) => {
                    let collapsed = self.messages.get(focus).is_some_and(|m| m.collapsed);
                    match self.fold(focus, None, !collapsed) {
                        Ok(changed) => {
                            self.reveal(focus);
                            Self::changed(changed)
                        }
                        Err(_) => Outcome::Consumed,
                    }
                }
                None => Outcome::Consumed,
            },
            Key::Copy => Self::offer(self.selected_text(), clipboard),
            Key::CopyMessage => match self.focus {
                Some(focus) => self.copy_message(focus, clipboard),
                None => Outcome::NothingToCopy,
            },
            Key::SelectAll => Self::changed(self.select_all()),
        }
    }

    /// A fold the user asked for: the view keeps its place instead of
    /// following the end, so the row they pressed stays where it was.
    fn fold(
        &mut self,
        message: usize,
        section: Option<usize>,
        collapsed: bool,
    ) -> Result<bool, Error> {
        let follow = core::mem::replace(&mut self.follow, false);
        let result = match section {
            Some(section) => self.set_section_collapsed(message, section, collapsed),
            None => self.set_collapsed(message, collapsed),
        };
        if !matches!(result, Ok(true)) {
            self.follow = follow;
        }
        result
    }

    fn press(
        &mut self,
        x: i64,
        y: i64,
        extend: bool,
        at_ms: u64,
        clipboard: &mut dyn Clipboard,
    ) -> Outcome {
        self.dragging = false;
        self.scrolling = None;
        self.word = false;
        self.pressed = None;
        let click = self.click.take();
        if !self.rect.contains(x, y) {
            return Outcome::Ignored;
        }
        if !self.view().contains(x, y) {
            return self.press_scrollbar(y);
        }
        let row = self.rows().find(|(_, _, rect)| rect.contains(x, y));
        let Some((_, line, rect)) = row else {
            // Below the last row: a selection ends at the text's end.
            let end = self.lines.last().map(|&line| self.line_end(line));
            return Self::changed(self.begin(end, extend, None));
        };
        let message = line.message as usize;
        let focus_changed = self.focus != Some(message);
        self.focus = Some(message);
        let rect = self.frame(message, rect);
        match line.kind {
            Kind::Header => {
                if self
                    .action_rect(rect, message)
                    .is_some_and(|action| action.contains(x, y))
                {
                    return Outcome::Action(message);
                }
                if self.button(rect).contains(x, y) {
                    return self.copy_message(message, clipboard);
                }
                if rect.contains(x, y) && x < rect.x + 3 * self.cell() {
                    let collapsed = self.messages.get(message).is_some_and(|m| m.collapsed);
                    return match self.fold(message, None, !collapsed) {
                        Ok(_) => Outcome::Changed,
                        Err(_) => Self::changed(focus_changed),
                    };
                }
                Self::changed(focus_changed)
            }
            // Beside a bubble's title row, nothing is folded.
            Kind::Title if !rect.contains(x, y) => Self::changed(focus_changed),
            Kind::Title => {
                let section = usize::from(line.section);
                let collapsed = self.section(line).is_some_and(|section| section.collapsed);
                match self.fold(message, Some(section), !collapsed) {
                    Ok(_) => Outcome::Changed,
                    Err(_) => Self::changed(focus_changed),
                }
            }
            _ => {
                let s = self.surface.scale.value() as i64;
                let paired = click.filter(|&(at, cx, cy)| {
                    at_ms
                        .checked_sub(at)
                        .is_some_and(|gap| gap <= MULTI_CLICK_MS)
                        && cx.abs_diff(x) <= (NEAR * s) as u64
                        && cy.abs_diff(y) <= (NEAR * s) as u64
                });
                let word = (paired.is_some() && !extend && line.is_text())
                    .then(|| self.word_at(line, x))
                    .flatten();
                let point = self.point_on(line, rect, x, y);
                self.pressed = (paired.is_none() && !extend).then_some((x, y));
                let changed = self.begin(Some(point), extend, word);
                Self::changed(changed || focus_changed)
            }
        }
    }

    /// Starts a drag at `point`: a new empty selection there, the old one
    /// extended to it, or `word`'s, which a drag does not extend.
    fn begin(&mut self, point: Option<Point>, extend: bool, word: Option<(Point, Point)>) -> bool {
        let Some(point) = point else {
            return false;
        };
        let old = self.selection;
        self.selection = if let Some(word) = word {
            self.word = true;
            Some(word)
        } else {
            match self.selection {
                Some((anchor, _)) if extend => Some((anchor, point)),
                _ => Some((point, point)),
            }
        };
        self.dragging = true;
        old != self.selection
    }

    /// The word of letters and digits under `x`, across the section's
    /// wrapped rows but not past its shown text; `None` off a word, past
    /// the row's text among it.
    fn word_at(&self, line: Line, x: i64) -> Option<(Point, Point)> {
        let section = self.section(line)?;
        let at = self.byte_at(line, x, false);
        if at >= line.end as usize {
            return None;
        }
        let text = section.shown().get(..self.shown_end(line)?)?;
        let after = text.get(at..)?;
        if !after.chars().next().is_some_and(char::is_alphanumeric) {
            return None;
        }
        let before = text.get(..at)?;
        let start = before
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_alphanumeric())
            .last()
            .map_or(at, |(i, _)| i);
        let end = after
            .char_indices()
            .find(|(_, c)| !c.is_alphanumeric())
            .map_or(text.len(), |(i, _)| at + i);
        Some((line.point(start), line.point(end)))
    }

    /// The end of the last shown text row of `line`'s section.
    fn shown_end(&self, line: Line) -> Option<usize> {
        let (start, end) = self.span(line.message as usize).ok()?;
        self.lines
            .get(start..end)?
            .iter()
            .rev()
            .find(|row| row.is_text() && row.section == line.section)
            .map(|row| row.end as usize)
    }

    /// Paints the list: the rectangle chrome, the rows' paper, each shown
    /// row and the scrollbar's thumb; nothing without a layout.
    pub fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        if !self.laid {
            return;
        }
        let view = self.view();
        fill(self.rect, CHROME, damage, sink);
        fill(view, PAPER, damage, sink);
        let selection = self.ordered().filter(|(lo, hi)| lo != hi);
        for (at, line, row) in self.rows() {
            let Some(row_clip) = row.intersection(view).and_then(|r| r.intersection(damage)) else {
                continue;
            };
            let index = line.message as usize;
            let rect = self.frame(index, row);
            let Some(clip) = rect.intersection(row_clip) else {
                // Beside a bubble cut off by damage, its time may still
                // be in the damage.
                if line.kind == Kind::Header {
                    self.paint_time(index, rect, row_clip, sink);
                }
                continue;
            };
            let side = self.messages.get(index).map_or(Side::Full, |m| m.side);
            let paper = match side {
                Side::Full | Side::Plain | Side::Divider => PAPER,
                Side::Left => CHROME,
                Side::Right => BUBBLE,
            };
            if !side.across() {
                // A bubble's ground, its top corners stepped round on its
                // header and its bottom ones on its foot, the top of the
                // gap below it.
                let s = self.surface.scale.value() as i64;
                // A focused header is the selected row's, and so is the foot
                // below it when it is the bubble's only row.
                let header_led = match line.kind {
                    Kind::Header => true,
                    Kind::Gap => at
                        .checked_sub(1)
                        .and_then(|before| self.lines.get(before))
                        .is_some_and(|before| before.kind == Kind::Header),
                    _ => false,
                };
                let ground = if header_led && self.focus == Some(index) {
                    SELECTED_ROW
                } else {
                    paper
                };
                let (rect, corners) = match line.kind {
                    Kind::Gap => (
                        Rect {
                            height: (FOOT * s).min(i64::from(rect.height)) as u32,
                            ..rect
                        },
                        (false, true),
                    ),
                    kind => (rect, (kind == Kind::Header, false)),
                };
                rounded(rect, corners, CORNER * s, ground, clip, sink);
            }
            match line.kind {
                // The time after the header, whose band a full one is in.
                Kind::Header => {
                    self.paint_header(line, rect, clip, sink);
                    self.paint_time(index, rect, row_clip, sink);
                }
                Kind::Title => {
                    let collapsed = self.section(line).is_some_and(|section| section.collapsed);
                    let title = self
                        .section(line)
                        .and_then(|section| section.title.as_deref())
                        .unwrap_or("");
                    let mark = if collapsed { SHUT } else { OPEN };
                    self.run(
                        [mark, ' '].into_iter().chain(title.chars()),
                        rect,
                        0,
                        GlyphStyle::medium(LINE_NUMBER, paper),
                        clip,
                        sink,
                    );
                }
                Kind::More => self.run(
                    MORE.chars(),
                    rect,
                    0,
                    GlyphStyle::medium(LINE_NUMBER, paper),
                    clip,
                    sink,
                ),
                Kind::Text | Kind::Styled => {
                    self.paint_text(line, rect, paper, selection, clip, sink)
                }
                Kind::Image => self.paint_picture(line, rect, selection, clip, sink),
                Kind::Gap => {}
            }
        }
        let bar = self.scrollbar();
        fill(
            bar.thumb,
            if bar.enabled() { LINE_NUMBER } else { BORDER },
            damage,
            sink,
        );
    }

    /// A picture's slice on its row: the picture placed at the text
    /// area's left, its top as many rows above as the slice is down it,
    /// clipped to the row. A picture whose text the selection holds whole
    /// is framed in the selection's ground, as a copy takes it: an empty
    /// text only strictly inside, as `selected_piece` takes it.
    fn paint_picture(
        &self,
        line: Line,
        rect: Rect,
        selection: Option<(Point, Point)>,
        clip: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        let Some(placed) = self.picture_rect(line, rect) else {
            return;
        };
        sink(Draw {
            clip,
            primitive: Primitive::Image {
                id: picture_id(
                    self.picture_tag,
                    line.message as usize,
                    usize::from(line.section),
                ),
                rect: placed,
            },
        });
        let (start, end) = (self.line_start(line), self.line_end(line));
        let held = selection.is_some_and(|(lo, hi)| {
            if start == end {
                lo < start && end < hi
            } else {
                lo <= start && end <= hi
            }
        });
        if !held {
            return;
        }
        let ground = if self.focused {
            SELECTED
        } else {
            INACTIVE_SELECTION
        };
        let edge = 2 * self.surface.scale.value() as u32;
        let right = placed.x + i64::from(placed.width.saturating_sub(edge));
        let bottom = placed.y + i64::from(placed.height.saturating_sub(edge));
        for side in [
            Rect {
                height: edge.min(placed.height),
                ..placed
            },
            Rect {
                y: bottom,
                height: edge.min(placed.height),
                ..placed
            },
            Rect {
                width: edge.min(placed.width),
                ..placed
            },
            Rect {
                x: right,
                width: edge.min(placed.width),
                ..placed
            },
        ] {
            fill(side, ground, clip, sink);
        }
    }

    /// Where the picture a picture row slices is drawn whole, its row at
    /// `rect`.
    fn picture_rect(&self, line: Line, rect: Rect) -> Option<Rect> {
        let framed = self.section(line)?.picture.as_ref()?;
        let message = self.messages.get(line.message as usize)?;
        let scale = self.surface.scale.value();
        let (width, height) = picture_size(&framed.picture, self.wrap_columns(message), scale);
        let above = i64::from(line.start) * (CELL_HEIGHT * scale) as i64;
        Some(Rect {
            x: rect.x + self.cell(),
            y: rect.y - above,
            width: u32::try_from(width).ok()?,
            height: u32::try_from(height).ok()?,
        })
    }

    /// Tags the picture ids it draws with `tag`; `picture` answers only
    /// ids of its own tag, so a composition showing two lists asks both.
    pub fn set_picture_tag(&mut self, tag: u16) {
        self.picture_tag = tag;
    }

    /// Hands `with` the picture `id` names (`Primitive::Image`), fitted
    /// to the size the list draws it at: fitted on first use and kept
    /// until that size changes.
    pub fn picture(
        &self,
        admission: &impl td_alloc::Reservations,
        id: u64,
        with: &mut dyn FnMut(&Fitted),
    ) {
        if id >> 48 != u64::from(self.picture_tag) {
            return;
        }
        let message = ((id >> 16) & 0xffff_ffff) as usize;
        let section = (id & 0xffff) as usize;
        let Some(message) = self.messages.get(message) else {
            return;
        };
        let Some(framed) = message
            .sections
            .get(section)
            .and_then(|section| section.picture.as_ref())
        else {
            return;
        };
        let (width, height) = picture_size(
            &framed.picture,
            self.wrap_columns(message),
            self.surface.scale.value(),
        );
        let fitted = {
            let Some(mut slot) = C::fitted(&framed.fitted) else {
                return;
            };
            match slot.as_ref() {
                Some(fitted) if (fitted.width, fitted.height) == (width, height) => fitted.clone(),
                _ => {
                    let Some(fitted) = framed.picture.fit(admission, width, height) else {
                        return;
                    };
                    let fitted = Arc::new(fitted);
                    *slot = Some(fitted.clone());
                    fitted
                }
            }
        };
        with(&fitted);
    }

    /// Message `index`'s time, beside its bubble's header or in its
    /// header across the list, in line-number ink: `row_clip` is the header row's, since
    /// beside a bubble is outside its frame.
    fn paint_time(&self, index: usize, header: Rect, row_clip: Rect, sink: &mut dyn FnMut(Draw)) {
        let (Some(message), Some(at)) = (self.messages.get(index), self.time_rect(index, header))
        else {
            return;
        };
        let Some((text, _)) = &message.time else {
            return;
        };
        let ground = match message.side {
            side if side.across() && self.focus == Some(index) => SELECTED_ROW,
            Side::Full => CHROME,
            _ => PAPER,
        };
        text_run(
            self.surface.scale,
            text.chars(),
            (at.x, at.y),
            at,
            GlyphStyle::medium(LINE_NUMBER, ground),
            row_clip,
            sink,
        );
    }

    /// A run of glyphs on a row from `column` cells into its text area.
    fn run(
        &self,
        chars: impl Iterator<Item = char>,
        rect: Rect,
        column: usize,
        style: GlyphStyle,
        clip: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        let cell = self.cell();
        let left = rect.x + cell;
        let bounds = Rect {
            x: left,
            width: (i64::from(rect.width) - 2 * cell).max(0) as u32,
            ..rect
        };
        text_run(
            self.surface.scale,
            chars.map(|c| if c == '\t' { ' ' } else { c }),
            (left + column as i64 * cell, rect.y),
            bounds,
            style,
            clip,
            sink,
        );
    }

    fn paint_text(
        &self,
        line: Line,
        rect: Rect,
        paper: u32,
        selection: Option<(Point, Point)>,
        clip: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        if self
            .section(line)
            .is_some_and(|section| section.rich.is_some())
        {
            return self.paint_rich(line, rect, paper, selection, clip, sink);
        }
        let text = self.text(line);
        let start = line.start as usize;
        let normal = GlyphStyle::medium(INK, paper);
        let Some((a, b)) = selection.and_then(|(lo, hi)| self.selected(line, lo, hi)) else {
            return self.run(text.chars(), rect, 0, normal, clip, sink);
        };
        let columns = |byte: usize| {
            text.get(..byte.saturating_sub(start))
                .map_or(0, |head| head.chars().count())
        };
        let (from, to) = (columns(a), columns(b));
        let (ground, ink) = if self.focused {
            (SELECTED, PAPER)
        } else {
            (INACTIVE_SELECTION, INK)
        };
        let cell = self.cell();
        let shown = Rect {
            x: rect.x + cell,
            width: (i64::from(rect.width) - 2 * cell).max(0) as u32,
            ..rect
        };
        if let Some(area) = (Rect {
            x: rect.x + cell + from as i64 * cell,
            width: (to.saturating_sub(from) as i64 * cell) as u32,
            ..rect
        })
        .intersection(shown)
        {
            fill(area, ground, clip, sink);
        }
        self.run(text.chars().take(from), rect, 0, normal, clip, sink);
        self.run(
            text.chars().skip(from).take(to.saturating_sub(from)),
            rect,
            from,
            GlyphStyle::medium(ink, ground),
            clip,
            sink,
        );
        self.run(text.chars().skip(to), rect, to, normal, clip, sink);
    }

    /// A styled section's row: its block's prefix in quiet ink a cell a
    /// character (in Mono with faces), a code block's ground, and
    /// each character in its run's look on its ground (code's, or the
    /// selection's) at its measured pen, in prose faces when they are
    /// loaded, a link underlined and struck text struck through in its
    /// ink under its advance.
    fn paint_rich(
        &self,
        line: Line,
        rect: Rect,
        paper: u32,
        selection: Option<(Point, Point)>,
        clip: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        let Some(rich) = self
            .section(line)
            .and_then(|section| section.rich.as_deref())
        else {
            return;
        };
        let start = line.start as usize;
        let block = rich.block_at(start);
        let indent = usize::from(line.indent);
        let cell = self.cell();
        let s = self.surface.scale.value() as i64;
        let shown = Rect {
            x: rect.x + cell,
            width: (i64::from(rect.width) - 2 * cell).max(0) as u32,
            ..rect
        };
        // Code stands on the other of the two grounds a row may have.
        let code_ground = if paper == PAPER { CHROME } else { PAPER };
        let code_block = block.is_some_and(|block| block.code);
        let proportional = self.proportional();
        let left = shown.x + indent as i64 * cell;
        // The row's baseline, its largest text's; text of another size
        // stands on it.
        let baseline = self.styled.baseline(line.size);
        let top = |class: u8| rect.y + baseline - self.styled.baseline(class);
        if let Some(block) = block {
            let prefix = rich.prefix(block, start == block.start as usize);
            let style = GlyphStyle::medium(LINE_NUMBER, paper);
            if proportional {
                // In the monospace prose face, a cell a character, so it
                // stands on the text's baseline, kept off the text.
                let area = Rect {
                    width: (left - shown.x).max(0) as u32,
                    ..shown
                };
                if let Some(area) = area.intersection(clip) {
                    for (column, scalar) in prefix.chars().take(indent).enumerate() {
                        sink(Draw {
                            clip: area,
                            primitive: Primitive::Glyph {
                                x: shown.x + column as i64 * cell,
                                y: top(0),
                                scalar: prose::shown(scalar),
                                style: style.with_family(TextFamily::Mono),
                            },
                        });
                    }
                }
            } else {
                self.run(prefix.chars().take(indent), rect, 0, style, clip, sink);
            }
        }
        let base = if code_block { code_ground } else { paper };
        if code_block {
            let x = shown.x + indent as i64 * cell;
            let width = (shown.x + i64::from(shown.width) - x).max(0) as u32;
            if let Some(area) = (Rect { x, width, ..rect }).intersection(shown) {
                fill(area, code_ground, clip, sink);
            }
        }
        let selected = selection.and_then(|(lo, hi)| self.selected(line, lo, hi));
        let (selected_ground, selected_ink) = if self.focused {
            (SELECTED, PAPER)
        } else {
            (INACTIVE_SELECTION, INK)
        };
        self.walk(line, &mut |glyph| {
            let (byte, look, link) = (glyph.byte, glyph.look, glyph.link);
            let x = left + glyph.x0;
            let at = Rect {
                x,
                width: (glyph.x1 - glyph.x0).max(0) as u32,
                ..rect
            };
            let chosen = selected.is_some_and(|(a, b)| a <= byte && byte < b);
            let ground = if chosen {
                selected_ground
            } else if look.has(Look::CODE) {
                code_ground
            } else {
                base
            };
            if ground != base {
                if let Some(area) = at.intersection(shown) {
                    fill(area, ground, clip, sink);
                }
            }
            let ink = if chosen {
                selected_ink
            } else if link.is_some() {
                ACCENT
            } else if look.has(Look::QUIET) {
                LINE_NUMBER
            } else {
                INK
            };
            let style = styled_glyph(
                look,
                glyph.code,
                proportional,
                self.surface.scale,
                ink,
                ground,
            );
            let class = size_class(look);
            if proportional {
                // A prose glyph at its pen, the raster setting it on the
                // line's baseline, clipped to the text area.
                if let Some(area) = shown.intersection(clip) {
                    sink(Draw {
                        clip: area,
                        primitive: Primitive::Glyph {
                            x,
                            y: top(class),
                            // What was measured: a tab as a space, another
                            // control as the replacement.
                            scalar: prose::shown(glyph.scalar),
                            style,
                        },
                    });
                }
            } else {
                text_run(
                    self.surface.scale,
                    core::iter::once(if glyph.scalar == '\t' {
                        ' '
                    } else {
                        glyph.scalar
                    }),
                    (x, rect.y),
                    shown,
                    style,
                    clip,
                    sink,
                );
            }
            // A link's underline on the baseline, a strike's line through
            // the middle of the lowercase, as high as the glyph's size, each
            // under its advance.
            let middle = (prose::CELL_BASELINE - CELL_HEIGHT / 2) as i64 * s;
            let middle = middle * self.styled.baseline(class) / self.styled.baseline(0).max(1);
            for (on, y) in [
                (link.is_some(), baseline),
                (look.has(Look::STRIKE), baseline - middle),
            ] {
                let line = Rect {
                    y: rect.y + y,
                    height: s as u32,
                    ..at
                };
                if let Some(area) = line.intersection(shown).filter(|_| on) {
                    fill(area, ink, clip, sink);
                }
            }
            true
        });
    }

    fn paint_header(&self, line: Line, rect: Rect, clip: Rect, sink: &mut dyn FnMut(Draw)) {
        let Some(message) = self.messages.get(line.message as usize) else {
            return;
        };
        let s = self.surface.scale.value() as i64;
        let cell = self.cell();
        let focused = self.focus == Some(line.message as usize);
        let ground = match (focused, message.side) {
            (true, _) => SELECTED_ROW,
            (false, Side::Right) => BUBBLE,
            (false, Side::Full | Side::Left) => CHROME,
            (false, Side::Plain | Side::Divider) => PAPER,
        };
        // A header on the paper is quiet, so the text below it leads.
        let ink = if message.side.on_paper() {
            LINE_NUMBER
        } else {
            INK
        };
        // A full header is a band under a rule; one on the paper is its
        // ground alone; a bubble's is its top, its ground already painted
        // round.
        if message.side.on_paper() {
            fill(rect, ground, clip, sink);
        } else if message.side == Side::Full {
            fill(rect, ground, clip, sink);
            fill(
                Rect {
                    height: s as u32,
                    ..rect
                },
                BORDER,
                clip,
                sink,
            );
        }
        let button = self.button(rect);
        let action = self.action_rect(rect, line.message as usize);
        // What the header's text stops before: the leftmost button.
        let buttons = action.map_or(button.x, |action| action.x);
        let y = rect.y + 4 * s;
        let glyphs = |chars: &mut dyn Iterator<Item = char>,
                      x: i64,
                      right: i64,
                      ink: u32,
                      sink: &mut dyn FnMut(Draw)| {
            let bounds = Rect {
                x,
                y: rect.y,
                width: (right - x).max(0) as u32,
                height: rect.height,
            };
            text_run(
                self.surface.scale,
                chars,
                (x, y),
                bounds,
                GlyphStyle::medium(ink, ground),
                clip,
                sink,
            );
        };
        let mark = if message.collapsed { SHUT } else { OPEN };
        glyphs(
            &mut core::iter::once(mark),
            rect.x + cell,
            buttons,
            ink,
            sink,
        );
        // The verdict ends a cell before the buttons; the label and status
        // stop a cell before the verdict.
        let right = buttons - cell;
        let limit = self.header_limit(line.message as usize, rect);
        let verdict_x = limit + cell;
        let label_x = rect.x + 3 * cell;
        glyphs(&mut message.label.chars(), label_x, limit, ink, sink);
        let mut end = label_x + message.label.chars().count() as i64 * cell;
        if let Some((status, tone)) = &message.status {
            let x = label_x + (message.label.chars().count() as i64 + 2) * cell;
            glyphs(&mut status.chars(), x, limit, tone.ink(), sink);
            end = x + status.chars().count() as i64 * cell;
        }
        if message.side == Side::Divider && !focused {
            // The rule runs from a cell past what the header shows
            // (its time included) to a cell before its verdict; a
            // focused header is the selected row's band alone.
            let shown = self
                .time_rect(line.message as usize, rect)
                .map_or(end, |time| time.x + i64::from(time.width));
            let from = shown.min(limit) + cell;
            let to = limit;
            if to > from {
                fill(
                    Rect {
                        x: from,
                        y: rect.y + i64::from(rect.height) / 2,
                        width: (to - from) as u32,
                        height: s as u32,
                    },
                    BORDER,
                    clip,
                    sink,
                );
            }
        }
        if let Some((verdict, tone)) = &message.verdict {
            glyphs(
                &mut [tone.mark(), ' '].into_iter().chain(verdict.chars()),
                verdict_x,
                right,
                tone.ink(),
                sink,
            );
        }
        // An icon button is flat: its icon half a cell in, on the
        // header's ground, or lit `BORDER`, which stands off every ground
        // a header has, while the pointer hovers over it.
        let icon = |scalar: char, at: Rect, sink: &mut dyn FnMut(Draw)| {
            let lit = self.hovered().is_some_and(|(x, y)| at.contains(x, y));
            let face = if lit { BORDER } else { ground };
            if lit {
                fill(at, face, clip, sink);
            }
            text_run(
                self.surface.scale,
                core::iter::once(scalar),
                (at.x + cell / 2, y),
                at,
                GlyphStyle::medium(INK, face),
                clip,
                sink,
            );
        };
        if self.icons {
            icon(COPY_ICON, button, sink);
        } else if let Some(button) = Button::new(self.surface, button) {
            button.emit(COPY_LABEL, false, true, clip, sink);
        }
        match (message.action.as_deref(), &message.action_icon, action) {
            (Some(_), Some((scalar, _)), Some(at)) if self.icons => icon(*scalar, at, sink),
            (Some(caption), _, Some(at)) => {
                if let Some(action) = Button::new(self.surface, at) {
                    action.emit(caption, false, true, clip, sink);
                }
            }
            _ => {}
        }
    }
}

fn fill(rect: Rect, color: u32, damage: Rect, sink: &mut dyn FnMut(Draw)) {
    if let Some(area) = rect.intersection(damage) {
        sink(Draw {
            clip: area,
            primitive: Primitive::Fill { rect: area, color },
        });
    }
}

/// Fills `rect` in `color` with its top corners, its bottom ones or both
/// stepped round to `radius`, a pixel row a step, clipped to `damage`.
fn rounded(
    rect: Rect,
    (top, bottom): (bool, bool),
    radius: i64,
    color: u32,
    damage: Rect,
    sink: &mut dyn FnMut(Draw),
) {
    let height = i64::from(rect.height);
    let width = i64::from(rect.width);
    // Round at both ends, a corner takes at most half the height.
    let tall = if top && bottom { height / 2 } else { height };
    let radius = radius.min(tall).min(width / 2).max(0);
    let above = if top { radius } else { 0 };
    let below = if bottom { radius } else { 0 };
    fill(
        Rect {
            y: rect.y + above,
            height: (height - above - below).max(0) as u32,
            ..rect
        },
        color,
        damage,
        sink,
    );
    let row = |y: i64, step: i64, sink: &mut dyn FnMut(Draw)| {
        let inset = corner_inset(radius, step);
        fill(
            Rect {
                x: rect.x + inset,
                y,
                width: (width - 2 * inset).max(0) as u32,
                height: 1,
            },
            color,
            damage,
            sink,
        );
    };
    for step in 0..above {
        row(rect.y + step, step, sink);
    }
    for step in 0..below {
        row(rect.y + height - 1 - step, step, sink);
    }
}

// Measure at the row's centre in half pixels. Twice the radius fits
// the u32 width. The squared reach is 3 mod 4, so no half-pixel ties.
fn corner_inset(radius: i64, step: i64) -> i64 {
    let diameter = (2 * radius) as u64;
    let dy = diameter - 2 * step as u64 - 1;
    let reach = (diameter * diameter - dy * dy).isqrt();
    radius - reach.div_ceil(2) as i64
}

fn shifted(point: Point, count: usize) -> Option<Point> {
    Some(Point {
        message: point.message.checked_sub(count)?,
        ..point
    })
}

/// A walk over text in pieces, handing each to the visitor it is given.
type Pieces<'a> = dyn FnMut(&mut dyn FnMut(&str)) + 'a;

/// The pieces `visit` gives, gathered once their length is known: `None`
/// when they are empty, `Limit` past the clipboard's ceiling.
fn gather(visit: &mut Pieces<'_>) -> Result<Option<Arc<str>>, Error> {
    let mut length = 0usize;
    visit(&mut |piece| length = length.saturating_add(piece.len()));
    if length == 0 {
        return Ok(None);
    }
    if length > crate::clipboard::MAX_BYTES {
        return Err(Error::Limit);
    }
    let mut text = String::new();
    text.try_reserve_exact(length).map_err(|_| Error::Limit)?;
    visit(&mut |piece| text.push_str(piece));
    Ok(Some(Arc::from(text)))
}

fn push(out: &mut Vec<Line>, budget: usize, line: Line) -> Result<(), Error> {
    if out.len() >= budget {
        return Err(Error::Limit);
    }
    out.try_reserve(1).map_err(|_| Error::Limit)?;
    out.push(line);
    Ok(())
}

/// One laid-out row of message `message`.
fn row(
    message: usize,
    section: usize,
    kind: Kind,
    start: usize,
    end: usize,
) -> Result<Line, Error> {
    Ok(Line {
        message: u32::try_from(message).map_err(|_| Error::Limit)?,
        section: u8::try_from(section).map_err(|_| Error::Limit)?,
        kind,
        indent: 0,
        size: 0,
        start: u32::try_from(start).map_err(|_| Error::Limit)?,
        end: u32::try_from(end).map_err(|_| Error::Limit)?,
    })
}

/// A section's text rows to lay out: whose they are, the columns they wrap
/// to and the end of the row budget in `out`.
struct Wrap<'a, C: Caches> {
    message: usize,
    section: usize,
    target: &'a Section<C>,
    columns: usize,
    budget: usize,
}

/// Appends a section's text rows from byte `from` (a row's start) to
/// `out`, `shown` rows of it already laid before that one, an excerpt cut
/// at `EXCERPT_ROWS` with a `More` row.
fn wrap_section<C: Caches>(
    wrap: Wrap<'_, C>,
    from: usize,
    shown: usize,
    out: &mut Vec<Line>,
) -> Result<(), Error> {
    let text = wrap.target.shown().get(from..).ok_or(Error::Limit)?;
    let mut rows = shown;
    let mut more = false;
    self::wrap(text, wrap.columns, &mut |start, end| {
        if wrap.target.excerpt && rows == EXCERPT_ROWS {
            more = true;
            return Ok(false);
        }
        rows += 1;
        let line = row(
            wrap.message,
            wrap.section,
            Kind::Text,
            from + start,
            from + end,
        )?;
        push(out, wrap.budget, line)?;
        Ok(true)
    })?;
    if more {
        push(
            out,
            wrap.budget,
            row(wrap.message, wrap.section, Kind::More, 0, 0)?,
        )?;
    }
    Ok(())
}

/// The bytes `a` and `b` begin with alike, at a character boundary.
fn common_prefix(a: &str, b: &str) -> usize {
    let mut same = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    while !a.is_char_boundary(same) {
        same -= 1;
    }
    same
}

/// How many size classes a styled row's text takes: the prose size,
/// `Look::LARGE`'s and `Look::LARGER`'s.
const SIZES: usize = 3;

/// The size class of text in `look`: 0 the prose size, 1 `LARGE`, 2
/// `LARGER`, the larger when both.
fn size_class(look: Look) -> u8 {
    if look.has(Look::LARGER) {
        2
    } else if look.has(Look::LARGE) {
        1
    } else {
        0
    }
}

/// Size class `class` at `scale`: the prose size, a quarter larger, a
/// half larger.
fn class_size(class: u8, scale: Scale) -> Size {
    let pixels = u32::from(prose::SIZE) * scale.value() as u32;
    // Another class is none, the prose size, as `Rows` reads it.
    match class {
        1 => Size::clamped(pixels * 5 / 4),
        2 => Size::clamped(pixels * 3 / 2),
        _ => Size::DEFAULT,
    }
}

/// A styled row's height in font pixels and its baseline below its top
/// in pixels, by the size class of its largest text: the cell's at every
/// class on the cell.
#[derive(Clone, Copy, Debug)]
struct Rows {
    height: [u64; SIZES],
    baseline: [i64; SIZES],
}

impl Rows {
    fn cell(scale: usize) -> Self {
        Self {
            height: [CELL_HEIGHT as u64; SIZES],
            baseline: [(prose::CELL_BASELINE * scale) as i64; SIZES],
        }
    }

    fn height(self, class: u8) -> u64 {
        self.height
            .get(usize::from(class))
            .copied()
            .unwrap_or(CELL_HEIGHT as u64)
    }

    fn baseline(self, class: u8) -> i64 {
        self.baseline
            .get(usize::from(class))
            .or(self.baseline.first())
            .copied()
            .unwrap_or(0)
    }
}

/// The size class of the largest text shown from `from` to `to`.
fn largest(rich: &Rich, from: usize, to: usize) -> u8 {
    let first = size_class(rich.look(from).0);
    rich.changes(from, to)
        .map(|(_, look, _)| size_class(look))
        .fold(first, u8::max)
}

/// A styled character's glyph style in `ink` on `ground`: bold and italic
/// as its look says, and with prose faces in Mono when it is code (a code
/// block's or a code span's) and Sans otherwise, at its look's size at
/// `scale`; on the cell without them. Wrapping measures by it and
/// painting draws by it, so the two agree.
fn styled_glyph(
    look: Look,
    code: bool,
    proportional: bool,
    scale: Scale,
    ink: u32,
    ground: u32,
) -> GlyphStyle {
    let mut style = GlyphStyle::medium(ink, ground);
    if look.has(Look::BOLD) {
        style = style.bold();
    }
    if look.has(Look::ITALIC) {
        style = style.italic();
    }
    if !proportional {
        return style;
    }
    style
        .with_family(if code || look.has(Look::CODE) || look.has(Look::MONO) {
            TextFamily::Mono
        } else {
            TextFamily::Sans
        })
        .with_size(class_size(size_class(look), scale))
}

/// A styled row's scalar as `styled_walk` measures it: its shown byte, its
/// look, link and block's code, and its span in pixels from the left of
/// the row's text, `x0..x1`, empty for a mark of no width.
#[derive(Clone, Copy, Debug)]
struct Walked {
    byte: usize,
    scalar: char,
    look: Look,
    link: Option<usize>,
    code: bool,
    x0: i64,
    x1: i64,
}

/// Each scalar of a styled section's shown bytes `start..end`, until
/// `each` answers false, its pen summed in `UNIT`s as `wrap_rich`
/// measured it and rounded to pixels as prose rounds a pen, so a span
/// never drifts from its neighbours.
fn styled_walk(
    rich: &Rich,
    start: usize,
    end: usize,
    metrics: &mut Metrics,
    each: &mut dyn FnMut(Walked) -> bool,
) {
    let text = rich.shown().get(start..end).unwrap_or("");
    let code = rich.block_at(start).is_some_and(|block| block.code);
    let proportional = metrics.proportional();
    let scale = metrics.scale();
    let (mut look, mut link) = rich.look(start);
    let mut changes = rich.changes(start, end).peekable();
    let mut pen = 0u64;
    for (offset, scalar) in text.char_indices() {
        let byte = start + offset;
        while let Some(&(at, next, next_link)) = changes.peek() {
            if at > byte {
                break;
            }
            (look, link) = (next, next_link);
            changes.next();
        }
        let style = styled_glyph(look, code, proportional, scale, INK, PAPER);
        let x0 = i64::from(td_font::metrics::pixels(pen));
        let wide = metrics.advance_at(
            style.size,
            style.family,
            style.font_style,
            prose::shown(scalar),
        );
        pen = pen.saturating_add(u64::from(wide));
        let x1 = i64::from(td_font::metrics::pixels(pen));
        let walked = Walked {
            byte,
            scalar,
            look,
            link,
            code,
            x0,
            x1,
        };
        if !each(walked) {
            return;
        }
    }
}

/// The cells a block's prefix of `width` takes in `columns`: at most
/// half, so its text keeps the other half however deep its nesting.
fn fitted_indent(width: u16, columns: usize) -> u8 {
    u8::try_from(usize::from(width).min(columns / 2)).unwrap_or(u8::MAX)
}

/// Appends a styled section's text rows to `out`: each block's text
/// wrapped to the room its prefix leaves, measured in `metrics` as it is
/// drawn (`styled_glyph`), a row at least, an excerpt cut at
/// `EXCERPT_ROWS` with a `More` row.
fn wrap_rich<C: Caches>(
    wrap: Wrap<'_, C>,
    rich: &Rich,
    metrics: &mut Metrics,
    out: &mut Vec<Line>,
) -> Result<(), Error> {
    let shown = rich.shown();
    let blocks = rich.blocks();
    if blocks.is_empty() {
        let line = row(wrap.message, wrap.section, Kind::Styled, 0, 0)?;
        return push(out, wrap.budget, line);
    }
    let cell = u64::from(UNIT) * (CELL_WIDTH * metrics.scale().value()) as u64;
    let proportional = metrics.proportional();
    let scale = metrics.scale();
    let mut rows = 0;
    let mut more = false;
    for (number, block) in blocks.iter().enumerate() {
        let start = block.start as usize;
        // A block ends at the line ending before the next.
        let end = blocks
            .get(number + 1)
            .map_or(shown.len(), |next| (next.start as usize).saturating_sub(1));
        let text = shown.get(start..end.max(start)).ok_or(Error::Limit)?;
        let indent = fitted_indent(block.width, wrap.columns);
        let room = wrap.columns.saturating_sub(usize::from(indent)).max(1);
        let (mut look, _) = rich.look(start);
        let mut changes = rich.changes(start, start + text.len()).peekable();
        let mut advance = |at: usize, scalar: char| {
            let byte = start + at;
            while let Some(&(next_at, next, _)) = changes.peek() {
                if next_at > byte {
                    break;
                }
                look = next;
                changes.next();
            }
            let style = styled_glyph(look, block.code, proportional, scale, INK, PAPER);
            u64::from(metrics.advance_at(
                style.size,
                style.family,
                style.font_style,
                prose::shown(scalar),
            ))
        };
        wrap_by(text, room as u64 * cell, &mut advance, &mut |from, to| {
            if wrap.target.excerpt && rows == EXCERPT_ROWS {
                more = true;
                return Ok(false);
            }
            rows += 1;
            let mut line = row(
                wrap.message,
                wrap.section,
                Kind::Styled,
                start + from,
                start + to,
            )?;
            line.indent = indent;
            if proportional {
                line.size = largest(rich, start + from, start + to);
            }
            push(out, wrap.budget, line)?;
            Ok(true)
        })?;
        if more {
            return push(
                out,
                wrap.budget,
                row(wrap.message, wrap.section, Kind::More, 0, 0)?,
            );
        }
    }
    Ok(())
}

/// The columns `rows` of `message` take, at most `most`: a text row's
/// prefix and scalars, a styled row's prefix and its measured width in
/// whole cells, a title row's mark, space and title, a picture's width
/// in cells at `scale`, the more row's text.
fn laid_columns<C: Caches>(
    message: &Message<C>,
    rows: &[Line],
    most: usize,
    scale: usize,
    metrics: &mut Metrics,
) -> usize {
    let section = |line: &Line| message.sections.get(usize::from(line.section));
    let cell = (CELL_WIDTH * scale.max(1)) as u64;
    rows.iter()
        .map(|line| match line.kind {
            Kind::Styled => section(line)
                .and_then(|section| section.rich.as_deref())
                .map_or(0, |rich| {
                    let mut width = 0;
                    styled_walk(
                        rich,
                        line.start as usize,
                        line.end as usize,
                        metrics,
                        &mut |glyph| {
                            width = glyph.x1;
                            true
                        },
                    );
                    usize::from(line.indent) + (width.max(0) as u64).div_ceil(cell) as usize
                }),
            Kind::Text => section(line).map_or(0, |section| {
                let text = section
                    .shown()
                    .get(line.start as usize..line.end as usize)
                    .unwrap_or("");
                usize::from(line.indent) + text.chars().count()
            }),
            Kind::Title => section(line)
                .and_then(|section| section.title.as_ref())
                .map_or(0, |title| title.chars().count() + 2),
            Kind::Image => section(line)
                .and_then(|section| section.picture.as_ref())
                .map_or(0, |framed| {
                    let (width, _) = picture_size(&framed.picture, most, scale);
                    width.div_ceil(CELL_WIDTH * scale.max(1))
                }),
            Kind::More => MORE.chars().count(),
            Kind::Header | Kind::Gap => 0,
        })
        .max()
        .unwrap_or(0)
        .min(most)
}

/// Appends message `index`'s rows to `out`, at most `budget` rows in all:
/// its header; unless collapsed, each section's title row and, unless the
/// section is collapsed, its text wrapped to `columns`; and the gap below.
fn layout<C: Caches>(
    index: usize,
    message: &Message<C>,
    columns: usize,
    scale: usize,
    budget: usize,
    metrics: &mut Metrics,
    out: &mut Vec<Line>,
) -> Result<(), Error> {
    let budget = out.len().saturating_add(budget);
    push(out, budget, row(index, 0, Kind::Header, 0, 0)?)?;
    if !message.collapsed {
        for (number, section) in message.sections.iter().enumerate() {
            if section.title.is_some() {
                push(out, budget, row(index, number, Kind::Title, 0, 0)?)?;
                if section.collapsed {
                    continue;
                }
            }
            if let Some(framed) = &section.picture {
                let (_, height) = picture_size(&framed.picture, columns, scale);
                let rows = picture_rows(height, scale);
                for slice in 0..rows {
                    push(out, budget, row(index, number, Kind::Image, slice, rows)?)?;
                }
                continue;
            }
            let wrap = Wrap {
                message: index,
                section: number,
                target: section,
                columns,
                budget,
            };
            match &section.rich {
                Some(rich) => wrap_rich(wrap, rich, metrics, out)?,
                None => wrap_section(wrap, 0, 0, out)?,
            }
        }
    }
    push(out, budget, row(index, 0, Kind::Gap, 0, 0)?)
}

/// Wraps `text` into rows of at most `columns` scalars (`wrap_by`, each
/// scalar one wide).
fn wrap(
    text: &str,
    columns: usize,
    row: &mut dyn FnMut(usize, usize) -> Result<bool, Error>,
) -> Result<(), Error> {
    wrap_by(text, columns as u64, &mut |_, _| 1, row)
}

/// Wraps `text` into rows at most `limit` wide, each scalar as wide as
/// `advance` answers for it at its byte, handing each row's byte range to
/// `row` until it answers false. A newline ends a row and belongs to none;
/// a row breaks after the last space or tab that leaves its word whole,
/// else within the word, and holds a scalar at least; a space or tab
/// reaching past the limit stays on its row, unshown, so rows tile the
/// text between newlines. Empty text, or text ending in a newline, ends in
/// an empty row; text ending in such an unshown space does not.
fn wrap_by(
    text: &str,
    limit: u64,
    advance: &mut dyn FnMut(usize, char) -> u64,
    row: &mut dyn FnMut(usize, usize) -> Result<bool, Error>,
) -> Result<(), Error> {
    let limit = limit.max(1);
    let mut start = 0;
    let mut column: u64 = 0;
    let mut space: Option<(usize, u64)> = None;
    let mut overflowed = false;
    for (at, scalar) in text.char_indices() {
        // A row ended by an unshown space is ended; a newline right after
        // it starts the next and adds no empty row.
        let ended = core::mem::take(&mut overflowed);
        let blank = scalar == ' ' || scalar == '\t';
        if scalar == '\n' {
            if !ended && !row(start, at)? {
                return Ok(());
            }
            start = at + 1;
            column = 0;
            space = None;
            continue;
        }
        let wide = advance(at, scalar);
        if column > 0 && column.saturating_add(wide) > limit {
            if blank {
                let next = at + scalar.len_utf8();
                if !row(start, next)? {
                    return Ok(());
                }
                start = next;
                column = 0;
                space = None;
                overflowed = true;
                continue;
            }
            match space {
                Some((after, at_column)) if after > start => {
                    if !row(start, after)? {
                        return Ok(());
                    }
                    start = after;
                    column = column.saturating_sub(at_column);
                    // The word carried down may leave this scalar no room
                    // where advances differ: it starts a row of its own.
                    if column > 0 && column.saturating_add(wide) > limit {
                        if !row(start, at)? {
                            return Ok(());
                        }
                        start = at;
                        column = 0;
                    }
                }
                _ => {
                    if !row(start, at)? {
                        return Ok(());
                    }
                    start = at;
                    column = 0;
                }
            }
            space = None;
        }
        column = column.saturating_add(wide);
        if blank {
            space = Some((at + scalar.len_utf8(), column));
        }
    }
    if !overflowed {
        row(start, text.len())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_corner_row_agrees_with_the_circle_at_the_pixel_centre() {
        for radius in 1..=4 * CORNER {
            for step in 0..radius {
                let dy = radius as f64 - step as f64 - 0.5;
                let dx = ((radius * radius) as f64 - dy * dy).sqrt();
                assert_eq!(
                    corner_inset(radius, step),
                    (radius as f64 - dx).round() as i64
                );
            }
        }
    }
}
