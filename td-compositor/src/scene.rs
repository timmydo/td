use crate::bar::{self, BAR_HEIGHT};
use crate::buffer::{
    BufferCeiling, BufferCharge, DamageRect, DamageRegion, Opacity, Surface, SHM_BYTES_PER_PIXEL,
};
use crate::control::{ControlSnapshot, ControlWindow};
use crate::help::Help;
use crate::launcher::{LaunchRequest, Launcher, LauncherAction};
use crate::layout::{
    self, Axis, Command, DropKind, Layout, Placement, Presentation, Rect, ViewLayout,
};
use crate::output::{CursorImage, CursorPlaneSize};
use crate::ui;
use crate::MAX_UI_DIMENSION;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

// The buffer owns the format vocabulary; the scene re-exports it so the
// renderer and the protocol keep spelling it the one way.
pub use crate::buffer::{SHM_ARGB8888, SHM_XRGB8888};
/// Sway's default: a thin frame and no dead space. The border is drawn
/// OUTSIDE its tile, into the gap, so a gap of exactly one border fills the
/// output's edge with frame and lets two neighbours share one divider.
const BORDER: usize = 2;
pub(crate) const GAP: usize = BORDER;
/// One line of 2x glyphs with a little air, as the status bar is sized. The
/// tile keeps this band and the client gets what is left, so the number is
/// layout rather than decoration.
pub(crate) const TITLE_HEIGHT: usize = 20;
/// The text cell centred down the band.
const TITLE_TEXT_TOP: usize = (TITLE_HEIGHT - crate::text::CELL_HEIGHT) / 2;
const TITLE_TEXT_LEFT: usize = 6;
/// What every client's surfaces together may make td hold in its own
/// memory: the larger of this floor and `SCENE_OUTPUTS` whole outputs. An
/// output is at most `MAX_UI_FRAME_BYTES`, so no output lifts it past
/// 512 MiB. Each client is bounded first by its own ceiling.
const MIN_SCENE_BYTES: usize = 128 * 1024 * 1024;
/// Sixteen copied windows the size of the output, or eight GPU ones, each
/// of which costs td a snapshot and a copy destination.
const SCENE_OUTPUTS: usize = 16;
/// Client dmabufs td may hold under lease, across every client: far more
/// than it may copy on a small output, because holding one keeps a
/// client's allocation alive rather than growing td's own memory. Each
/// client is bounded first by its own ceiling; this bounds what all of them
/// together make td keep, each buffer once however many surfaces show it
/// (`Runtime::lease_dmabuf`).
pub(crate) const MAX_SCENE_DEVICE_BYTES: usize = 512 * 1024 * 1024;
pub const MAX_INPUT_REGION_OPERATIONS: usize = 256;
/// Pieces of still-undecided area `InputRegion::covers` keeps before it
/// answers "not covered" rather than keep working.
const MAX_COVER_PIECES: usize = 64;
/// Longer than any title bar can show at any plausible width, and short
/// enough that a client cannot spend the compositor's memory on one. Counted
/// in CHARACTERS rather than bytes so the truncation cannot split a UTF-8
/// sequence and leave a string the renderer walks off the end of.
pub const MAX_TITLE_CHARS: usize = 256;
/// The widest and tallest cursor td will hold pixels for. Themes stop at 256
/// on a side, so this refuses nothing an operator would see; what it bounds
/// is a client naming a wl_surface of output size as its cursor, which the
/// protocol permits and which would cost the scene a second framebuffer for
/// an image a few dozen pixels of are ever on screen at once.
pub(crate) const MAX_CURSOR_DIMENSION: usize = 256;
/// One CLIENT's retained cursor surfaces together. The dimension bound above
/// limits one image; nothing limits how many cursor surfaces a client
/// creates, so a per-surface bound would bound nothing.
///
/// Per client rather than one shared ledger, which the tile path settled the
/// same way with `client_surface_total`: a single first-come total lets one
/// client that pointed with 32 full-size cursors once deny every other
/// client a cursor for as long as it stays connected, and the denial is
/// silent — the others just show td's cross with nothing saying why. At 1
/// MiB a client holds four full-size cursors, or an animated set of the
/// ordinary 32-pixel kind hundreds of frames deep.
///
/// Counted in PIXEL bytes, which is what dominates and not what a map entry
/// costs: a tiny image is a few accounted bytes and some tens of real ones,
/// so this bounds the pixels rather than the footprint. What keeps the
/// difference finite is that a client's surfaces are capped elsewhere.
pub(crate) const MAX_CURSOR_BYTES_PER_CLIENT: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SurfaceKey {
    pub client: u64,
    pub object: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SurfacePoint {
    pub key: SurfaceKey,
    pub x: i32,
    pub y: i32,
}

/// Where a popup sits, in its PARENT's window-geometry coordinates — which is
/// where the positioner resolved it and exactly what the client was told in
/// `xdg_popup.configure`. Kept relative rather than resolved to the output
/// once: a parent that moves takes its menu with it, and an absolute rectangle
/// would need recomputing by everything that can move a tile.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PopupPlacement {
    pub parent: SurfaceKey,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// The output's usable rectangle expressed in a popup parent's
/// window-geometry coordinates. This is the coordinate space an
/// `xdg_positioner` uses, so the server can solve edge constraints before it
/// sends the one configure version-1 popups receive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PopupConstraint {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// A popup and where it sits in the stack. The order is the SCENE's own
/// counter, not anything the client chose: a submenu has to be drawn over —
/// and asked before — the menu it hangs off, and object ids cannot say which
/// came first, because a client may reuse an id the moment td retires it with
/// `wl_display.delete_id`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PlacedPopup {
    placement: PopupPlacement,
    order: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PlacedSubsurface {
    parent: SurfaceKey,
    x: i32,
    y: i32,
}

#[derive(Clone, Copy)]
struct SurfaceLayer {
    key: SurfaceKey,
    rect: ImageRect,
    crop: Crop,
}

/// One visible unscaled rectangle, clipped before it reaches the renderer.
pub(crate) struct ClientRect<'a> {
    pub surface: &'a Surface,
    pub source: (usize, usize),
    pub destination: (usize, usize),
    pub size: (usize, usize),
}

pub(crate) enum Paint<'a> {
    Fill(Rect, [u8; 4]),
    Title(Placement),
    Client(ClientRect<'a>),
}

pub(crate) struct Stage<'a> {
    pub desktop: bool,
    pub draw: &'a mut dyn FnMut(Paint<'_>) -> bool,
}

pub(crate) struct Foreground {
    pub bar: bool,
    pointer: bool,
}

/// A window's own bounds inside its surface, as `xdg_surface.set_window_geometry`
/// gave them: surface-local, so the origin is where the client's invisible
/// margin ends and the window a person sees begins. Signed and unclipped,
/// because the protocol allows both — a geometry may name a rectangle reaching
/// outside the surface, and only the surface's own pixels decide what that
/// means. `Scene::crop_of` is where the two meet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// The part of a surface that IS the window, in the surface's own pixels: a
/// window geometry resolved against the pixels a client actually committed.
/// Unsigned and inside the surface by construction, which is what lets the
/// renderer take it as a source offset and the hit test as a coordinate shift.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Crop {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

impl Crop {
    /// All of it, which is what an unmentioned geometry means and what a cursor
    /// image is: only a toplevel has a window geometry, so the pointer's own
    /// image is drawn whole by construction rather than by a default nothing
    /// sets.
    fn whole(surface: &Surface) -> Crop {
        Crop {
            x: 0,
            y: 0,
            width: surface.width(),
            height: surface.height(),
        }
    }
}

/// What a client asked its pointer to look like while the pointer is over
/// its own surfaces. One slot for the whole scene rather than one per client:
/// the protocol makes a cursor undefined again on every `wl_pointer.leave`,
/// so a client re-sets it on each enter, and remembering the last cursor of
/// every client that ever had focus would be unbounded state nothing reads.
enum ClientCursor {
    /// `set_cursor` with a null surface: NO cursor over this client, which is
    /// what a full-screen video player or a game asks for.
    Hidden,
    /// The surface being pointed WITH, and the pixel of it that sits on the
    /// pointer's own position. Deliberately no pixels: what a surface
    /// CONTAINS is the surface's own state, held in `cursor_images` and
    /// outliving any number of `set_cursor` calls, where which surface is
    /// being pointed with is the cursor's. A client that pre-renders four
    /// cursor surfaces and switches between them by naming them is asking
    /// for exactly that distinction.
    ///
    /// The hotspot is WIDER than the `int` a client names one with, because it
    /// is an accumulator: every attach decrements it, so a sequence a client
    /// can send in one breath reaches outside the range any single request
    /// could ask for, and clamping there would lose the way back.
    Shown {
        surface: u32,
        hotspot_x: i64,
        hotspot_y: i64,
    },
}

/// What the pointer draws, once the selection above has been resolved
/// against the surface contents. `None` from `Scene::drawn_cursor` is td's
/// own cross, which covers both "no client cursor" and "a named surface
/// whose pixels have not arrived".
enum DrawnCursor<'a> {
    Nothing,
    Image {
        image: &'a Surface,
        hotspot_x: i64,
        hotspot_y: i64,
    },
}

/// Where the pointer is shown, as `Scene::plane_cursor` answers.
pub(crate) enum PlaneCursor<'a> {
    /// Drawn into the frame by the renderer.
    Software,
    /// Not shown at all, and the cursor plane is clear.
    Hidden,
    /// On the cursor plane, with the image's top-left pixel at `corner`.
    Shown {
        image: CursorImage<'a>,
        corner: (i64, i64),
        identity: CursorIdentity,
    },
}

/// Which image the cursor plane shows: the selection and the generation,
/// equal only while the selection and the drawn pixels are.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CursorIdentity {
    paint: CursorPaint,
    generation: u64,
}

/// td's own cross: a plus `CROSS_SIDE` pixels across whose centre is the
/// pointer.
const CROSS_SIDE: usize = 13;
const CROSS_HOTSPOT: i64 = (CROSS_SIDE / 2) as i64;

/// The cross as a cursor-plane image: opaque white on transparent.
static CROSS_IMAGE: [u8; CROSS_SIDE * CROSS_SIDE * 4] = cross_image();

const fn cross_image() -> [u8; CROSS_SIDE * CROSS_SIDE * 4] {
    let mut pixels = [0u8; CROSS_SIDE * CROSS_SIDE * 4];
    let centre = CROSS_SIDE / 2;
    let mut rest: &mut [u8] = &mut pixels;
    let mut at = 0;
    while let Some((byte, tail)) = rest.split_first_mut() {
        let pixel = at / 4;
        if pixel / CROSS_SIDE == centre || pixel % CROSS_SIDE == centre {
            *byte = 0xff;
        }
        rest = tail;
        at += 1;
    }
    pixels
}

/// A `set_cursor` that named a surface: which one, and where on it the
/// pointer's own position falls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CursorRequest {
    pub surface: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
}

/// What the pointer PAINTS, coarsely enough that two SELECTIONS can be
/// compared by it. Which surface is named rather than what that surface
/// contains: comparing contents would mean comparing pixels, and the one
/// call that changes them — `commit_cursor` — answers for itself whether the
/// surface it wrote is the one being drawn.
///
/// The surface has to be in here even though the hotspot usually moves with
/// it. A client switching between pre-rendered cursors names a different
/// surface at the SAME hotspot, which is a different image at the same place
/// and owes a repaint that a hotspot alone reports as no change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CursorPaint {
    /// td's own, which stands for both "no client cursor" and "a client
    /// named one whose pixels have not arrived".
    Cross,
    Nothing,
    Image {
        surface: SurfaceKey,
        hotspot_x: i64,
        hotspot_y: i64,
    },
}

/// Where an image lands on the output, in the output's own pixels. Signed,
/// unlike the layout's `Rect`: subtracting a hotspot puts a cursor's top-left
/// off the top or left edge whenever the pointer is near one, which is the
/// ordinary case at a corner rather than something to refuse.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ImageRect {
    x: i64,
    y: i64,
    width: usize,
    height: usize,
}

impl ImageRect {
    /// A tile's client area. Unsigned at the source because a placement is
    /// computed inside the output, and clipped to the tile rather than to the
    /// image: a client that committed a buffer larger than the tile it was
    /// configured for must not paint over its neighbour.
    fn tile(rect: Rect) -> ImageRect {
        ImageRect {
            x: i64::try_from(rect.x).unwrap_or(i64::MAX),
            y: i64::try_from(rect.y).unwrap_or(i64::MAX),
            width: rect.width,
            height: rect.height,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InputRegion {
    operations: Vec<InputRegionOperation>,
}

pub type SharedInputRegion = Arc<InputRegion>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct InputRegionOperation {
    add: bool,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl InputRegion {
    pub fn new() -> InputRegion {
        InputRegion {
            operations: Vec::new(),
        }
    }

    pub fn add(&mut self, x: i32, y: i32, width: i32, height: i32) -> bool {
        self.push(true, x, y, width, height)
    }

    pub fn subtract(&mut self, x: i32, y: i32, width: i32, height: i32) -> bool {
        self.push(false, x, y, width, height)
    }

    pub fn len(&self) -> usize {
        self.operations.len()
    }

    fn push(&mut self, add: bool, x: i32, y: i32, width: i32, height: i32) -> bool {
        if width <= 0 || height <= 0 || self.operations.len() >= MAX_INPUT_REGION_OPERATIONS {
            return false;
        }
        self.operations.push(InputRegionOperation {
            add,
            x,
            y,
            width,
            height,
        });
        true
    }

    /// Whether the region covers every pixel of a `width` by `height`
    /// buffer at the surface origin. Exact, or a refusal when the answer
    /// would take more than `MAX_COVER_PIECES` pieces of uncovered area to
    /// work out: a region is the client's hint, and a buffer read as not
    /// covered is drawn correctly, only by blending.
    ///
    /// The operations are walked from the last: a later one decides every
    /// pixel it touches. What is still undecided is a set of rectangles; a
    /// subtraction meeting any of it leaves a pixel uncovered, an addition
    /// decides what it overlaps as covered.
    pub(crate) fn covers(&self, width: usize, height: usize) -> bool {
        let (Ok(width), Ok(height)) = (i64::try_from(width), i64::try_from(height)) else {
            return false;
        };
        if width == 0 || height == 0 {
            return false;
        }
        let mut front = [(0i64, 0i64, 0i64, 0i64); MAX_COVER_PIECES];
        let mut back = [(0i64, 0i64, 0i64, 0i64); MAX_COVER_PIECES];
        if let Some(first) = front.first_mut() {
            *first = (0, 0, width, height);
        }
        let mut pieces = 1usize;
        // Swapped by reference, so the walk copies no arrays.
        let (mut undecided, mut next) = (&mut front, &mut back);
        for operation in self.operations.iter().rev() {
            let left = i64::from(operation.x);
            let top = i64::from(operation.y);
            let right = left.saturating_add(i64::from(operation.width));
            let bottom = top.saturating_add(i64::from(operation.height));
            let mut kept = 0usize;
            for &(x0, y0, x1, y1) in undecided.get(..pieces).unwrap_or(&[]) {
                let overlaps = left < x1 && right > x0 && top < y1 && bottom > y0;
                if !overlaps {
                    let Some(slot) = next.get_mut(kept) else {
                        return false;
                    };
                    *slot = (x0, y0, x1, y1);
                    kept += 1;
                    continue;
                }
                if !operation.add {
                    return false;
                }
                // What of the piece lies outside the addition: above,
                // below, then left and right of it within its rows.
                let (mid0, mid1) = (y0.max(top), y1.min(bottom));
                for rest in [
                    (x0, y0, x1, mid0),
                    (x0, mid1, x1, y1),
                    (x0, mid0, x1.min(left), mid1),
                    (x0.max(right), mid0, x1, mid1),
                ] {
                    if rest.0 < rest.2 && rest.1 < rest.3 {
                        let Some(slot) = next.get_mut(kept) else {
                            return false;
                        };
                        *slot = rest;
                        kept += 1;
                    }
                }
            }
            std::mem::swap(&mut undecided, &mut next);
            pieces = kept;
            if pieces == 0 {
                return true;
            }
        }
        false
    }

    fn contains(&self, x: i32, y: i32) -> bool {
        let x = i64::from(x);
        let y = i64::from(y);
        let mut contains = false;
        for operation in &self.operations {
            let left = i64::from(operation.x);
            let top = i64::from(operation.y);
            let right = left.saturating_add(i64::from(operation.width));
            let bottom = top.saturating_add(i64::from(operation.height));
            if x >= left && x < right && y >= top && y < bottom {
                contains = operation.add;
            }
        }
        contains
    }
}

const TITLE_FOCUSED: [u8; 4] = [0x50, 0x28, 0x60, 0];
const TITLE_UNFOCUSED: [u8; 4] = [0x38, 0x34, 0x3c, 0];
const TITLE_TEXT: [u8; 4] = [0xf0, 0xe8, 0xf8, 0];
/// The presentation buttons at a band's right end, and the ink they draw in.
/// `ON` marks the presentation the container is ALREADY in, so the band says
/// which of the three it is as well as offering the other two.
const BUTTON_WIDTH: usize = 16;
const BUTTON_INSET: usize = 3;
const BUTTON_INK: [u8; 4] = [0xc8, 0xc0, 0xd0, 0];
const BUTTON_INK_ON: [u8; 4] = [0x60, 0xd0, 0x60, 0];
/// The least height an icon can be drawn in. The stack is the demanding one:
/// two lines, a gap after each, and the body — five units of a line's own
/// thickness, of which three are inked. SIX pixels rather than five, because
/// at five the body comes out as thin as the lines above it and the picture
/// stops being two titles over a window.
const BUTTON_ICON_LEAST: usize = 6;

/// What a bare press on a title band landed on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BandPress {
    /// One of the presentation buttons, and the window whose band carries it.
    /// The window comes with it because the command acts on the container the
    /// FOCUSED leaf is in: a button pressed on an unfocused band has to move
    /// focus there first, or it would present some other container entirely.
    Button(SurfaceKey, Presentation),
    /// The band itself, which is the drag handle.
    Handle(SurfaceKey),
}

/// What a band's buttons do, left to right. Ordered so the two GROUPED
/// presentations sit together and the ungrouped one is LAST, nearest the
/// band's end, which is where a pointer travelling right lands soonest and
/// undoing is the commoner ask.
pub(crate) const BUTTONS: [Presentation; 3] = [
    Presentation::Stacked,
    Presentation::Tabbed,
    Presentation::Split,
];

/// Why `next` does not fit the scene's `ceiling`, naming the resource that
/// ran out (`BufferCharge::exceeded`).
fn scene_ceiling_refusal(next: BufferCharge, ceiling: BufferCeiling) -> String {
    let (needed, kind, limit) = next.exceeded(ceiling);
    format!("scene surfaces need {needed}{kind} bytes, exceeding {limit}")
}

/// A button's icon: what the container would LOOK like in that presentation,
/// drawn from the same rectangles the layout would use. A stack is two
/// collapsed titles over the window they leave, tabs are one row divided
/// across with a body under it, and a split is two tiles side by side. Nothing here is a glyph — a letter would name the chord
/// rather than the arrangement, and the chords are already on the help sheet.
fn draw_button(
    frame: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    slot: Rect,
    shows: Presentation,
    ink: [u8; 4],
) {
    // The icon is inset from the slot on every side, so adjacent buttons have a
    // gap between their marks without the slots themselves overlapping — the
    // slots are what the hit test uses, and a gap in THOSE would be a press
    // that lands on nothing between two buttons.
    let pad = BUTTON_INSET;
    let Some(icon) = inset(slot, pad) else {
        return;
    };
    let mut mark = |x: usize, y: usize, w: usize, h: usize| {
        ui::fill(frame, width, height, stride, (x, y, w, h), ink);
    };
    match shows {
        // Two collapsed titles and the window under them, which is what a
        // stack IS: bands in a run and one leaf given the rest. Drawn as two
        // thin lines over a THICK body rather than three equal bars — three
        // equal bars is a hamburger, a menu everywhere else, and it says
        // nothing about which of the three is shown.
        //
        // It fills the icon top to bottom, as the other two do. An earlier
        // form centred a short run inside the icon and left blank rows above
        // and below, which read as a smaller button beside its neighbours
        // rather than as a different picture.
        Presentation::Stacked => {
            let line = (icon.height / BUTTON_ICON_LEAST).max(1);
            let step = line.saturating_mul(2);
            mark(icon.x, icon.y, icon.width, line);
            mark(icon.x, icon.y.saturating_add(step), icon.width, line);
            // Exactly what the two lines and their gaps leave, with no floor
            // under it. A floor would be the wrong failure: `ui::fill` bounds
            // a mark to the FRAME rather than to the slot, so a body forced
            // thicker than the room left would land on the band or on the
            // neighbouring button. It cannot bind at any height the gate
            // admits — four units are spent and at least two remain — and
            // below the gate an unpainted body beats an escaped one.
            let body = icon.y.saturating_add(step.saturating_mul(2));
            mark(
                icon.x,
                body,
                icon.width,
                icon.y.saturating_add(icon.height).saturating_sub(body),
            );
        }
        // One row divided across, and the body it leaves below.
        Presentation::Tabbed => {
            let strip = icon.height / 3;
            let tab = icon.width.saturating_sub(1) / 2;
            mark(icon.x, icon.y, tab, strip);
            mark(
                icon.x.saturating_add(tab).saturating_add(1),
                icon.y,
                icon.width.saturating_sub(tab).saturating_sub(1),
                strip,
            );
            mark(
                icon.x,
                icon.y.saturating_add(strip).saturating_add(1),
                icon.width,
                icon.height.saturating_sub(strip).saturating_sub(1),
            );
        }
        // Two tiles side by side: the arrangement with no run at all.
        Presentation::Split => {
            let tile = icon.width.saturating_sub(1) / 2;
            mark(icon.x, icon.y, tile, icon.height);
            mark(
                icon.x.saturating_add(tile).saturating_add(1),
                icon.y,
                icon.width.saturating_sub(tile).saturating_sub(1),
                icon.height,
            );
        }
    }
}

/// `rect` shrunk by `pad` on every side, or `None` when that leaves nothing.
fn inset(rect: Rect, pad: usize) -> Option<Rect> {
    let width = rect.width.checked_sub(pad.saturating_mul(2))?;
    let height = rect.height.checked_sub(pad.saturating_mul(2))?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(Rect {
        x: rect.x.saturating_add(pad),
        y: rect.y.saturating_add(pad),
        width,
        height,
    })
}

/// Where the buttons sit in `band`, in `BUTTONS` order, or `None` when the band
/// is too narrow to hold them beside a readable name.
///
/// Narrow rather than merely small: a tabbed run divides ONE strip between its
/// leaves, so a column of eight gives each tab a few dozen pixels, and buttons
/// drawn there would be the whole tab with the title squeezed out. Answering
/// `None` is what keeps that band a title; the keys still reach every
/// presentation, and one wider band elsewhere still carries the buttons.
///
/// Too SHORT counts as too narrow, and for a sharper reason than tidiness: a
/// tile clipped down to a sliver keeps a band and loses its client, and an icon
/// that cannot be drawn in it would leave the band's last 48 pixels answering a
/// press with nothing on screen to say they would.
///
/// One function rather than two, because the painter and the hit test must
/// agree exactly: a button drawn where nothing answers is a button that does
/// nothing when pressed, and there is nothing on screen to say so.
pub(crate) fn band_buttons(band: Rect) -> Option<[Rect; BUTTONS.len()]> {
    let strip = BUTTON_WIDTH.saturating_mul(BUTTONS.len());
    // Room for the buttons AND a name beside them. `TITLE_TEXT_LEFT` is where
    // the text starts; one CELL past it is the least that reads as a title
    // rather than as a clipped smear — a cell being a glyph at the scale the
    // titles are actually drawn, or the reserve is less than one and the
    // smear is what the band shows.
    let cell = crate::text::CELL_WIDTH;
    let least = strip.saturating_add(TITLE_TEXT_LEFT).saturating_add(cell);
    // The same height `draw_button` needs, asked HERE so the two cannot
    // disagree about whether this band has buttons at all.
    let tall_enough = band
        .height
        .checked_sub(BUTTON_INSET.saturating_mul(2))
        .is_some_and(|icon| icon >= BUTTON_ICON_LEAST);
    if band.width < least || !tall_enough {
        return None;
    }
    let left = band.x.saturating_add(band.width).saturating_sub(strip);
    let mut rects = [Rect {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    }; BUTTONS.len()];
    for (index, slot) in rects.iter_mut().enumerate() {
        *slot = Rect {
            x: left.saturating_add(index.saturating_mul(BUTTON_WIDTH)),
            y: band.y,
            width: BUTTON_WIDTH,
            height: band.height,
        };
    }
    Some(rects)
}

/// The rectangle a border wraps: the client's area and its band together. Only
/// decoration reads this — a border around the client area alone would leave a
/// window's own title bar outside its own frame, which is why `Placement` keeps
/// the two rects and this composes them rather than the other way round.
///
/// The two abut by construction — the band is carved off the top of the tile
/// — so the frame runs from the band's top to the client's bottom.
///
/// A STACKED leaf is the exception, and the placement is ASKED rather than
/// measured. Every band there sits in the run at the container's top while the
/// content is below all of them, so the run's LAST band abuts the content
/// exactly as an ordinary band does and adjacency cannot tell the two apart.
/// Joining it would put that leaf's border one border ABOVE its own band —
/// over the band of the leaf before it — and only when the last of a stack is
/// shown, so a stack's frame is the client area alone whichever leaf that is.
/// The band is then its own strip, which is how a stack reads: one title per
/// window, with the shown one framed beneath them all.
/// The placement a point is in: a band, or a client area that is actually
/// shown. A stacked-away leaf is its band and nothing else, so the two
/// rectangles are asked SEPARATELY rather than as one union — their union
/// would swallow the bands lying between them.
fn tile_at(placements: &[Placement], x: usize, y: usize) -> Option<usize> {
    placements.iter().position(|placement| {
        contains(placement.band, x, y) || (placement.visible && contains(placement.rect, x, y))
    })
}

/// Where a release would put the dragged window. A tile drop names a window to
/// go beside or into; a workspace drop names a desktop to leave for. Both are
/// promised the same way — a block over what the release would use — which is
/// what keeps `aim_drop`'s "did the promise move" question one comparison.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DropDestination {
    Tile { target: SurfaceKey, kind: DropKind },
    Workspace(u8),
}

/// What a release would do, and the block that says so. Held for the whole
/// gesture so the release applies exactly what was drawn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DropHint {
    destination: DropDestination,
    area: Rect,
}

/// How thick the bar is for a drop that lands BETWEEN two windows rather than
/// over one. A run drop has no area of its own — it names a position in a list
/// — so the block marks the edge it would go in at.
const HINT_BAR: usize = 12;

/// The half of `frame` a `Beside` drop would take.
fn hint_half(frame: Rect, axis: Axis, before: bool) -> Rect {
    let half = |whole: usize| whole.saturating_add(1) / 2;
    match (axis, before) {
        (Axis::Horizontal, true) => Rect {
            width: half(frame.width),
            ..frame
        },
        (Axis::Horizontal, false) => {
            let width = half(frame.width);
            Rect {
                x: frame.x.saturating_add(frame.width.saturating_sub(width)),
                width,
                ..frame
            }
        }
        (Axis::Vertical, true) => Rect {
            height: half(frame.height),
            ..frame
        },
        (Axis::Vertical, false) => {
            let height = half(frame.height);
            Rect {
                y: frame.y.saturating_add(frame.height.saturating_sub(height)),
                height,
                ..frame
            }
        }
    }
}

/// The bar marking the edge of `frame` a leaf would slide in at, drawn along
/// the direction the run actually travels rather than along the container.
fn hint_bar(frame: Rect, run: Axis, before: bool) -> Rect {
    match run {
        Axis::Horizontal => {
            let width = HINT_BAR.min(frame.width);
            Rect {
                x: if before {
                    frame.x
                } else {
                    frame.x.saturating_add(frame.width.saturating_sub(width))
                },
                width,
                ..frame
            }
        }
        Axis::Vertical => {
            let height = HINT_BAR.min(frame.height);
            Rect {
                y: if before {
                    frame.y
                } else {
                    frame.y.saturating_add(frame.height.saturating_sub(height))
                },
                height,
                ..frame
            }
        }
    }
}

/// The block a drop kind promises over the target, given the direction that
/// target's own run travels.
///
/// A swap covers the target's whole frame: the two windows trade places, so the
/// dragged one really does end up there. Everything else is one of two shapes,
/// and which one is decided by the TREE rather than by the zone that was aimed,
/// because `insert_beside` only SPLITS where the asked-for axis differs from
/// the target's own container and the target is not in a group. Anywhere else
/// it is a plain insert into a run, where the dragged window takes a whole slot
/// and every sibling shrinks — so promising the half the pointer was over would
/// be a picture the release cannot keep. A split gets that half; an insert gets
/// a bar on the edge it goes in at.
///
/// A GROUPED target then differs once more in WHERE the bar goes. Its leaves
/// all share one content rectangle, which `frame_rect` hands back, while the
/// run itself is the BANDS at the container's top — down them for a stack,
/// across them for tabs — so a bar on the content rectangle would mark a place
/// the new band does not appear. It is drawn on the target's own band instead,
/// along the direction the placement says its run travels. The swap stays the
/// exception in the tree too, keeping the content rectangle it really does
/// take.
fn hint_area(placement: &Placement, kind: DropKind, run: Option<Axis>) -> Rect {
    let frame = frame_rect(placement);
    let bar = |before| match placement.run {
        Some(along) => hint_bar(placement.band, along, before),
        None => hint_bar(frame, run.unwrap_or(Axis::Vertical), before),
    };
    match kind {
        DropKind::Swap => frame,
        DropKind::InRun { before } => bar(before),
        // A grouped target DISCARDS the drop's axis, which is what the tree
        // does: `insert_beside` refuses the cross-axis split inside a group,
        // so every edge drop onto one joins the run and the bar goes the way
        // the run does, not the way the pointer asked.
        DropKind::Beside { axis, before } if placement.run.is_some() || run == Some(axis) => {
            bar(before)
        }
        DropKind::Beside { axis, before } => hint_half(frame, axis, before),
    }
}

/// A tile's five zones. The middle NINTH is the swap, and outside it the
/// nearest edge picks the side — so every point in the tile answers, and the
/// answer changes only at a boundary rather than at a distance from one.
///
/// A ninth rather than a half-sized centre because the edges are what the
/// operator aims at: a drop that means "put it below this" wants most of the
/// bottom of the tile to say so, and a swap is the one gesture with a
/// deliberate target to hit. Ties go to the earlier edge in the order left,
/// right, top, bottom. Distances are scaled by the tile's own size, so the
/// tie locus is that tile's DIAGONALS whatever its proportions rather than a
/// square one's, and a tie has to go somewhere.
///
/// Degenerate tiles answer `Swap`: a rect with no width or height has no
/// edges to be nearer one of, and a swap is the drop that needs no room.
fn zone_of(rect: Rect, x: usize, y: usize) -> DropKind {
    if rect.width == 0 || rect.height == 0 {
        return DropKind::Swap;
    }
    // Thirds by multiplication rather than division, so a tile whose width is
    // not divisible by three still splits at the same two boundaries the
    // comparisons below use.
    let dx = x.saturating_sub(rect.x);
    let dy = y.saturating_sub(rect.y);
    let left = dx.saturating_mul(3) < rect.width;
    let right = dx.saturating_mul(3) >= rect.width.saturating_mul(2);
    let top = dy.saturating_mul(3) < rect.height;
    let bottom = dy.saturating_mul(3) >= rect.height.saturating_mul(2);
    if !left && !right && !top && !bottom {
        return DropKind::Swap;
    }
    // Scaled to the tile's own size before comparing, or the nearest edge of
    // a wide short tile would always be one of the tall pair.
    let to_left = dx.saturating_mul(rect.height);
    let to_right = rect
        .width
        .saturating_sub(1)
        .saturating_sub(dx.min(rect.width.saturating_sub(1)))
        .saturating_mul(rect.height);
    let to_top = dy.saturating_mul(rect.width);
    let to_bottom = rect
        .height
        .saturating_sub(1)
        .saturating_sub(dy.min(rect.height.saturating_sub(1)))
        .saturating_mul(rect.width);
    let nearest = to_left.min(to_right).min(to_top).min(to_bottom);
    if to_left == nearest {
        return DropKind::Beside {
            axis: Axis::Horizontal,
            before: true,
        };
    }
    if to_right == nearest {
        return DropKind::Beside {
            axis: Axis::Horizontal,
            before: false,
        };
    }
    if to_top == nearest {
        return DropKind::Beside {
            axis: Axis::Vertical,
            before: true,
        };
    }
    DropKind::Beside {
        axis: Axis::Vertical,
        before: false,
    }
}

fn frame_rect(placement: &Placement) -> Rect {
    if placement.run.is_some() {
        return placement.rect;
    }
    Rect {
        x: placement.rect.x,
        y: placement.band.y,
        width: placement.rect.width,
        height: placement.band.height.saturating_add(placement.rect.height),
    }
}

/// The shortest output whose tiling area leaves a client `rows` tall: the
/// bar, the two GAP insets, the title band, and the rows themselves. Written
/// out rather than as a number so a caller cannot silently lose its client
/// area when one of those changes — which is what carving the band out of
/// every tile did to the dozen places across this crate that had a literal
/// here, the `selftest` subcommand the recipe runs among them.
pub(crate) fn least_output_height(rows: usize) -> usize {
    BAR_HEIGHT
        .saturating_add(GAP.saturating_mul(2))
        .saturating_add(TITLE_HEIGHT)
        .saturating_add(rows)
}

/// How deep a chain of popups is drawn. A menu opening a submenu opening a
/// submenu is three; anything past this is a client fault or a cycle, and the
/// bound is what stops the walk rather than a guarantee about the chain.
const MAX_POPUP_DEPTH: usize = 32;
pub(crate) const MAX_SUBSURFACE_DEPTH: usize = 32;

pub struct Scene {
    pub(crate) viewport: Option<crate::desktop_viewport::Viewport>,
    surfaces: BTreeMap<SurfaceKey, Surface>,
    input_regions: BTreeMap<SurfaceKey, SharedInputRegion>,
    /// Each surface's opaque region, for as long as the wl_surface lives:
    /// surface state that outlasts a role and a buffer, so each buffer
    /// stored is measured against it (`Surface::set_opaque_cover`).
    opaque_regions: BTreeMap<SurfaceKey, SharedInputRegion>,
    /// What each toplevel says its own bounds are, for the surfaces whose
    /// clients have said. Its lifetime is the xdg_surface OBJECT's, like a
    /// title and unlike an input region: a client sets it once at startup and
    /// need never send it again, so dropping it with the pixels would tile a
    /// remapped window's shadow margins as dead borders again.
    geometries: BTreeMap<SurfaceKey, WindowGeometry>,
    /// The popups a client has mapped, and where each one goes. Separate from
    /// `layout` because a popup is NOT tiled: it floats over its parent by the
    /// rules the client gave, and the arrangement neither makes room for it nor
    /// is disturbed by it.
    popups: BTreeMap<SurfaceKey, PlacedPopup>,
    popup_order: u64,
    /// Active subsurface edges and each parent's active bottom-to-top stack.
    /// A `None` stack entry is the parent surface itself. The server owns the
    /// pending copy because parent commits are the protocol boundary that
    /// applies it; the scene sees only one drawable, hit-testable answer.
    subsurfaces: BTreeMap<SurfaceKey, PlacedSubsurface>,
    subsurface_stacks: BTreeMap<SurfaceKey, Vec<Option<SurfaceKey>>>,
    /// The popups holding an explicit grab. Kept beside `popups` rather than
    /// inside `PlacedPopup` because a grab is taken BEFORE the popup is
    /// mapped — the protocol refuses one after — so at the moment it is
    /// recorded there is no placement to put it in.
    ///
    /// It is the SEAT's record, one set for the whole scene, where the shell
    /// keeps a per-popup flag of the same fact for a different question: the
    /// shell's answers whether a popup may be nested under, this one answers
    /// which popup holds the seat now. The difference that matters is here:
    /// this is dropped when a MAPPING ends, so a menu that unmapped itself
    /// holds nothing — and separately when the object or its surface is
    /// destroyed, which is the only road a popup that grabbed and never
    /// mapped has, having no mapping to end.
    grabs: BTreeSet<SurfaceKey>,
    /// Toplevels admitted by the private portal manager. They keep their
    /// layout home but are not leaves while mapped: the active workspace's
    /// newest mapped entry is a centered modal layer instead. A separate
    /// order is required because object ids are reusable and say nothing
    /// about which dialog was presented last.
    portal_dialogs: BTreeSet<SurfaceKey>,
    portal_dialog_order: Vec<SurfaceKey>,
    titles: BTreeMap<SurfaceKey, String>,
    /// The client's `xdg_toplevel.set_app_id`, kept for the same lifetime and
    /// on the same terms as `titles`. Retained at all only because the control
    /// report needs a name a CALLER can predict: a surface key is stable while
    /// the window lives but says nothing about what the window is, and an
    /// agent asked to put "the browser" somewhere has to be able to find it.
    app_ids: BTreeMap<SurfaceKey, String>,
    /// The name a control caller addresses a window by, and the reason it is
    /// not the `SurfaceKey`: `object` is a Wayland object id, which a client
    /// may reuse once it has destroyed the surface holding it, so an id read
    /// from an earlier report could come to name a DIFFERENT window of the
    /// same client. A handle is minted once and never reissued, so a stale one
    /// names nothing rather than something else.
    handles: BTreeMap<SurfaceKey, u64>,
    /// Never decremented and never reused, which is the whole point. `u64` at
    /// one handle per mapped toplevel is not a counter anything can exhaust.
    next_handle: u64,
    layout: Layout,
    pointer_x: i32,
    pointer_y: i32,
    /// The scene's host-byte ceiling; see `MIN_SCENE_BYTES`.
    surface_limit: usize,
    surface_charge: BufferCharge,
    /// Current pre-role or retired-subsurface pixels owned by the server.
    /// These reservations keep them inside the shared scene ceiling until
    /// role assignment or disposal, without making them visible surfaces.
    inactive_surface_charges: BTreeMap<SurfaceKey, BufferCharge>,
    /// What a drag is drawing INSTEAD of `layout`. Not a second source of
    /// truth: it is derived from `layout` on every pointer frame and dropped
    /// by every mutation of it, so nothing here can outlive what it was
    /// computed from.
    hint: Option<DropHint>,
    /// The cursor of the client the pointer is focused on, and which client
    /// that is. Held together because the pair is what makes it droppable on
    /// a focus change without asking the pointer model a second time.
    cursor: Option<(u64, ClientCursor)>,
    /// What each cursor-role surface CONTAINS. Keyed by surface rather than
    /// by client because that is whose state it is: it survives the client
    /// pointing with something else and is there again when it points back,
    /// which a client switching between pre-rendered cursors relies on.
    /// Emptied of a surface by its destroy or a null attach, and of a
    /// client by its departure.
    cursor_images: BTreeMap<SurfaceKey, Surface>,
    cursor_charge: BufferCharge,
    /// Advanced by every change of the selection and of the drawn surface's
    /// pixels, so the cursor plane can tell an image it shows from a new one
    /// without comparing pixels, and another surface's commits leave a move
    /// a move. A departing client advances it too.
    cursor_generation: u64,
    /// The backend's cursor plane, while the pointer may be shown on it.
    cursor_plane: Option<CursorPlaneSize>,
    launcher: Launcher,
    help: Help,
    /// Print's chooser card, which holds its capture while it is up.
    pub(crate) screenshot: crate::screenshot::Chooser,
    /// The open-with card the portal asked for, while it is up
    /// (open_with.rs).
    open_with: Option<crate::open_with::Card>,
    attention: bool,
    attention_draining: bool,
    attention_request: Option<crate::attention::Prepared>,
    attention_request_attempted: bool,
    attention_notice: crate::attention::Notice,
    /// The PIN field, or its touch request, drawn over the retained prompt
    /// of the PIN step it answers, which stays the one its successor
    /// follows.
    attention_field: Option<crate::attention::Field>,
    /// The lock surface (td-login/TOKEN-LOGIN.md, "Session lock"): drawn
    /// by display rendering alone, beneath any attention screen, while no
    /// client is rendered, focused or given input. Only `lock` sets it,
    /// and production reaches that only through the generation's first
    /// paint (`Runtime::first_paint`).
    locked: bool,
    /// The lock surface's rows, which follow root's latest `1a` answer.
    lock_rows: Vec<String>,
    /// A failed revocation's notice from that answer, which the attention
    /// screen also shows.
    revocation: Option<&'static str>,
    /// Root's hostname intake as the authority worker last read it, which
    /// the menu's `H` row shows from when the screen opens.
    hostnames: crate::authority::Hostnames,
    /// This attention lifetime left the lock surface: its success notice
    /// stays above the drain row, which cancels nothing.
    attention_unlocked: bool,
    status: bar::Status,
    /// A screenshot's outcome, which the bar shows in place of `status`
    /// until the runtime clears it.
    notice: Option<String>,
    /// The notice is a volume key's outcome, which leaves the audio field
    /// where it was drawn for the next notch and press.
    notice_audio: bool,
    /// The configured application's pending launch, which the bar shows
    /// beside the workspaces until its window maps.
    launch: Option<String>,
    pub(crate) text: crate::text::Text,
}

impl Scene {
    pub fn new() -> Scene {
        Scene {
            viewport: None,
            surfaces: BTreeMap::new(),
            input_regions: BTreeMap::new(),
            opaque_regions: BTreeMap::new(),
            geometries: BTreeMap::new(),
            popups: BTreeMap::new(),
            popup_order: 0,
            subsurfaces: BTreeMap::new(),
            subsurface_stacks: BTreeMap::new(),
            grabs: BTreeSet::new(),
            portal_dialogs: BTreeSet::new(),
            portal_dialog_order: Vec::new(),
            titles: BTreeMap::new(),
            app_ids: BTreeMap::new(),
            handles: BTreeMap::new(),
            // From 1, so that 0 is never a handle any window has: a reader
            // that defaults an absent number gets something that resolves to
            // nothing rather than to the first window minted.
            next_handle: 1,
            layout: Layout::new(),
            pointer_x: 0,
            pointer_y: 0,
            surface_limit: MIN_SCENE_BYTES,
            surface_charge: BufferCharge::none(),
            inactive_surface_charges: BTreeMap::new(),
            hint: None,
            cursor: None,
            cursor_images: BTreeMap::new(),
            cursor_charge: BufferCharge::none(),
            cursor_generation: 0,
            cursor_plane: None,
            launcher: Launcher::new(),
            help: Help::default(),
            screenshot: crate::screenshot::Chooser::default(),
            open_with: None,
            attention: false,
            attention_draining: false,
            attention_request: None,
            attention_request_attempted: false,
            attention_notice: crate::attention::Notice::default(),
            attention_field: None,
            locked: false,
            lock_rows: crate::attention::lock_rows(None),
            revocation: None,
            hostnames: crate::authority::Hostnames::default(),
            attention_unlocked: false,
            status: bar::Status::default(),
            notice: None,
            notice_audio: false,
            launch: None,
            text: crate::text::Text::default(),
        }
    }

    /// The face the chrome's text draws through; a new scene draws Unifont.
    pub(crate) fn set_text(&mut self, text: crate::text::Text) {
        self.text = text;
    }

    pub(crate) fn set_launcher_authority(&mut self, available: bool) {
        self.launcher.set_authority(available);
    }

    pub(crate) fn set_hostnames(&mut self, hostnames: crate::authority::Hostnames) {
        self.hostnames = hostnames;
    }

    pub(crate) fn set_launcher_table(&mut self, rows: &[crate::launcher_table::Row]) {
        self.launcher.set_table(rows);
    }

    pub(crate) fn set_installed(&mut self, installed: impl Fn(&str) -> Option<bool>) {
        self.launcher.set_installed(installed);
    }

    /// The launcher table application a card request names.
    pub(crate) fn launcher_application(&self, index: usize) -> Option<&str> {
        self.launcher.application(index)
    }

    /// A client named what its pointer should look like: which surface to
    /// point WITH and where on it the pointer falls, or `None` for a null
    /// surface, which asks for no cursor at all.
    ///
    /// Selection only. What the named surface CONTAINS arrived, or will
    /// arrive, through `commit_cursor` and outlives any number of these
    /// calls, so naming a surface a client committed to earlier draws it
    /// again with no fresh commit — which is what a client switching between
    /// pre-rendered cursors does. Answers whether anything on screen changed,
    /// since a toolkit re-setting the same cursor on every enter owes no
    /// repaint.
    pub fn set_cursor(&mut self, client: u64, request: Option<CursorRequest>) -> bool {
        let was = self.cursor_paint();
        self.cursor = Some((
            client,
            match request {
                None => ClientCursor::Hidden,
                Some(request) => ClientCursor::Shown {
                    surface: request.surface,
                    hotspot_x: i64::from(request.hotspot_x),
                    hotspot_y: i64::from(request.hotspot_y),
                },
            },
        ));
        let changed = was != self.cursor_paint();
        if changed {
            self.cursor_generation = self.cursor_generation.wrapping_add(1);
        }
        changed
    }

    /// What a cursor-role surface contains. Retained whether or not the
    /// client is pointing with it at the moment, because it is the SURFACE's
    /// state; only the repaint is conditional.
    ///
    /// Refused, rather than clamped, above `MAX_CURSOR_DIMENSION`: a clamp
    /// would draw part of an image whose hotspot was computed for the whole
    /// of it, putting the operator's point somewhere other than where they
    /// are pointing. A refusal also DISCARDS whatever that surface held
    /// before, since its contents are now something td will not draw and the
    /// previous frame is one the client has replaced.
    ///
    /// Answers whether anything on screen changed, which a commit to a
    /// surface nobody is pointing with does not.
    pub fn commit_cursor(&mut self, key: SurfaceKey, image: Surface) -> bool {
        let drawn = self.drawn_cursor_key() == Some(key);
        // Both refusals DISCARD what the surface held, and for one reason:
        // the surface's contents are now the image just committed, and td
        // cannot draw it. Keeping the previous frame would paint one the
        // client has replaced — and, since the buffer is released either
        // way, would freeze an animated cursor on a frame while the client
        // believed every one of them took. The cross says something is
        // wrong; a stale frame says nothing.
        let refused = image.width() > MAX_CURSOR_DIMENSION
            || image.height() > MAX_CURSOR_DIMENSION
            || !self.cursor_fits(key, image.charge());
        if refused {
            return self.forget_cursor_image(key) && drawn;
        }
        self.forget_cursor_image(key);
        self.cursor_charge = self.cursor_charge.saturating_add(image.charge());
        self.cursor_images.insert(key, image);
        if drawn {
            self.cursor_generation = self.cursor_generation.wrapping_add(1);
        }
        drawn
    }

    /// Whether `key`'s client may take on `charge` more of cursor pixels,
    /// counting what the same surface already holds as returned first: a
    /// client replacing one frame with another the same size must not walk
    /// into its own ceiling.
    fn cursor_fits(&self, key: SurfaceKey, charge: BufferCharge) -> bool {
        let held = self
            .cursor_images
            .iter()
            .filter(|(held, _)| held.client == key.client && **held != key)
            .fold(BufferCharge::none(), |total, (_, image)| {
                total.saturating_add(image.charge())
            });
        held.saturating_add(charge).fits(BufferCeiling {
            host_bytes: MAX_CURSOR_BYTES_PER_CLIENT,
            // A cursor is drawn from linear bytes, and a dmabuf has none
            // until a copy lands, which a cursor never gets, so a dmabuf
            // cursor is refused like an oversized one: td's cross stands.
            device_bytes: 0,
        })
    }

    /// An attach carried an offset, so a cursor drawn WITH this surface moves
    /// its hotspot by it — decremented, as the protocol says, because a cursor
    /// is drawn at `pointer - hotspot` and so it is the decrement that slides
    /// the image the way the offset points. A NULL attach carries one too, and
    /// this is where it lands: the contents go, the hotspot still moves.
    ///
    /// Only the surface being pointed with has a hotspot to move: it is the
    /// pointer's state rather than the surface's, and a client naming this
    /// surface later supplies one with the request. That is the limit of what
    /// this can do rather than an approximation of it.
    ///
    /// The subtraction saturates because nothing here may panic; at `i64` that
    /// bound is out of reach, since a client would have to spend billions of
    /// attaches walking to it.
    pub fn offset_cursor(&mut self, key: SurfaceKey, offset: (i32, i32)) -> bool {
        if offset == (0, 0) {
            return false;
        }
        let was = self.cursor_paint();
        if let Some((
            client,
            ClientCursor::Shown {
                surface,
                hotspot_x,
                hotspot_y,
            },
        )) = self.cursor.as_mut()
        {
            if *client == key.client && *surface == key.object {
                *hotspot_x = hotspot_x.saturating_sub(i64::from(offset.0));
                *hotspot_y = hotspot_y.saturating_sub(i64::from(offset.1));
            }
        }
        was != self.cursor_paint()
    }

    /// A cursor surface's pixels are taken away by a null attach, leaving the
    /// surface itself named and still aimed. td's own cross stands until the
    /// client commits something to it again.
    pub fn detach_cursor(&mut self, key: SurfaceKey) -> bool {
        let drawn = self.drawn_cursor_key() == Some(key);
        self.forget_cursor_image(key) && drawn
    }

    /// Drop a cursor surface's retained pixels. Answers whether there were
    /// any, which is not the same as whether the screen changed.
    fn forget_cursor_image(&mut self, key: SurfaceKey) -> bool {
        let Some(held) = self.cursor_images.remove(&key) else {
            return false;
        };
        self.cursor_charge = self.cursor_charge.saturating_sub(held.charge());
        if self.drawn_cursor_key() == Some(key) {
            self.cursor_generation = self.cursor_generation.wrapping_add(1);
        }
        true
    }

    /// The surface the pointer is drawing WITH, whether or not it has any
    /// pixels yet. `None` for a hidden cursor as well as for no cursor: both
    /// draw no client image, and neither is a surface.
    fn drawn_cursor_key(&self) -> Option<SurfaceKey> {
        match self.cursor.as_ref() {
            Some((client, ClientCursor::Shown { surface, .. })) => Some(SurfaceKey {
                client: *client,
                object: *surface,
            }),
            _ => None,
        }
    }

    /// The client cursor image which is actually selected for drawing.
    /// Retained cursor-role buffers which are not current are deliberately
    /// absent: application evidence must prove a presented cursor, not merely
    /// bytes a client uploaded.
    pub(crate) fn drawn_cursor_image(&self) -> Option<(SurfaceKey, usize, usize)> {
        let key = self.drawn_cursor_key()?;
        match self.drawn_cursor()? {
            DrawnCursor::Image { image, .. } => {
                // Evidence must describe what the renderer DREW. A buffer
                // with no bytes would be drawn as `draw_surface`'s
                // placeholder, not the client's image, so reporting the
                // dimensions would publish a cursor that is not on the
                // screen; a dmabuf cursor is declined before it gets here in
                // any case. This closes that one way
                // of not being drawn, not every way: a cursor clipped off the
                // output is still reported, as it was before.
                image.linear_bytes()?;
                Some((key, image.width(), image.height()))
            }
            DrawnCursor::Nothing => None,
        }
    }

    /// What the pointer paints, with the selection resolved against the
    /// surface contents. `None` is td's own cross.
    fn drawn_cursor(&self) -> Option<DrawnCursor<'_>> {
        match self.cursor.as_ref() {
            None => None,
            Some((_, ClientCursor::Hidden)) => Some(DrawnCursor::Nothing),
            Some((
                client,
                ClientCursor::Shown {
                    surface,
                    hotspot_x,
                    hotspot_y,
                },
            )) => {
                let image = self.cursor_images.get(&SurfaceKey {
                    client: *client,
                    object: *surface,
                })?;
                Some(DrawnCursor::Image {
                    image,
                    hotspot_x: *hotspot_x,
                    hotspot_y: *hotspot_y,
                })
            }
        }
    }

    fn cursor_paint(&self) -> CursorPaint {
        match self.drawn_cursor() {
            None => CursorPaint::Cross,
            Some(DrawnCursor::Nothing) => CursorPaint::Nothing,
            Some(DrawnCursor::Image {
                hotspot_x,
                hotspot_y,
                ..
            }) => match self.drawn_cursor_key() {
                Some(surface) => CursorPaint::Image {
                    surface,
                    hotspot_x,
                    hotspot_y,
                },
                None => CursorPaint::Cross,
            },
        }
    }

    /// Let the pointer use the backend's cursor plane, or stop it: a backend
    /// without one, or one whose plane refused a request.
    pub(crate) fn set_cursor_plane(&mut self, plane: Option<CursorPlaneSize>) {
        self.cursor_plane = plane;
    }

    pub(crate) fn cursor_plane(&self) -> Option<CursorPlaneSize> {
        self.cursor_plane
    }

    /// Where the pointer is shown: drawn into the frame, on the cursor
    /// plane, or nowhere. One answer for every render, the comparison
    /// renders among them, so they agree with what was presented.
    ///
    /// Drawn into the frame without a plane, under a viewport (the pointer
    /// scales with the scene), and for an image the plane cannot hold or
    /// the renderer cannot read. Nowhere on a private screen, which draws no
    /// pointer, and for a client's hidden cursor.
    pub(crate) fn plane_cursor(&self) -> PlaneCursor<'_> {
        let Some(plane) = self.cursor_plane else {
            return PlaneCursor::Software;
        };
        if self.viewport.is_some() {
            return PlaneCursor::Software;
        }
        if self.private_screen() {
            return PlaneCursor::Hidden;
        }
        let image = match self.drawn_cursor() {
            Some(DrawnCursor::Nothing) => return PlaneCursor::Hidden,
            None => CursorImage {
                pixels: &CROSS_IMAGE,
                width: CROSS_SIDE,
                height: CROSS_SIDE,
                opaque: false,
                hotspot: (CROSS_HOTSPOT, CROSS_HOTSPOT),
            },
            Some(DrawnCursor::Image {
                image,
                hotspot_x,
                hotspot_y,
            }) => {
                let Some(pixels) = image.linear_bytes() else {
                    return PlaneCursor::Software;
                };
                CursorImage {
                    pixels,
                    width: image.width(),
                    height: image.height(),
                    // XRGB: the fourth byte is padding, every pixel opaque.
                    opaque: image.pixel_is_opaque(0),
                    hotspot: (hotspot_x, hotspot_y),
                }
            }
        };
        if image.width > plane.width || image.height > plane.height {
            return PlaneCursor::Software;
        }
        PlaneCursor::Shown {
            image,
            corner: (
                i64::from(self.pointer_x).saturating_sub(image.hotspot.0),
                i64::from(self.pointer_y).saturating_sub(image.hotspot.1),
            ),
            identity: CursorIdentity {
                paint: self.cursor_paint(),
                generation: self.cursor_generation,
            },
        }
    }

    /// Whether the cursor plane, not the frame, shows the pointer.
    pub(crate) fn pointer_on_plane(&self) -> bool {
        !matches!(self.plane_cursor(), PlaneCursor::Software)
    }

    /// The cursor as the renderer will draw it: the hotspot and the size of
    /// the image behind it, absent while td's own cross stands.
    #[cfg(test)]
    pub(crate) fn cursor_image(&self) -> Option<(i64, i64, usize, usize)> {
        match self.drawn_cursor()? {
            DrawnCursor::Image {
                image,
                hotspot_x,
                hotspot_y,
            } => Some((hotspot_x, hotspot_y, image.width(), image.height())),
            DrawnCursor::Nothing => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn cursor_is_hidden(&self) -> bool {
        matches!(self.cursor, Some((_, ClientCursor::Hidden)))
    }

    #[cfg(test)]
    pub(crate) fn cursor_bytes(&self) -> usize {
        self.cursor_charge.host_bytes()
    }

    /// How many cursor buffers are held, which the bytes do not say: a
    /// thousand one-pixel cursors and one large one can weigh the same.
    #[cfg(test)]
    pub(crate) fn cursor_buffers(&self) -> usize {
        self.cursor_charge.held()
    }

    /// Which client the pointer is focused on, as the pointer model answers
    /// it — a grab included, so a cursor set before a button press survives
    /// the drag off its own surface that the press entitles the client to.
    ///
    /// Any change drops the SELECTION, because `wl_pointer.leave` makes a
    /// cursor undefined: a client sets one on every enter, and keeping the
    /// last one would show a departed client's cursor over the bar and the
    /// gaps. The surfaces' CONTENTS are untouched — they are not the
    /// cursor's to discard, and a client whose pointer re-enters names one
    /// of them again rather than resending it.
    pub fn focus_cursor(&mut self, client: Option<u64>) -> bool {
        if self.cursor.as_ref().map(|(owner, _)| *owner) == client {
            return false;
        }
        let was = self.cursor_paint();
        self.cursor = None;
        was != CursorPaint::Cross
    }

    pub fn commit(&mut self, key: SurfaceKey, surface: Surface) -> Result<bool, String> {
        self.commit_parented(key, surface, None)
    }

    /// Map an auxiliary toplevel into its mapped parent's run. Existing
    /// contents are merely replaced; a later parent request moves the layout
    /// through `place_toplevel` instead of making every repaint raise a
    /// window again.
    pub fn commit_parented(
        &mut self,
        key: SurfaceKey,
        surface: Surface,
        parent: Option<SurfaceKey>,
    ) -> Result<bool, String> {
        let is_new = self.store_surface(key, surface)?;
        // `or_insert`, not `if is_new`: an unmap DROPS the surface entry, so a
        // window that unmaps and maps again is new to `store_surface` while
        // being the same window to everyone else. Reminting there would change
        // a window's name under a caller holding it, which is the failure this
        // exists to prevent.
        // `entry`, because this runs on every buffer of every window and a
        // `contains_key` before an `insert` walks the tree twice to answer one
        // question.
        if let std::collections::btree_map::Entry::Vacant(slot) = self.handles.entry(key) {
            // `checked_add`, and NOTHING minted when it fails. A counter that
            // saturates would hand `u64::MAX` to every window after the last,
            // so two live windows would report one name and a stale address
            // would land on whichever the map happened to order first — the
            // one thing a handle promises not to do. Running out instead
            // leaves the window unnamed: the report omits it and no caller can
            // address it, which is the choice made everywhere else here, that
            // no name beats a wrong one.
            if let Some(next) = self.next_handle.checked_add(1) {
                slot.insert(self.next_handle);
                self.next_handle = next;
            }
        }
        if is_new {
            if self.portal_dialogs.contains(&key) {
                self.layout.float(key, parent);
            } else if !parent.is_some_and(|parent| self.layout.place_after(key, parent)) {
                self.layout.map(key);
            }
            self.hint = None;
        }
        Ok(is_new)
    }

    /// Move a portal-owned toplevel out of tiling while retaining the
    /// workspace its parent (or its prior standalone mapping) selected. The
    /// scene's order is the modal stack; only its newest mapped entry on the
    /// active workspace is drawn and routed input.
    pub fn set_portal_dialog(&mut self, key: SurfaceKey, parent: Option<SurfaceKey>) -> bool {
        let was_last = self.portal_dialog_order.last().copied() == Some(key);
        self.portal_dialogs.insert(key);
        self.portal_dialog_order
            .retain(|candidate| *candidate != key);
        self.portal_dialog_order.push(key);
        let moved = self.layout.float(key, parent);
        self.hint = None;
        !was_last || moved
    }

    /// Return a dismissed portal to ordinary tiling. A parent request which
    /// replaced the manager's relationship survives and determines where the
    /// window re-enters; otherwise its retained workspace home does.
    pub fn clear_portal_dialog(&mut self, key: SurfaceKey, parent: Option<SurfaceKey>) -> bool {
        if !self.portal_dialogs.remove(&key) {
            return false;
        }
        self.portal_dialog_order
            .retain(|candidate| *candidate != key);
        if self.is_mapped(key) && !parent.is_some_and(|parent| self.layout.place_after(key, parent))
        {
            self.layout.map(key);
        }
        self.hint = None;
        true
    }

    /// Forget manager policy without remapping a surface which is itself
    /// being destroyed.
    pub fn forget_portal_dialog(&mut self, key: SurfaceKey) -> bool {
        let removed = self.portal_dialogs.remove(&key);
        if removed {
            self.portal_dialog_order
                .retain(|candidate| *candidate != key);
        }
        removed
    }

    /// Apply a parent request to windows which are already mapped. Unmapped
    /// children keep the relationship in the shell and are placed when their
    /// first pixels arrive.
    pub fn place_toplevel(&mut self, key: SurfaceKey, parent: SurfaceKey) -> bool {
        if !self.is_mapped(key) || !self.is_mapped(parent) {
            return false;
        }
        if self.portal_dialogs.contains(&key) {
            let changed = self.layout.float(key, Some(parent));
            if changed {
                self.hint = None;
            }
            return changed;
        }
        let changed = self.layout.place_after(key, parent);
        if changed {
            self.hint = None;
        }
        changed
    }

    pub fn toplevels_share_workspace(&self, one: SurfaceKey, other: SurfaceKey) -> bool {
        self.layout.workspace_of(one).is_some()
            && self.layout.workspace_of(one) == self.layout.workspace_of(other)
    }

    pub fn toplevels_overlap_in_group(&self, one: SurfaceKey, other: SurfaceKey) -> bool {
        self.layout.grouped_together(one, other)
    }

    /// A popup's pixels and where they go. It shares `surfaces` with the tiles
    /// — the ceiling is the whole scene's, and a client cannot be allowed
    /// to spend it through menus instead of windows — but it never enters the
    /// LAYOUT, which is the whole difference between a popup and a window.
    pub fn commit_popup(
        &mut self,
        key: SurfaceKey,
        surface: Surface,
        placement: PopupPlacement,
    ) -> Result<(), String> {
        self.store_surface(key, surface)?;
        self.place_popup(key, placement);
        Ok(())
    }

    /// A popup's placement for pixels already in the scene: the commit
    /// refilled the surface it holds (`refill_target`). Answers whether the
    /// popup moved or is new.
    pub fn place_popup(&mut self, key: SurfaceKey, placement: PopupPlacement) -> bool {
        // A popup already up keeps the place it was given: a client that
        // recommits its menu has not raised it over a submenu opened since.
        let (order, moved) = match self.popups.get(&key) {
            Some(placed) => (placed.order, placed.placement != placement),
            None => {
                self.popup_order = self.popup_order.saturating_add(1);
                (self.popup_order, true)
            }
        };
        self.popups.insert(key, PlacedPopup { placement, order });
        moved
    }

    /// The bytes of `key`'s current surface a copy of this shape may
    /// overwrite in place; see `Surface::refill_target`.
    pub(crate) fn refill_target(
        &mut self,
        key: SurfaceKey,
        width: usize,
        height: usize,
        format: u32,
    ) -> Option<&mut [u8]> {
        self.surfaces
            .get_mut(&key)?
            .refill_target(width, height, format)
    }

    /// The surface `key` currently shows, if it has pixels.
    pub(crate) fn surface(&self, key: SurfaceKey) -> Option<&Surface> {
        self.surfaces.get(&key)
    }

    /// The same, to fill or move a dmabuf snapshot, or replace the backing
    /// and lease in place. The charge always includes the snapshot, and
    /// an in-place replacement must preserve the charge.
    pub(crate) fn surface_mut(&mut self, key: SurfaceKey) -> Option<&mut Surface> {
        self.surfaces.get_mut(&key)
    }

    /// Take the surface ceiling from the output's size.
    pub(crate) fn bound_to_output(&mut self, output: crate::output::OutputDimensions) {
        self.surface_limit = output
            .width
            .saturating_mul(output.height)
            .saturating_mul(4)
            .min(crate::MAX_UI_FRAME_BYTES)
            .saturating_mul(SCENE_OUTPUTS)
            .max(MIN_SCENE_BYTES);
    }

    /// What the scene's surfaces and inactive reservations are charged.
    #[cfg(test)]
    pub(crate) fn surface_charge(&self) -> BufferCharge {
        self.surface_charge
    }

    /// Store a subsurface frame without introducing a layout leaf. Its parent
    /// edge is applied separately by the parent's commit, so a child may have
    /// pixels before it becomes visible and mapping still remains recursive.
    pub fn commit_subsurface(&mut self, key: SurfaceKey, surface: Surface) -> Result<(), String> {
        self.store_surface(key, surface)?;
        Ok(())
    }

    pub fn associate_subsurface(
        &mut self,
        key: SurfaceKey,
        parent: SurfaceKey,
        x: i32,
        y: i32,
    ) -> bool {
        self.subsurfaces
            .insert(key, PlacedSubsurface { parent, x, y })
            != Some(PlacedSubsurface { parent, x, y })
    }

    pub fn stack_subsurfaces(
        &mut self,
        parent: SurfaceKey,
        stack: Vec<Option<SurfaceKey>>,
    ) -> bool {
        if self.subsurface_stacks.get(&parent) == Some(&stack) {
            return false;
        }
        self.subsurface_stacks.insert(parent, stack);
        true
    }

    /// Remove a subsurface's contents while retaining its active parent edge.
    /// A NULL attach hides the compound branch but does not forget the role,
    /// position, or sibling order.
    pub fn detach_subsurface(&mut self, key: SurfaceKey) -> bool {
        self.discard_pixels(key)
    }

    /// End the association and unmap the role surface immediately. Child
    /// associations remain: they are hidden until this surface is mapped as a
    /// root again, exactly as children of any other unmapped parent are.
    fn remove_subsurface_association(&mut self, key: SurfaceKey) {
        if let Some(placed) = self.subsurfaces.remove(&key) {
            if let Some(stack) = self.subsurface_stacks.get_mut(&placed.parent) {
                stack.retain(|entry| *entry != Some(key));
            }
        }
    }

    pub fn take_subsurface(&mut self, key: SurfaceKey) -> Result<Option<Surface>, String> {
        if self.inactive_surface_charges.contains_key(&key) {
            return Err("subsurface already has an inactive charge reservation".to_string());
        }
        self.remove_subsurface_association(key);
        self.input_regions.remove(&key);
        let Some(surface) = self.surfaces.remove(&key) else {
            return Ok(None);
        };
        self.inactive_surface_charges.insert(key, surface.charge());
        Ok(Some(surface))
    }

    pub fn replace_inactive_surface(
        &mut self,
        key: SurfaceKey,
        charge: BufferCharge,
    ) -> Result<(), String> {
        let prior = self
            .inactive_surface_charges
            .get(&key)
            .copied()
            .unwrap_or_else(BufferCharge::none);
        let retained = self
            .surface_charge
            .checked_sub(prior)
            .ok_or_else(|| "scene inactive charge accounting underflow".to_string())?;
        let next = retained
            .checked_add(charge)
            .ok_or_else(|| "scene inactive charge accounting overflow".to_string())?;
        let ceiling = BufferCeiling {
            host_bytes: self.surface_limit,
            // Leases bound device memory, once per held buffer: a scene
            // total would count a buffer shown on two surfaces twice.
            device_bytes: usize::MAX,
        };
        if !next.fits(ceiling) {
            return Err(scene_ceiling_refusal(next, ceiling));
        }
        self.inactive_surface_charges.insert(key, charge);
        self.surface_charge = next;
        Ok(())
    }

    pub fn detach_inactive_surface(&mut self, key: SurfaceKey) {
        if let Some(charge) = self.inactive_surface_charges.remove(&key) {
            self.surface_charge = self.surface_charge.saturating_sub(charge);
        }
    }

    pub fn restore_inactive_subsurface(
        &mut self,
        key: SurfaceKey,
        surface: Surface,
    ) -> Result<(), String> {
        if self.surfaces.contains_key(&key) {
            return Err("subsurface is already mapped while restoring inactive pixels".to_string());
        }
        let Some(reserved) = self.inactive_surface_charges.remove(&key) else {
            return Err("subsurface has no inactive charge reservation".to_string());
        };
        if surface.charge() != reserved {
            self.inactive_surface_charges.insert(key, reserved);
            return Err(
                "subsurface inactive charge reservation does not match its image".to_string(),
            );
        }
        let mut surface = surface;
        surface.set_opaque_cover(self.opaque_covers(key, &surface));
        self.surfaces.insert(key, surface);
        Ok(())
    }

    pub fn remove_subsurface(&mut self, key: SurfaceKey) -> bool {
        self.remove_subsurface_association(key);
        let changed = self.discard_pixels(key);
        self.detach_inactive_surface(key);
        changed
    }

    /// The layout-bearing root of an active compound-surface chain. `None`
    /// means the bounded-depth invariant was somehow escaped; callers must not
    /// attribute a child to an unproven parent in that case.
    pub fn subsurface_root(&self, key: SurfaceKey) -> Option<SurfaceKey> {
        let mut at = key;
        for _ in 0..=MAX_SUBSURFACE_DEPTH {
            let Some(placed) = self.subsurfaces.get(&at) else {
                return Some(at);
            };
            at = placed.parent;
        }
        None
    }

    /// The root only when every surface on the active chain has pixels. The
    /// renderer stops at the first absent intermediate, so a caller proving
    /// that a descendant was drawn must ask this stricter question.
    pub fn mapped_subsurface_root(&self, key: SurfaceKey) -> Option<SurfaceKey> {
        let mut at = key;
        for _ in 0..=MAX_SUBSURFACE_DEPTH {
            if !self.surfaces.contains_key(&at) {
                return None;
            }
            let Some(placed) = self.subsurfaces.get(&at) else {
                return Some(at);
            };
            at = placed.parent;
        }
        None
    }

    fn append_surface_layers(
        &self,
        key: SurfaceKey,
        origin: (i64, i64),
        root_rect: Option<ImageRect>,
        root_clip: ImageRect,
        depth: usize,
        visit: &mut dyn FnMut(SurfaceLayer),
    ) {
        if depth > MAX_SUBSURFACE_DEPTH {
            return;
        }
        let Some(surface) = self.surfaces.get(&key) else {
            return;
        };
        let crop = self.crop_of(key, surface);
        let rect = root_rect.unwrap_or(ImageRect {
            x: origin.0,
            y: origin.1,
            width: surface.width(),
            height: surface.height(),
        });
        let layer = clip_surface_layer(SurfaceLayer { key, rect, crop }, root_clip);
        let default_stack = [None];
        let stack = self
            .subsurface_stacks
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or(&default_stack);
        for entry in stack {
            match entry {
                None => {
                    if let Some(layer) = layer {
                        visit(layer);
                    }
                }
                Some(child) => {
                    let Some(placed) = self.subsurfaces.get(child) else {
                        continue;
                    };
                    if placed.parent != key {
                        continue;
                    }
                    self.append_surface_layers(
                        *child,
                        (
                            origin.0.saturating_add(i64::from(placed.x)),
                            origin.1.saturating_add(i64::from(placed.y)),
                        ),
                        None,
                        root_clip,
                        depth.saturating_add(1),
                        visit,
                    );
                }
            }
        }
    }

    fn surface_layers(&self, root: SurfaceKey, rect: ImageRect) -> Vec<SurfaceLayer> {
        let mut layers = Vec::new();
        self.visit_surface_layers(root, rect, &mut |layer| layers.push(layer));
        layers
    }

    /// `surface_layers` in drawing order, handed to `visit` one at a time.
    fn visit_surface_layers(
        &self,
        root: SurfaceKey,
        rect: ImageRect,
        visit: &mut dyn FnMut(SurfaceLayer),
    ) {
        let Some(surface) = self.surfaces.get(&root) else {
            return;
        };
        let crop = self.crop_of(root, surface);
        let origin = (
            rect.x
                .saturating_sub(i64::try_from(crop.x).unwrap_or(i64::MAX)),
            rect.y
                .saturating_sub(i64::try_from(crop.y).unwrap_or(i64::MAX)),
        );
        self.append_surface_layers(root, origin, Some(rect), rect, 0, visit);
    }

    /// This popup holds the seat's grab. Answers whether that was news, so a
    /// caller need not re-answer focus for a grab it already recorded.
    ///
    /// Recorded for a popup that is not on screen yet, which is the only time
    /// it can be: the grab request must precede the first buffer. Until the
    /// popup maps it is a grab nobody can be focused on, which `topmost_grab`
    /// expresses by reading the stack rather than this set.
    pub fn grab_popup(&mut self, key: SurfaceKey) -> bool {
        self.grabs.insert(key)
    }

    /// The topmost popup holding a grab, which is the one the protocol gives
    /// the keyboard to. Read off the same stacking order the paint and the
    /// hit test use, so the menu that has the keyboard is the menu drawn over
    /// the others and the one a click lands on.
    ///
    /// A grabbing popup holds it only while it hangs off the FOCUSED window,
    /// and that is td's own limit on the protocol's "always". Without it a
    /// grab is a keystroke sink with no way out: the override below beats
    /// click-to-focus and `Super+arrow` alike, a grab suspends
    /// focus-follows-mouse, and nothing yet closes a menu on a click outside
    /// — so any client with a visible tile could take every key the operator
    /// typed, invisibly, until they closed its window. Review demonstrated
    /// exactly that. Tying the grab to the focused window leaves the menu of
    /// the window you are using in charge and gives the operator the two
    /// gestures they already have to take the seat back.
    ///
    /// It is a divergence, recorded in DESIGN.md §3 with the alternative:
    /// dismissing the chain outright, which needs the dismissal path this
    /// increment does not build.
    ///
    /// SHOWN is the rest of it, and takes BOTH halves of what being on screen
    /// means. `popup_rect` answers the first: the chain resolves to a visible
    /// tile and every link abuts, so a menu over a window on another
    /// workspace, or behind a stacked sibling, reaches no rectangle. It does
    /// not answer the second, which review also caught: it resolves
    /// rectangles without clipping, so a menu abutting its parent and lying
    /// wholly past the output edge, or wholly inside the strip the bar is
    /// painted over, has a rectangle and no pixels.
    ///
    /// A popup that grabbed and has not mapped is not a candidate either: it
    /// is in `grabs` and not in the stack.
    ///
    /// The empty case is answered before any placement is built, because the
    /// pointer path asks on every report and almost never has a grab.
    pub fn topmost_grab(&self, width: usize, height: usize) -> Option<SurfaceKey> {
        if self.grabs.is_empty() {
            return None;
        }
        let focused = self.portal_modal().or_else(|| self.layout.focused())?;
        let placements = self.tiled_placements(width, height);
        let mut stack = self.popups_stacked();
        stack.retain(|key| {
            self.grabs.contains(key)
                // Pixels, as the paint and the hit test both require. The
                // `popups` ⊆ `surfaces` invariant holds only because every
                // path pairs the two, and it is written down nowhere.
                && self.surfaces.contains_key(key)
                && self.popup_root(*key) == Some(focused)
                && self
                    .popup_rect(*key, &placements)
                    .is_some_and(|rect| on_screen(rect, width, height))
        });
        stack.pop()
    }

    /// The grabbing popups a press where the pointer is would take down,
    /// TOPMOST first — the order the protocol dismisses a chain in, and the
    /// order `release_dropped` already sends in.
    ///
    /// A grabbing popup SURVIVES a press on itself or on anything hanging off
    /// it, which is the whole of what "outside" means for a menu: pressing a
    /// submenu is not pressing outside the menu it hangs off. Everything else
    /// goes, and a press on nothing at all — the bar, a gap, another window —
    /// is outside every one of them.
    ///
    /// The seat's set without the bounds `topmost_grab` puts on it, which is
    /// the difference between holding the keyboard and being up. A menu off
    /// screen, or hanging off a window that is not focused, holds no keyboard
    /// and is still a menu its client believes is open; a press elsewhere is
    /// still the gesture that ends it, and leaving it recorded would leave a
    /// grab nothing can now reach.
    ///
    /// MAPPED popups only, though, because the walk is `popups_stacked`. A
    /// grab recorded before its first buffer is not dismissed by a press, and
    /// that is a gap rather than a definition: such a menu opens holding the
    /// keyboard after the operator has already clicked away from it. The shell
    /// refusing a grab after mapping bounds it to one commit, and closing it
    /// needs a press to reach a menu with no rectangle to be outside of.
    pub fn grabs_dismissed_by_pointer(&self, width: usize, height: usize) -> Vec<SurfaceKey> {
        if self.grabs.is_empty() {
            return Vec::new();
        }
        let placements = self.tiled_placements(width, height);
        let hit = self.popup_target_from(&placements).map(|point| point.key);
        let mut chain = self.popups_stacked();
        let modal = self.portal_modal();
        chain.retain(|key| {
            self.grabs.contains(key)
                && modal.is_none_or(|root| self.popup_root(*key) == Some(root))
                && !self.shelters(*key, hit)
        });
        chain.reverse();
        chain
    }

    /// Whether this client owns any recorded grab, which decides whether a
    /// press is the compositor's to swallow. The protocol: "during a popup
    /// grab, the client owning the grab will receive pointer and touch events
    /// for all their surfaces as normal (similar to an `owner-events` grab in
    /// X11 parlance)". So a press on ANY surface of the owning client is that
    /// client's — its own window as much as its menu — and only a press
    /// belonging to somebody else is one td may take.
    pub fn client_holds_grab(&self, client: u64) -> bool {
        let modal = self.portal_modal();
        self.grabs.iter().any(|key| {
            key.client == client && modal.is_none_or(|root| self.popup_root(*key) == Some(root))
        })
    }

    /// Whether a press on `hit` is a press INSIDE `key`: on that popup itself,
    /// or on one descended from it. Bounded by the depth the placement walk is
    /// bounded by, so a broken edge is a false rather than a loop.
    fn shelters(&self, key: SurfaceKey, hit: Option<SurfaceKey>) -> bool {
        let mut at = hit.and_then(|hit| self.subsurface_root(hit));
        for _ in 0..=MAX_POPUP_DEPTH {
            let Some(current) = at else {
                return false;
            };
            if current == key {
                return true;
            }
            at = self
                .popups
                .get(&current)
                .map(|placed| placed.placement.parent);
        }
        false
    }

    /// The grab alone, for the two ends a mapping does not have. The seat's
    /// record is dropped with a mapping that ENDS — see `forget_popup` — and
    /// these are the roads where no mapping is involved: the xdg_popup object
    /// being destroyed, and the wl_surface being destroyed. Both matter for
    /// the same reason, that a key can come back: a wl_surface outlives its
    /// xdg_popup and may be given another, and a destroyed surface's id is
    /// reusable once `delete_id` has been sent. Either way the next popup to
    /// wear this key would map holding a grab it never asked for.
    ///
    /// These are also the only roads a popup that grabbed and never mapped
    /// has. `drop_popups_of` cascades over `popups`, which such a popup is
    /// not in, so destroying its PARENT's surface leaves its grab recorded.
    /// That is inert rather than wrong — the stack it would have to be on to
    /// reach the keyboard is built from `popups` too — and it is freed when
    /// its own object or surface goes, or with its client.
    pub fn release_grab(&mut self, key: SurfaceKey) -> bool {
        self.grabs.remove(&key)
    }

    /// A popup leaves the scene. A MAPPING that ends takes the seat's grab
    /// with it, and that is not bookkeeping: a menu comes back by being
    /// committed again, and one that silently kept the grab it took before
    /// would hold the keyboard on a second mapping the protocol will not let
    /// it grab for — `invalid_grab` is exactly "tried to grab after being
    /// mapped", so the same having-mapped that makes a re-grab illegal is
    /// what ends this one.
    ///
    /// A popup that was never mapped has no mapping to end, and this is the
    /// half a first draft got wrong. A grab arrives BEFORE the first buffer,
    /// and a client may legally attach a null buffer and commit in between —
    /// that is an initial commit, not a take-down — so dropping the grab for
    /// every caller of this would lose it for a menu that had not yet opened.
    /// The roads that are not a mapping ending go through `release_grab`.
    fn forget_popup(&mut self, key: SurfaceKey) -> bool {
        let mapped = self.popups.remove(&key).is_some();
        if mapped {
            self.grabs.remove(&key);
        }
        mapped
    }

    /// A popup taken down, by a null attach or by its role object going away.
    /// Its pixels go with it: an unmapped popup is not a window that might come
    /// back to the same tile, it is a menu that has been dismissed. Its
    /// SUBMENUS go too — a menu that has gone leaves nothing for a submenu to
    /// hang off, and one left behind would be spending the scene's byte
    /// ceiling on a rectangle no chain can reach.
    pub fn unmap_popup(&mut self, key: SurfaceKey) -> (bool, Vec<SurfaceKey>) {
        let drawn = self.forget_popup(key);
        self.discard_pixels(key);
        (drawn, self.drop_popups_of(key))
    }

    /// Every popup hanging off this surface, and theirs in turn, pixels
    /// included. No depth bound, and none needed: each round REMOVES what it
    /// finds, so the map strictly shrinks and even a cycle runs out.
    ///
    /// They are RETURNED because the scene is not the only ledger these pixels
    /// are on. A caller keeping a second one has to give back exactly what
    /// went, and the only account of that is the walk that did it: a walk of
    /// the parent edges made anywhere else can answer differently, since by
    /// then the edges it would read are the ones this removed.
    fn drop_popups_of(&mut self, key: SurfaceKey) -> Vec<SurfaceKey> {
        // The dropped list IS the worklist — each menu taken down is then
        // asked for its own submenus — so a cursor over it replaces the
        // separate stack this kept. Termination has two halves: the list
        // grows only by removals from a shrinking map, and the cursor
        // advances every round, so it reaches the end of whatever grew.
        let mut dropped: Vec<SurfaceKey> = Vec::new();
        let mut scanned = 0usize;
        let mut parent = key;
        loop {
            let children: Vec<SurfaceKey> = self
                .popups
                .iter()
                .filter(|(_, placed)| placed.placement.parent == parent)
                .map(|(child, _)| *child)
                .collect();
            for child in children {
                self.forget_popup(child);
                self.discard_pixels(child);
                dropped.push(child);
            }
            let Some(&next) = dropped.get(scanned) else {
                break;
            };
            parent = next;
            scanned = scanned.saturating_add(1);
        }
        dropped
    }

    /// How many grabs the seat is holding a record of, INCLUDING any for
    /// popups that are not on the stack. `topmost_grab` cannot show one of
    /// those, which is exactly why the count is exposed: a departing client's
    /// entry is invisible on screen and its keys can never come back, so what
    /// a stale one costs is a set that grows with every client that ever
    /// opened a menu.
    #[cfg(test)]
    pub(crate) fn grabs_held(&self) -> usize {
        self.grabs.len()
    }

    #[cfg(test)]
    pub(crate) fn popup_placement(&self, key: SurfaceKey) -> Option<PopupPlacement> {
        self.popups.get(&key).map(|placed| placed.placement)
    }

    /// The popups bottom-first, which is placement order. Exposed so a test
    /// can assert that this and the parent chain DISAGREE, since every claim
    /// about dismissal order rests on their being different things.
    #[cfg(test)]
    pub(crate) fn popup_stack(&self) -> Vec<SurfaceKey> {
        self.popups_stacked()
    }

    /// The pixels alone, charged by kind, without saying what they are FOR.
    /// Answers whether the surface is one td had not seen before.
    fn store_surface(&mut self, key: SurfaceKey, surface: Surface) -> Result<bool, String> {
        let is_new = !self.surfaces.contains_key(&key);
        let prior = self
            .surfaces
            .get(&key)
            .map(Surface::charge)
            .unwrap_or_else(BufferCharge::none);
        let retained = self
            .surface_charge
            .checked_sub(prior)
            .ok_or_else(|| "scene charge accounting underflow".to_string())?;
        let next = retained
            .checked_add(surface.charge())
            .ok_or_else(|| "scene charge accounting overflow".to_string())?;
        let ceiling = BufferCeiling {
            host_bytes: self.surface_limit,
            // Leases bound device memory, once per held buffer: a scene
            // total would count a buffer shown on two surfaces twice.
            device_bytes: usize::MAX,
        };
        if !next.fits(ceiling) {
            return Err(scene_ceiling_refusal(next, ceiling));
        }
        let mut surface = surface;
        surface.set_opaque_cover(self.opaque_covers(key, &surface));
        self.surfaces.insert(key, surface);
        self.surface_charge = next;
        Ok(is_new)
    }

    /// Whether `key`'s opaque region covers `surface`'s buffer. Not
    /// measured for a buffer whose format has no alpha, where the answer
    /// changes nothing.
    fn opaque_covers(&self, key: SurfaceKey, surface: &Surface) -> bool {
        self.opaque_regions.get(&key).is_some_and(|region| {
            !surface.format_is_opaque() && region.covers(surface.width(), surface.height())
        })
    }

    /// A commit's new opaque region for `key`, which holds whatever role
    /// the surface plays or none; `None` is the protocol's empty region.
    /// Answers whether a stored buffer's opacity changed.
    pub fn set_opaque_region(
        &mut self,
        key: SurfaceKey,
        region: Option<SharedInputRegion>,
    ) -> bool {
        match region {
            Some(region) => self.opaque_regions.insert(key, region),
            None => self.opaque_regions.remove(&key),
        };
        let Some(covered) = self
            .surfaces
            .get(&key)
            .map(|surface| self.opaque_covers(key, surface))
        else {
            return false;
        };
        let Some(surface) = self.surfaces.get_mut(&key) else {
            return false;
        };
        let before = surface.opacity();
        surface.set_opaque_cover(covered);
        before != surface.opacity()
    }

    /// The `wl_surface` named `key` was destroyed, and its opaque region
    /// with it.
    pub fn forget_opaque_region(&mut self, key: SurfaceKey) {
        self.opaque_regions.remove(&key);
    }

    pub fn set_input_region(&mut self, key: SurfaceKey, region: Option<SharedInputRegion>) -> bool {
        if !self.surfaces.contains_key(&key) {
            return false;
        }
        if let Some(region) = region {
            self.input_regions.insert(key, region);
        } else {
            self.input_regions.remove(&key);
        }
        true
    }

    /// The window's own bounds inside its surface, as a commit applied them —
    /// stored as the client gave them, since resolving one needs the pixels it
    /// is resolved against and those change under it. `None` goes back to the
    /// whole surface, which is the xdg_surface's destroy and nothing else: the
    /// protocol gives a client no way to unset one.
    ///
    /// Accepted for a surface that has NOT committed pixels, unlike an input
    /// region: a toolkit sets its geometry on the commit before its first
    /// buffer, so refusing it there would lose the geometry of every window
    /// that opens the ordinary way. Answers whether the stored rectangle
    /// changed, since a client re-sending the same one owes no repaint.
    pub fn set_window_geometry(
        &mut self,
        key: SurfaceKey,
        geometry: Option<WindowGeometry>,
    ) -> bool {
        let was = self.geometries.get(&key).copied();
        match geometry {
            Some(geometry) => self.geometries.insert(key, geometry),
            None => self.geometries.remove(&key),
        };
        was != geometry
    }

    /// Where this surface's window is inside it. The geometry a client set,
    /// resolved against the pixels it committed; the whole surface when no
    /// geometry is set, which the protocol makes the default and which is
    /// every client that never mentions one.
    ///
    /// A geometry naming NO part of the surface leaves the whole surface
    /// standing rather than cropping to nothing. That is a divergence and a
    /// deliberate one: the alternative reading of an empty intersection is a
    /// window with no pixels, which on screen is a black tile the client
    /// cannot see is its own doing — and the case is reachable without any
    /// client mistake, since the geometry outlives the buffer it was measured
    /// against and a later, smaller buffer can fall outside it.
    fn crop_of(&self, key: SurfaceKey, surface: &Surface) -> Crop {
        let whole = Crop::whole(surface);
        let Some(geometry) = self.geometries.get(&key) else {
            return whole;
        };
        let (Ok(width), Ok(height)) = (
            usize::try_from(geometry.width),
            usize::try_from(geometry.height),
        ) else {
            return whole;
        };
        let (Some((x, width)), Some((y, height))) = (
            clipped_span(geometry.x, width, surface.width()),
            clipped_span(geometry.y, height, surface.height()),
        ) else {
            return whole;
        };
        Crop {
            x,
            y,
            width,
            height,
        }
    }

    /// The toplevel's title, as `xdg_toplevel.set_title` gave it. Accepted for
    /// a surface that has NOT committed yet, unlike an input region: a client
    /// sets its title before its first buffer and need never send it again, so
    /// refusing it there would lose most titles there are. Answers whether the
    /// stored text changed, since a repaint is only owed when it did.
    ///
    /// Its lifetime is the xdg_toplevel OBJECT's, not the mapped pixels': it
    /// survives every unmap and is dropped by `remove`, `forget_title` and
    /// client teardown. An input region can ride `discard_pixels` because the
    /// client re-supplies one on every commit; nothing re-supplies a title.
    pub fn set_title(&mut self, key: SurfaceKey, title: String) -> bool {
        // The string is a client's, so it is bounded here rather than trusted.
        // It outlives the request in a map that lives as long as the client,
        // and nothing downstream would ever shorten it.
        let title = match title.char_indices().nth(MAX_TITLE_CHARS) {
            Some((offset, _)) => title.get(..offset).unwrap_or_default().to_string(),
            None => title,
        };
        // An EMPTY title is no title rather than a title that is blank, so
        // whatever draws one has a single absent case to answer rather than
        // two that look the same on screen.
        if title.is_empty() {
            return self.titles.remove(&key).is_some();
        }
        if self.titles.get(&key) == Some(&title) {
            return false;
        }
        self.titles.insert(key, title);
        true
    }

    /// Drop a title because its ROLE OBJECT went, which is the one teardown
    /// `remove` does not cover: destroying an xdg_toplevel leaves its
    /// wl_surface alive, and a toplevel created on that surface next would
    /// otherwise inherit the dead one's name until it set its own.
    pub fn forget_title(&mut self, key: SurfaceKey) -> bool {
        // The app id goes with it. Both are the role object's, and a toplevel
        // created next on the same wl_surface would otherwise inherit the dead
        // one's name — the exact confusion `forget_title` exists to prevent,
        // and worse for a field a caller ADDRESSES windows by.
        //
        // So the answer is "something was forgotten", not "a title was". A
        // client may set an app id and no title, which is ordinary, and
        // answering `false` there would call a real teardown a no-op.
        let had_app_id = self.app_ids.remove(&key).is_some();
        // The handle goes with them. A toplevel created next on the same
        // `wl_surface` is a different window, and inheriting the name would
        // be the recycled-object-id confusion handles exist to end, one level
        // up.
        let had_handle = self.handles.remove(&key).is_some();
        self.titles.remove(&key).is_some() || had_app_id || had_handle
    }

    /// The toplevel's app id, as `xdg_toplevel.set_app_id` gave it, bounded
    /// and stored on `set_title`'s terms. Empty is absent, so a reader has one
    /// absent case rather than two that look alike.
    pub fn set_app_id(&mut self, key: SurfaceKey, app_id: &str) -> bool {
        let app_id = match app_id.char_indices().nth(MAX_TITLE_CHARS) {
            Some((offset, _)) => app_id.get(..offset).unwrap_or_default(),
            None => app_id,
        };
        if app_id.is_empty() {
            return self.app_ids.remove(&key).is_some();
        }
        if self.app_ids.get(&key).map(String::as_str) == Some(app_id) {
            return false;
        }
        self.app_ids.insert(key, app_id.to_string());
        true
    }

    /// Wind the counter FORWARD, so a test can reach its end without minting
    /// its way there. Forward only, and clamped rather than checked: a test
    /// that wound it back would reissue handles from inside the type that
    /// promises never to, and nothing downstream could tell that apart from a
    /// real defect.
    #[cfg(test)]
    pub fn set_next_handle(&mut self, next: u64) {
        self.next_handle = next.max(self.next_handle);
    }

    /// This window's handle, if it has taken pixels at least once.
    pub fn handle(&self, key: SurfaceKey) -> Option<u64> {
        self.handles.get(&key).copied()
    }

    /// The window a handle names, if it still names one.
    ///
    /// Linear over the windows that HAVE handles, which is more than the ones
    /// on screen: an unmap keeps a handle, so this scans every live surface
    /// that has ever committed. That is bounded by `MAX_OBJECTS` per client
    /// times the connected clients, and it runs under the lock the report walk
    /// already runs its own linear pass under; a second map keyed the other
    /// way would be a second thing to keep in step for no gain at that size.
    pub fn key_for_handle(&self, handle: u64) -> Option<SurfaceKey> {
        self.handles
            .iter()
            .find_map(|(key, candidate)| (*candidate == handle).then_some(*key))
    }

    pub fn app_id(&self, key: SurfaceKey) -> Option<&str> {
        self.app_ids.get(&key).map(String::as_str)
    }

    /// A mapped toplevel whose own app id is `app_id`, the first by key:
    /// what the launcher activates for a table application. Any client
    /// may claim an app id, so this is a window to raise, not a proof.
    pub fn mapped_with_app_id(&self, app_id: &str) -> Option<SurfaceKey> {
        self.mapped_app_ids()
            .find(|(_, id)| *id == app_id)
            .map(|(key, _)| key)
    }

    pub(crate) fn mapped_app_ids(&self) -> impl Iterator<Item = (SurfaceKey, &str)> {
        self.app_ids
            .iter()
            .filter(|(key, _)| self.is_mapped(**key))
            .map(|(key, id)| (*key, id.as_str()))
    }

    /// Test-only, for `title`'s reason: what a geometry DOES is read inside
    /// this type, by the two functions that draw and aim through it.
    #[cfg(test)]
    pub fn window_geometry(&self, key: SurfaceKey) -> Option<WindowGeometry> {
        self.geometries.get(&key).copied()
    }

    /// The client's own title. The renderer reads the map directly, inside
    /// this type; this is for the CONTROL report, which names a window by
    /// what the person looking at the screen would call it.
    pub fn title(&self, key: SurfaceKey) -> Option<&str> {
        self.titles.get(&key).map(String::as_str)
    }

    /// Whether the surface has pixels, which is what decides whether a band is
    /// drawn for it at all. The caller is the repaint decision on a rename: a
    /// title on a surface that has never committed is on no screen yet.
    pub fn is_mapped(&self, key: SurfaceKey) -> bool {
        self.surfaces.contains_key(&key)
    }

    fn take_pixels(&mut self, key: SurfaceKey) -> Option<Surface> {
        self.input_regions.remove(&key);
        if let Some(surface) = self.surfaces.remove(&key) {
            self.surface_charge = self.surface_charge.saturating_sub(surface.charge());
            return Some(surface);
        }
        None
    }

    fn discard_pixels(&mut self, key: SurfaceKey) -> bool {
        self.take_pixels(key).is_some()
    }

    pub fn unmap(&mut self, key: SurfaceKey) -> (bool, Vec<SurfaceKey>) {
        let layout_changed = self.layout.contains(key)
            || (self.portal_dialogs.contains(&key) && self.is_mapped(key));
        self.forget_popup(key);
        let dropped = self.drop_popups_of(key);
        self.discard_pixels(key);
        self.layout.unmap(key);
        // A block is drawn over the arrangement rather than replacing it, so
        // one dropped here owes a repaint and nothing else. Every caller
        // repaints unconditionally, which is why this reports the LAYOUT alone
        // — saying otherwise would ask for a round of configures for pixels no
        // client was ever told about.
        self.clear_hint();
        (layout_changed, dropped)
    }

    pub fn remove(&mut self, key: SurfaceKey) -> (bool, Vec<SurfaceKey>) {
        let layout_changed = self.layout.contains(key)
            || (self.portal_dialogs.contains(&key) && self.is_mapped(key));
        self.forget_portal_dialog(key);
        self.remove_subsurface(key);
        self.subsurface_stacks.remove(&key);
        self.discard_pixels(key);
        self.geometries.remove(&key);
        // The SURFACE is gone, so the grab goes whether or not this popup was
        // ever mapped: the id is reusable once `delete_id` has been sent.
        self.release_grab(key);
        self.forget_popup(key);
        // Every popup this surface was the PARENT of goes too, and their
        // submenus with them. A menu whose window has gone is a rectangle
        // floating over whatever tile the layout gives that space to next.
        // Who they were is the caller's to act on — it is what tells their
        // clients they were dismissed — which is why they are returned rather
        // than merely dropped.
        let dropped = self.drop_popups_of(key);
        self.titles.remove(&key);
        self.app_ids.remove(&key);
        self.handles.remove(&key);
        self.layout.forget(key);
        self.clear_hint();
        self.forget_cursor_surface(key);
        (layout_changed, dropped)
    }

    /// Destroying a surface takes its pixels with it wherever td holds them —
    /// for a tile that is `discard_pixels` above, and for a cursor it is
    /// this. A client that destroyed the surface it was pointing with has
    /// said nothing about what to point with instead, so td's own cross is
    /// what is left rather than a copy of an image that no longer exists.
    fn forget_cursor_surface(&mut self, key: SurfaceKey) -> bool {
        let was = self.cursor_paint();
        self.forget_cursor_image(key);
        if self.drawn_cursor_key() == Some(key) {
            self.cursor = None;
        }
        was != self.cursor_paint()
    }

    pub fn remove_client(&mut self, client: u64) -> bool {
        let layout_changed = self.surfaces.keys().any(|key| key.client == client);
        let mut removed = self
            .surfaces
            .iter()
            .filter(|(key, _)| key.client == client)
            .fold(BufferCharge::none(), |total, (_, surface)| {
                total.saturating_add(surface.charge())
            });
        self.surfaces.retain(|key, _| key.client != client);
        self.inactive_surface_charges.retain(|key, charge| {
            if key.client == client {
                removed = removed.saturating_add(*charge);
                return false;
            }
            true
        });
        self.input_regions.retain(|key, _| key.client != client);
        self.opaque_regions.retain(|key, _| key.client != client);
        self.geometries.retain(|key, _| key.client != client);
        self.popups.retain(|key, _| key.client != client);
        self.subsurfaces
            .retain(|key, placed| key.client != client && placed.parent.client != client);
        self.subsurface_stacks.retain(|key, stack| {
            if key.client == client {
                return false;
            }
            stack.retain(|entry| entry.is_none_or(|key| key.client != client));
            true
        });
        self.grabs.retain(|key| key.client != client);
        self.portal_dialogs.retain(|key| key.client != client);
        self.portal_dialog_order.retain(|key| key.client != client);
        self.titles.retain(|key, _| key.client != client);
        self.app_ids.retain(|key, _| key.client != client);
        self.handles.retain(|key, _| key.client != client);
        self.surface_charge = self.surface_charge.saturating_sub(removed);
        // Cursor surfaces are not in `surfaces`, so the sweep above misses
        // them: a departing client's retained cursor pixels would be held
        // for the life of the compositor with nothing left to name them.
        let mut cursors = BufferCharge::none();
        self.cursor_images.retain(|key, image| {
            if key.client == client {
                cursors = cursors.saturating_add(image.charge());
                return false;
            }
            true
        });
        self.cursor_charge = self.cursor_charge.saturating_sub(cursors);
        self.cursor_generation = self.cursor_generation.wrapping_add(1);
        if self
            .cursor
            .as_ref()
            .is_some_and(|(owner, _)| *owner == client)
        {
            self.cursor = None;
        }
        self.layout.unmap_client(client);
        self.clear_hint();
        layout_changed
    }

    pub fn command(&mut self, command: Command) {
        self.layout.apply(command);
        self.hint = None;
    }

    /// A client's fullscreen request for its own window; see
    /// `Layout::set_client_fullscreen`. Answers whether anything changed.
    pub fn set_client_fullscreen(&mut self, key: SurfaceKey, wanted: bool) -> bool {
        let changed = self.layout.set_client_fullscreen(key, wanted);
        if changed {
            self.hint = None;
        }
        changed
    }

    /// Which workspace a window is on, and whether it is one the arrangement
    /// can act on at all. Both for the control channel, which is the only
    /// caller that names a window it did not just receive an event about.
    pub fn workspace_of(&self, key: SurfaceKey) -> Option<u8> {
        self.layout.workspace_of(key)
    }

    pub fn is_arranged(&self, key: SurfaceKey) -> bool {
        self.layout.is_arranged(key)
    }

    /// Whether this window is OUTSIDE the tiling tree while still on screen.
    ///
    /// A portal dialog is the only one: `Layout::float` unmaps it from its
    /// workspace and keeps its home, so it is drawn and reported but is not a
    /// leaf anything can tile. Asked so the report can say so, rather than
    /// leaving a caller to discover it by being refused.
    ///
    /// STILL ON SCREEN is half the question. `unmap` leaves portal membership
    /// alone, so a dismissed dialog stays in the set — and answering from
    /// membership alone told a caller that a window absent from the report was
    /// floating, when the truth is that it is gone.
    pub fn is_floating(&self, key: SurfaceKey) -> bool {
        self.portal_dialogs.contains(&key) && self.is_mapped(key)
    }

    /// Send a NAMED window to a workspace, which is the strip drop's move
    /// reached by a caller that has no pointer.
    pub fn send_key_to_workspace(&mut self, key: SurfaceKey, number: u8) -> bool {
        self.layout.move_key_to_workspace(key, number)
    }

    pub fn focus_key(&mut self, key: SurfaceKey) -> bool {
        self.layout.focus_key(key)
    }

    pub fn activate_key(&mut self, key: SurfaceKey) -> Option<bool> {
        self.layout.activate_key(key)
    }

    /// Refuses to open the launcher over the screenshot card, as the sheet
    /// refuses to rise over the launcher: one overlay at a time.
    /// Opening it takes down the open-with card, as every other overlay
    /// does: the card is the one that never rises over another.
    pub fn launcher(&mut self, action: LauncherAction) -> Option<LaunchRequest> {
        if action == LauncherAction::Open && self.screenshot.visible() {
            return None;
        }
        if action == LauncherAction::Open {
            self.open_with = None;
        }
        self.launcher.apply(action)
    }

    pub(crate) fn sandbox_listing(&self) -> Option<crate::authority::SandboxListing> {
        self.launcher.sandbox_listing()
    }

    pub(crate) fn refresh_sandboxes(&mut self) -> bool {
        self.launcher.refresh_sandboxes()
    }

    pub fn launcher_visible(&self) -> bool {
        self.launcher.visible()
    }

    /// Set the sheet's one bit outright rather than by an action, so a
    /// restore cannot be about a DIRECTION. Refuses to raise it behind the
    /// launcher, which is where "the two are never both up" now lives —
    /// before, that held only because nothing happened to call it.
    pub fn set_help(&mut self, visible: bool) -> bool {
        if visible {
            self.open_with = None;
        }
        self.help
            .set(visible && !self.launcher.visible() && !self.screenshot.visible());
        self.help.visible()
    }

    /// Put the screenshot card up holding `capture`. Refused behind any
    /// other overlay or a private screen, so the card is never up beside
    /// one and a capture never outlives a lock.
    pub(crate) fn open_chooser(
        &mut self,
        capture: crate::screenshot::Capture,
        saves: bool,
    ) -> bool {
        self.open_with = None;
        if self.modal() {
            return false;
        }
        self.screenshot.open(capture, saves);
        true
    }

    /// Put the open-with card up. Refused behind any other overlay or a
    /// private screen: the card rises over none of them.
    pub(crate) fn open_open_with(&mut self, card: crate::open_with::Card) -> bool {
        if self.modal() {
            return false;
        }
        self.open_with = Some(card);
        true
    }

    /// Take the card down; whether it was up.
    pub(crate) fn close_open_with(&mut self) -> bool {
        self.open_with.take().is_some()
    }

    pub(crate) fn open_with_visible(&self) -> bool {
        self.open_with.is_some()
    }

    pub(crate) fn open_with_row(&self, index: usize) -> Option<&'static str> {
        self.open_with.as_ref()?.row(index)
    }

    /// What the control report says of the card at `now`, if it is up.
    pub(crate) fn open_with_report(
        &self,
        now: std::time::Instant,
    ) -> Option<crate::control::OpenWithReport> {
        let card = self.open_with.as_ref()?;
        Some(crate::control::OpenWithReport {
            rows: card.rows(),
            settled: card.takes_input(now),
        })
    }

    pub(crate) fn open_with_shown(&self) -> Option<std::time::Instant> {
        self.open_with.as_ref().map(crate::open_with::Card::shown)
    }

    /// What a key press asks of the card.
    pub(crate) fn open_with_key(
        &mut self,
        code: u16,
        now: std::time::Instant,
    ) -> Option<crate::open_with::Answer> {
        self.open_with.as_mut()?.key(code, now)
    }

    /// What a press asks of the card, where the pointer is: a left press
    /// may answer; any other button only keeps it from settling.
    pub(crate) fn open_with_press(
        &mut self,
        left: bool,
        width: usize,
        height: usize,
        now: std::time::Instant,
    ) -> Option<crate::open_with::Answer> {
        let (x, y) = self.pointer_at_usize()?;
        let card = self.open_with.as_mut()?;
        if !left {
            card.touch(now);
            return None;
        }
        card.press_at(x, y, width, height, now)
    }

    /// The card's capture, closing it.
    pub(crate) fn take_chooser(&mut self) -> Option<crate::screenshot::Capture> {
        self.screenshot.take()
    }

    pub(crate) fn chooser_visible(&self) -> bool {
        self.screenshot.visible()
    }

    pub(crate) fn chooser_saves(&self) -> bool {
        self.screenshot.saves()
    }

    #[cfg(test)]
    pub(crate) fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Show `notice` on the bar in place of the status line, or the line
    /// again; whether that changed.
    pub(crate) fn set_notice(&mut self, notice: Option<String>) -> bool {
        let changed = self.notice != notice;
        self.notice = notice;
        self.notice_audio = false;
        changed
    }

    /// Show a volume key's outcome in the status line's place. Unlike any
    /// other notice it keeps the audio field live, so a run of notches
    /// over the field is not ended by the first one's answer.
    pub(crate) fn set_audio_notice(&mut self, notice: String) {
        self.notice = Some(notice);
        self.notice_audio = true;
    }

    #[cfg(test)]
    pub(crate) fn launch(&self) -> Option<&str> {
        self.launch.as_deref()
    }

    /// Show a pending launch's state on the bar, or none; whether that
    /// changed.
    pub(crate) fn set_launch(&mut self, launch: Option<String>) -> bool {
        let changed = self.launch != launch;
        self.launch = launch;
        changed
    }

    pub fn help_visible(&self) -> bool {
        self.help.visible()
    }

    /// Whether the sheet lists `Super+l`: the paired profile binds it.
    pub(crate) fn list_lock_binding(&mut self, locks: bool) {
        self.help.list_lock(locks);
    }

    /// Either overlay is modal: it owns the keyboard, withdraws pointer
    /// hover, and must not be clicked through to the tiles it covers.
    pub fn modal(&self) -> bool {
        self.private_screen()
            || self.launcher.visible()
            || self.help.visible()
            || self.screenshot.visible()
            || self.open_with.is_some()
    }

    pub fn launcher_checkpoint(&self) -> Launcher {
        self.launcher.clone()
    }

    pub fn restore_launcher(&mut self, launcher: Launcher) {
        self.launcher = launcher;
    }

    pub fn views(&self, width: usize, height: usize) -> Vec<ViewLayout> {
        let mut views = self
            .layout
            .views(width, self.tiled_height(height), GAP, TITLE_HEIGHT);
        for view in &mut views {
            view.rect.y = view.rect.y.saturating_add(BAR_HEIGHT);
        }
        let modal = self.portal_modal();
        if modal.is_some() {
            for view in &mut views {
                view.activated = false;
            }
        }
        for key in &self.portal_dialog_order {
            if !self.is_mapped(*key) {
                continue;
            }
            let placement = self.portal_dialog_placement(*key, width, height);
            views.push(ViewLayout {
                key: *key,
                rect: placement.rect,
                visible: modal == Some(*key),
                activated: modal == Some(*key),
                fullscreen: false,
            });
        }
        views
    }

    /// The newest mapped portal dialog belonging to the active workspace.
    /// Older dialogs remain configured but hidden until the one above them is
    /// dismissed, which gives the scene one modal input owner at a time.
    pub fn portal_modal(&self) -> Option<SurfaceKey> {
        let active = self.layout.active_workspace();
        self.portal_dialog_order
            .iter()
            .rev()
            .copied()
            .find(|key| self.is_mapped(*key) && self.layout.workspace_of(*key) == Some(active))
    }

    /// Whether an input surface belongs to the dialog that currently owns
    /// the portal modal layer. Subsurfaces and the dialog's popup tree belong
    /// to it; an older dialog or an application surface does not.
    pub fn portal_modal_owns_surface(&self, key: SurfaceKey) -> bool {
        let Some(modal) = self.portal_modal() else {
            return false;
        };
        self.subsurface_root(key)
            .and_then(|root| self.popup_root(root))
            == Some(modal)
    }

    fn portal_dialog_placement(&self, key: SurfaceKey, width: usize, height: usize) -> Placement {
        let usable_height = height.saturating_sub(BAR_HEIGHT);
        let frame_width = width.saturating_mul(3) / 4;
        let frame_height = usable_height.saturating_mul(3) / 4;
        let band_height = TITLE_HEIGHT.min(frame_height);
        let frame_x = width.saturating_sub(frame_width) / 2;
        let frame_y = BAR_HEIGHT.saturating_add(usable_height.saturating_sub(frame_height) / 2);
        Placement {
            key,
            rect: Rect {
                x: frame_x,
                y: frame_y.saturating_add(band_height),
                width: frame_width,
                height: frame_height.saturating_sub(band_height),
            },
            band: Rect {
                x: frame_x,
                y: frame_y,
                width: frame_width,
                height: band_height,
            },
            focused: true,
            run: None,
            presented: Presentation::Split,
            visible: true,
        }
    }

    /// The output minus the status bar. EVERY consumer of tiling geometry
    /// goes through this and `tiled_placements` — the renderer, the layout
    /// published to clients, and the pointer hit test — because two of them
    /// disagreeing is a click that lands on a different tile than the one
    /// under the cursor, with nothing on screen to say so.
    fn tiled_height(&self, height: usize) -> usize {
        height.saturating_sub(BAR_HEIGHT)
    }

    /// Every tile on screen, the bar's height already added. There is one
    /// arrangement to ask about since a drag draws a block instead of
    /// re-flowing, so this takes no tree: it used to, for a second geometry
    /// that no longer exists.
    pub(crate) fn tiled_placements(&self, width: usize, height: usize) -> Vec<Placement> {
        let mut placements =
            self.layout
                .placements(width, self.tiled_height(height), GAP, TITLE_HEIGHT);
        for placement in &mut placements {
            placement.rect.y = placement.rect.y.saturating_add(BAR_HEIGHT);
            placement.band.y = placement.band.y.saturating_add(BAR_HEIGHT);
        }
        if let Some(modal) = self.portal_modal() {
            for placement in &mut placements {
                placement.focused = false;
            }
            placements.push(self.portal_dialog_placement(modal, width, height));
        }
        placements
    }

    /// The line the bar paints. Owned here so the sampler thread hands over
    /// text and nothing in the render path reads a clock or a file. Answers
    /// the text it REPLACED when the line changed, so a caller whose paint
    /// fails can put it back: otherwise the scene holds a line the screen
    /// never showed, and the next identical sample repaints nothing.
    pub fn set_status(&mut self, status: bar::Status) -> Option<bar::Status> {
        if self.status == status {
            return None;
        }
        Some(std::mem::replace(&mut self.status, status))
    }

    pub fn focused(&self) -> Option<SurfaceKey> {
        self.layout.focused()
    }

    #[cfg(test)]
    pub fn surface_size(&self, key: SurfaceKey) -> Option<(usize, usize)> {
        self.surfaces
            .get(&key)
            .map(|surface| (surface.width(), surface.height()))
    }

    /// Answers whether the pointer actually MOVED, which a nonzero delta does
    /// not settle: a delta pointing off the edge of the output is clamped
    /// away, leaving a report that asked to move and did not.
    pub fn move_pointer(&mut self, dx: i32, dy: i32, width: usize, height: usize) -> bool {
        let max_x = i32::try_from(width.saturating_sub(1)).unwrap_or(i32::MAX);
        let max_y = i32::try_from(height.saturating_sub(1)).unwrap_or(i32::MAX);
        let was = (self.pointer_x, self.pointer_y);
        self.pointer_x = self.pointer_x.saturating_add(dx).clamp(0, max_x);
        self.pointer_y = self.pointer_y.saturating_add(dy).clamp(0, max_y);
        was != (self.pointer_x, self.pointer_y)
    }

    /// Put the pointer where an ABSOLUTE device says it is. BOTH coordinates,
    /// always: a device that named only one axis this frame is still somewhere
    /// on the other, and the reader carries that position rather than leaving
    /// the cursor's — which after a relative device moved it is nowhere the
    /// absolute one is pointing.
    ///
    /// Answers whether the pointer moved, as `move_pointer` does and for a
    /// sharper reason: an absolute device re-sends the position it already has
    /// far more readily than a relative one sends a zero delta, and every one
    /// of those would otherwise cost a paint and re-answer focus.
    pub fn place_pointer(&mut self, x: Fraction, y: Fraction, width: usize, height: usize) -> bool {
        let was = (self.pointer_x, self.pointer_y);
        self.pointer_x = across(x, width);
        self.pointer_y = across(y, height);
        was != (self.pointer_x, self.pointer_y)
    }

    #[cfg(test)]
    pub fn pointer_target(&self, width: usize, height: usize) -> Option<SurfacePoint> {
        let placements = self.tiled_placements(width, height);
        self.pointer_target_from(&placements)
    }

    pub(crate) fn pointer_at(&self) -> (i32, i32) {
        (self.pointer_x, self.pointer_y)
    }

    /// Everything the control report says about the arrangement, built here
    /// because this is where the layout and the titles both live. Computed
    /// from the tree rather than read off the runtime's published map: that
    /// one is refreshed by a settle, and an answer is worth more when it
    /// cannot be a frame behind the question that asked it.
    pub(crate) fn control_snapshot(&self, width: usize, height: usize) -> ControlSnapshot {
        let windows = self
            .views(width, height)
            .into_iter()
            .filter_map(|view| {
                // A view whose leaf the layout does not place is a window that
                // left the tree between the walk and this line, which cannot
                // happen inside one borrow — and a made-up number would be
                // worse than the window going unreported.
                let workspace = self.layout.workspace_of(view.key)?;
                // Same argument as the workspace above: a mapped toplevel has
                // been through `commit_parented` and so has a handle, and
                // inventing one would name a window nothing can resolve.
                let handle = self.handle(view.key)?;
                Some(ControlWindow {
                    handle,
                    key: view.key,
                    workspace,
                    rect: view.rect,
                    visible: view.visible,
                    focused: view.activated,
                    // The layout's own answer, not the renderer's gated one:
                    // `view.fullscreen` is false for every window on a
                    // workspace nobody is looking at, which would report a
                    // hidden fullscreen window as an ordinary tile whose
                    // rectangle overlaps its neighbours' with nothing saying
                    // why.
                    fullscreen: self.layout.is_fullscreen(view.key),
                    floating: self.portal_dialogs.contains(&view.key),
                    // Filled by `Runtime::control_snapshot`: the scene holds
                    // the arrangement and the runtime holds the relationships.
                    parent: None,
                    app_id: self.app_id(view.key).map(str::to_string),
                    title: self.title(view.key).map(str::to_string),
                })
            })
            .collect();
        ControlSnapshot {
            width,
            height,
            active_workspace: self.layout.active_workspace(),
            occupied: self.workspace_records().0,
            windows,
            open_with: None,
        }
    }

    pub(crate) fn layout(&self) -> &Layout {
        &self.layout
    }

    pub(crate) fn spare_for_columns(&self) -> Option<u8> {
        self.workspace_records().1
    }

    pub(crate) fn arrange_grid(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        keys: &[SurfaceKey],
        destination: u8,
        columns: &[u8],
    ) -> bool {
        if destination != self.layout.active_workspace()
            && self.workspace_records().0.contains(&destination)
        {
            return false;
        }
        self.layout
            .arrange_grid(admission, keys, destination, columns)
    }

    pub(crate) fn arrange_columns(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        keys: &[SurfaceKey],
        destination: u8,
    ) -> bool {
        self.layout.arrange_columns(admission, keys, destination)
    }

    /// Open a window BELOW another, which is the drop an operator makes on a
    /// bottom edge. Test-only, and it exists because a new window now JOINS
    /// the container it opens in: there is no mode to set beforehand, so a
    /// test that wants a column says so at the moment it makes one.
    #[cfg(test)]
    pub(crate) fn drop_below(&mut self, moved: SurfaceKey, over: SurfaceKey) -> bool {
        self.layout.drop_onto(
            moved,
            over,
            DropKind::Beside {
                axis: Axis::Vertical,
                before: false,
            },
        )
    }

    /// Work out where a release would land the dragged window and hold the
    /// block that says so. The arrangement does NOT move while a drag is in
    /// flight: an operator aiming at a tile that slid out from under the
    /// pointer as they approached it could not hit anything, which is what a
    /// live re-flow did. The screen stays put and the answer is drawn ON it.
    ///
    /// Read off the SCREEN geometry, which is now the only geometry there is.
    /// The aim used to be computed against the layout with the dragged window
    /// taken out, and that existed solely so the picture could not push its own
    /// target away; with nothing re-flowing, aiming at what the operator can
    /// see is both simpler and what they mean.
    ///
    /// A press alone must not move the window; that is the CALLER's threshold
    /// from the press point, not a region here. Answers whether the BLOCK
    /// moved, so a pointer crossing no boundary costs no repaint.
    pub fn aim_drop(&mut self, dragged: SurfaceKey, width: usize, height: usize) -> bool {
        let hint = self.drop_hint(dragged, width, height);
        let changed = self.hint != hint;
        self.hint = hint;
        changed
    }

    fn drop_hint(&self, dragged: SurfaceKey, width: usize, height: usize) -> Option<DropHint> {
        // The bar's rows are the strip's ALONE: on them a release is a
        // workspace or a cancelled drag, and never the tiles. Nothing is laid
        // out under the bar — `tiled_placements` offsets every rect and band
        // past it — so falling through would reach nothing anyway; asking here
        // is what keeps that a property of this function rather than of a
        // distant offset, and it keeps the strip's own walk off the path every
        // ordinary tile drag takes, which is a `Vec` per motion frame.
        if usize::try_from(self.pointer_y).is_ok_and(|y| y < BAR_HEIGHT) {
            return self.workspace_hint(dragged);
        }
        let placements = self.tiled_placements(width, height);
        let (placement, kind) = self.drop_target_in(&placements)?;
        // Its own tile lands nothing — a window cannot be moved beside itself
        // — so there is no block to promise one. This is also why no dead zone
        // is needed any more: with the picture static, a window's own tile is
        // its own tile rather than a neighbour's grown into its place.
        let target = placement.key;
        if target == dragged {
            return None;
        }
        let area = hint_area(placement, kind, self.layout.run_direction(target));
        Some(DropHint {
            destination: DropDestination::Tile { target, kind },
            area,
        })
    }

    /// A drop on the workspace strip, if that is where the pointer is.
    ///
    /// The workspace the window is ALREADY on lands nothing, for the reason its
    /// own tile does: there is no move to promise, so no block goes up and the
    /// release is a cancelled drag rather than a repaint that changed nothing.
    fn workspace_hint(&self, dragged: SurfaceKey) -> Option<DropHint> {
        let x = usize::try_from(self.pointer_x).ok()?;
        let y = usize::try_from(self.pointer_y).ok()?;
        let desks = self.desks();
        let number = bar::desk_at(&desks, x, y)?;
        if self.layout.workspace_of(dragged) == Some(number) {
            return None;
        }
        let (left, width) = bar::desk_cell(&desks, number)?;
        Some(DropHint {
            destination: DropDestination::Workspace(number),
            area: Rect {
                x: left,
                y: 0,
                width,
                height: BAR_HEIGHT,
            },
        })
    }

    /// The strip the bar is showing, which the hit test and the painting must
    /// agree on. Small enough that recomputing it per pointer frame during a
    /// drag costs nothing worth caching: nine numbers and a `Vec` of them.
    pub(crate) fn desks(&self) -> Vec<u8> {
        let (occupied, spare) = self.workspace_records();
        bar::desks(occupied, self.layout.active_workspace(), spare)
    }

    /// Which workspaces are in use, and the lowest free one. One derivation,
    /// so the strip an operator reads and the report a program reads cannot
    /// disagree about which workspaces exist: a mapped window presented
    /// outside the tiling roots still holds the workspace it came from, and
    /// the two answers would differ for exactly that window otherwise.
    fn workspace_records(&self) -> (Vec<u8>, Option<u8>) {
        self.layout.workspace_bar(
            self.portal_dialogs
                .iter()
                .copied()
                .filter(|key| self.is_mapped(*key)),
        )
    }

    /// The workspace a PRESS on the strip switches to: the cell under the
    /// pointer, and only when it is not the one already active — pressing the
    /// cell an operator is standing on switches nothing, exactly as a drop on
    /// it moves nothing. Only the CELLS answer, as a drop does: the status
    /// line beside them names no workspace, so a press there is a press on the
    /// bar rather than on whichever number was drawn last.
    ///
    /// A press over the bar reaches no client — every tile is offset below it
    /// and a popup takes no clicks there — so this is the compositor's to
    /// answer, the same seam that makes a title band draggable.
    pub fn desk_pressed(&self) -> Option<u8> {
        let (x, y) = self.pointer_at_usize()?;
        // The bar's own rows first, so the press every ordinary click makes on
        // a tile does not walk the strip and allocate for it.
        if y >= BAR_HEIGHT {
            return None;
        }
        let number = bar::desk_at(&self.desks(), x, y)?;
        (number != self.layout.active_workspace()).then_some(number)
    }

    /// Whether a press here is on the launcher's button, the strip's first
    /// cell. Asked of the pointer as `desk_pressed` is, and for the same
    /// reason the compositor's to answer: no client takes a press on the bar.
    pub fn launcher_pressed(&self) -> bool {
        self.pointer_at_usize()
            .is_some_and(|(x, y)| bar::launcher_at(x, y))
    }

    /// Whether the pointer is on the bar's audio field as the line draws
    /// it: not while another notice takes the line's place, but under the
    /// volume's own, which a notch over the field just asked for.
    fn audio_field_under_pointer(&self) -> bool {
        let Some((x, y)) = self.pointer_at_usize() else {
            return false;
        };
        if y >= BAR_HEIGHT || (self.notice.is_some() && !self.notice_audio) {
            return false;
        }
        let Some(span) = self.status.audio.as_ref() else {
            return false;
        };
        bar::audio_at(
            &self.desks(),
            self.launch.as_deref(),
            &self.status.text,
            span,
            x,
            y,
        )
    }

    /// Whether a press here opens the sound panel: on the audio field, and
    /// only with the authority that starts it, as the launcher's SOUND
    /// entry is shown only then.
    pub fn audio_pressed(&self) -> bool {
        self.launcher.authority() && self.audio_field_under_pointer()
    }

    /// The volume step a wheel turned over the audio field asks: louder
    /// pushed away, `vertical` positive. The vertical axis alone: a tilt
    /// sideways is the strip's, as anywhere on the bar. One step for the
    /// report, whatever its detents, as one key press is.
    pub fn audio_scrolled(&self, vertical: i32) -> Option<crate::audio::Key> {
        if vertical == 0 || !self.audio_field_under_pointer() {
            return None;
        }
        Some(if vertical > 0 {
            crate::audio::Key::Up
        } else {
            crate::audio::Key::Down
        })
    }

    /// What a press on the OPEN launcher asks of it, given where the pointer
    /// is: a row activates its entry, anywhere off the card closes it, and
    /// the card's own margins and title ask nothing.
    pub fn launcher_press(&self, width: usize, height: usize) -> Option<LauncherAction> {
        if !self.launcher.visible() {
            return None;
        }
        let (x, y) = self.pointer_at_usize()?;
        self.launcher.press_at(x, y, width, height)
    }

    /// The workspace a WHEEL turned over the bar switches to, `notches` along
    /// from the active one.
    ///
    /// The whole bar answers this and not just the cells, which is where it
    /// parts company with a press: a notch names a DIRECTION rather than a
    /// target, so the status line has an answer for one and not for the other,
    /// and the row an operator flicks the wheel over is the bar rather than a
    /// twenty-pixel cell within it. Which is also why the strip is not what it
    /// walks — `layout::workspace_step` says what it walks instead, and why.
    /// The one exception is the audio field, whose vertical notch steps the
    /// volume (`audio_scrolled`, asked first).
    pub fn desk_scrolled(&self, notches: i32) -> Option<u8> {
        let (_, y) = self.pointer_at_usize()?;
        if y >= BAR_HEIGHT {
            return None;
        }
        layout::workspace_step(self.layout.active_workspace(), notches)
    }

    #[cfg(test)]
    pub fn hint_is_live(&self) -> bool {
        self.hint.is_some()
    }

    #[cfg(test)]
    pub(crate) fn hint_area(&self) -> Option<Rect> {
        self.hint.map(|hint| hint.area)
    }

    /// Apply the drop the block was promising. Computed ONCE, when the block
    /// was drawn, and kept: a release that re-derived it could answer
    /// differently from what the operator was looking at.
    ///
    /// `None` when there was no block; otherwise whether the ARRANGEMENT
    /// moved. Those are two answers rather than one because they buy different
    /// things: a block that came down owes a repaint whatever the drop did,
    /// and only a drop that moved something owes the clients their configures.
    /// Folding them into one bool stranded the block for a drop that landed
    /// where the window already was — the commonest gesture there is — since
    /// the caller then had nothing left to clear and no reason to paint.
    pub fn commit_drop(&mut self, dragged: SurfaceKey) -> Option<bool> {
        let hint = self.hint.take()?;
        Some(match hint.destination {
            DropDestination::Tile { target, kind } => self.layout.drop_onto(dragged, target, kind),
            DropDestination::Workspace(number) => {
                self.layout.move_key_to_workspace(dragged, number)
            }
        })
    }

    /// Whether the block standing NOW names a workspace rather than a tile.
    /// Asked of a release before `commit_drop` takes the hint, because a drop
    /// onto a cell names a workspace as outright as a press on one does and
    /// spends the same report's notch (§1). The destination rather than the
    /// answer `commit_drop` gives: what matters is what the gesture NAMED, and
    /// a drop that moved nothing named it just the same.
    pub fn hint_names_workspace(&self) -> bool {
        matches!(
            self.hint.map(|hint| hint.destination),
            Some(DropDestination::Workspace(_))
        )
    }

    /// Take the block down. Answers whether the screen moves, which it does
    /// whenever one was up — but no client is owed a configure, since the
    /// arrangement underneath never changed.
    pub fn clear_hint(&mut self) -> bool {
        self.hint.take().is_some()
    }

    /// A stack's title bands select a window on press. Hovering its content
    /// still focuses the window the stack is showing.
    pub fn hover_focus_at_pointer(&self, width: usize, height: usize) -> Option<SurfaceKey> {
        self.window_at_pointer(width, height, false)
    }

    /// The window under the pointer, band or client area. `None` over the
    /// status bar, a gap or a border — nowhere that belongs to a window, so
    /// nothing to answer. A stacked-away leaf answers only for its own BAND:
    /// every leaf of a stack shares one content rectangle, so that rectangle
    /// is the SHOWN leaf's and `tile_at`'s `visible` guard is what keeps a
    /// hidden one from claiming it.
    ///
    /// The TILE is the window, not the client's pixels within it: an
    /// undersized buffer or a narrow input region delivers nothing over the
    /// rest of the tile, and this answers there anyway. Same decision the
    /// band already is, and deliberate — a client cannot decline the keyboard
    /// by shrinking, which would leave part of a tile nothing could focus.
    /// The cost is that a press and a hover over such a spot no longer name
    /// the same target.
    fn window_at_pointer(
        &self,
        width: usize,
        height: usize,
        include_stacked_bands: bool,
    ) -> Option<SurfaceKey> {
        let placements = self.tiled_placements(width, height);
        // A pointer over a menu is over the WINDOW that opened it. Answering
        // the tile underneath would hand focus-follows-mouse to whatever the
        // menu overhangs, and a toolkit told its window was deactivated closes
        // the menu — so the menu would shut as the pointer moved onto it.
        if let Some(popup) = self.popup_target_from(&placements) {
            return self.popup_root(self.subsurface_root(popup.key)?);
        }
        if let Some(point) = self.pointer_target_from(&placements) {
            let root = self.subsurface_root(point.key)?;
            if self.portal_modal().is_some() {
                return Some(root);
            }
            if self.layout.contains(root) {
                return Some(root);
            }
        }
        if self.portal_modal().is_some() {
            return None;
        }
        let (x, y) = self.pointer_at_usize()?;
        let placement = placements.get(tile_at(&placements, x, y)?)?;
        if !include_stacked_bands
            && placement.run == Some(Axis::Vertical)
            && contains(placement.band, x, y)
        {
            return None;
        }
        Some(placement.key)
    }

    /// The window an ALT press picks up: the one under the pointer, and only
    /// where a drag of it could reach somewhere. A press that could move
    /// nothing must not be taken from the client — a fullscreen one would
    /// lose every Alt click it has.
    pub fn draggable_at_pointer(&self, width: usize, height: usize) -> Option<SurfaceKey> {
        let key = self.window_at_pointer(width, height, true)?;
        self.layout.can_drag(key).then_some(key)
    }

    fn pointer_at_usize(&self) -> Option<(usize, usize)> {
        Some((
            usize::try_from(self.pointer_x).ok()?,
            usize::try_from(self.pointer_y).ok()?,
        ))
    }

    /// What a bare press on a TITLE BAND lands on: one of the presentation
    /// buttons at its right end, or the band itself, which is the handle a
    /// drag takes. A band reaches no client — the hit test above knows only
    /// client areas — so this is a question only the compositor answers, and
    /// the seam that makes a band draggable without a client seeing it.
    ///
    /// One lookup rather than two, and the ORDER is the answer's shape rather
    /// than a rule the caller has to remember: both gestures open with a press
    /// on the same strip, so a caller that asked about the handle first would
    /// make every button a drag handle that never fires.
    pub fn band_press_at_pointer(&self, width: usize, height: usize) -> Option<BandPress> {
        let placements = self.tiled_placements(width, height);
        let (x, y) = self.pointer_at_usize()?;
        let index = placements
            .iter()
            .position(|placement| contains(placement.band, x, y))?;
        let placement = placements.get(index)?;
        if let Some((rects, _)) = self.band_buttons_of(placement) {
            if let Some(at) = rects.iter().position(|slot| contains(*slot, x, y)) {
                return Some(BandPress::Button(placement.key, *BUTTONS.get(at)?));
            }
        }
        Some(BandPress::Handle(placement.key))
    }

    /// The buttons a band actually carries, with the presentation its container
    /// is already in. `None` where it carries none, which is a band with no
    /// room for them.
    ///
    /// The painter and the hit test both come through here rather than each
    /// asking `band_buttons`: a button drawn where nothing answers is a button
    /// that does nothing when pressed, with nothing on screen to say so.
    ///
    /// The presentation is READ OFF the placement rather than walked out of the
    /// tree, and off the placement's own `presented` rather than derived from
    /// the `run` beside it: the two are the same fact for a leaf in a container
    /// and are not for a leaf its WORKSPACE presents, which is in no run at
    /// all. Asking the layout per band
    /// instead would search the tree once for every window on every repaint,
    /// which is quadratic in a flat row of them, and would be a SECOND reading
    /// of the rule `presented_mut` owns: a band could then mark one container
    /// while its buttons changed another.
    ///
    /// Every window has a presenting container, so there is no case here that
    /// answers nothing: a leaf with no container of its own is presented by its
    /// WORKSPACE, which is what puts these buttons on the very first window
    /// rather than leaving the one band an operator sees first saying least.
    fn band_buttons_of(
        &self,
        placement: &Placement,
    ) -> Option<([Rect; BUTTONS.len()], Presentation)> {
        if self.portal_dialogs.contains(&placement.key) {
            return None;
        }
        Some((band_buttons(placement.band)?, placement.presented))
    }

    /// Where a drop lands: the window under the pointer, and what landing
    /// there means. Read off the screen, which a drag no longer disturbs.
    ///
    /// A tile has FIVE zones. Over the middle the two windows trade places;
    /// over an edge the dragged one lands on that side, in a column for the
    /// top and bottom edges and in a row for the left and right — whatever
    /// the target's own container runs as, since the drop names its axis and
    /// `insert_beside` makes the container it needs. Inside a STACK it does
    /// not: that container presents a list, so `insert_beside` puts the leaf
    /// in the list rather than building a container the stack would not draw.
    ///
    /// A title BAND is the exception and keeps two zones along the run it is
    /// part of. Five will not fit in a strip a line of text tall, and the run
    /// is a list rather than an area: the only thing a drop onto one can
    /// sensibly mean is a position in it.
    #[cfg(test)]
    pub fn drop_target(&self, width: usize, height: usize) -> Option<(SurfaceKey, DropKind)> {
        let placements = self.tiled_placements(width, height);
        self.drop_target_in(&placements)
            .map(|(placement, kind)| (placement.key, kind))
    }

    /// The same over placements already in hand, which is how the aim asks:
    /// it wants the target's own rectangle as well as the kind, and building
    /// the arrangement twice a frame to get them separately is a per-motion
    /// allocation for an answer one pass already has.
    fn drop_target_in<'a>(&self, placements: &'a [Placement]) -> Option<(&'a Placement, DropKind)> {
        let (x, y) = self.pointer_at_usize()?;
        let placement = placements.get(tile_at(placements, x, y)?)?;
        if contains(placement.band, x, y) {
            let band = placement.band;
            let before = match self.layout.run_direction(placement.key) {
                Some(Axis::Horizontal) => x < band.x.saturating_add(band.width / 2),
                Some(Axis::Vertical) | None => y < band.y.saturating_add(band.height / 2),
            };
            return Some((placement, DropKind::InRun { before }));
        }
        Some((placement, zone_of(placement.rect, x, y)))
    }

    /// Where a popup lands on the OUTPUT. Its placement is measured from its
    /// PARENT's window geometry, and that parent may be another popup — a
    /// submenu hangs off the menu that opened it — so the chain is walked back
    /// to the tile it ultimately belongs to. `None` where that tile is not on
    /// screen: a menu whose window is on another workspace or stacked away
    /// behind a sibling is not drawn either.
    ///
    /// The walk is BOUNDED rather than trusted to end. The server should not
    /// be able to hand it a cycle — DESIGN.md §3 sets out the six rules that
    /// between them PIN each parent edge to the popup that was already there
    /// when the edge was made, so a chain only ever runs back through popups
    /// constructed before it — but that is an argument across two modules
    /// which review has had to correct three times, twice for a leg that was
    /// missing outright, and what it protects is a compositor that never
    /// paints again. So the bound stays and draws nothing, rather than
    /// trusting the reasoning.
    fn popup_rect(&self, key: SurfaceKey, placements: &[Placement]) -> Option<ImageRect> {
        let mut chain = Vec::with_capacity(MAX_POPUP_DEPTH);
        let mut at = key;
        let root = loop {
            let Some(placed) = self.popups.get(&at) else {
                break at;
            };
            if chain.len() == MAX_POPUP_DEPTH {
                return None;
            }
            chain.push(placed.placement);
            at = placed.placement.parent;
        };
        let mut rect = None;
        for candidate in placements {
            if candidate.key == root && candidate.visible {
                rect = Some(ImageRect::tile(candidate.rect));
                break;
            }
        }
        let mut rect = rect?;
        // Resolved parent-first, which is what lets each one be CHECKED
        // against what it was placed on.
        for placement in chain.iter().rev() {
            let on = ImageRect {
                x: rect.x.saturating_add(i64::from(placement.x)),
                y: rect.y.saturating_add(i64::from(placement.y)),
                width: usize::try_from(placement.width).ok()?,
                height: usize::try_from(placement.height).ok()?,
            };
            if !abuts(on, rect) {
                return None;
            }
            rect = on;
        }
        Some(rect)
    }

    /// The usable output in `parent`'s coordinates. A parent may itself be a
    /// popup, so use the same bounded chain resolution as paint and hit-test;
    /// an invisible or unplaceable parent has no constraint answer yet.
    pub fn popup_constraint(
        &self,
        parent: SurfaceKey,
        width: usize,
        height: usize,
    ) -> Option<PopupConstraint> {
        let placements = self.tiled_placements(width, height);
        let parent = if self.popups.contains_key(&parent) {
            self.popup_rect(parent, &placements)?
        } else {
            placements
                .iter()
                .find(|placement| placement.key == parent && placement.visible)
                .map(|placement| ImageRect::tile(placement.rect))?
        };
        let usable_height = height.saturating_sub(BAR_HEIGHT);
        Some(PopupConstraint {
            x: i32::try_from(parent.x.saturating_neg()).ok()?,
            y: i32::try_from(i64::try_from(BAR_HEIGHT).ok()?.saturating_sub(parent.y)).ok()?,
            width: i32::try_from(width).ok()?,
            height: i32::try_from(usable_height).ok()?,
        })
    }

    /// The window at the end of a popup's parent chain. Bounded as the walk
    /// above is, and for the same reason.
    fn popup_root(&self, key: SurfaceKey) -> Option<SurfaceKey> {
        let mut at = key;
        for _ in 0..=MAX_POPUP_DEPTH {
            let Some(placed) = self.popups.get(&at) else {
                return Some(at);
            };
            at = placed.placement.parent;
        }
        None
    }

    /// The popups bottom-first. ONE order for both passes: whichever is drawn
    /// last is what a click has to land on, and two orders free to disagree
    /// are a menu you can see and cannot press.
    fn popups_stacked(&self) -> Vec<SurfaceKey> {
        let mut stack: Vec<(u64, SurfaceKey)> = self
            .popups
            .iter()
            .map(|(key, placed)| (placed.order, *key))
            .collect();
        stack.sort_unstable();
        stack.into_iter().map(|(_, key)| key).collect()
    }

    /// A popup under the pointer, topmost first. Popups are asked BEFORE the
    /// tiles: a menu is drawn over the window it belongs to, and a click that
    /// went to the window under it would activate whatever the menu is
    /// covering.
    ///
    /// Topmost is the scene's own stacking order, which is creation order: a
    /// submenu is created after the menu it hangs off and the protocol stacks
    /// it above.
    fn popup_target_from(&self, placements: &[Placement]) -> Option<SurfacePoint> {
        let modal = self.portal_modal();
        // Under the bar here because it is under the bar on screen. The bar is
        // painted after the popups, so a menu reaching into that strip is
        // already invisible there — and one that still answered for it would
        // take clicks over pixels that are td's own. It is the same rule the
        // tiles get for free: `tiled_placements` offsets every rect below the
        // bar, so `tile_at` never answers there either.
        if self.pointer_y < i32::try_from(BAR_HEIGHT).ok()? {
            return None;
        }
        for key in self.popups_stacked().into_iter().rev() {
            if modal.is_some_and(|root| self.popup_root(key) != Some(root)) {
                continue;
            }
            let Some(rect) = self.popup_rect(key, placements) else {
                continue;
            };
            for layer in self.surface_layers(key, rect).into_iter().rev() {
                let Some(point) = inside(layer.rect, layer.crop, self.pointer_x, self.pointer_y)
                else {
                    continue;
                };
                if self
                    .input_regions
                    .get(&layer.key)
                    .is_some_and(|region| !region.contains(point.0, point.1))
                {
                    continue;
                }
                return Some(SurfacePoint {
                    key: layer.key,
                    x: point.0,
                    y: point.1,
                });
            }
        }
        None
    }

    fn pointer_target_from(&self, placements: &[Placement]) -> Option<SurfacePoint> {
        if let Some(popup) = self.popup_target_from(placements) {
            return Some(popup);
        }
        self.tile_point(placements, self.pointer_x, self.pointer_y)
    }

    // A transparent layer or changed input region can redirect a click
    // even when every pixel in the submitted picture stays the same.
    pub(crate) fn pointer_digest(
        &self,
        root: SurfaceKey,
        tile: Rect,
        pixels: &[u8],
        stride: usize,
        generation: impl Fn(SurfaceKey) -> u64,
    ) -> Option<[u8; 32]> {
        let mut hash = crate::sha256::Sha256::new();
        if let Some(mode) = self
            .surface(root)?
            .description
            .as_deref()
            .and_then(|d| d.lines().next())
        {
            hash.update(&mode.len().to_be_bytes());
            hash.update(mode.as_bytes());
        }
        let left = tile.x.checked_mul(4)?;
        let right = tile.x.checked_add(tile.width)?.checked_mul(4)?;
        if right > stride {
            return None;
        }
        for y in tile.y..tile.y.checked_add(tile.height)? {
            let row = stride.checked_mul(y)?;
            hash.update(pixels.get(row.checked_add(left)?..row.checked_add(right)?)?);
        }
        self.visit_surface_layers(root, ImageRect::tile(tile), &mut |layer| {
            let SurfaceLayer { key, rect, crop } = layer;
            hash.update(&key.client.to_be_bytes());
            hash.update(&key.object.to_be_bytes());
            hash.update(&generation(key).to_be_bytes());
            hash.update(&rect.x.to_be_bytes());
            hash.update(&rect.y.to_be_bytes());
            for n in [
                rect.width,
                rect.height,
                crop.x,
                crop.y,
                crop.width,
                crop.height,
            ] {
                hash.update(&n.to_be_bytes());
            }
            let Some(region) = self.input_regions.get(&key) else {
                hash.update(&[0]);
                return;
            };
            hash.update(&[1]);
            hash.update(&region.operations.len().to_be_bytes());
            for op in &region.operations {
                hash.update(&[u8::from(op.add)]);
                for n in [op.x, op.y, op.width, op.height] {
                    hash.update(&n.to_be_bytes());
                }
            }
        });
        Some(hash.finalize())
    }

    /// Hit test without moving the seat. The caller handles popups first.
    pub(crate) fn tile_point(
        &self,
        placements: &[Placement],
        x: i32,
        y: i32,
    ) -> Option<SurfacePoint> {
        let modal = self.portal_modal();
        for placement in placements.iter().rev() {
            if modal.is_some_and(|key| placement.key != key) {
                continue;
            }
            if !placement.visible {
                continue;
            }
            let rect = ImageRect::tile(placement.rect);
            for layer in self.surface_layers(placement.key, rect).into_iter().rev() {
                let Some((local_x, local_y)) = inside(layer.rect, layer.crop, x, y) else {
                    continue;
                };
                if self
                    .input_regions
                    .get(&layer.key)
                    .is_some_and(|region| !region.contains(local_x, local_y))
                {
                    continue;
                }
                return Some(SurfacePoint {
                    key: layer.key,
                    x: local_x,
                    y: local_y,
                });
            }
        }
        None
    }

    #[cfg(test)]
    pub fn pointer_target_for(
        &self,
        key: SurfaceKey,
        width: usize,
        height: usize,
    ) -> Option<SurfacePoint> {
        let placements = self.tiled_placements(width, height);
        self.pointer_target_for_from(key, &placements)
    }

    fn pointer_target_for_from(
        &self,
        key: SurfaceKey,
        placements: &[Placement],
    ) -> Option<SurfacePoint> {
        // A grab that a press established on a POPUP is resolved against the
        // popup, through the rectangle the paint uses. Answering for tiles
        // alone reported the grabbed surface as gone on the very next frame,
        // and `Pointer::reconcile_grab` reads that as the press having nothing
        // left to release against: the menu got a press and never the release
        // a toolkit activates on.
        let root = self.subsurface_root(key)?;
        let rect = match self.popups.contains_key(&root) {
            true => self.popup_rect(root, placements)?,
            false => placements
                .iter()
                .filter(|placement| placement.key == root && placement.visible)
                .map(|placement| ImageRect::tile(placement.rect))
                .next()?,
        };
        let layer = self
            .surface_layers(root, rect)
            .into_iter()
            .find(|layer| layer.key == key)?;
        // Deliberately NOT bounded by that rectangle, for either kind: a grab
        // follows the pointer wherever it goes, and a drag that left the
        // surface still reports to the surface it started on.
        let local = |pointer: i32, origin: i64, crop: usize| -> Option<i32> {
            i32::try_from(
                i64::from(pointer)
                    .saturating_sub(origin)
                    .saturating_add(i64::try_from(crop).ok()?),
            )
            .ok()
        };
        Some(SurfacePoint {
            key,
            x: local(self.pointer_x, layer.rect.x, layer.crop.x)?,
            y: local(self.pointer_y, layer.rect.y, layer.crop.y)?,
        })
    }

    pub fn pointer_targets(
        &self,
        grab: Option<SurfaceKey>,
        width: usize,
        height: usize,
    ) -> (Option<SurfacePoint>, Option<SurfacePoint>) {
        let placements = self.tiled_placements(width, height);
        (
            self.pointer_target_from(&placements),
            grab.and_then(|key| self.pointer_target_for_from(key, &placements)),
        )
    }

    /// The band across the top of one tile. Painted in the BORDER pass, before
    /// any client pixels, for the reason the borders are: a tile's decoration
    /// must not be able to overwrite a neighbour's buffer.
    ///
    /// A window with no title gets a bare band rather than a placeholder. The
    /// band is what says the window is there and is the handle a drag will
    /// take; inventing a name for it would put a word on screen no client
    /// chose.
    pub(crate) fn draw_title(
        &self,
        frame: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
        placement: &Placement,
    ) {
        let band = placement.band;
        if band.width == 0 || band.height == 0 {
            return;
        }
        let rect = (band.x, band.y, band.width, band.height);
        let fill = if placement.focused {
            TITLE_FOCUSED
        } else {
            TITLE_UNFOCUSED
        };
        ui::fill(frame, width, height, stride, rect, fill);
        // Before the name and independently of it: a window that set no title
        // still sits in a container, and its band is the only handle the
        // pointer has on one.
        let buttons = self.band_buttons_of(placement);
        if let Some((rects, current)) = buttons {
            for (slot, wanted) in rects.iter().zip(BUTTONS) {
                let ink = if wanted == current {
                    BUTTON_INK_ON
                } else {
                    BUTTON_INK
                };
                draw_button(frame, width, height, stride, *slot, wanted, ink);
            }
        }
        let Some(title) = self.titles.get(&placement.key) else {
            return;
        };
        // The name is clipped to what the buttons leave, not to the band: a
        // title running under them would read as part of an icon.
        let text_clip = match buttons.as_ref().and_then(|(rects, _)| rects.first()) {
            Some(first) => (band.x, band.y, first.x.saturating_sub(band.x), band.height),
            None => rect,
        };
        self.text.draw(
            frame,
            width,
            height,
            stride,
            (
                band.x.saturating_add(TITLE_TEXT_LEFT),
                band.y.saturating_add(TITLE_TEXT_TOP),
            ),
            title,
            (TITLE_TEXT, fill),
            text_clip,
        );
    }

    pub(crate) fn attention_visible(&self) -> bool {
        self.attention
    }

    pub(crate) fn attention_draining(&self) -> bool {
        self.attention_draining
    }

    /// Whether the output shows only compositor-owned pixels, the
    /// attention screen or the lock surface: no client is rendered there,
    /// and none is focused or given input.
    pub(crate) fn private_screen(&self) -> bool {
        self.attention || self.locked
    }

    pub(crate) fn locked(&self) -> bool {
        self.locked
    }

    /// The lock surface's one entry. Its production callers are the
    /// generation's first paint and the live `Runtime::lock_session`,
    /// which a source pin holds.
    pub(crate) fn lock(&mut self) {
        self.locked = true;
        // A lock after an unlock's success, still draining, shows no
        // `SESSION UNLOCKED` over the relocked session.
        self.attention_unlocked = false;
        self.launcher.apply(LauncherAction::Close);
        self.help.set(false);
        self.screenshot.close();
        self.open_with = None;
    }

    /// The lock surface's rows from now on; whether they changed.
    pub(crate) fn set_lock_rows(&mut self, rows: Vec<String>) -> bool {
        let changed = self.lock_rows != rows;
        self.lock_rows = rows;
        changed
    }

    /// The attention screen's revocation notice from now on; whether it
    /// changed.
    pub(crate) fn set_revocation(&mut self, notice: Option<&'static str>) -> bool {
        let changed = self.revocation != notice;
        self.revocation = notice;
        changed
    }

    /// Leaves the lock surface from the attention lifetime opened on it.
    pub(crate) fn unlock(&mut self) {
        self.attention_unlocked = self.attention && self.locked;
        self.locked = false;
    }

    pub(crate) fn set_attention(&mut self, visible: bool) {
        self.attention_request = None;
        self.attention_field = None;
        self.attention = visible;
        self.attention_draining = false;
        self.attention_unlocked = false;
        // On the lock surface the chord is the unlock itself: no menu.
        if visible && !self.attention_request_attempted {
            self.attention_notice = if self.locked {
                crate::attention::Notice::Pending
            } else {
                crate::attention::Notice::Menu(self.hostnames.current())
            };
        }
        if visible {
            self.launcher.apply(LauncherAction::Close);
            self.help.set(false);
            self.screenshot.close();
            self.open_with = None;
        }
    }

    pub(crate) fn finish_attention_close(&mut self) {
        self.attention_request_attempted = false;
    }

    pub(crate) fn drain_attention(&mut self) {
        self.attention_request = None;
        self.attention_field = None;
        self.attention_draining = true;
    }

    /// The notice the attention screen shows while no prompt is up.
    #[cfg(test)]
    pub(crate) fn attention_shown(&self) -> Option<crate::attention::Notice> {
        (self.attention && self.attention_request.is_none()).then_some(self.attention_notice)
    }

    pub(crate) fn set_attention_notice(&mut self, notice: crate::attention::Notice) {
        self.attention_request = None;
        self.attention_field = None;
        self.attention_notice = notice;
    }

    /// Draws `field` beneath the retained prompt, which stays retained and
    /// is drawn exactly as presented: refused where the prompt leaves no
    /// room for it.
    pub(crate) fn set_attention_field(
        &mut self,
        field: crate::attention::Field,
    ) -> Result<(), String> {
        if !self
            .attention_request
            .as_ref()
            .is_some_and(crate::attention::Prepared::holds_field)
        {
            return Err("the PIN field does not fit beneath its prompt".into());
        }
        self.attention_field = Some(field);
        Ok(())
    }

    /// Back to the prompt alone, which stays retained.
    pub(crate) fn clear_attention_field(&mut self) {
        self.attention_field = None;
    }

    pub(crate) fn attention_field(&self) -> Option<crate::attention::Field> {
        self.attention_field
    }

    #[cfg(test)]
    pub(crate) fn prepare_attention_request(
        &mut self,
        request: crate::authority::consent::Request,
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<(), String> {
        self.prepare_attention_request_with_time(
            &crate::allocation::Alloc::UNLIMITED,
            request,
            width,
            height,
            stride,
            None,
        )
    }

    pub(crate) fn prepare_attention_request_with_time(
        &mut self,
        admission: &crate::allocation::Alloc,
        request: crate::authority::consent::Request,
        width: usize,
        height: usize,
        stride: usize,
        remaining: Option<u64>,
    ) -> Result<(), String> {
        if !self.attention || self.attention_draining {
            return Err("trusted prompt requires active attention".into());
        }
        // A new prompt, or none, replaces a PIN field.
        self.attention_field = None;
        if self.attention_request_attempted {
            // A login step's, an upgrade's or protector management's
            // successor carries device data root admits, so only its shape
            // is checked here; an enrollment's is derived.
            let follows = match self.attention_request() {
                Some(previous) if previous.is_login() => previous.login_successor(&request).is_ok(),
                Some(previous) if previous.upgrade_step().is_some() => {
                    previous.upgrade_successor(&request).is_ok()
                }
                Some(previous) if previous.protector_step().is_some() => {
                    previous.protector_successor(&request).is_ok()
                }
                Some(previous) => previous.following_enrollment_step()?.as_ref() == Some(&request),
                None => false,
            };
            self.attention_request = None;
            if !follows {
                return Err("trusted prompt must follow the exact operation step".into());
            }
        }
        self.attention_request_attempted = true;
        self.attention_request = Some(crate::attention::Prepared::with_time(
            admission, request, width, height, stride, remaining,
        )?);
        Ok(())
    }

    pub(crate) fn discard_attention_request(&mut self) {
        self.attention_request = None;
        self.attention_field = None;
    }

    pub(crate) fn attention_request(&self) -> Option<&crate::authority::consent::Request> {
        self.attention_request
            .as_ref()
            .map(crate::attention::Prepared::request)
    }

    pub(crate) fn render_display(
        &self,
        frame: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<(), String> {
        if self.attention {
            if let Some(request) = &self.attention_request {
                let painted = match self.attention_field {
                    Some(field) => request.paint_field(frame, width, height, stride, field),
                    None => request.paint(frame, width, height, stride),
                };
                return if painted {
                    Ok(())
                } else {
                    Err("trusted prompt raster does not match output target".into())
                };
            }
            crate::attention::paint(
                frame,
                width,
                height,
                stride,
                self.attention_draining,
                self.attention_unlocked,
                self.attention_notice,
                self.revocation,
            );
        } else if self.locked {
            crate::attention::paint_lock(frame, width, height, stride, &self.lock_rows);
        } else {
            self.render(frame, width, height, stride);
        }
        Ok(())
    }

    pub fn render(&self, frame: &mut [u8], width: usize, height: usize, stride: usize) {
        self.render_omitting(frame, width, height, stride, None);
    }

    pub(crate) fn paint_desktop_launcher(
        &self,
        launcher: &Launcher,
        frame: &mut [u8],
        width: usize,
        height: usize,
    ) {
        bar::paint_launcher_button(frame, width, height, width * 4, true);
        launcher.paint(frame, width, height, width * 4, &self.text);
    }

    pub(crate) fn clear_of_popups(&self, placements: &[Placement]) -> bool {
        !self
            .popups
            .keys()
            .any(|key| self.popup_rect(*key, placements).is_some())
    }

    /// Use the same placements as the screenshot, with the focused tile first.
    #[cfg(test)]
    pub(crate) fn agent_context(&self, width: usize, height: usize) -> String {
        self.describe_windows(width, height, String::new())
    }

    pub(crate) fn describe_windows(&self, width: usize, height: usize, mut text: String) -> String {
        let placements = self.tiled_placements(width, height);
        let admission = crate::allocation::Alloc::UNLIMITED;
        let clear = self.clear_of_popups(&placements);
        for tile in placements
            .iter()
            .filter(|p| p.focused)
            .chain(placements.iter().filter(|p| !p.focused))
        {
            let r = tile.rect;
            if !tile.visible || r.width == 0 || r.height == 0 {
                continue;
            }
            let key = tile.key;
            let Some(surface) = self.surfaces.get(&key) else {
                continue;
            };
            let before = text.len();
            let app = self.app_id(key).unwrap_or_default();
            let title = self.title(key).unwrap_or_default();
            if crate::allocation::write_fmt_in(
                &admission,
                &mut text,
                format_args!(
                    "\nWindow x={} y={} width={} height={} focused={} app={:?} title={:?}\n",
                    r.x,
                    r.y,
                    r.width,
                    r.height,
                    tile.focused,
                    app.get(..app.floor_char_boundary(128)).unwrap_or_default(),
                    title
                        .get(..title.floor_char_boundary(256))
                        .unwrap_or_default()
                ),
            )
            .is_err()
            {
                break;
            }
            if text.len() > 20480 {
                text.truncate(before);
                break;
            }
            if let Some(content) = self
                .eligible_description(key, r, surface)
                .filter(|content| clear && text.len() + content.len() <= 20480)
            {
                if crate::allocation::push_str_in(&admission, &mut text, content).is_err() {
                    break;
                }
            }
        }
        text
    }

    pub(crate) fn eligible_description<'a>(
        &self,
        key: SurfaceKey,
        r: crate::layout::Rect,
        surface: &'a Surface,
    ) -> Option<&'a str> {
        let content = surface.description.as_deref()?;
        // A dmabuf may still show the previous buffer's snapshot.
        if surface.width() > r.width
            || surface.height() > r.height
            || surface.is_dmabuf()
            || self.crop_of(key, surface) != Crop::whole(surface)
        {
            return None;
        }
        let mut single = true;
        self.visit_surface_layers(key, ImageRect::tile(r), &mut |layer| {
            single &= layer.key == key
        });
        single.then_some(content)
    }

    /// What a screenshot shows: the ordinary render without the cursor or
    /// any compositor overlay, which are the moment's furniture rather
    /// than the screen's content. Never the private screens, whose pixels
    /// only `render_display` draws.
    pub(crate) fn render_screenshot(
        &self,
        frame: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
    ) {
        self.paint_scene(frame, width, height, stride, None, Furniture::Omitted);
    }

    /// Render the same final scene while withholding one surface's pixels.
    /// The rest of its role and descendants stay in place, so comparing this
    /// image with the ordinary render identifies only that surface's final
    /// visible contribution after clipping, stacking and overlays.
    pub(crate) fn render_omitting(
        &self,
        frame: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
        omitted: Option<SurfaceKey>,
    ) {
        if let Some(view) = &self.viewport {
            let size = view.size;
            view.paint(frame, stride, |pixels| {
                self.paint_scene(
                    pixels,
                    size.width,
                    size.height,
                    size.width * 4,
                    omitted,
                    Furniture::Drawn,
                )
            });
        } else {
            self.paint_scene(frame, width, height, stride, omitted, Furniture::Drawn);
        }
    }

    fn paint_scene(
        &self,
        frame: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
        omitted: Option<SurfaceKey>,
        furniture: Furniture,
    ) {
        let placements = self.tiled_placements(width, height);
        let target = (width, height, stride);
        self.paint_scene_within(frame, target, &placements, omitted, furniture, None, None);
    }

    /// The same base, placement and stacking walk as CPU rendering. Only
    /// ordinary desktops may split at the client and foreground boundaries.
    pub(crate) fn stage_clients(
        &self,
        frame: &mut [u8],
        target: (usize, usize, usize),
        damage: td_gpu::scene::Rect,
        stage: &mut Stage<'_>,
    ) -> Option<Foreground> {
        if !self.clip_allowed() {
            return None;
        }
        let (width, height, _) = target;
        let placements = self.tiled_placements(width, height);
        let area = Rect {
            x: usize::try_from(damage.x).ok()?,
            y: usize::try_from(damage.y).ok()?,
            width: usize::from(damage.width),
            height: usize::from(damage.height),
        };
        let clip = self.clip_area(area, &placements, width, height);
        let ok = self.paint_scene_within(
            frame,
            target,
            &placements,
            None,
            Furniture::Drawn,
            Some(clip),
            Some(stage),
        );
        ok.then(|| Foreground {
            bar: bar_strip(width, height).is_some_and(|part| shares_pixel(clip, part)),
            pointer: self
                .pointer_area(width, height)
                .is_some_and(|part| shares_pixel(clip, part)),
        })
    }

    pub(crate) fn finish_clients(
        &self,
        frame: &mut [u8],
        (width, height, stride): (usize, usize, usize),
        foreground: Foreground,
    ) {
        if foreground.bar {
            self.paint_bar(frame, width, height, stride, Furniture::Drawn);
        }
        if foreground.pointer {
            self.paint_pointer(frame, width, height, stride);
        }
    }

    /// `paint_scene`, or with `clip` only the pixels inside it. A clip
    /// must already hold whole every band, border strip, bar and pointer it
    /// touches (`clip_area`), which are drawn whole; client layers and the
    /// background are cut to it.
    #[allow(clippy::too_many_arguments)]
    fn paint_scene_within(
        &self,
        frame: &mut [u8],
        (width, height, stride): (usize, usize, usize),
        placements: &[Placement],
        omitted: Option<SurfaceKey>,
        furniture: Furniture,
        clip: Option<Rect>,
        mut stage: Option<&mut Stage<'_>>,
    ) -> bool {
        let modal = self.portal_modal();
        let touches = |part: Option<Rect>| match clip {
            None => true,
            Some(clip) => part.is_some_and(|part| shares_pixel(clip, part)),
        };
        let cut = |layer: SurfaceLayer| match clip {
            None => Some(layer),
            Some(clip) => clip_surface_layer(layer, ImageRect::tile(clip)),
        };
        // Only for rows that do not overlap in memory, which every backend's
        // frame satisfies; the skip is then simple to argue.
        let covered = if stride >= width.saturating_mul(4) {
            self.covered_areas(placements, modal, omitted, width, height)
        } else {
            Covered::default()
        };
        let (rows, columns) = match clip {
            Some(clip) => (
                clip.y..clip.y.saturating_add(clip.height),
                clip.x..clip.x.saturating_add(clip.width),
            ),
            None => (0..height, 0..width),
        };
        // `take(height)`: every other painter here clips to the output, and
        // the shadow buffer being exactly that tall is the framebuffer's
        // arithmetic rather than this function's contract. An opaque tile
        // layer later overwrites every byte of what it covers, so the
        // background under it is never seen.
        if let (Some(pass), Some(area)) = (stage.as_mut().filter(|s| s.desktop), clip) {
            // Interior damage on an opaque tile needs no clear.
            if !covered
                .areas
                .iter()
                .take(covered.count)
                .any(|&r| holds(r, area))
                && !(pass.draw)(Paint::Fill(area, BACKGROUND))
            {
                return false;
            }
        } else {
            for (y, row) in frame.chunks_mut(stride).take(height).enumerate() {
                if !rows.contains(&y) {
                    continue;
                }
                let visible = width.saturating_mul(4).min(row.len());
                if let Some(pixels) = row.get_mut(..visible) {
                    covered.fill_uncovered(pixels, y, columns.start..columns.end, BACKGROUND);
                }
            }
        }

        // EVERY band before ANY border, rather than the two per placement.
        // They are separate rectangles that overlap in a stack — the shown
        // leaf's border rides one border up into the run's last band — so
        // interleaving them lets a band drawn later erase a border drawn
        // earlier, and only when the shown leaf is not the last of its run.
        // Same argument one pass down as decoration before client pixels.
        for placement in placements {
            if modal == Some(placement.key) {
                continue;
            }
            if !self.surfaces.contains_key(&placement.key) {
                continue;
            }
            if !touches(output_rect(placement.band, width, height)) {
                continue;
            }
            // Whether or not the client is shown: a leaf stacked away behind a
            // sibling draws nothing else, and its band says it is there.
            if let Some(pass) = stage.as_mut().filter(|s| s.desktop) {
                if !(pass.draw)(Paint::Title(*placement)) {
                    return false;
                }
            } else {
                self.draw_title(frame, width, height, stride, placement);
            }
        }
        // Unfocused frames first: neighbours share the divider between them,
        // and the focused colour has to win it on every side.
        let unfocused = placements.iter().filter(|placement| !placement.focused);
        let focused = placements.iter().filter(|placement| placement.focused);
        for placement in unfocused.chain(focused) {
            if modal == Some(placement.key) {
                continue;
            }
            if !self.surfaces.contains_key(&placement.key) || !placement.visible {
                continue;
            }
            // The FRAME, not the client area: a tile too short to hold both is
            // all band and no client, and guarding on the client alone would
            // drop the one thing left to draw for it.
            let outline = frame_rect(placement);
            if outline.width == 0 || outline.height == 0 {
                continue;
            }
            if clip.is_some() {
                // Only the strips the clip holds, each whole.
                let color = border_color(placement.focused);
                for strip in border_strips(outline, width, height) {
                    if let Some(strip) = strip.filter(|strip| touches(Some(*strip))) {
                        if let Some(pass) = stage.as_mut().filter(|s| s.desktop) {
                            if !(pass.draw)(Paint::Fill(strip, color)) {
                                return false;
                            }
                            continue;
                        }
                        fill_rect(
                            frame,
                            width,
                            height,
                            stride,
                            i64::try_from(strip.x).unwrap_or(i64::MAX),
                            i64::try_from(strip.y).unwrap_or(i64::MAX),
                            strip.width,
                            strip.height,
                            color,
                        );
                    }
                }
                continue;
            }
            let x = i64::try_from(outline.x).unwrap_or(i64::MAX);
            let y = i64::try_from(outline.y).unwrap_or(i64::MAX);
            draw_border(
                frame,
                width,
                height,
                stride,
                x,
                y,
                outline.width,
                outline.height,
                placement.focused,
            );
        }
        let mut client = |layer: SurfaceLayer, surface: &Surface| {
            let Some(stage) = stage.as_deref_mut() else {
                draw_surface(
                    frame, width, height, stride, layer.rect, surface, layer.crop,
                );
                return true;
            };
            let Some(visible) = clip_surface_layer(
                layer,
                ImageRect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                },
            ) else {
                return true;
            };
            (stage.draw)(Paint::Client(ClientRect {
                surface,
                source: (visible.crop.x, visible.crop.y),
                destination: (visible.rect.x as usize, visible.rect.y as usize),
                size: (visible.crop.width, visible.crop.height),
            }))
        };
        for placement in placements {
            if modal == Some(placement.key) {
                continue;
            }
            // The CLIENT area here, where the border pass above wants the
            // frame: a tile too short to hold a band has no client pixels to
            // draw, and `draw_surface` was already a no-op for one.
            if !placement.visible || placement.rect.width == 0 || placement.rect.height == 0 {
                continue;
            }
            for layer in self.surface_layers(placement.key, ImageRect::tile(placement.rect)) {
                if omitted == Some(layer.key) {
                    continue;
                }
                let Some(surface) = self.surfaces.get(&layer.key) else {
                    continue;
                };
                let Some(layer) = cut(layer) else {
                    continue;
                };
                if !client(layer, surface) {
                    return false;
                }
            }
        }
        // Popups go over every window and under everything that is not one.
        // Over, because a menu belongs on top of the window that opened it;
        // under the bar and the overlays, because those are td's own surfaces
        // and a client cannot be allowed to cover them. Bottom of the stack
        // first, so a submenu lands on the menu it hangs off rather than under
        // it.
        for key in self.popups_stacked() {
            if self
                .popup_root(key)
                .is_some_and(|root| self.portal_dialogs.contains(&root))
            {
                continue;
            }
            let Some(rect) = self.popup_rect(key, placements) else {
                continue;
            };
            for layer in self.surface_layers(key, rect) {
                if omitted == Some(layer.key) {
                    continue;
                }
                let Some(surface) = self.surfaces.get(&layer.key) else {
                    continue;
                };
                let Some(layer) = cut(layer) else {
                    continue;
                };
                if !client(layer, surface) {
                    return false;
                }
            }
        }
        if stage.is_some() {
            return true;
        }
        // Over the windows and under everything that is not one: the block
        // says where a release would land, and a bar or an overlay it hid
        // would be a worse lie than the one it answers.
        if let Some(hint) = self.hint {
            if !matches!(hint.destination, DropDestination::Workspace(_)) {
                draw_hint(frame, width, height, stride, hint.area);
            }
        }
        // A portal dialog is a client surface but not an ordinary window
        // layer. Draw its complete frame after application popups so an app
        // cannot cover the broker's UI, then draw only popups rooted in that
        // dialog above it. Lower portal dialogs remain configured and hidden.
        if let Some(modal) = modal {
            if let Some(placement) = placements.iter().find(|placement| placement.key == modal) {
                self.draw_title(frame, width, height, stride, placement);
                let outline = frame_rect(placement);
                if outline.width != 0 && outline.height != 0 {
                    draw_border(
                        frame,
                        width,
                        height,
                        stride,
                        i64::try_from(outline.x).unwrap_or(i64::MAX),
                        i64::try_from(outline.y).unwrap_or(i64::MAX),
                        outline.width,
                        outline.height,
                        true,
                    );
                }
                if placement.rect.width != 0 && placement.rect.height != 0 {
                    for layer in self.surface_layers(placement.key, ImageRect::tile(placement.rect))
                    {
                        if omitted == Some(layer.key) {
                            continue;
                        }
                        let Some(surface) = self.surfaces.get(&layer.key) else {
                            continue;
                        };
                        draw_surface(
                            frame, width, height, stride, layer.rect, surface, layer.crop,
                        );
                    }
                }
                for key in self.popups_stacked() {
                    if self.popup_root(key) != Some(modal) {
                        continue;
                    }
                    let Some(rect) = self.popup_rect(key, placements) else {
                        continue;
                    };
                    for layer in self.surface_layers(key, rect) {
                        if omitted == Some(layer.key) {
                            continue;
                        }
                        let Some(surface) = self.surfaces.get(&layer.key) else {
                            continue;
                        };
                        draw_surface(
                            frame, width, height, stride, layer.rect, surface, layer.crop,
                        );
                    }
                }
            }
        }
        if touches(bar_strip(width, height)) {
            self.paint_bar(frame, width, height, stride, furniture);
        }
        // A workspace block is the one that goes OVER the bar rather than
        // under it. The rule above — a block must not hide the bar — is about
        // a block that would obscure something it is not talking about; this
        // one IS the bar, and drawn in the same order would be painted away by
        // the strip it is promising.
        if let Some(hint) = self.hint {
            if matches!(hint.destination, DropDestination::Workspace(_)) {
                draw_hint(frame, width, height, stride, hint.area);
            }
        }
        if furniture == Furniture::Omitted {
            return true;
        }
        self.launcher
            .paint(frame, width, height, stride, &self.text);
        self.help.paint(frame, width, height, stride, &self.text);
        self.screenshot
            .paint(frame, width, height, stride, &self.text);
        if let Some(card) = &self.open_with {
            let label = |name: &str| self.launcher.label(name);
            card.paint(frame, (width, height, stride), &self.text, label);
        }
        if touches(self.pointer_area(width, height)) {
            self.paint_pointer(frame, width, height, stride);
        }
        true
    }

    /// Whether a paint may redraw only damaged areas of the retained
    /// frame: nothing is up that `paint_scene_within` does not cut to a
    /// clip — no private screen, overlay, drag hint, portal dialog or
    /// viewport.
    pub(crate) fn clip_allowed(&self) -> bool {
        !self.modal()
            && self.screenshot.prompt.is_none()
            && self.hint.is_none()
            && self.portal_modal().is_none()
            && self.viewport.is_none()
    }

    /// Redraw only `damage`, in output pixels, into `frame`, which must
    /// hold this scene's full render apart from what changed inside it. The
    /// result equals a full render. A scene that does not allow it is
    /// rendered whole.
    pub(crate) fn render_clipped(
        &self,
        frame: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
        damage: &DamageRegion,
    ) -> Result<(), String> {
        if !self.clip_allowed() {
            return self.render_display(frame, width, height, stride);
        }
        let placements = self.tiled_placements(width, height);
        for rect in damage.rects() {
            let Some(area) = rect.clipped(width, height).and_then(damage_rect) else {
                continue;
            };
            let clip = self.clip_area(area, &placements, width, height);
            self.paint_scene_within(
                frame,
                (width, height, stride),
                &placements,
                None,
                Furniture::Drawn,
                Some(clip),
                None,
            );
        }
        Ok(())
    }

    /// `area` grown until every band, border strip, the bar and the pointer
    /// it touches lies wholly inside it, so those are drawn whole.
    fn clip_area(&self, area: Rect, placements: &[Placement], width: usize, height: usize) -> Rect {
        let mut area = area;
        let pointer = self.pointer_area(width, height);
        let bar = bar_strip(width, height);
        // Each pass that grows takes in a part it did not hold; a bounded
        // number of passes is a safety net, past which all of it is drawn.
        for _ in 0..=placements.len().saturating_mul(5).saturating_add(2) {
            let mut grown = false;
            let mut take = |part: Option<Rect>| {
                if let Some(part) = part {
                    if shares_pixel(area, part) && !holds(area, part) {
                        area = bounding(area, part);
                        grown = true;
                    }
                }
            };
            for placement in placements {
                if !self.surfaces.contains_key(&placement.key) {
                    continue;
                }
                take(output_rect(placement.band, width, height));
                if placement.visible {
                    for strip in border_strips(frame_rect(placement), width, height) {
                        take(strip);
                    }
                }
            }
            take(bar);
            take(pointer);
            if !grown {
                return area;
            }
        }
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    /// Add to `output` where `damage`, in `key`'s buffer pixels, shows on the
    /// output: through every layer `key` is drawn as, cut to what it draws.
    /// A surface drawn nowhere adds nothing.
    pub(crate) fn damage_on_output(
        &self,
        key: SurfaceKey,
        damage: &DamageRegion,
        width: usize,
        height: usize,
        output: &mut DamageRegion,
    ) {
        let mut add = |layer: SurfaceLayer| {
            if layer.key != key {
                return;
            }
            let Some(drawn) = clip_surface_layer(
                layer,
                ImageRect::tile(Rect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                }),
            ) else {
                return;
            };
            let origin_x = drawn
                .rect
                .x
                .saturating_sub(i64::try_from(drawn.crop.x).unwrap_or(i64::MAX));
            let origin_y = drawn
                .rect
                .y
                .saturating_sub(i64::try_from(drawn.crop.y).unwrap_or(i64::MAX));
            let bounds = DamageRect {
                x0: drawn.rect.x,
                y0: drawn.rect.y,
                x1: drawn
                    .rect
                    .x
                    .saturating_add(i64::try_from(drawn.rect.width).unwrap_or(i64::MAX)),
                y1: drawn
                    .rect
                    .y
                    .saturating_add(i64::try_from(drawn.rect.height).unwrap_or(i64::MAX)),
            };
            for rect in damage.rects() {
                let shown = DamageRect {
                    x0: origin_x.saturating_add(rect.x0).max(bounds.x0),
                    y0: origin_y.saturating_add(rect.y0).max(bounds.y0),
                    x1: origin_x.saturating_add(rect.x1).min(bounds.x1),
                    y1: origin_y.saturating_add(rect.y1).min(bounds.y1),
                };
                output.add(shown);
            }
        };
        let placements = self.tiled_placements(width, height);
        let modal = self.portal_modal();
        for placement in &placements {
            if modal == Some(placement.key)
                || !placement.visible
                || placement.rect.width == 0
                || placement.rect.height == 0
            {
                continue;
            }
            self.visit_surface_layers(placement.key, ImageRect::tile(placement.rect), &mut add);
        }
        for popup in self.popups_stacked() {
            if self
                .popup_root(popup)
                .is_some_and(|root| self.portal_dialogs.contains(&root))
            {
                continue;
            }
            if let Some(rect) = self.popup_rect(popup, &placements) {
                self.visit_surface_layers(popup, rect, &mut add);
            }
        }
    }

    /// Where the pointer is drawn into the frame, if it is.
    fn pointer_area(&self, width: usize, height: usize) -> Option<Rect> {
        if self.pointer_on_plane() {
            return None;
        }
        let (x, y) = (i64::from(self.pointer_x), i64::from(self.pointer_y));
        let at = match self.drawn_cursor() {
            Some(DrawnCursor::Nothing) => return None,
            Some(DrawnCursor::Image {
                image,
                hotspot_x,
                hotspot_y,
            }) => ImageRect {
                x: x.saturating_sub(hotspot_x),
                y: y.saturating_sub(hotspot_y),
                width: image.width(),
                height: image.height(),
            },
            None => ImageRect {
                x: x.saturating_sub(CROSS_HOTSPOT),
                y: y.saturating_sub(CROSS_HOTSPOT),
                width: CROSS_SIDE,
                height: CROSS_SIDE,
            },
        };
        image_on_output(at, width, height)
    }

    /// The output areas the tile pass below overwrites whole: every tile
    /// layer it draws from a buffer whose every pixel is opaque.
    fn covered_areas(
        &self,
        placements: &[Placement],
        modal: Option<SurfaceKey>,
        omitted: Option<SurfaceKey>,
        width: usize,
        height: usize,
    ) -> Covered {
        let mut covered = Covered::default();
        for placement in placements {
            // The tile pass's own conditions.
            if modal == Some(placement.key)
                || !placement.visible
                || placement.rect.width == 0
                || placement.rect.height == 0
            {
                continue;
            }
            let rect = ImageRect::tile(placement.rect);
            self.visit_surface_layers(placement.key, rect, &mut |layer| {
                if omitted == Some(layer.key) {
                    return;
                }
                let Some(surface) = self.surfaces.get(&layer.key) else {
                    return;
                };
                if surface.opacity() == Opacity::Opaque && surface.linear_bytes().is_some() {
                    if let Some(area) = drawn_area(width, height, layer.rect, surface, layer.crop) {
                        covered.add(area);
                    }
                }
            });
        }
        covered
    }

    /// The pointer, unless the cursor plane shows it or nothing does.
    fn paint_pointer(&self, frame: &mut [u8], width: usize, height: usize, stride: usize) {
        if self.pointer_on_plane() {
            return;
        }
        draw_pointer(
            frame,
            width,
            height,
            stride,
            self.pointer_x,
            self.pointer_y,
            self.drawn_cursor(),
        );
    }

    pub(crate) fn render_status(
        &self,
        frame: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<(), String> {
        if self.modal() || self.screenshot.prompt.is_some() || self.hint.is_some() {
            return self.render_display(frame, width, height, stride);
        }
        self.paint_strip(frame, width, height.min(BAR_HEIGHT), stride, true);
        Ok(())
    }

    pub(crate) fn paint_strip(
        &self,
        frame: &mut [u8],
        width: usize,
        rows: usize,
        stride: usize,
        pointer: bool,
    ) {
        self.paint_bar(frame, width, rows, stride, Furniture::Drawn);
        if pointer {
            self.paint_pointer(frame, width, rows, stride);
        }
    }

    fn paint_bar(
        &self,
        frame: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
        furniture: Furniture,
    ) {
        let active = self.layout.active_workspace();
        let desks = self.desks();
        bar::paint(
            frame,
            width,
            height,
            stride,
            &self.text,
            &desks,
            active,
            self.launcher.visible() && furniture == Furniture::Drawn,
            // A launch's cell is the moment's furniture too.
            match furniture {
                Furniture::Drawn => self.launch.as_deref(),
                Furniture::Omitted => None,
            },
            // A notice is the moment's furniture too: a second shot taken
            // within it shows the line, not the last one's outcome.
            match furniture {
                Furniture::Drawn => self.notice.as_deref().unwrap_or(&self.status.text),
                Furniture::Omitted => &self.status.text,
            },
        );
    }
}

/// Whether a render draws the cursor and the compositor's overlays.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Furniture {
    Drawn,
    Omitted,
}

/// Where along an axis an absolute device is pointing, as a fraction of its
/// own span. This is the form a report crosses in, because neither end can do
/// the arithmetic alone: the device's range is meaningless outside the reader
/// that asked for it, and the output's size is unknown there.
///
/// It is the EXACT ratio — the device's offset over the device's span, neither
/// reduced nor rescaled. A fixed-point intermediate would floor it once before
/// `across` floors it again, and two floorings put a report as much as a pixel
/// from where the operator was pointing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fraction {
    pub numerator: u32,
    pub denominator: u32,
}

/// A fraction of an extent, in pixels. ROUNDED and then clamped to the last
/// pixel, which is what makes both edges reachable — and it is the rounding
/// that does the work rather than the clamp.
///
/// Even a producer that floors the scaled position must reach the last
/// column. Column 799 of 800 can arrive as 32726 on a 0..=32767 axis.
/// Flooring again loses a pixel, so round to the nearest column.
///
/// A zero denominator answers 0 rather than dividing: it means the device
/// declared no span, and the near edge is the only defensible reading of a
/// position that cannot have one.
///
/// Rounding recovers EVERY column rather than most of them, and that is a
/// property of the output width as much as of the arithmetic: it holds for all
/// of `0..w` exactly while `w <= 16384`. The bound below is where the two are
/// tied, because widening the output is what would quietly break it — the
/// resolutions any test samples would still pass.
const _: () = assert!(
    MAX_UI_DIMENSION <= 16384,
    "a wider output loses columns to host coordinate flooring; see `across`"
);

pub(crate) fn across(fraction: Fraction, extent: usize) -> i32 {
    if fraction.denominator == 0 {
        return 0;
    }
    let extent = i64::try_from(extent).unwrap_or(i64::MAX);
    let last = i32::try_from(extent.saturating_sub(1)).unwrap_or(i32::MAX);
    let denominator = i64::from(fraction.denominator);
    let scaled = i64::from(fraction.numerator)
        .saturating_mul(extent)
        .saturating_add(denominator / 2)
        / denominator;
    i32::try_from(scaled)
        .unwrap_or(i32::MAX)
        .clamp(0, last.max(0))
}

fn contains(rect: Rect, x: usize, y: usize) -> bool {
    x >= rect.x
        && y >= rect.y
        && x < rect.x.saturating_add(rect.width)
        && y < rect.y.saturating_add(rect.height)
}

/// The drop block: sway's translucent blue, mixed into whatever is already
/// there rather than replacing it, so the window underneath stays readable and
/// the block reads as an overlay instead of as a hole in the screen.
///
/// Blended in integer thirds — two parts what is there, one part blue. There
/// is no alpha channel in this framebuffer to carry it, and mixing at draw
/// time is the whole of what "semi-transparent" can mean for a surface that
/// gets composited once.
fn draw_hint(frame: &mut [u8], width: usize, height: usize, stride: usize, area: Rect) {
    // B, G, R — the framebuffer is XRGB8888 and little-endian, so this is
    // blue rather than the orange the bytes read as.
    const HINT: [u8; 3] = [0xf0, 0x90, 0x30];
    let last_row = area.y.saturating_add(area.height).min(height);
    let last_column = area.x.saturating_add(area.width).min(width);
    for row in area.y..last_row {
        let Some(line) = frame.get_mut(row.saturating_mul(stride)..) else {
            continue;
        };
        let Some(pixels) = line.get_mut(..width.saturating_mul(4).min(line.len())) else {
            continue;
        };
        for column in area.x..last_column {
            let at = column.saturating_mul(4);
            let Some(pixel) = pixels.get_mut(at..at.saturating_add(3)) else {
                continue;
            };
            for (channel, tint) in pixel.iter_mut().zip(HINT.iter()) {
                *channel = (u16::from(*channel)
                    .saturating_mul(2)
                    .saturating_add(u16::from(*tint))
                    / 3) as u8;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_border(
    frame: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    x: i64,
    y: i64,
    surface_width: usize,
    surface_height: usize,
    focused: bool,
) {
    let color = border_color(focused);
    let border = i64::try_from(BORDER).unwrap_or(0);
    let start_x = x.saturating_sub(border);
    let start_y = y.saturating_sub(border);
    let outer_width = surface_width.saturating_add(BORDER.saturating_mul(2));
    fill_rect(
        frame,
        width,
        height,
        stride,
        start_x,
        start_y,
        outer_width,
        BORDER,
        color,
    );
    fill_rect(
        frame,
        width,
        height,
        stride,
        start_x,
        y.saturating_add(i64::try_from(surface_height).unwrap_or(i64::MAX)),
        outer_width,
        BORDER,
        color,
    );
    fill_rect(
        frame,
        width,
        height,
        stride,
        start_x,
        y,
        BORDER,
        surface_height,
        color,
    );
    fill_rect(
        frame,
        width,
        height,
        stride,
        x.saturating_add(i64::try_from(surface_width).unwrap_or(i64::MAX)),
        y,
        BORDER,
        surface_height,
        color,
    );
}

fn fill_pixels(pixels: &mut [[u8; 4]], color: [u8; 4]) {
    // Keep thin borders cheaper than building the repeated block.
    if pixels.len() < 64 {
        pixels.fill(color);
        return;
    }
    let (blocks, tail) = pixels.as_chunks_mut::<16>();
    blocks.fill([color; 16]);
    tail.fill(color);
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(
    frame: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    x: i64,
    y: i64,
    rect_width: usize,
    rect_height: usize,
    color: [u8; 4],
) {
    let Some((source_x, columns)) = visible_span(x, rect_width, width) else {
        return;
    };
    let Some((source_y, rows)) = visible_span(y, rect_height, height) else {
        return;
    };
    let start_x = x.saturating_add(i64::try_from(source_x).unwrap_or(i64::MAX));
    let start_y = y.saturating_add(i64::try_from(source_y).unwrap_or(i64::MAX));
    let (Ok(column), Ok(first_row)) = (usize::try_from(start_x), usize::try_from(start_y)) else {
        return;
    };
    for target_y in first_row..first_row.saturating_add(rows) {
        match frame_span(frame, stride, column, target_y, columns) {
            Some(span) => fill_pixels(span.as_chunks_mut::<4>().0, color),
            None => {
                for target_x in column..column.saturating_add(columns) {
                    put_pixel(
                        frame,
                        width,
                        height,
                        stride,
                        i64::try_from(target_x).unwrap_or(i64::MAX),
                        i64::try_from(target_y).unwrap_or(i64::MAX),
                        color,
                    );
                }
            }
        }
    }
}

/// The desktop behind every window.
const BACKGROUND: [u8; 4] = [0x30, 0x25, 0x20, 0];

/// How many opaque areas one paint remembers; further ones are painted
/// over the background like any other layer.
const COVERED: usize = 16;

/// Output areas an opaque layer overwrites whole, so the background pass
/// can leave them alone.
#[derive(Default)]
struct Covered {
    areas: [Rect; COVERED],
    count: usize,
}

impl Covered {
    fn add(&mut self, area: Rect) {
        if let Some(slot) = self.areas.get_mut(self.count) {
            *slot = area;
            self.count = self.count.saturating_add(1);
        }
    }

    /// `color` over row `y`'s `columns` outside every covered area.
    fn fill_uncovered(&self, row: &mut [u8], y: usize, columns: Range<usize>, color: [u8; 4]) {
        let pixels = row.as_chunks_mut::<4>().0;
        let areas = self.areas.get(..self.count).unwrap_or(&[]);
        let across = |area: &&Rect| y >= area.y && y - area.y < area.height;
        let end = columns.end.min(pixels.len());
        let mut at = columns.start;
        while at < end {
            // Past every area that covers `at`; else fill up to the next one.
            let covered_to = areas
                .iter()
                .filter(across)
                .filter(|area| area.x <= at && at < area.x.saturating_add(area.width))
                .map(|area| area.x.saturating_add(area.width))
                .max();
            let next = match covered_to {
                Some(past) => past,
                None => {
                    let next = areas
                        .iter()
                        .filter(across)
                        .map(|area| area.x)
                        .filter(|x| *x > at)
                        .min()
                        .unwrap_or(end)
                        .min(end);
                    if let Some(gap) = pixels.get_mut(at..next) {
                        fill_pixels(gap, color);
                    }
                    next
                }
            };
            at = next;
        }
    }
}

/// The output pixels `draw_surface` writes for this layer: its placement
/// clipped to the crop, the surface and the output.
fn drawn_area(
    width: usize,
    height: usize,
    at: ImageRect,
    surface: &Surface,
    from: Crop,
) -> Option<Rect> {
    let columns = from
        .width
        .min(at.width)
        .min(surface.width().saturating_sub(from.x));
    let rows = from
        .height
        .min(at.height)
        .min(surface.height().saturating_sub(from.y));
    let (skip_x, columns) = visible_span(at.x, columns, width)?;
    let (skip_y, rows) = visible_span(at.y, rows, height)?;
    Some(Rect {
        x: usize::try_from(at.x.saturating_add(i64::try_from(skip_x).ok()?)).ok()?,
        y: usize::try_from(at.y.saturating_add(i64::try_from(skip_y).ok()?)).ok()?,
        width: columns,
        height: rows,
    })
}

/// `pixels` pixels of row `y` from column `x`, when the frame holds all of
/// them. `None` sends a caller to the per-pixel path, which writes whatever
/// part of a short frame exists.
fn frame_span(
    frame: &mut [u8],
    stride: usize,
    x: usize,
    y: usize,
    pixels: usize,
) -> Option<&mut [u8]> {
    let start = y.checked_mul(stride)?.checked_add(x.checked_mul(4)?)?;
    frame.get_mut(start..start.checked_add(pixels.checked_mul(4)?)?)
}

// Bulk-read write-combined pixels once before inspecting alpha or blending.
#[inline(never)]
fn composite_gpu_row(target: &mut [u8], source: &[u8], opacity: Opacity, scratch: &mut [u8; 8192]) {
    for (dst, src) in target
        .chunks_mut(scratch.len())
        .zip(source.chunks(scratch.len()))
    {
        let Some(cached) = scratch.get_mut(..src.len()) else {
            return;
        };
        cached.copy_from_slice(src);
        composite_row(dst, cached, opacity);
    }
}

/// One row of surface pixels over the frame, exactly as `put_pixel` and
/// `blend_pixel` would write them one at a time: an opaque pixel lands with
/// a zero fourth byte, a translucent one is blended premultiplied and leaves
/// the frame's fourth byte alone.
fn composite_row(target: &mut [u8], source: &[u8], opacity: Opacity) {
    let len = target.len().min(source.len());
    let (Some(target), Some(source)) = (target.get_mut(..len), source.get(..len)) else {
        return;
    };
    let (out, rest) = target.as_chunks_mut::<16>();
    let (blocks, tail) = source.as_chunks::<16>();
    if opacity == Opacity::Opaque {
        copy_opaque_blocks(out, blocks);
        for (to, [b, g, r, _]) in rest
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(tail.as_chunks::<4>().0)
        {
            *to = [*b, *g, *r, 0];
        }
        return;
    }
    for (to, from) in out.iter_mut().zip(blocks) {
        let word = u128::from_le_bytes(*from);
        if word & BLOCK_ALPHA == BLOCK_ALPHA {
            *to = (word & !BLOCK_ALPHA).to_le_bytes();
        } else {
            blend_group(to, from);
        }
    }
    blend_group(rest, tail);
}

const BLOCK_ALPHA: u128 = 0xff00_0000_ff00_0000_ff00_0000_ff00_0000;

// Inlining this loop at opt-level=s splits the vector mask into scalar ops.
#[inline(never)]
fn copy_opaque_blocks(out: &mut [[u8; 16]], blocks: &[[u8; 16]]) {
    for (to, from) in out.iter_mut().zip(blocks) {
        *to = (u128::from_le_bytes(*from) & !BLOCK_ALPHA).to_le_bytes();
    }
}

fn blend_group(target: &mut [u8], source: &[u8]) {
    let target = target.as_chunks_mut::<4>().0;
    let source = source.as_chunks::<4>().0;
    for (to, [blue, green, red, alpha]) in target.iter_mut().zip(source) {
        if *alpha == u8::MAX {
            *to = [*blue, *green, *red, 0];
            continue;
        }
        let inverse = u16::from(u8::MAX - *alpha);
        let blend = |dst: u8, src: u8| src.saturating_add((u16::from(dst) * inverse / 255) as u8);
        let [b, g, r, _] = to;
        *b = blend(*b, *blue);
        *g = blend(*g, *green);
        *r = blend(*r, *red);
    }
}

/// Whether two rectangles share a pixel.
fn shares_pixel(a: Rect, b: Rect) -> bool {
    a.width != 0
        && a.height != 0
        && b.width != 0
        && b.height != 0
        && a.x < b.x.saturating_add(b.width)
        && b.x < a.x.saturating_add(a.width)
        && a.y < b.y.saturating_add(b.height)
        && b.y < a.y.saturating_add(a.height)
}

/// Whether `outer` holds every pixel of `inner`.
fn holds(outer: Rect, inner: Rect) -> bool {
    outer.x <= inner.x
        && outer.y <= inner.y
        && inner.x.saturating_add(inner.width) <= outer.x.saturating_add(outer.width)
        && inner.y.saturating_add(inner.height) <= outer.y.saturating_add(outer.height)
}

fn bounding(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = a.x.saturating_add(a.width).max(b.x.saturating_add(b.width));
    let bottom =
        a.y.saturating_add(a.height)
            .max(b.y.saturating_add(b.height));
    Rect {
        x,
        y,
        width: right.saturating_sub(x),
        height: bottom.saturating_sub(y),
    }
}

/// The part of an image placed at a signed origin that is on the output.
fn image_on_output(at: ImageRect, width: usize, height: usize) -> Option<Rect> {
    let (skip_x, columns) = visible_span(at.x, at.width, width)?;
    let (skip_y, rows) = visible_span(at.y, at.height, height)?;
    Some(Rect {
        x: usize::try_from(at.x.saturating_add(i64::try_from(skip_x).ok()?)).ok()?,
        y: usize::try_from(at.y.saturating_add(i64::try_from(skip_y).ok()?)).ok()?,
        width: columns,
        height: rows,
    })
}

/// The part of a layout rectangle that is on the output.
fn output_rect(rect: Rect, width: usize, height: usize) -> Option<Rect> {
    image_on_output(ImageRect::tile(rect), width, height)
}

/// A non-empty damage rectangle already inside the output, unsigned.
fn damage_rect(rect: DamageRect) -> Option<Rect> {
    let x = usize::try_from(rect.x0).ok()?;
    let y = usize::try_from(rect.y0).ok()?;
    Some(Rect {
        x,
        y,
        width: usize::try_from(rect.x1).ok()?.checked_sub(x)?,
        height: usize::try_from(rect.y1).ok()?.checked_sub(y)?,
    })
}

/// The status bar's strip, which `bar::paint` fills whole.
fn bar_strip(width: usize, height: usize) -> Option<Rect> {
    output_rect(
        Rect {
            x: 0,
            y: 0,
            width,
            height: BAR_HEIGHT,
        },
        width,
        height,
    )
}

fn border_color(focused: bool) -> [u8; 4] {
    if focused {
        [0xc0, 0x70, 0xf0, 0]
    } else {
        [0x70, 0x70, 0x70, 0]
    }
}

/// The four strips `draw_border` fills around `outline`, on the output.
fn border_strips(outline: Rect, width: usize, height: usize) -> [Option<Rect>; 4] {
    let x = i64::try_from(outline.x).unwrap_or(i64::MAX);
    let y = i64::try_from(outline.y).unwrap_or(i64::MAX);
    let border = i64::try_from(BORDER).unwrap_or(0);
    let outer = outline.width.saturating_add(BORDER.saturating_mul(2));
    let right = x.saturating_add(i64::try_from(outline.width).unwrap_or(i64::MAX));
    let bottom = y.saturating_add(i64::try_from(outline.height).unwrap_or(i64::MAX));
    let strip = |x, y, strip_width, strip_height| {
        image_on_output(
            ImageRect {
                x,
                y,
                width: strip_width,
                height: strip_height,
            },
            width,
            height,
        )
    };
    [
        strip(
            x.saturating_sub(border),
            y.saturating_sub(border),
            outer,
            BORDER,
        ),
        strip(x.saturating_sub(border), bottom, outer, BORDER),
        strip(x.saturating_sub(border), y, BORDER, outline.height),
        strip(right, y, BORDER, outline.height),
    ]
}

fn visible_span(origin: i64, length: usize, limit: usize) -> Option<(usize, usize)> {
    let length = i64::try_from(length).unwrap_or(i64::MAX);
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let start = origin.max(0).min(limit);
    let end = origin.saturating_add(length).max(0).min(limit);
    if end <= start {
        return None;
    }
    let source = usize::try_from(start.saturating_sub(origin)).ok()?;
    let visible = usize::try_from(end.saturating_sub(start)).ok()?;
    Some((source, visible))
}

/// The same clipping as `visible_span`, answered as an ABSOLUTE span rather
/// than as an offset into the rect: a source offset is what the renderer needs
/// and where the span BEGINS is what a crop needs. One arithmetic rather than
/// two that have to agree — a crop and a paint that disagreed by a pixel would
/// put the pointer on a different part of the window than the one drawn.
fn clipped_span(origin: i32, length: usize, limit: usize) -> Option<(usize, usize)> {
    let (skipped, visible) = visible_span(i64::from(origin), length, limit)?;
    let start = i64::from(origin).saturating_add(i64::try_from(skipped).unwrap_or(i64::MAX));
    Some((usize::try_from(start).ok()?, visible))
}

fn draw_surface(
    frame: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    at: ImageRect,
    surface: &Surface,
    from: Crop,
) {
    let (x, y) = (at.x, at.y);
    let draw_width = from.width.min(at.width);
    let draw_height = from.height.min(at.height);
    let Some((source_x_start, visible_columns)) = visible_span(x, draw_width, width) else {
        return;
    };
    let Some((source_y_start, visible_rows)) = visible_span(y, draw_height, height) else {
        return;
    };
    let Ok(column) =
        usize::try_from(x.saturating_add(i64::try_from(source_x_start).unwrap_or(i64::MAX)))
    else {
        return;
    };
    // Where the renderer reads a buffer's BYTES. A dmabuf whose first copy
    // has not landed has none, and is drawn as a placeholder in the band
    // colour over its visible rectangle rather than assumed readable or
    // left showing whatever the frame already held
    // (applications/hardware-rendering.md, "Unreadable clients").
    let Some(pixels) = surface.linear_bytes() else {
        let Ok(first_row) =
            usize::try_from(y.saturating_add(i64::try_from(source_y_start).unwrap_or(i64::MAX)))
        else {
            return;
        };
        for target_y in first_row..first_row.saturating_add(visible_rows) {
            if let Some(target) = frame_span(frame, stride, column, target_y, visible_columns) {
                for pixel in target.as_chunks_mut::<4>().0 {
                    *pixel = TITLE_UNFOCUSED;
                }
            }
        }
        return;
    };
    let opacity = surface.opacity();
    let mut scratch = surface.gpu_snapshot().map(|_| [0; 8192]);
    // The crop's first visible column, in bytes of a source row.
    let first_byte = from
        .x
        .saturating_add(source_x_start)
        .saturating_mul(SHM_BYTES_PER_PIXEL);
    // `skip` before `enumerate`: the index has to count from the CROP's own
    // origin, because that is the pixel the destination starts at.
    for (source_y, row) in pixels
        .chunks_exact(surface.width().saturating_mul(SHM_BYTES_PER_PIXEL))
        .take(surface.height())
        .skip(from.y)
        .enumerate()
        .skip(source_y_start)
        .take(visible_rows)
    {
        let Ok(target_y) =
            usize::try_from(y.saturating_add(i64::try_from(source_y).unwrap_or(i64::MAX)))
        else {
            continue;
        };
        let last_byte = first_byte
            .saturating_add(visible_columns.saturating_mul(SHM_BYTES_PER_PIXEL))
            .min(row.len());
        let source = row.get(first_byte..last_byte).unwrap_or(&[]);
        let count = source.len() / SHM_BYTES_PER_PIXEL;
        match frame_span(frame, stride, column, target_y, count) {
            Some(target) => match &mut scratch {
                Some(row) => composite_gpu_row(target, source, opacity, row),
                None => composite_row(target, source, opacity),
            },
            None => {
                for (offset, pixel) in source.as_chunks::<4>().0.iter().enumerate() {
                    let target_x = i64::try_from(column.saturating_add(offset)).unwrap_or(i64::MAX);
                    let target_y = i64::try_from(target_y).unwrap_or(i64::MAX);
                    let [blue, green, red, alpha] = *pixel;
                    if surface.pixel_is_opaque(alpha) {
                        put_pixel(
                            frame,
                            width,
                            height,
                            stride,
                            target_x,
                            target_y,
                            [blue, green, red, 0],
                        );
                    } else {
                        blend_pixel(frame, width, height, stride, target_x, target_y, *pixel);
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blend_pixel(
    frame: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    x: i64,
    y: i64,
    source: [u8; 4],
) {
    let Ok(x) = usize::try_from(x) else {
        return;
    };
    let Ok(y) = usize::try_from(y) else {
        return;
    };
    if x >= width || y >= height {
        return;
    }
    let Some(offset) = y
        .checked_mul(stride)
        .and_then(|row| x.checked_mul(4).and_then(|column| row.checked_add(column)))
    else {
        return;
    };
    let Some(end) = offset.checked_add(4) else {
        return;
    };
    let Some(pixel) = frame.get_mut(offset..end) else {
        return;
    };
    let [blue, green, red, _] = pixel else {
        return;
    };
    let [source_blue, source_green, source_red, alpha] = source;
    let inverse = u16::from(u8::MAX.saturating_sub(alpha));
    *blue = u16::from(source_blue)
        .saturating_add(u16::from(*blue) * inverse / 255)
        .min(255) as u8;
    *green = u16::from(source_green)
        .saturating_add(u16::from(*green) * inverse / 255)
        .min(255) as u8;
    *red = u16::from(source_red)
        .saturating_add(u16::from(*red) * inverse / 255)
        .min(255) as u8;
}

fn put_pixel(
    frame: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    x: i64,
    y: i64,
    color: [u8; 4],
) {
    let Ok(x) = usize::try_from(x) else {
        return;
    };
    let Ok(y) = usize::try_from(y) else {
        return;
    };
    if x >= width || y >= height {
        return;
    }
    let Some(offset) = y
        .checked_mul(stride)
        .and_then(|row| x.checked_mul(4).and_then(|column| row.checked_add(column)))
    else {
        return;
    };
    let Some(end) = offset.checked_add(4) else {
        return;
    };
    if let Some(pixel) = frame.get_mut(offset..end) {
        pixel.copy_from_slice(&color);
    }
}

/// The pointer, as whichever client it is over asked for it to look — and as
/// td draws it otherwise. td's own cross is the fallback rather than the
/// default, and it stands for three different situations: no client focused,
/// a client that has asked for nothing, and one that named a cursor surface
/// whose pixels have not arrived. All three mean the same thing to an
/// operator, which is that nobody has said where the pointer is except td.
fn draw_pointer(
    frame: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    x: i32,
    y: i32,
    cursor: Option<DrawnCursor<'_>>,
) {
    match cursor {
        Some(DrawnCursor::Nothing) => {}
        Some(DrawnCursor::Image {
            image,
            hotspot_x,
            hotspot_y,
        }) => draw_surface(
            frame,
            width,
            height,
            stride,
            ImageRect {
                // The hotspot is the pixel of the IMAGE that sits on the
                // pointer, so the image's own corner is that far back from
                // it. In i64 because both are client-chosen: a hotspot near
                // `i32::MIN` under a pointer near `i32::MAX` is a difference
                // no i32 holds, and saturating it would draw the image at an
                // edge rather than off-screen where it belongs.
                x: i64::from(x).saturating_sub(hotspot_x),
                y: i64::from(y).saturating_sub(hotspot_y),
                width: image.width(),
                height: image.height(),
            },
            image,
            Crop::whole(image),
        ),
        None => draw_cross(frame, width, height, stride, x, y),
    }
}

fn clip_surface_layer(layer: SurfaceLayer, bounds: ImageRect) -> Option<SurfaceLayer> {
    let width = layer.crop.width.min(layer.rect.width);
    let height = layer.crop.height.min(layer.rect.height);
    let right = layer
        .rect
        .x
        .saturating_add(i64::try_from(width).unwrap_or(i64::MAX));
    let bottom = layer
        .rect
        .y
        .saturating_add(i64::try_from(height).unwrap_or(i64::MAX));
    let bound_right = bounds
        .x
        .saturating_add(i64::try_from(bounds.width).unwrap_or(i64::MAX));
    let bound_bottom = bounds
        .y
        .saturating_add(i64::try_from(bounds.height).unwrap_or(i64::MAX));
    let left = layer.rect.x.max(bounds.x);
    let top = layer.rect.y.max(bounds.y);
    let right = right.min(bound_right);
    let bottom = bottom.min(bound_bottom);
    if left >= right || top >= bottom {
        return None;
    }
    let source_x = usize::try_from(left.checked_sub(layer.rect.x)?).ok()?;
    let source_y = usize::try_from(top.checked_sub(layer.rect.y)?).ok()?;
    let width = usize::try_from(right.checked_sub(left)?).ok()?;
    let height = usize::try_from(bottom.checked_sub(top)?).ok()?;
    Some(SurfaceLayer {
        key: layer.key,
        rect: ImageRect {
            x: left,
            y: top,
            width,
            height,
        },
        crop: Crop {
            x: layer.crop.x.checked_add(source_x)?,
            y: layer.crop.y.checked_add(source_y)?,
            width,
            height,
        },
    })
}

/// Whether a point is on a drawn rectangle, and where in the SURFACE's own
/// coordinates it lands if so. The crop is what the rectangle shows, so its
/// origin is added back exactly as the tile hit test adds it — one arithmetic
/// for both, since a popup and a tile differ in where they are rather than in
/// how a point maps into them.
fn inside(rect: ImageRect, crop: Crop, x: i32, y: i32) -> Option<(i32, i32)> {
    let width = i64::try_from(crop.width.min(rect.width)).ok()?;
    let height = i64::try_from(crop.height.min(rect.height)).ok()?;
    let local_x = i64::from(x).checked_sub(rect.x)?;
    let local_y = i64::from(y).checked_sub(rect.y)?;
    if local_x < 0 || local_x >= width || local_y < 0 || local_y >= height {
        return None;
    }
    let local_x = local_x.checked_add(i64::try_from(crop.x).ok()?)?;
    let local_y = local_y.checked_add(i64::try_from(crop.y).ok()?)?;
    Some((i32::try_from(local_x).ok()?, i32::try_from(local_y).ok()?))
}

/// Whether two drawn rectangles share a pixel. A rectangle with no area shares
/// none, which is the answer that matters where this is used: a rectangle of
/// no size touches nothing.
fn overlaps(a: ImageRect, b: ImageRect) -> bool {
    if a.width == 0 || a.height == 0 || b.width == 0 || b.height == 0 {
        return false;
    }
    let end = |at: i64, span: usize| at.saturating_add(i64::try_from(span).unwrap_or(i64::MAX));
    a.x < end(b.x, b.width)
        && b.x < end(a.x, a.width)
        && a.y < end(b.y, b.height)
        && b.y < end(a.y, a.height)
}

/// Any pixel of this rectangle inside the output and below the bar. The bar
/// is painted after the popups, so a menu reaching only into that strip is
/// already invisible there — the rule `popup_target_from` applies to the
/// pointer, applied here to the keyboard for the same reason.
///
/// Half-open on every edge, because a rectangle that only TOUCHES the output
/// covers none of it.
fn on_screen(rect: ImageRect, width: usize, height: usize) -> bool {
    let span =
        |start: i64, len: usize| start.saturating_add(i64::try_from(len).unwrap_or(i64::MAX));
    let bar = i64::try_from(BAR_HEIGHT).unwrap_or(i64::MAX);
    span(rect.x, rect.width) > 0
        && span(rect.y, rect.height) > bar
        && rect.x < i64::try_from(width).unwrap_or(i64::MAX)
        && rect.y < i64::try_from(height).unwrap_or(i64::MAX)
}

/// Whether a popup may hang off this parent — the protocol's requirement that
/// a child surface "intersect with or be at least partially adjacent to" its
/// parent, which is one pixel of slack on every side rather than an overlap.
/// The ADJACENT half is the ordinary case and not a corner: a submenu is hung
/// off the menu's right edge, touching it and overlapping it by nothing.
///
/// Checking it at all is what stops a client placing a menu somewhere it has
/// no business being. Popups are asked before tiles, so an unanchored one
/// would take the clicks of whatever window it was dropped over — another
/// client's, since a rectangle free of its parent is free of everything.
fn abuts(child: ImageRect, parent: ImageRect) -> bool {
    overlaps(
        child,
        ImageRect {
            x: parent.x.saturating_sub(1),
            y: parent.y.saturating_sub(1),
            width: parent.width.saturating_add(2),
            height: parent.height.saturating_add(2),
        },
    )
}

fn draw_cross(frame: &mut [u8], width: usize, height: usize, stride: usize, x: i32, y: i32) {
    for delta in -CROSS_HOTSPOT..=CROSS_HOTSPOT {
        put_pixel(
            frame,
            width,
            height,
            stride,
            i64::from(x).saturating_add(delta),
            i64::from(y),
            [0xff, 0xff, 0xff, 0],
        );
        put_pixel(
            frame,
            width,
            height,
            stride,
            i64::from(x),
            i64::from(y).saturating_add(delta),
            [0xff, 0xff, 0xff, 0],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface(color: [u8; 4], width: usize, height: usize) -> Surface {
        let mut pixels = Vec::new();
        for _ in 0..width.saturating_mul(height) {
            pixels.extend_from_slice(&color);
        }
        Surface::from_shm_pixels(width, height, pixels, SHM_XRGB8888).unwrap()
    }

    /// A pixel of the TILING area, whose top is the status bar's bottom.
    /// These tests are about tiling geometry, so they render into an output
    /// the bar's height taller and address it from there — otherwise every
    /// coordinate below would encode how tall the bar happens to be.
    fn tiled(frame: &[u8], stride: usize, x: usize, y: usize) -> [u8; 4] {
        pixel(frame, stride, x, y.saturating_add(BAR_HEIGHT))
    }

    fn count_color(frame: &[u8], stride: usize, rect: Rect, color: [u8; 4]) -> usize {
        let mut total = 0usize;
        for y in rect.y..rect.y.saturating_add(rect.height) {
            for x in rect.x..rect.x.saturating_add(rect.width) {
                if pixel(frame, stride, x, y) == color {
                    total = total.saturating_add(1);
                }
            }
        }
        total
    }

    fn pixel(frame: &[u8], stride: usize, x: usize, y: usize) -> [u8; 4] {
        let offset = y
            .checked_mul(stride)
            .and_then(|row| x.checked_mul(4).and_then(|column| row.checked_add(column)))
            .unwrap();
        frame
            .get(offset..offset.saturating_add(4))
            .unwrap()
            .try_into()
            .unwrap()
    }

    #[test]
    fn clipped_surface_never_grows_or_escapes_frame() {
        let mut scene = Scene::new();
        scene
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 8,
                },
                surface([1, 2, 3, 0], 100, 100),
            )
            .unwrap();
        let height = least_output_height(2);
        // The "never grows" half of this test's name, made falsifiable: the
        // buffer carries rows the output does not, and `0xaa` is what nothing
        // may have touched. A `frame.len()` assertion could not fail — the
        // slice's length is not something `render` can change.
        let stride = 20 * 4;
        let mut frame = vec![0xaa; stride * (height + 4)];
        scene.render(&mut frame, 20, height, stride);
        assert!(
            frame
                .get(stride * height..)
                .is_some_and(|rows| rows.iter().all(|byte| *byte == 0xaa)),
            "the clipped surface escaped the output"
        );
        assert!(frame.as_chunks::<4>().0.contains(&[1, 2, 3, 0]));
    }

    #[test]
    fn a_title_outlives_the_request_and_dies_with_its_surface() {
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        // Accepted BEFORE any commit. A client sets its title once, before its
        // first buffer, and never sends it again — refusing it here the way an
        // input region is refused would lose every title there is.
        assert!(scene.set_title(key, "FIREFOX".to_string()));
        assert_eq!(scene.title(key), Some("FIREFOX"));
        // Answers whether the text CHANGED, since a repaint is only owed then.
        assert!(!scene.set_title(key, "FIREFOX".to_string()));
        assert!(scene.set_title(key, "FIREFOX - A PAGE".to_string()));

        scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
        assert_eq!(scene.title(key), Some("FIREFOX - A PAGE"));

        // Survives an UNMAP, which an input region does not: the client
        // re-supplies a region on every commit and nothing re-supplies a
        // title. A null-buffer attach is both the transient unmap and the
        // opening of the initial handshake, so dropping it here would lose
        // the name of a window that is about to come straight back.
        scene.unmap(key);
        assert_eq!(scene.title(key), Some("FIREFOX - A PAGE"));
        scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
        assert_eq!(
            scene.title(key),
            Some("FIREFOX - A PAGE"),
            "remapped nameless"
        );

        // Gone with the surface, or a re-used key inherits a stale name.
        scene.remove(key);
        assert_eq!(scene.title(key), None);
    }

    #[test]
    fn forgetting_a_toplevel_that_set_only_an_app_id_is_not_a_no_op() {
        // The answer is "something was forgotten", not "a title was". Setting
        // an app id and no title is ordinary — a terminal does it — and a
        // `false` there calls a real teardown a no-op for a caller that reads
        // the answer.
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        let mut scene = Scene::new();
        assert!(scene.set_app_id(key, "org.td.terminal"));
        assert_eq!(scene.title(key), None, "the fixture set a title");
        assert!(
            scene.forget_title(key),
            "forgetting an app id answered that nothing was forgotten"
        );
        assert_eq!(scene.app_id(key), None);
        assert!(!scene.forget_title(key), "already gone");
    }

    #[test]
    fn an_app_id_lives_and_dies_exactly_as_a_title_does() {
        // It is stored for the same reason and on the same terms, so it has
        // to go at the same three moments. An app id outliving its window
        // would NAME a window that is gone — worse than naming none, because
        // the control report addresses windows by it.
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        let other = SurfaceKey {
            client: 2,
            object: 1,
        };

        assert!(scene.set_app_id(key, "org.mozilla.firefox"));
        assert_eq!(scene.app_id(key), Some("org.mozilla.firefox"));
        assert!(
            !scene.set_app_id(key, "org.mozilla.firefox"),
            "an unchanged app id is not a change"
        );
        // Empty is absent, as it is for a title: one absent case, not two.
        assert!(scene.set_app_id(key, ""));
        assert_eq!(scene.app_id(key), None);

        // 1. the role object goes, leaving the wl_surface alive.
        assert!(scene.set_app_id(key, "org.td.term"));
        scene.forget_title(key);
        assert_eq!(
            scene.app_id(key),
            None,
            "a destroyed toplevel kept its name"
        );

        // 2. the surface goes.
        assert!(scene.set_app_id(key, "org.td.term"));
        scene.remove(key);
        assert_eq!(scene.app_id(key), None, "a removed surface kept its name");

        // 3. the client goes, taking every surface of its own and no others.
        assert!(scene.set_app_id(key, "org.td.term"));
        assert!(scene.set_app_id(other, "org.td.other"));
        scene.remove_client(1);
        assert_eq!(scene.app_id(key), None, "a departed client kept its name");
        assert_eq!(
            scene.app_id(other),
            Some("org.td.other"),
            "another client's name went with it"
        );
    }

    #[test]
    fn a_handle_outlives_an_unmap_because_the_window_did() {
        // The trap this exists for: an unmap DROPS the surface entry, so a
        // window that hides and comes back is new to `store_surface` while
        // being the same window to a caller holding its name. Minting on that
        // answer would rename a window behind the caller's back, which is the
        // exact failure the whole handle scheme exists to prevent.
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
        let minted = scene.handle(key).expect("a mapped window has a handle");
        // Ordinary repainting first: a second buffer on a window that never
        // went anywhere. This is the commonest commit there is, so a rule that
        // renamed a window here would rename most windows constantly.
        scene.commit(key, surface([4, 5, 6, 0], 8, 8)).unwrap();
        assert_eq!(
            scene.handle(key),
            Some(minted),
            "a repaint renamed the window it painted"
        );
        scene.unmap(key);
        scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
        assert_eq!(
            scene.handle(key),
            Some(minted),
            "a remapped window was renamed"
        );
        assert_eq!(scene.key_for_handle(minted), Some(key));
    }

    #[test]
    fn a_handle_is_never_reissued_however_the_window_went() {
        // The property the control surface's addressing rests on. A Wayland
        // object id may come back — a client that destroys a surface may be
        // handed the same number for the next one — so a caller holding an
        // id read from an earlier report could address a DIFFERENT window.
        // A handle that only counts up makes a stale name resolve to nothing.
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        let mut seen = Vec::new();
        for _ in 0..3 {
            scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
            let minted = scene.handle(key).expect("mapped");
            assert!(!seen.contains(&minted), "handle {minted} came back");
            seen.push(minted);
            // The same key, recycled the way a client may recycle it.
            scene.remove(key);
            assert_eq!(scene.handle(key), None, "a removed window kept its name");
        }
        for stale in &seen {
            assert_eq!(
                scene.key_for_handle(*stale),
                None,
                "handle {stale} named a window again"
            );
        }
    }

    #[test]
    fn a_handle_lives_and_dies_exactly_as_a_title_does() {
        // Same three moments as `an_app_id_lives_and_dies_exactly_as_a_title
        // _does`, and for a sharper reason: a name that outlived its window
        // would be a name a control caller could still ACT on.
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        let other = SurfaceKey {
            client: 2,
            object: 1,
        };

        // 1. the role object goes, leaving the wl_surface alive. A toplevel
        // created on it next is a different window and must not inherit this
        // one's name.
        scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
        let first = scene.handle(key).expect("mapped");
        assert!(
            scene.forget_title(key),
            "forgetting a named window answered that nothing was forgotten"
        );
        assert_eq!(
            scene.handle(key),
            None,
            "a destroyed toplevel kept its name"
        );
        scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
        assert_ne!(
            scene.handle(key),
            Some(first),
            "the next toplevel on the surface inherited a dead window's name"
        );

        // 2. the surface goes.
        scene.remove(key);
        assert_eq!(scene.handle(key), None, "a removed surface kept its name");

        // 3. the client goes, taking its own windows and no others.
        scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
        scene.commit(other, surface([1, 2, 3, 0], 8, 8)).unwrap();
        let survivor = scene.handle(other).expect("mapped");
        scene.remove_client(1);
        assert_eq!(scene.handle(key), None, "a departed client kept its name");
        assert_eq!(
            scene.handle(other),
            Some(survivor),
            "another client's window was renamed"
        );
    }

    #[test]
    fn a_retired_handle_never_names_the_window_that_replaced_it() {
        // The case the whole scheme exists for, and the one a test that only
        // removes everything cannot see: the OLD window is gone, a NEW one is
        // alive on the same Wayland key, and the stale name must find neither
        // the dead window nor the live one. A resolver that fell back to
        // "something near enough" would pass a suite that only ever asks after
        // an empty scene.
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        let mut scene = Scene::new();
        for teardown in 0..3 {
            scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
            let retired = scene.handle(key).expect("mapped");
            match teardown {
                0 => {
                    scene.remove(key);
                }
                1 => {
                    scene.forget_title(key);
                }
                _ => {
                    scene.remove_client(1);
                }
            }
            // The replacement: same client, same object, different window.
            scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
            let live = scene.handle(key).expect("mapped");
            assert_ne!(live, retired, "teardown {teardown} reissued a name");
            assert_eq!(
                scene.key_for_handle(retired),
                None,
                "teardown {teardown}: a retired name found a window"
            );
            assert_eq!(
                scene.key_for_handle(live),
                Some(key),
                "teardown {teardown}: the live window lost its name"
            );
            scene.remove(key);
        }
    }

    #[test]
    fn a_counter_at_its_end_stops_naming_rather_than_repeat_a_name() {
        // `u64` will not run out, but the behaviour AT the end is a choice and
        // not a detail: saturating would hand one name to every window after
        // the last, so two live windows would answer to it and a stale address
        // would land on whichever the map ordered first. Refusing to mint
        // leaves the window unnamed instead — off the report and unaddressable
        // — which is the same trade the report makes everywhere else, that no
        // name beats a wrong one.
        let mut scene = Scene::new();
        let last = SurfaceKey {
            client: 1,
            object: 1,
        };
        let beyond = SurfaceKey {
            client: 1,
            object: 2,
        };
        let further = SurfaceKey {
            client: 1,
            object: 3,
        };
        scene.set_next_handle(u64::MAX);
        scene.commit(last, surface([1, 2, 3, 0], 8, 8)).unwrap();
        assert_eq!(scene.handle(last), None, "the last handle was minted");
        scene.commit(beyond, surface([1, 2, 3, 0], 8, 8)).unwrap();
        scene.commit(further, surface([1, 2, 3, 0], 8, 8)).unwrap();
        assert_eq!(scene.handle(beyond), None);
        assert_eq!(scene.handle(further), None);
        assert_eq!(
            scene.key_for_handle(u64::MAX),
            None,
            "an exhausted counter handed out its own end"
        );
        // And an unnamed window is left OUT of the report rather than put in
        // it under a name nothing can resolve.
        let snapshot = scene.control_snapshot(800, 600);
        assert!(
            snapshot.windows.is_empty(),
            "an unnamed window was reported: {:?}",
            snapshot.windows
        );
    }

    #[test]
    fn a_commit_the_scene_refuses_mints_no_name() {
        // "The first time a toplevel TAKES pixels", not the first time it
        // tries to. Minting above `store_surface` rather than after it would
        // burn a name on a commit the ceiling refused, leaving a handle for a
        // surface the scene never held and advancing the counter for a window
        // that never appeared. That also unpicks the bound `key_for_handle`
        // documents, which counts stored surfaces and not attempted ones.
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        scene.surface_charge = BufferCharge::shm(MIN_SCENE_BYTES);
        let refused = scene
            .commit(key, surface([1, 2, 3, 0], 8, 8))
            .expect_err("the ceiling passed a surface it cannot hold");
        assert!(
            refused.contains("exceeding"),
            "refused for another reason: {refused}"
        );
        assert_eq!(scene.handle(key), None, "a refused commit minted a name");

        // And the counter did not move: the window that DOES take pixels gets
        // the name the refused one would have taken.
        scene.surface_charge = BufferCharge::none();
        scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
        assert_eq!(
            scene.handle(key),
            Some(1),
            "a refused commit spent a name anyway"
        );
    }

    #[test]
    fn no_window_is_ever_named_zero() {
        // A reader that defaults an absent number gets one that resolves to
        // nothing, rather than to whichever window was minted first.
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        assert_eq!(scene.key_for_handle(0), None, "0 named a window");
        scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
        assert_eq!(scene.handle(key), Some(1));
        assert_eq!(scene.key_for_handle(0), None, "0 named the first window");
    }

    #[test]
    fn an_empty_title_is_no_title_rather_than_a_blank_one() {
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        // The wire accepts a one-byte string that is just its NUL, so this is
        // reachable. Whatever draws a title should have ONE absent case.
        assert!(!scene.set_title(key, String::new()));
        assert_eq!(scene.title(key), None);

        assert!(scene.set_title(key, "NAMED".to_string()));
        assert!(scene.set_title(key, String::new()), "clearing is a change");
        assert_eq!(scene.title(key), None);
    }

    #[test]
    fn a_destroyed_toplevel_takes_its_name_with_it() {
        // The one teardown `remove` does not cover: the role object goes and
        // its wl_surface lives on.
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
        scene.set_title(key, "OLD TOPLEVEL".to_string());
        assert!(scene.forget_title(key));
        assert_eq!(scene.title(key), None);
        assert!(!scene.forget_title(key), "already gone");
    }

    #[test]
    fn a_client_cannot_spend_the_compositors_memory_on_a_title() {
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        // Truncated by CHARACTERS, not bytes: cutting a multi-byte sequence in
        // half would leave a string that is not UTF-8 at all.
        let long = "é".repeat(MAX_TITLE_CHARS * 4);
        assert!(scene.set_title(key, long));
        let stored = scene.title(key).unwrap();
        assert_eq!(stored.chars().count(), MAX_TITLE_CHARS);
        assert_eq!(stored.len(), MAX_TITLE_CHARS * 2, "é is two bytes");

        // A title exactly at the bound is kept whole.
        let exact = "A".repeat(MAX_TITLE_CHARS);
        assert!(scene.set_title(key, exact.clone()));
        assert_eq!(scene.title(key), Some(exact.as_str()));
    }

    #[test]
    fn client_removal_takes_its_titles_with_it() {
        let mut scene = Scene::new();
        let mine = SurfaceKey {
            client: 1,
            object: 1,
        };
        let theirs = SurfaceKey {
            client: 2,
            object: 1,
        };
        scene.set_title(mine, "MINE".to_string());
        scene.set_title(theirs, "THEIRS".to_string());
        scene.remove_client(1);
        assert_eq!(scene.title(mine), None);
        assert_eq!(scene.title(theirs), Some("THEIRS"));
    }

    #[test]
    fn client_removal_removes_only_its_surfaces() {
        let mut scene = Scene::new();
        scene
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 4,
                },
                surface([1, 2, 3, 0], 1, 1),
            )
            .unwrap();
        scene
            .commit(
                SurfaceKey {
                    client: 2,
                    object: 4,
                },
                surface([4, 5, 6, 0], 1, 1),
            )
            .unwrap();
        assert!(scene.remove_client(1));
        assert!(!scene.remove_client(3));
        assert_eq!(scene.surfaces.len(), 1);
        assert!(!scene.layout.contains(SurfaceKey {
            client: 1,
            object: 4
        }));
        assert!(scene.layout.check_invariants().is_ok());
        assert!(scene.surfaces.contains_key(&SurfaceKey {
            client: 2,
            object: 4
        }));
    }

    #[test]
    fn every_consumer_of_tiling_geometry_agrees_and_none_of_it_is_under_the_bar() {
        let mut scene = Scene::new();
        for object in 1..=3 {
            scene
                .commit(
                    SurfaceKey { client: 1, object },
                    surface([1, 2, 3, 0], 8, 8),
                )
                .unwrap();
        }
        scene
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 4,
                },
                surface([4, 5, 6, 0], 8, 8),
            )
            .unwrap();
        // The fourth size is the SMALL one, and it has to leave a client area
        // to be one: it was `BAR_HEIGHT + 60` until the band was carved out,
        // which took its tiles to zero client height and made every view here
        // skip the agreement assertion below. Four of four exercised, nothing
        // said so, and this is the file the helper was written for.
        let mut exercised = 0usize;
        for (width, height) in [
            (320, 200),
            (640, 400),
            (1920, 1080),
            (200, least_output_height(4)),
        ] {
            for view in scene.views(width, height) {
                // Nothing tiled may occupy a row the bar owns.
                assert!(
                    view.rect.y >= BAR_HEIGHT,
                    "{width}x{height}: view at y={}",
                    view.rect.y
                );
                assert!(
                    view.rect.y.saturating_add(view.rect.height) <= height,
                    "{width}x{height}: view runs past the output"
                );
                if view.rect.width == 0 || view.rect.height == 0 {
                    continue;
                }
                exercised = exercised.saturating_add(1);
                // The published layout and the hit test must name the same
                // surface at the same point, or a click lands on a tile other
                // than the one under the cursor with nothing to say so. Near
                // the ORIGIN, since hit testing is over the surface's own
                // pixels and these are smaller than the tiles they sit in.
                let x = view.rect.x.saturating_add(1);
                let y = view.rect.y.saturating_add(1);
                scene.pointer_x = i32::try_from(x).unwrap();
                scene.pointer_y = i32::try_from(y).unwrap();
                // Through `pointer_targets` — the PRODUCTION entry point.
                // Asking the `#[cfg(test)]` wrapper instead would let this
                // test pass while the compositor's own hit test drifted,
                // which is the exact defect the reservation is here to
                // prevent and the one that half-happened while it landed.
                assert_eq!(
                    scene
                        .pointer_targets(None, width, height)
                        .0
                        .map(|point| point.key),
                    Some(view.key),
                    "{width}x{height}: hit test disagrees with the layout at {x},{y}"
                );
            }
        }
        // Four surfaces at four output sizes, and the assertion above must
        // have RUN for every one of them. Without this the whole loop is
        // satisfied by a `continue`, which is how the smallest size stopped
        // testing anything and nothing failed.
        assert_eq!(exercised, 16);
    }

    #[test]
    fn a_title_band_tops_every_tile_partitions_it_and_swallows_its_own_clicks() {
        let mut scene = Scene::new();
        for object in 1..=3u32 {
            scene
                .commit(
                    SurfaceKey { client: 1, object },
                    surface([1, 2, 3, 0], 8, 8),
                )
                .unwrap();
        }
        scene
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 4,
                },
                surface([4, 5, 6, 0], 8, 8),
            )
            .unwrap();
        below(&mut scene, 4);
        // The last is a tile SHORTER than a band: the two GAP insets and 12
        // rows, so that arrangement is all band and no client and the
        // partition below has to hold there too.
        for (width, height) in [
            (320, least_output_height(8)),
            (640, 400),
            (1920, 1080),
            (200, BAR_HEIGHT + 2 * GAP + 12),
        ] {
            // The tile the split ACTUALLY produced, asked for independently:
            // band 0 leaves it uncarved. Deriving it from the band plus the
            // client instead — which is what `frame_rect` does — would make
            // the partition below agree with itself, and a client one row
            // short of its tile would pass.
            let tiles: Vec<Rect> = scene
                .layout
                .placements(width, scene.tiled_height(height), GAP, 0)
                .into_iter()
                .map(|placement| Rect {
                    y: placement.rect.y.saturating_add(BAR_HEIGHT),
                    ..placement.rect
                })
                .collect();
            let placements = scene.tiled_placements(width, height);
            assert_eq!(placements.len(), tiles.len());
            for (index, placement) in placements.iter().enumerate() {
                let band = placement.band;
                let client = placement.rect;
                let tile = *tiles.get(index).unwrap();
                assert_eq!((band.x, band.y), (tile.x, tile.y));
                assert_eq!(band.width, tile.width);
                assert_eq!((client.x, client.width), (band.x, band.width));
                // The band and the client PARTITION the tile: they meet at one
                // row and together cover it exactly, so a client rect that
                // grew back into the band — or fell one row short of it —
                // fails here rather than by painting over something.
                assert_eq!(band.height, TITLE_HEIGHT.min(tile.height));
                assert_eq!(client.y, band.y.saturating_add(band.height));
                assert_eq!(
                    client.y.saturating_add(client.height),
                    tile.y.saturating_add(tile.height),
                    "{width}x{height}: the tile is not the band plus the client"
                );
                // And `frame_rect` recovers exactly that tile, which is what
                // the border is drawn around.
                assert_eq!(frame_rect(placement), tile);
                if tile.width == 0 || band.height == 0 {
                    continue;
                }
                // And a click anywhere in the band reaches no client —
                // including the columns the surface's own pixels start in,
                // which is exactly where the hit test would answer if the
                // carve were missing.
                for y in band.y..band.y.saturating_add(band.height) {
                    for x in [band.x, band.x + 1, band.x + band.width - 1] {
                        scene.pointer_x = i32::try_from(x).unwrap();
                        scene.pointer_y = i32::try_from(y).unwrap();
                        assert_eq!(
                            scene.pointer_targets(None, width, height).0,
                            None,
                            "{width}x{height}: the band is clickable at {x},{y}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_five_zones_of_a_tile_answer_swap_and_the_four_sides() {
        // A tile at an offset, so a zone read from the point's ABSOLUTE
        // coordinates rather than its position within the rect is caught.
        let rect = Rect {
            x: 10,
            y: 10,
            width: 90,
            height: 90,
        };
        let left = DropKind::Beside {
            axis: Axis::Horizontal,
            before: true,
        };
        let right = DropKind::Beside {
            axis: Axis::Horizontal,
            before: false,
        };
        let above = DropKind::Beside {
            axis: Axis::Vertical,
            before: true,
        };
        let below = DropKind::Beside {
            axis: Axis::Vertical,
            before: false,
        };
        for (x, y, expected) in [
            (55, 55, DropKind::Swap),
            (40, 40, DropKind::Swap),
            (69, 69, DropKind::Swap),
            (55, 12, above),
            (55, 98, below),
            (12, 55, left),
            (98, 55, right),
            // The middle NINTH, so a point just outside it is a side even
            // though it is nowhere near an edge.
            (55, 39, above),
            (55, 70, below),
            (39, 55, left),
            (70, 55, right),
        ] {
            assert_eq!(zone_of(rect, x, y), expected, "at {x},{y}");
        }

        // Every point in the tile answers, and every zone is REACHABLE — a
        // sweep of the whole rect finds all five. Not that it finds nothing
        // else: `DropKind` has five inhabitants and a sixth is not
        // expressible, so the count is the reachability claim alone.
        let mut seen = Vec::new();
        for y in rect.y..rect.y + rect.height {
            for x in rect.x..rect.x + rect.width {
                let zone = zone_of(rect, x, y);
                if !seen.contains(&zone) {
                    seen.push(zone);
                }
            }
        }
        assert_eq!(seen.len(), 5, "{seen:?}");

        // The nearest edge is judged in PROPORTION to the tile, or a wide
        // short one would answer top or bottom almost everywhere: this point
        // is 5 pixels from the left of 300 and 1 from the top of 30, which is
        // nearer the left as a fraction and nearer the top in pixels.
        let wide = Rect {
            x: 0,
            y: 0,
            width: 300,
            height: 30,
        };
        assert_eq!(zone_of(wide, 5, 1), left);
        // And the other way: 30 of 300 across is a tenth, 1 of 30 down is a
        // thirtieth, so this one really is nearest the top.
        assert_eq!(zone_of(wide, 30, 1), above);

        // A TALL narrow tile, where the same rule bites the other way round —
        // the pair that pixels favour here is left and right, and proportion
        // has to overrule them. Two of 30 across is a fifteenth, five of 300
        // down is a sixtieth: nearer the top as a fraction, nearer the left
        // in pixels.
        let tall = Rect {
            x: 0,
            y: 0,
            width: 30,
            height: 300,
        };
        assert_eq!(zone_of(tall, 2, 5), above);
        assert_eq!(zone_of(tall, 1, 40), left);

        // A tile with no area has no edges to be nearer one of, and a swap is
        // the drop that needs no room.
        for degenerate in [
            Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 10,
            },
            Rect {
                x: 0,
                y: 0,
                width: 10,
                height: 0,
            },
        ] {
            assert_eq!(zone_of(degenerate, 0, 0), DropKind::Swap);
        }
    }

    #[test]
    fn a_bands_half_is_read_along_the_run_it_would_join() {
        // A band drop names a POSITION in a list, so which half of the band
        // the pointer is on has to be read along the direction that list
        // actually runs — across for a row, down for a stack. Reading it the
        // other way round makes one side of the row unaskable.
        //
        // This used to be a test about two geometries disagreeing: the drop
        // was aimed at the layout with the dragged window taken OUT, where a
        // row of two collapses and the target is in no container at all. With
        // the picture no longer re-flowing under a drag there is one geometry
        // and the question is simply the run's.
        let mut scene = Scene::new();
        for object in 1..=2 {
            scene
                .commit(
                    SurfaceKey { client: 1, object },
                    surface([1, 1, 1, 0], 8, 8),
                )
                .unwrap();
        }
        let (width, height) = (240, 600);
        let key = |object| SurfaceKey { client: 1, object };
        assert_eq!(scene.layout.run_direction(key(2)), Some(Axis::Horizontal));
        let band = tile(&scene, width, height, 2).band;
        assert!(band.width > band.height, "the band does not run across");

        // Left and right of the band's middle, BELOW its own middle so a
        // reading taken down the band would answer the same for both.
        for (x, before) in [
            (band.x + 1, true),
            (band.x + band.width.saturating_sub(2), false),
        ] {
            scene.pointer_x = i32::try_from(x).unwrap();
            scene.pointer_y = i32::try_from(band.y + band.height - 1).unwrap();
            assert_eq!(
                scene.drop_target(width, height),
                Some((key(2), DropKind::InRun { before })),
                "band at x={x}"
            );
        }
    }

    #[test]
    fn a_tabs_half_is_read_across_its_own_share_and_its_block_stands_on_that_edge() {
        // The tabbed half of the rule above, and the case where reading it the
        // wrong way is worst: a stacked band spans the container, so a reading
        // taken across still varies with the pointer, while a tab is one Nth of
        // one strip and a reading taken DOWN answers the same for every point
        // in it — one half of the tab unreachable, silently.
        let mut scene = Scene::new();
        let key = |object| SurfaceKey { client: 1, object };
        for object in 1..=3 {
            scene
                .commit(key(object), surface([1, 1, 1, 0], 8, 8))
                .unwrap();
            if object == 2 {
                scene.command(Command::Move(crate::layout::Direction::Down));
            }
        }
        scene.command(Command::SetPresentation(
            crate::layout::Presentation::Tabbed,
        ));
        let (width, height) = (240, 600);
        assert_eq!(
            scene.layout.run_direction(key(2)),
            Some(Axis::Horizontal),
            "a tabbed leaf's run does not travel across"
        );

        let band = tile(&scene, width, height, 2).band;
        assert!(band.width < width, "the tab is the whole strip");
        // Both aimed BELOW the tab's own middle, so a reading taken down it
        // would answer `before: false` for the two of them.
        for (x, before) in [
            (band.x + 1, true),
            (band.x + band.width.saturating_sub(2), false),
        ] {
            scene.pointer_x = i32::try_from(x).unwrap();
            scene.pointer_y = i32::try_from(band.y + band.height - 1).unwrap();
            assert_eq!(
                scene.drop_target(width, height),
                Some((key(2), DropKind::InRun { before })),
                "tab at x={x}"
            );
            // And the block promising it stands on the edge the run runs to —
            // a bar down the tab's side, not across its top.
            let area = hint_area(
                &tile(&scene, width, height, 2),
                DropKind::InRun { before },
                Some(Axis::Horizontal),
            );
            assert_eq!(
                area.height, band.height,
                "the block is not the tab's height"
            );
            assert!(area.width < band.width, "the block spans the whole tab");
            assert_eq!(
                area.x,
                if before {
                    band.x
                } else {
                    band.x + band.width - area.width
                },
                "the block is on the wrong side of the tab"
            );
        }
    }

    #[test]
    fn a_drop_reads_five_zones_in_a_tile_and_two_along_a_band() {
        // A row of two and a column of two in one arrangement:
        // `H[1, V[2, 3]]`.
        let mut scene = Scene::new();
        for object in 1..=2 {
            scene
                .commit(
                    SurfaceKey { client: 1, object },
                    surface([1, 1, 1, 0], 8, 8),
                )
                .unwrap();
        }
        scene
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 3,
                },
                surface([1, 1, 1, 0], 8, 8),
            )
            .unwrap();
        below(&mut scene, 3);
        // Tall enough that the COLUMN's two tiles each keep a real client
        // area. `least_output_height` reserves rows for one tile, and with two
        // the client comes out shorter than its own band — which makes a tile
        // and its band nearly the same rectangle, so a drop measured over the
        // whole tile agrees with one measured over the band and the two stop
        // being distinguishable.
        let (width, height) = (240, 600);
        let placements = scene.tiled_placements(width, height);
        assert!(
            placements
                .iter()
                .all(|placement| placement.rect.height > placement.band.height),
            "the output is too short to tell a tile from its band"
        );
        let at = |object: u32| {
            let index = placements
                .iter()
                .position(|placement| placement.key.object == object)
                .unwrap();
            *placements.get(index).unwrap()
        };
        let key = |object| SurfaceKey { client: 1, object };
        let go = |scene: &mut Scene, x: usize, y: usize| {
            scene.pointer_x = i32::try_from(x).unwrap();
            scene.pointer_y = i32::try_from(y).unwrap();
        };

        // The tile's own five zones reach the layout unchanged, and they do
        // NOT depend on the target's container: 1 sits in the ROW and still
        // answers above and below, which is the whole of what this commit
        // adds — a drop that makes the column it needs.
        let tile = at(1).rect;
        let middle = (tile.x + tile.width / 2, tile.y + tile.height / 2);
        for (x, y, expected) in [
            (middle.0, middle.1, DropKind::Swap),
            (
                middle.0,
                tile.y + 1,
                DropKind::Beside {
                    axis: Axis::Vertical,
                    before: true,
                },
            ),
            (
                middle.0,
                tile.y + tile.height - 2,
                DropKind::Beside {
                    axis: Axis::Vertical,
                    before: false,
                },
            ),
            (
                tile.x + 1,
                middle.1,
                DropKind::Beside {
                    axis: Axis::Horizontal,
                    before: true,
                },
            ),
            (
                tile.x + tile.width - 2,
                middle.1,
                DropKind::Beside {
                    axis: Axis::Horizontal,
                    before: false,
                },
            ),
        ] {
            go(&mut scene, x, y);
            assert_eq!(
                scene.drop_target(width, height),
                Some((key(1), expected)),
                "tile at {x},{y}"
            );
        }

        // A BAND keeps TWO zones along the run it is part of, because a strip
        // a line of text tall has no room for five and a run is a list rather
        // than an area. It names no axis at all — a place in the target's own
        // container, whatever that is.
        //
        // 2 sits in the COLUMN, so its band's run goes top to bottom and its
        // own top and bottom halves decide; its left and right do not.
        let band = at(2).band;
        for (x, y, before) in [
            (band.x + band.width / 2, band.y + 1, true),
            (band.x + band.width / 2, band.y + band.height - 1, false),
            (band.x + 1, band.y + 1, true),
            (band.x + band.width - 2, band.y + 1, true),
        ] {
            go(&mut scene, x, y);
            assert_eq!(
                scene.drop_target(width, height),
                Some((key(2), DropKind::InRun { before })),
                "column band at {x},{y}"
            );
        }

        // 1 sits in the ROW, where each leaf carries its own band at the top
        // of its own tile — so that run goes LEFT TO RIGHT and the half is
        // read across. Reading a band's height for this would make one side
        // of a row unreachable, every point in a 20-pixel strip answering the
        // same way.
        let row_band = at(1).band;
        for (x, before) in [
            (row_band.x + 1, true),
            (row_band.x + row_band.width - 2, false),
        ] {
            go(&mut scene, x, row_band.y + 1);
            assert_eq!(
                scene.drop_target(width, height),
                Some((key(1), DropKind::InRun { before })),
                "row band at x={x}"
            );
        }

        // A STACKED row: its bands run DOWN the container's top even though
        // the container itself is horizontal, so the half is read that way.
        scene.command(Command::Focus(crate::layout::Direction::Left));
        scene.command(Command::ToggleGrouped);
        let stacked = scene.tiled_placements(width, height);
        assert!(stacked.iter().all(|placement| placement.run.is_some()));
        let run = stacked.first().unwrap().band;
        for (y, before) in [(run.y + 1, true), (run.y + run.height - 1, false)] {
            go(&mut scene, run.x + run.width - 2, y);
            assert_eq!(
                scene.drop_target(width, height),
                Some((key(1), DropKind::InRun { before })),
                "stacked band at y={y}"
            );
        }

        // A stacked leaf's CONTENT area is a drop zone too, with the tile's
        // five, and only for the leaf that is SHOWN: the others' rectangles
        // cover the very same pixels, so without that guard a hidden one
        // would claim them. The shown leaf must not be the first, or a hit
        // test that ignored visibility would agree with this anyway.
        scene.command(Command::Focus(crate::layout::Direction::Down));
        let stacked = scene.tiled_placements(width, height);
        let shown = stacked
            .iter()
            .position(|placement| placement.visible)
            .unwrap();
        assert!(shown > 0, "the shown leaf is first, so this proves nothing");
        let shown_key = stacked.get(shown).unwrap().key;
        let content = stacked.get(shown).unwrap().rect;
        assert!(content.height > 0);
        for (y, expected) in [
            (
                content.y + 1,
                DropKind::Beside {
                    axis: Axis::Vertical,
                    before: true,
                },
            ),
            (content.y + content.height / 2, DropKind::Swap),
            (
                content.y + content.height - 2,
                DropKind::Beside {
                    axis: Axis::Vertical,
                    before: false,
                },
            ),
        ] {
            go(&mut scene, content.x + content.width / 2, y);
            assert_eq!(
                scene.drop_target(width, height),
                Some((shown_key, expected)),
                "stacked content at y={y}"
            );
        }

        // The desktop is neither: a release there is a cancelled drag.
        go(&mut scene, 0, height - 1);
        assert_eq!(scene.drop_target(width, height), None);
        assert_eq!(scene.band_press_at_pointer(width, height), None);
    }

    #[test]
    fn a_stacked_column_draws_every_band_but_only_the_focused_client() {
        let mut scene = Scene::new();
        let colors = [[1, 2, 3, 0], [4, 5, 6, 0], [7, 8, 9, 0]];
        for (index, color) in colors.iter().enumerate() {
            let object = u32::try_from(index).unwrap().saturating_add(1);
            scene
                .commit(SurfaceKey { client: 1, object }, surface(*color, 400, 400))
                .unwrap();
            // Only the SECOND makes the column; every later one joins it,
            // since a new window opens in the container the focused one is in.
            if index == 1 {
                below(&mut scene, object);
            }
        }
        let (width, height) = (320, least_output_height(200));
        let stride = width * 4;
        let mut frame = vec![0u8; stride * height];
        scene.pointer_x = 0;
        scene.pointer_y = i32::try_from(height - 1).unwrap();

        scene.command(Command::ToggleGrouped);

        // EVERY position in the stack, not just the one that happens to be
        // focused. All three leaves share the one content rectangle, so with
        // the last one shown a renderer that ignored visibility would paint
        // the other two and then overpaint them — green for the wrong reason,
        // which is what the first draft of this test did.
        for (index, shown) in colors.iter().enumerate() {
            let object = u32::try_from(index).unwrap().saturating_add(1);
            assert!(scene.focus_key(SurfaceKey { client: 1, object }));
            scene.render(&mut frame, width, height, stride);

            let placements = scene.tiled_placements(width, height);
            assert_eq!(placements.len(), 3);
            // Every band is painted, whether or not its client is shown: the
            // band is what says a stacked-away window is there.
            for placement in &placements {
                assert_eq!(
                    pixel(&frame, stride, placement.band.x + 1, placement.band.y + 1),
                    if placement.focused {
                        TITLE_FOCUSED
                    } else {
                        TITLE_UNFOCUSED
                    },
                    "a band went unpainted at {:?}",
                    placement.band
                );
            }
            // The frame a BORDER wraps is the client area ALONE in a stack.
            // The run's last band abuts the content exactly as an ordinary
            // band does, so joining it — which adjacency alone cannot refuse
            // — would draw that leaf's border one border above its own band,
            // inside the band before it, and only when the last of the stack
            // is shown.
            let content = placements.first().unwrap().rect;
            let run_top = placements.first().unwrap().band.y;
            let last_band = placements.last().unwrap().band;
            let above = Rect {
                x: last_band.x.saturating_sub(BORDER),
                y: run_top.saturating_sub(BORDER),
                width: last_band.width.saturating_add(BORDER * 2),
                height: last_band.y.saturating_sub(run_top.saturating_sub(BORDER)),
            };
            assert_eq!(
                count_color(&frame, stride, above, [0xc0, 0x70, 0xf0, 0]),
                0,
                "a border reached above the run's last band"
            );
            // The shown leaf's own top border SURVIVES the run. It rides one
            // border up into the last band, so a pass that drew each band
            // beside its border would erase it with a band belonging to a
            // later placement — every time the shown leaf is not the last.
            assert_eq!(
                pixel(&frame, stride, content.x + 10, content.y - 1),
                [0xc0, 0x70, 0xf0, 0],
                "the shown leaf's top border was painted over"
            );
            // Only the focused leaf's pixels reach the screen. The other two
            // are SIZED for the content area — so they keep their buffers
            // across a toggle — which is exactly why "not drawn" cannot be
            // inferred from the rectangle and has to be asserted here.
            assert!(
                frame.as_chunks::<4>().0.contains(shown),
                "the shown client {shown:?} never reached the screen"
            );
            for (other, hidden) in colors.iter().enumerate() {
                if other == index {
                    continue;
                }
                assert!(
                    !frame.as_chunks::<4>().0.contains(hidden),
                    "a stacked-away client painted {hidden:?}"
                );
            }

            // And a click anywhere in the content area reaches the shown leaf
            // only — never one of the two stacked behind it, whose rectangle
            // covers the very same pixels.
            for (dx, dy) in [(1, 1), (10, 20), (50, 100)] {
                scene.pointer_x = i32::try_from(content.x + dx).unwrap();
                scene.pointer_y = i32::try_from(content.y + dy).unwrap();
                assert_eq!(
                    scene
                        .pointer_targets(None, width, height)
                        .0
                        .map(|point| point.key),
                    Some(SurfaceKey { client: 1, object }),
                    "the hit test reached a stacked-away client at {dx},{dy}"
                );
            }
            // A grab is resolved the way a workspace switch resolves one: a
            // leaf that is not SHOWN is not somewhere the pointer can be, so
            // a grab held on it answers nothing rather than coordinates in a
            // window nobody can see.
            for other in 0..colors.len() {
                let held = SurfaceKey {
                    client: 1,
                    object: u32::try_from(other).unwrap().saturating_add(1),
                };
                assert_eq!(
                    scene.pointer_targets(Some(held), width, height).1.is_some(),
                    other == index,
                    "a grab on {held:?} resolved wrongly while {object} was shown"
                );
            }
            // Back to a corner, so the cursor never paints over the content
            // the next iteration is about to inspect.
            scene.pointer_x = 0;
            scene.pointer_y = i32::try_from(height - 1).unwrap();
        }
    }

    #[test]
    fn a_title_paints_into_its_own_band_and_nowhere_else() {
        let mut scene = Scene::new();
        let named = SurfaceKey {
            client: 1,
            object: 1,
        };
        let nameless = SurfaceKey {
            client: 1,
            object: 2,
        };
        scene.commit(named, surface([1, 2, 3, 0], 8, 8)).unwrap();
        scene.commit(nameless, surface([4, 5, 6, 0], 8, 8)).unwrap();
        // Longer than the tile is wide, so the clip is exercised rather than
        // assumed: 2x glyphs advance 12 pixels each, and the tile is 124.
        assert!(scene.set_title(named, "AB".repeat(40)));

        let (width, height) = (320, least_output_height(8));
        let stride = width * 4;
        let mut frame = vec![0u8; stride * height];
        // Parked outside every tile: the sprite paints last, over anything.
        scene.pointer_x = 0;
        scene.pointer_y = i32::try_from(height - 1).unwrap();
        scene.render(&mut frame, width, height, stride);

        let placements = scene.tiled_placements(width, height);
        let index = placements
            .iter()
            .position(|placement| placement.key == named)
            .unwrap();
        let band = placements.get(index).unwrap().band;
        let inside = count_color(&frame, stride, band, TITLE_TEXT);
        assert!(inside > 0, "the title never reached its band");
        // Every text pixel in the OUTPUT is one of those: the clip holds the
        // overlong title inside the band, and the untitled window's band is
        // bare rather than carrying a placeholder. One count answers both,
        // and a band drawn without the text's clip fails it.
        let whole = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        assert_eq!(count_color(&frame, stride, whole, TITLE_TEXT), inside);
    }

    #[test]
    fn a_bands_buttons_sit_at_its_right_end_and_answer_only_there() {
        let mut scene = Scene::new();
        let key = |object| SurfaceKey { client: 1, object };
        for object in 1..=2 {
            scene
                .commit(key(object), surface([1, 1, 1, 0], 8, 8))
                .unwrap();
        }
        let (width, height) = (600, least_output_height(8));
        let band = tile(&scene, width, height, 1).band;
        let rects = band_buttons(band).expect("a full-width band carries buttons");

        // Flush to the band's right edge, adjacent, and inside it.
        assert_eq!(
            rects.last().map(|slot| slot.x.saturating_add(slot.width)),
            Some(band.x.saturating_add(band.width))
        );
        for pair in rects.windows(2) {
            let (left, right) = (pair.first().unwrap(), pair.get(1).unwrap());
            assert_eq!(
                left.x.saturating_add(left.width),
                right.x,
                "a gap or overlap"
            );
        }
        // A whole title CELL beside them, not merely a nonzero gap — which
        // clearing the threshold at all would guarantee, and so would prove
        // nothing. `a_bands_least_width_...` pins the threshold itself.
        assert!(
            rects.first().unwrap().x.saturating_sub(band.x)
                >= TITLE_TEXT_LEFT + crate::text::CELL_WIDTH,
            "no room left for a name"
        );

        // Each button answers over its own slot and nothing answers left of
        // the first — that part of the band is still a drag handle.
        for (index, slot) in rects.iter().enumerate() {
            scene.pointer_x = i32::try_from(slot.x + slot.width / 2).unwrap();
            scene.pointer_y = i32::try_from(slot.y + slot.height / 2).unwrap();
            assert_eq!(
                scene.band_press_at_pointer(width, height),
                Some(BandPress::Button(key(1), *BUTTONS.get(index).unwrap())),
                "button {index}"
            );
        }
        scene.pointer_x = i32::try_from(rects.first().unwrap().x.saturating_sub(1)).unwrap();
        assert_eq!(
            scene.band_press_at_pointer(width, height),
            Some(BandPress::Handle(key(1))),
            "the strip's left stopped being a drag handle"
        );
    }

    #[test]
    fn the_first_window_carries_buttons_and_they_reach_its_workspace() {
        // The band an operator sees FIRST used to be the one that said least:
        // a lone window is in no container, so it had no presentation and its
        // band offered nothing until a second window existed. Its workspace is
        // its container now, so the buttons are there and pressing one is real.
        let mut scene = Scene::new();
        let key = |object| SurfaceKey { client: 1, object };
        scene.commit(key(1), surface([1, 1, 1, 0], 8, 8)).unwrap();
        let (width, height) = (600, least_output_height(8));
        assert_eq!(scene.tiled_placements(width, height).len(), 1);
        let alone = tile(&scene, width, height, 1);
        assert!(
            scene.band_buttons_of(&alone).is_some(),
            "the first window's band carries no buttons"
        );

        // Pressing one is not a no-op: the mark moves, and the choice is
        // waiting for the window that makes it visible.
        let lit = |scene: &Scene| {
            let frame = painted(scene, width, height);
            let band = tile(scene, width, height, 1).band;
            band_buttons(band)
                .unwrap()
                .iter()
                .map(|slot| count_color(&frame, width * 4, *slot, BUTTON_INK_ON) > 0)
                .collect::<Vec<_>>()
        };
        assert_eq!(lit(&scene), [false, false, true], "split is not marked");
        let slots = band_buttons(alone.band).unwrap();
        // Pressed where the pointer would press it, not by command: the hit
        // test is the half of a button an operator uses, and a lone window is
        // the case that answered nothing. Aimed before the frame below is
        // taken, since the pointer is itself something the scene draws.
        let stack = slots.first().copied().unwrap();
        scene.pointer_x = i32::try_from(stack.x + stack.width / 2).unwrap();
        scene.pointer_y = i32::try_from(stack.y + stack.height / 2).unwrap();
        assert_eq!(
            scene.band_press_at_pointer(width, height),
            Some(BandPress::Button(
                key(1),
                crate::layout::Presentation::Stacked
            )),
            "the first window's band answered no button"
        );
        // And the press moves NOTHING else. This is an assertion about PIXELS
        // and it has to be: a lone leaf laid out as a run of one would draw
        // the same tile and lose the border around its own title bar, since
        // `frame_rect` drops the band for any placement in a run. Both grouped
        // presentations are checked, because the lone-leaf case is served by
        // one line and a line can be written for one of them.
        let ungrouped = painted(&scene, width, height);
        let stride = width * 4;
        let moved_off_the_buttons = |after: &[u8]| {
            let mut moved = 0usize;
            for y in 0..height {
                for x in 0..width {
                    let at = y * stride + x * 4;
                    if ungrouped.get(at..at + 4) != after.get(at..at + 4)
                        && !slots.iter().any(|slot| contains(*slot, x, y))
                    {
                        moved = moved.saturating_add(1);
                    }
                }
            }
            moved
        };
        for (wanted, marks) in [
            (crate::layout::Presentation::Stacked, [true, false, false]),
            (crate::layout::Presentation::Tabbed, [false, true, false]),
        ] {
            scene.command(Command::SetPresentation(wanted));
            assert_eq!(lit(&scene), marks, "{wanted:?} did not take");
            assert_eq!(
                moved_off_the_buttons(&painted(&scene, width, height)),
                0,
                "{wanted:?} moved a lone window's pixels off its buttons"
            );
        }

        // A second window opens INTO that choice rather than ignoring it.
        scene.commit(key(2), surface([1, 1, 1, 0], 8, 8)).unwrap();
        assert!(
            scene
                .tiled_placements(width, height)
                .iter()
                .all(|placement| placement.run == Some(Axis::Horizontal)),
            "the workspace's tabs did not reach the container it grew"
        );
    }

    #[test]
    fn a_band_with_no_room_for_buttons_carries_none() {
        // A column of six tabs across a narrow output: each tab is a fraction
        // of one strip, and buttons there would be the whole tab with the
        // title squeezed out. The painter and the hit test come through the
        // same gate, so neither draws one either.
        let mut scene = Scene::new();
        let key = |object| SurfaceKey { client: 1, object };
        let height = least_output_height(8);
        for object in 1..=7 {
            scene
                .commit(key(object), surface([1, 1, 1, 0], 8, 8))
                .unwrap();
            if object == 3 {
                scene.command(Command::Move(crate::layout::Direction::Down));
            }
        }
        scene.command(Command::SetPresentation(
            crate::layout::Presentation::Tabbed,
        ));
        let narrow = 240;
        let tab = tile(&scene, narrow, height, 4);
        assert_eq!(tab.run, Some(Axis::Horizontal), "the column did not tab");
        assert!(band_buttons(tab.band).is_none(), "a tab found room");
        assert!(scene.band_buttons_of(&tab).is_none());
        scene.pointer_x = i32::try_from(tab.band.x + tab.band.width - 1).unwrap();
        scene.pointer_y = i32::try_from(tab.band.y + 1).unwrap();
        assert_eq!(
            scene.band_press_at_pointer(narrow, height),
            Some(BandPress::Handle(key(4))),
            "a narrow tab answered a button instead of a handle"
        );
    }

    #[test]
    fn the_stack_button_is_two_lines_over_a_thicker_window_and_fills_its_icon() {
        // Three marks are what tell this icon from the other two, and the
        // arithmetic has to hold at the band height the compositor actually
        // uses as well as at the edges. Counted as RUNS of ink rather than
        // rows: two marks that merged would colour the same rows and read as
        // one thicker mark on screen.
        // EVERY band height that carries buttons rather than a sample of
        // three. A band is `min(TITLE_HEIGHT, tile height)`, so the reachable
        // set is the gate's threshold up to a full band — nine heights — and
        // a 40 past it, since this arithmetic should not turn over on a band
        // taller than the one drawn today. Three samples left the middle
        // uncovered, where dividing by 5 rather than by the gate's own
        // constant draws three equal bars that pass every assertion below.
        for height in (BUTTON_ICON_LEAST + BUTTON_INSET * 2..=TITLE_HEIGHT).chain([40]) {
            let slot = Rect {
                x: 0,
                y: 0,
                width: BUTTON_WIDTH,
                height,
            };
            let (width, stride) = (BUTTON_WIDTH, BUTTON_WIDTH * 4);
            let mut frame = vec![0u8; stride * height];
            draw_button(
                &mut frame,
                width,
                height,
                stride,
                slot,
                Presentation::Stacked,
                BUTTON_INK,
            );
            let inked = |y: usize| {
                let row = Rect {
                    x: 0,
                    y,
                    width,
                    height: 1,
                };
                count_color(&frame, stride, row, BUTTON_INK) > 0
            };
            // Thicknesses of each run of ink, top to bottom.
            let mut runs: Vec<usize> = Vec::new();
            for y in 0..height {
                match (inked(y), y > 0 && inked(y - 1)) {
                    (true, false) => runs.push(1),
                    (true, true) => {
                        if let Some(last) = runs.last_mut() {
                            *last += 1;
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(
                runs.len(),
                3,
                "the stack icon is not three marks at {height}"
            );
            // The last is the WINDOW under two collapsed titles, so it is the
            // thickest — three equal bars would be a hamburger menu and would
            // say nothing about which leaf a stack shows.
            let body = runs.last().copied().unwrap();
            assert!(
                runs.iter().take(2).all(|thickness| body > *thickness),
                "the stack icon's body is not thicker than its lines at {height}"
            );
            // And it fills the icon rather than sitting short inside it, or it
            // reads as a smaller button beside its neighbours.
            let icon = inset(slot, BUTTON_INSET).unwrap();
            assert!(
                inked(icon.y),
                "the icon starts below its own top at {height}"
            );
            assert!(
                inked(icon.y + icon.height - 1),
                "the icon stops above its own bottom at {height}"
            );
            // And NOWHERE outside it. `ui::fill` bounds a mark to the FRAME
            // and not to the slot, so ink that overran the icon would land on
            // the band or on the neighbouring button — which is why the body
            // takes exactly what the lines leave and is given no floor.
            for y in (0..icon.y).chain(icon.y.saturating_add(icon.height)..height) {
                assert!(!inked(y), "ink at row {y} outside the icon at {height}");
            }
        }
    }

    #[test]
    fn a_band_too_short_to_draw_an_icon_carries_no_buttons_either() {
        // The refusal has to be the SAME question the painter asks, or the
        // band's last 48 pixels answer a press with nothing drawn there — a
        // short tile keeps its band and loses its client, so this is reachable
        // rather than theoretical.
        let wide = 600;
        let least = BUTTON_ICON_LEAST + BUTTON_INSET * 2;
        let draws = |height: usize, shows| {
            let stride = wide * 4;
            let mut frame = vec![0u8; stride * height.max(1)];
            draw_button(
                &mut frame,
                wide,
                height.max(1),
                stride,
                Rect {
                    x: 0,
                    y: 0,
                    width: BUTTON_WIDTH,
                    height,
                },
                shows,
                BUTTON_INK,
            );
            frame.chunks(4).any(|pixel| pixel == BUTTON_INK)
        };
        // Whenever the band answers, all THREE icons have something to draw —
        // the implication that matters, since `draw_button` is only ever
        // reached through this gate.
        for height in 0..=(least + 8) {
            let band = Rect {
                x: 0,
                y: 0,
                width: wide,
                height,
            };
            if band_buttons(band).is_none() {
                continue;
            }
            for shows in BUTTONS {
                assert!(
                    draws(height, shows),
                    "height {height} answers but draws nothing for {shows:?}"
                );
            }
        }
        // And the threshold is where it is: one pixel shorter refuses.
        let band = |height| Rect {
            x: 0,
            y: 0,
            width: wide,
            height,
        };
        assert!(
            band_buttons(band(least)).is_some(),
            "the least height refuses"
        );
        assert!(
            band_buttons(band(least - 1)).is_none(),
            "a band one pixel short still carries buttons"
        );
    }

    #[test]
    fn a_bands_least_width_leaves_a_whole_title_cell_beside_the_buttons() {
        // The reserve is a cell as titles are DRAWN. Reserving less leaves
        // part of one, which is the clipped smear the threshold exists to
        // prevent.
        let cell = crate::text::CELL_WIDTH;
        let least = BUTTON_WIDTH * BUTTONS.len() + TITLE_TEXT_LEFT + cell;
        let band = |width| Rect {
            x: 0,
            y: 0,
            width,
            height: TITLE_HEIGHT,
        };
        assert!(
            band_buttons(band(least)).is_some(),
            "the least width refuses"
        );
        assert!(
            band_buttons(band(least - 1)).is_none(),
            "a band one pixel short still carries buttons"
        );
        // The gap the title gets at that width is a whole cell, not part of one.
        let rects = band_buttons(band(least)).unwrap();
        let text = rects.first().unwrap().x - TITLE_TEXT_LEFT;
        assert!(text >= cell, "the name has less than one cell to sit in");
    }

    #[test]
    fn a_bands_buttons_mark_the_presentation_its_container_is_in() {
        let mut scene = Scene::new();
        let key = |object| SurfaceKey { client: 1, object };
        for object in 1..=2 {
            scene
                .commit(key(object), surface([1, 1, 1, 0], 8, 8))
                .unwrap();
        }
        let (width, height) = (600, least_output_height(8));
        let lit = |scene: &Scene| {
            let frame = painted(scene, width, height);
            let band = tile(scene, width, height, 1).band;
            band_buttons(band)
                .unwrap()
                .iter()
                .map(|slot| count_color(&frame, width * 4, *slot, BUTTON_INK_ON) > 0)
                .collect::<Vec<_>>()
        };
        // Exactly one is marked, and it moves with the presentation — the
        // band says which of the three the container is in as well as
        // offering the other two.
        assert_eq!(lit(&scene), [false, false, true], "split is not marked");
        scene.command(Command::SetPresentation(
            crate::layout::Presentation::Stacked,
        ));
        assert_eq!(lit(&scene), [true, false, false], "stacked is not marked");
        scene.command(Command::SetPresentation(
            crate::layout::Presentation::Tabbed,
        ));
        assert_eq!(lit(&scene), [false, true, false], "tabbed is not marked");
    }

    #[test]
    fn a_title_stops_before_the_buttons_rather_than_running_under_them() {
        let mut scene = Scene::new();
        let key = |object| SurfaceKey { client: 1, object };
        for object in 1..=2 {
            scene
                .commit(key(object), surface([1, 1, 1, 0], 8, 8))
                .unwrap();
        }
        // Long enough to reach the strip and past it.
        assert!(scene.set_title(key(1), "AB".repeat(60)));
        let (width, height) = (600, least_output_height(8));
        scene.pointer_x = 0;
        scene.pointer_y = i32::try_from(height - 1).unwrap();
        let frame = painted(&scene, width, height);
        let band = tile(&scene, width, height, 1).band;
        let rects = band_buttons(band).unwrap();
        let strip = Rect {
            x: rects.first().unwrap().x,
            y: band.y,
            width: band
                .x
                .saturating_add(band.width)
                .saturating_sub(rects.first().unwrap().x),
            height: band.height,
        };
        assert!(
            count_color(&frame, width * 4, band, TITLE_TEXT) > 0,
            "the title never reached its band"
        );
        assert_eq!(
            count_color(&frame, width * 4, strip, TITLE_TEXT),
            0,
            "the title ran under the buttons"
        );
    }

    #[test]
    fn a_tabs_title_is_clipped_to_its_share_of_the_strip() {
        // The clip that holds an overlong title inside a full-width band is
        // the same call for a tab, and a tab is where it MATTERS: the bands
        // are adjacent along the direction the text runs, so a title that
        // overflowed would land in the neighbouring tab's name rather than in
        // a gap. The other two are left untitled so one count answers it.
        let mut scene = Scene::new();
        let mut keys = Vec::new();
        for object in 1..=3 {
            let key = SurfaceKey { client: 1, object };
            scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
            if object == 2 {
                scene.command(Command::Move(crate::layout::Direction::Down));
            }
            keys.push(key);
        }
        let named = *keys.first().unwrap();
        assert!(scene.set_title(named, "AB".repeat(40)));
        scene.command(Command::SetPresentation(
            crate::layout::Presentation::Tabbed,
        ));

        let (width, height) = (320, least_output_height(8));
        let stride = width * 4;
        let mut frame = vec![0u8; stride * height];
        scene.pointer_x = 0;
        scene.pointer_y = i32::try_from(height - 1).unwrap();
        scene.render(&mut frame, width, height, stride);

        let placements = scene.tiled_placements(width, height);
        let index = placements
            .iter()
            .position(|placement| placement.key == named)
            .unwrap();
        let band = placements.get(index).unwrap().band;
        assert!(
            placements
                .iter()
                .all(|placement| placement.run == Some(Axis::Horizontal)),
            "the column did not tab, so this proves nothing"
        );
        assert!(band.width < width, "the tab is the whole strip");
        let inside = count_color(&frame, stride, band, TITLE_TEXT);
        assert!(inside > 0, "the title never reached its tab");
        let whole = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        assert_eq!(count_color(&frame, stride, whole, TITLE_TEXT), inside);
    }

    #[test]
    fn the_bar_names_the_workspaces_and_the_mark_follows_a_switch() {
        // The strip is the ONLY thing on screen that says which workspace an
        // operator is on: switching to an empty one leaves a bare desktop,
        // which is what the workspace they left looks like from behind a
        // fullscreen window. Driven through the scene rather than over
        // `bar::paint` directly, since what the strip is handed comes from the
        // layout and nothing else checks that it is asked at paint time.
        let mut scene = Scene::new();
        let key = |object| SurfaceKey { client: 1, object };
        let (width, height) = (600, least_output_height(8));
        let stride = width * 4;
        scene.commit(key(1), surface([1, 1, 1, 0], 8, 8)).unwrap();
        scene.command(Command::SwitchWorkspace(3));
        scene.commit(key(2), surface([1, 1, 1, 0], 8, 8)).unwrap();
        // The pointer paints last and parks at the origin, which is the first
        // cell — so it is moved off the strip before any of this is read.
        scene.pointer_y = i32::try_from(height - 1).unwrap();

        // Two workspaces hold a window, so the strip names both — and the
        // BLOCK is on the one being looked at.
        let blocks = |scene: &Scene| {
            let frame = painted(scene, width, height);
            // The block's OWN top row: the number is punched out of it lower
            // down, so a column of solid ink is not what a marked cell is.
            let mut runs = Vec::new();
            for x in 0..width {
                let inked = pixel(&frame, stride, x, 0) == bar::INK;
                match (inked, runs.last_mut()) {
                    (true, Some((_, end))) if *end == x => *end = x + 1,
                    (true, _) => runs.push((x, x + 1)),
                    _ => {}
                }
            }
            runs
        };
        let on_three = blocks(&scene);
        assert_eq!(
            on_three.len(),
            1,
            "one workspace is marked, not {on_three:?}"
        );
        scene.command(Command::SwitchWorkspace(1));
        let on_one = blocks(&scene);
        assert_eq!(on_one.len(), 1, "one workspace is marked, not {on_one:?}");
        // The mark MOVED, and leftwards, because 1 sorts before 3.
        assert!(
            on_one.first() < on_three.first(),
            "the mark did not follow the switch: {on_one:?} then {on_three:?}"
        );

        // A workspace nobody has been to is not on the strip; one the operator
        // switches to is, empty or not.
        scene.command(Command::SwitchWorkspace(7));
        let on_seven = blocks(&scene);
        assert_eq!(on_seven.len(), 1, "an empty workspace lost its mark");
        assert!(
            on_seven.first() > on_three.first(),
            "7 is not to the right of 3"
        );
    }

    #[test]
    fn a_fullscreen_tile_stops_at_the_bar_rather_than_covering_them() {
        // Fullscreen is where a dropped bar reservation reaches row 0: a
        // tiled placement is inset by GAP, so without the offset it would
        // start GAP rows down, over the bar but not at its top edge.
        // Fullscreen has no gap at all — it is the full area or nothing — so
        // it is the only arrangement whose pixels reach row 0 without it.
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        scene.commit(key, surface([9, 8, 7, 0], 400, 400)).unwrap();
        scene.command(Command::ToggleFullscreen);
        for (width, height) in [(320, 200), (640, 400)] {
            // `position`, not the iterator method whose name is also a shell
            // command: this file is `include_str!`'d into the td-compositor
            // recipe, so its text is scanned as a bootstrap step's.
            let views = scene.views(width, height);
            let index = views.iter().position(|view| view.key == key).unwrap();
            let view = *views.get(index).unwrap();
            assert_eq!(view.rect.y, BAR_HEIGHT, "{width}x{height}");
            assert_eq!(view.rect.x, 0, "{width}x{height}");
            assert_eq!(view.rect.height, height - BAR_HEIGHT, "{width}x{height}");
            assert_eq!(view.rect.width, width, "{width}x{height}");

            // And the pixels agree: the bar's rows keep their own colour and
            // the client's start immediately below them. The pointer sprite
            // is parked below the bar first — it paints last and would
            // otherwise be the thing found in row 0.
            let stride = width * 4;
            let mut frame = vec![0u8; stride * height];
            scene.pointer_x = i32::try_from(width / 4).unwrap();
            scene.pointer_y = i32::try_from(height - 1).unwrap();
            scene.render(&mut frame, width, height, stride);
            for y in 0..BAR_HEIGHT {
                // The leftmost pixels are the active workspace's cell, which
                // is the strip's two colours exchanged, so only THAT sample is
                // allowed either of them. The rest stay pinned to the bar's
                // background, or a strip that spanned the whole output would
                // pass this.
                let found = pixel(&frame, stride, 0, y);
                assert!(
                    found == bar::BACKGROUND || found == bar::INK,
                    "{width}x{height}: fullscreen reached the bar at 0,{y}"
                );
                for x in [width / 2, width - 1] {
                    assert_eq!(
                        pixel(&frame, stride, x, y),
                        bar::BACKGROUND,
                        "{width}x{height}: fullscreen reached the bar at {x},{y}"
                    );
                }
            }
            assert_eq!(pixel(&frame, stride, 0, BAR_HEIGHT), [9, 8, 7, 0]);

            // A click in ANY of the bar's rows and columns reaches no tile,
            // even though a fullscreen surface covers every column below.
            for y in 0..BAR_HEIGHT {
                for x in [0, width / 2, width - 1] {
                    scene.pointer_x = i32::try_from(x).unwrap();
                    scene.pointer_y = i32::try_from(y).unwrap();
                    assert_eq!(
                        scene.pointer_target(width, height),
                        None,
                        "{width}x{height}: the bar is clickable at {x},{y}"
                    );
                }
            }
            scene.pointer_x = 0;
            scene.pointer_y = i32::try_from(BAR_HEIGHT).unwrap();
            assert_eq!(
                scene.pointer_target(width, height).map(|point| point.key),
                Some(key)
            );
        }
    }

    #[test]
    fn an_output_no_taller_than_the_bar_tiles_nothing_and_paints_no_further() {
        let mut scene = Scene::new();
        scene
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([1, 2, 3, 0], 8, 8),
            )
            .unwrap();
        for height in [0, 1, BAR_HEIGHT] {
            let width = 64usize;
            let stride = width * 4;
            // Rows past the output, so "paints no further" is a readable
            // property rather than a buffer length that cannot change.
            let guard = 4usize;
            let mut frame = vec![0u8; stride * (height + guard)];
            scene.render(&mut frame, width, height, stride);
            assert!(
                frame
                    .get(stride * height..)
                    .is_some_and(|rows| rows.iter().all(|byte| *byte == 0)),
                "{height}: painted past the output"
            );
            assert!(scene
                .views(width, height)
                .iter()
                .all(|view| view.rect.height == 0 || view.rect.width == 0));
        }
    }

    #[test]
    fn renderer_uses_tiling_geometry_gaps_and_focus_borders() {
        let mut scene = Scene::new();
        for (object, color) in [(1, [1, 2, 3, 0]), (2, [4, 5, 6, 0])] {
            scene
                .commit(SurfaceKey { client: 1, object }, surface(color, 100, 100))
                .unwrap();
        }
        let width = 120usize;
        let height = 80 + BAR_HEIGHT;
        let stride = width * 4;
        let mut frame = vec![0; stride * height];
        scene.render(&mut frame, width, height, stride);

        // Two tiles side by side: the output's edge and the divider between
        // them are each one GAP, and each is exactly one border wide.
        let left = 24usize;
        let right = 72usize;
        // The divider is the gap's first column after the left tile, asked
        // of the layout rather than computed: a split's remainder pixel goes
        // to its first child.
        let first = scene
            .tiled_placements(width, height)
            .into_iter()
            .map(|placement| placement.rect)
            .min_by_key(|rect| rect.x)
            .unwrap();
        let divider = first.x + first.width;
        // A tile's top rows are its title band now, and the client's own
        // pixels start below it. Both are asserted, so a band that stopped
        // being drawn and a client that stopped being pushed down are two
        // different failures rather than one.
        assert_eq!(tiled(&frame, stride, left, GAP), TITLE_UNFOCUSED);
        assert_eq!(tiled(&frame, stride, right, GAP), TITLE_FOCUSED);
        assert_eq!(
            tiled(&frame, stride, left, GAP + TITLE_HEIGHT),
            [1, 2, 3, 0]
        );
        assert_eq!(
            tiled(&frame, stride, right, GAP + TITLE_HEIGHT),
            [4, 5, 6, 0]
        );
        assert_eq!(tiled(&frame, stride, 0, 30), [0x70, 0x70, 0x70, 0]);
        assert_eq!(tiled(&frame, stride, width - 1, 30), [0xc0, 0x70, 0xf0, 0]);
        assert_eq!(tiled(&frame, stride, divider, 30), [0xc0, 0x70, 0xf0, 0]);
        // No dead space: every tiled pixel is frame, band or client.
        let area = Rect {
            x: 0,
            y: BAR_HEIGHT,
            width,
            height: height - BAR_HEIGHT,
        };
        assert_eq!(count_color(&frame, stride, area, BACKGROUND), 0);
        // The bar owns its own rows and the tiles start below them. Sampled
        // at the launcher button's right edge, past its mark and the cursor.
        assert_eq!(pixel(&frame, stride, 23, 0), [0x18, 0x14, 0x20, 0]);
        assert_eq!(
            pixel(&frame, stride, 23, BAR_HEIGHT - 1),
            [0x18, 0x14, 0x20, 0]
        );

        scene.command(Command::Focus(crate::layout::Direction::Left));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(tiled(&frame, stride, 0, 30), [0xc0, 0x70, 0xf0, 0]);
        assert_eq!(tiled(&frame, stride, width - 1, 30), [0x70, 0x70, 0x70, 0]);
        // The shared divider follows focus to whichever side holds it, so
        // the unfocused neighbour's frame cannot be painted over it.
        assert_eq!(tiled(&frame, stride, divider, 30), [0xc0, 0x70, 0xf0, 0]);
        // The band follows focus with the border, and the two are separate
        // colours: a band that took the border's would say nothing new.
        assert_eq!(tiled(&frame, stride, left, GAP), TITLE_FOCUSED);
        assert_eq!(tiled(&frame, stride, right, GAP), TITLE_UNFOCUSED);
    }

    const BACKGROUND: [u8; 4] = [0x30, 0x25, 0x20, 0];
    const CROSS: [u8; 4] = [0xff, 0xff, 0xff, 0];
    const INK: [u8; 4] = [0x11, 0x22, 0x33, 0];
    const OTHER_INK: [u8; 4] = [0x44, 0x55, 0x66, 0];
    /// The one cursor surface most of these tests need; they are about what
    /// is DRAWN rather than about which surface named it.
    const CURSOR_SURFACE: u32 = 5;

    fn cursor_key(client: u64, object: u32) -> SurfaceKey {
        SurfaceKey { client, object }
    }

    fn aim(hotspot_x: i32, hotspot_y: i32) -> CursorRequest {
        CursorRequest {
            surface: CURSOR_SURFACE,
            hotspot_x,
            hotspot_y,
        }
    }

    /// A dmabuf whose first copy has not landed is drawn as a placeholder in
    /// the band colour over its visible rectangle, never as whatever the
    /// frame held; once a copy lands, its pixels are drawn.
    #[test]
    fn a_dmabuf_without_a_copy_draws_a_placeholder_until_one_lands() {
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        scene
            .commit(key, Surface::dmabuf_for_test(100, 100, 40_000))
            .unwrap();
        let width = 120usize;
        let height = 80 + BAR_HEIGHT;
        let stride = width * 4;
        let mut frame = vec![0xa5; stride * height];
        scene.render(&mut frame, width, height, stride);
        let inside = GAP + TITLE_HEIGHT;
        assert_eq!(tiled(&frame, stride, 60, inside), TITLE_UNFOCUSED);
        assert_eq!(tiled(&frame, stride, 60, inside + 40), TITLE_UNFOCUSED);
        let (slot, bytes) = scene
            .surface_mut(key)
            .unwrap()
            .snapshot_target(100, 100)
            .unwrap();
        *slot = Some([9, 8, 7, 0].repeat(bytes / 4));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(tiled(&frame, stride, 60, inside), [9, 8, 7, 0]);
        assert_eq!(tiled(&frame, stride, 60, inside + 40), [9, 8, 7, 0]);
    }

    /// An output with nothing committed to it, so every pixel below the bar
    /// is background and whatever the pointer paints is the only thing there.
    fn bare_output() -> (Scene, Vec<u8>, usize, usize, usize) {
        let width = 80usize;
        let height = least_output_height(40);
        let stride = width.saturating_mul(4);
        (
            Scene::new(),
            vec![0; stride * height],
            width,
            height,
            stride,
        )
    }

    #[test]
    fn a_client_cursor_lands_with_its_hotspot_on_the_pointer() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        // Nothing on screen moves for a cursor whose pixels have not
        // arrived, so the request itself owes no repaint.
        assert!(!scene.set_cursor(7, Some(aim(2, 3))));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), CROSS);

        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        // The hotspot is the pixel of the IMAGE that sits on the pointer, so
        // the image's own corner is that far back from it. Both corners are
        // asserted: a hotspot ADDED rather than subtracted puts the image the
        // same distance away on the other side, and one corner would not tell
        // the two apart.
        assert_eq!(pixel(&frame, stride, 38, 57), INK);
        assert_eq!(pixel(&frame, stride, 41, 60), INK);
        assert_eq!(pixel(&frame, stride, 37, 57), BACKGROUND);
        assert_eq!(pixel(&frame, stride, 42, 60), BACKGROUND);
        // And td's own is gone rather than drawn under it: the cross reaches
        // six pixels out, which a four-pixel image cannot have covered.
        assert_eq!(pixel(&frame, stride, 34, 60), BACKGROUND);
    }

    #[test]
    fn a_transparent_cursor_pixel_keeps_what_is_behind_it() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(0, 0)));
        // Opaque on the diagonal and clear elsewhere, which is the shape
        // every real cursor has: an arrow in a square of nothing. Premultiplied,
        // so a clear pixel contributes no colour of its own either.
        let mut pixels = Vec::new();
        for y in 0..2usize {
            for x in 0..2usize {
                if x == y {
                    pixels.extend_from_slice(&[INK[0], INK[1], INK[2], 0xff]);
                } else {
                    pixels.extend_from_slice(&[0, 0, 0, 0]);
                }
            }
        }
        assert!(scene.commit_cursor(
            cursor_key(7, CURSOR_SURFACE),
            Surface::from_shm_pixels(2, 2, pixels, SHM_ARGB8888).unwrap()
        ));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);
        assert_eq!(pixel(&frame, stride, 41, 61), INK);
        assert_eq!(pixel(&frame, stride, 41, 60), BACKGROUND);
        assert_eq!(pixel(&frame, stride, 40, 61), BACKGROUND);
    }

    #[test]
    fn a_hidden_cursor_paints_nothing_where_the_cross_was() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        assert!(scene.set_cursor(7, None));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), BACKGROUND);
        // Asking twice changes nothing, so the second request owes no paint.
        assert!(!scene.set_cursor(7, None));
    }

    #[test]
    fn pointer_focus_leaving_a_client_takes_its_cursor_with_it() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(0, 0)));
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);

        // Focus staying put keeps it, which is what makes the drop below
        // about the CHANGE rather than about being asked at all.
        assert!(!scene.focus_cursor(Some(7)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);

        // Onto a gap, the bar, or another client: `wl_pointer.leave` makes a
        // cursor undefined, and a departed client's is not td's to keep.
        assert!(scene.focus_cursor(None));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), CROSS);
        // And it does not come back when the pointer returns: the client
        // sets one again on the enter, which is what the protocol asks of it.
        assert!(!scene.focus_cursor(Some(7)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), CROSS);
    }

    /// Contents are keyed by CLIENT as well as surface, so one client's
    /// commit to the same object number cannot become another's cursor. The
    /// key type carries that rather than a check — but the same object
    /// number under two clients is exactly the collision a key that dropped
    /// the client would produce, so it is worth an assertion.
    #[test]
    fn one_clients_commit_cannot_fill_in_anothers_cursor() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(0, 0)));
        assert!(!scene.commit_cursor(cursor_key(9, CURSOR_SURFACE), surface(INK, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), CROSS);
        // Client 9's pixels are RETAINED — they are its surface's — and
        // pointing 7 at its own surface of the same number still draws 7's.
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(OTHER_INK, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), OTHER_INK);
    }

    /// The cursor ceiling allows no device memory: a cursor is drawn from
    /// linear bytes, and a dmabuf has none, so it is refused as an oversized
    /// one is and the cross stands in its place.
    #[test]
    fn a_dmabuf_cursor_is_refused_and_the_cross_stands() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(0, 0)));
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        assert!(scene.commit_cursor(
            cursor_key(7, CURSOR_SURFACE),
            Surface::dmabuf_for_test(4, 4, 64)
        ));
        assert!(!scene
            .cursor_images
            .contains_key(&cursor_key(7, CURSOR_SURFACE)));
        assert_eq!(scene.cursor_charge, BufferCharge::none());
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), CROSS);
    }

    /// The scene bounds td's own memory — copies, and the snapshots of the
    /// dmabufs it composites on the CPU — and only COUNTS dmabufs' device
    /// bytes: device memory is bounded by the runtime's leases, once per
    /// held buffer, which a per-surface total would count twice for a
    /// buffer on two surfaces.
    #[test]
    fn the_scene_bounds_copies_and_snapshots_and_counts_dmabufs() {
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        let other = SurfaceKey {
            client: 2,
            object: 1,
        };
        let third = SurfaceKey {
            client: 3,
            object: 1,
        };
        // A stand-in for copies filling the host ceiling but for two 8x8
        // dmabufs' snapshots and destinations: committing 128 MiB of real
        // surfaces would test nothing more.
        scene.surface_charge = BufferCharge::shm(MIN_SCENE_BYTES - 1024);
        scene
            .commit(key, Surface::dmabuf_for_test(8, 8, MAX_SCENE_DEVICE_BYTES))
            .unwrap();
        scene
            .commit(other, Surface::dmabuf_for_test(8, 8, 256))
            .unwrap();
        assert_eq!(
            scene.surface_charge.device_bytes(),
            MAX_SCENE_DEVICE_BYTES + 256
        );
        assert_eq!(scene.surface_charge.host_bytes(), MIN_SCENE_BYTES);
        let full = |needed: usize| {
            format!(
                "scene surfaces need {} bytes, exceeding {MIN_SCENE_BYTES}",
                MIN_SCENE_BYTES + needed
            )
        };
        let refused = scene
            .commit(third, surface([1, 2, 3, 0], 1, 1))
            .unwrap_err();
        assert_eq!(refused, full(4));
        // A dmabuf's snapshot and destination are refused as td's bytes,
        // as a copy is.
        let refused = scene
            .commit(third, Surface::dmabuf_for_test(1, 1, 4096))
            .unwrap_err();
        assert_eq!(refused, full(8));
        // The ledger returns what the scene stops holding as a surface.
        // The copies above were a stand-in charge; only the dmabufs are held.
        scene.surface_charge = BufferCharge::dmabuf(MAX_SCENE_DEVICE_BYTES + 256)
            .checked_add(BufferCharge::composition(1024))
            .unwrap();
        scene.commit(key, surface([1, 2, 3, 0], 8, 8)).unwrap();
        assert_eq!(
            (
                scene.surface_charge.host_bytes(),
                scene.surface_charge.device_bytes()
            ),
            (768, 256)
        );
        scene.remove_client(2);
        assert_eq!(scene.surface_charge, BufferCharge::shm(256));
    }

    /// A client may hold several cursor surfaces at once — an animated
    /// cursor is a frame per surface, and a toolkit pre-renders one per
    /// shape — and switching between them by NAMING them is a `set_cursor`
    /// with no commit behind it. Each surface keeps its own contents, so the
    /// switch draws what that surface holds rather than the cross.
    #[test]
    fn each_cursor_surface_keeps_its_own_contents_across_a_switch() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        let other = CURSOR_SURFACE.saturating_add(1);
        scene.set_cursor(7, Some(aim(0, 0)));

        // A commit to a surface nobody is pointing with is RETAINED and not
        // drawn: it owes no paint, and the cross still stands.
        assert!(!scene.commit_cursor(cursor_key(7, other), surface(OTHER_INK, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), CROSS);

        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);

        // Naming the other surface draws what IT holds — neither the cross
        // nor a copy of the surface just left. Two distinct inks, so a
        // switch that kept the previous image and one that drew nothing are
        // different failures rather than the same one.
        assert!(scene.set_cursor(
            7,
            Some(CursorRequest {
                surface: other,
                hotspot_x: 0,
                hotspot_y: 0,
            })
        ));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), OTHER_INK);

        // And back, with no commit in either direction.
        assert!(scene.set_cursor(7, Some(aim(0, 0))));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);
    }

    /// A destroyed surface takes its pixels with it wherever td holds them.
    /// A tile's go with `remove`; a cursor's went nowhere until this, so a
    /// client that destroyed the surface it was pointing with left a copy of
    /// a surface that no longer exists on screen until focus next moved.
    #[test]
    fn destroying_the_surface_being_pointed_with_takes_its_cursor_too() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(0, 0)));
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);

        // Another of the client's surfaces going first changes nothing: the
        // drop is about the surface being POINTED with, not about the client
        // destroying anything at all.
        scene.remove(SurfaceKey {
            client: 7,
            object: CURSOR_SURFACE.saturating_add(1),
        });
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);

        scene.remove(SurfaceKey {
            client: 7,
            object: CURSOR_SURFACE,
        });
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), CROSS);
    }

    /// A cursor surface whose buffer is taken away keeps its aim and loses
    /// its image, which is a different state from both "hidden" and "never
    /// named" even though the cross serves two of the three.
    #[test]
    fn detaching_a_cursor_buffer_leaves_the_surface_named_and_aimed() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(0, 0)));
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        assert!(scene.detach_cursor(cursor_key(7, CURSOR_SURFACE)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), CROSS);
        // Detaching twice takes nothing the second time, so it owes no paint.
        assert!(!scene.detach_cursor(cursor_key(7, CURSOR_SURFACE)));
        // Still NAMED: a commit is adopted without another `set_cursor`, which
        // a drop to "never named" would have refused.
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);
        // And it is scoped like every other cursor call: another surface's
        // detach takes nothing.
        assert!(!scene.detach_cursor(cursor_key(7, CURSOR_SURFACE.saturating_add(1))));
        assert!(!scene.detach_cursor(cursor_key(9, CURSOR_SURFACE)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);
    }

    /// The ledger is per CLIENT, and it is a ledger rather than a
    /// high-water mark: everything that drops a retained image has to give
    /// its charge back, or the ceiling leaks until no cursor is admitted at
    /// all and nothing says why.
    ///
    /// Bytes and HOLDINGS are checked at every step, because they are the two
    /// halves of applications/hardware-rendering.md's accounting row and they fail differently:
    /// a leaked holding is invisible to a byte ceiling, and would still be
    /// wrong under a kind whose cost is a card's rather than td's.
    #[test]
    fn the_cursor_ledger_is_per_client_and_gives_its_charge_back() {
        let mut scene = Scene::new();
        // A full-size cursor is a quarter of one client's allowance, so four
        // fit and the fifth does not.
        let side = MAX_CURSOR_DIMENSION;
        let each = side.saturating_mul(side).saturating_mul(4);
        assert_eq!(each.saturating_mul(4), MAX_CURSOR_BYTES_PER_CLIENT);
        for object in 0..4u32 {
            assert!(!scene.commit_cursor(cursor_key(7, object), surface(INK, side, side)));
        }
        assert_eq!(scene.cursor_bytes(), MAX_CURSOR_BYTES_PER_CLIENT);
        assert_eq!(scene.cursor_buffers(), 4);
        assert!(!scene.commit_cursor(cursor_key(7, 4), surface(INK, side, side)));
        assert_eq!(scene.cursor_bytes(), MAX_CURSOR_BYTES_PER_CLIENT);
        assert_eq!(scene.cursor_buffers(), 4);

        // ANOTHER client is unaffected, which one shared ledger would not
        // manage: a first-come total would let the client above deny every
        // other a cursor for as long as it stayed connected.
        assert!(!scene.commit_cursor(cursor_key(9, 0), surface(INK, side, side)));
        assert_eq!(
            scene.cursor_bytes(),
            MAX_CURSOR_BYTES_PER_CLIENT.saturating_add(each)
        );
        assert_eq!(scene.cursor_buffers(), 5);

        // Replacing a frame with one the same size is not a fifth cursor:
        // what the surface already holds is returned before the new image is
        // weighed, or a client at its ceiling could never redraw. The HOLDING
        // is returned with it — a replacement that added one without
        // subtracting would be invisible here in bytes and never given back.
        assert!(!scene.commit_cursor(cursor_key(7, 0), surface(OTHER_INK, side, side)));
        assert_eq!(
            scene.cursor_bytes(),
            MAX_CURSOR_BYTES_PER_CLIENT.saturating_add(each)
        );
        assert_eq!(scene.cursor_buffers(), 5);

        // Every route out gives the bytes back: a null attach, a destroy,
        // and a departure.
        assert!(!scene.detach_cursor(cursor_key(7, 0)));
        assert_eq!(
            scene.cursor_bytes(),
            MAX_CURSOR_BYTES_PER_CLIENT.saturating_add(each) - each
        );
        assert_eq!(scene.cursor_buffers(), 4);
        scene.remove(cursor_key(7, 1));
        assert_eq!(scene.cursor_bytes(), each.saturating_mul(3));
        assert_eq!(scene.cursor_buffers(), 3);
        scene.remove_client(7);
        assert_eq!(scene.cursor_bytes(), each);
        assert_eq!(scene.cursor_buffers(), 1);
        scene.remove_client(9);
        assert_eq!(scene.cursor_bytes(), 0);
        assert_eq!(scene.cursor_buffers(), 0);
        assert!(scene.cursor_images.is_empty());
    }

    /// A commit td cannot hold DISCARDS what the surface held, rather than
    /// leaving the previous frame drawn. The buffer is released either way,
    /// so keeping it would freeze an animated cursor on one frame while the
    /// client believed every one of them took.
    #[test]
    fn a_refused_cursor_frame_takes_the_one_it_replaces_with_it() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(0, 0)));
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);

        // Refused for its SIZE.
        let over = MAX_CURSOR_DIMENSION.saturating_add(1);
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, over, over)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), CROSS);
        assert_eq!(scene.cursor_bytes(), 0);

        // And refused for the client's CEILING, which answers the same way
        // rather than keeping a frame the client has replaced. The small
        // image is what is drawn; the others are just weight, taken to where
        // one more full-size image does not fit beside them.
        let side = MAX_CURSOR_DIMENSION;
        let full = side.saturating_mul(side).saturating_mul(4);
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        for object in 1..4u32 {
            assert!(!scene.commit_cursor(cursor_key(7, object), surface(INK, side, side)));
        }
        let half = side.saturating_div(2);
        assert!(!scene.commit_cursor(cursor_key(7, 4), surface(INK, half, half)));
        let weight = full
            .saturating_mul(3)
            .saturating_add(half.saturating_mul(half).saturating_mul(4));
        assert!(weight.saturating_add(full) > MAX_CURSOR_BYTES_PER_CLIENT);
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);

        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, side, side)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), CROSS);
        // The weight is still there: a refusal drops the surface's own image
        // and nobody else's.
        assert_eq!(scene.cursor_bytes(), weight);
    }

    const PLANE_64: CursorPlaneSize = CursorPlaneSize {
        width: 64,
        height: 64,
    };

    /// With a cursor plane the frame carries no pointer, in every render,
    /// the status strip's and the comparisons' among them; the plane is
    /// asked for td's cross at the pointer less its hotspot.
    #[test]
    fn a_pointer_on_the_cursor_plane_is_drawn_into_no_frame() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 4;
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 4), CROSS);
        let mut strip = frame.clone();
        scene
            .render_status(&mut strip, width, height, stride)
            .unwrap();
        assert_eq!(pixel(&strip, stride, 40, 4), CROSS);

        scene.set_cursor_plane(Some(PLANE_64));
        let mut planed = vec![0; frame.len()];
        scene.render(&mut planed, width, height, stride);
        assert_ne!(pixel(&planed, stride, 40, 4), CROSS);
        let mut omitted = vec![0; frame.len()];
        scene.render_screenshot(&mut omitted, width, height, stride);
        assert_eq!(
            planed, omitted,
            "the plane's frame differs from a pointer-free one"
        );
        let mut strip = planed.clone();
        scene
            .render_status(&mut strip, width, height, stride)
            .unwrap();
        assert_eq!(strip, planed);
        let PlaneCursor::Shown { image, corner, .. } = scene.plane_cursor() else {
            panic!("the cross is not on the plane");
        };
        assert_eq!((image.width, image.height), (CROSS_SIDE, CROSS_SIDE));
        assert_eq!(image.hotspot, (6, 6));
        assert_eq!(corner, (34, -2));
        // Opaque white on transparent, the plus through the hotspot.
        let at = |x: usize, y: usize| &image.pixels[(y * CROSS_SIDE + x) * 4..][..4];
        assert_eq!(at(6, 0), [0xff; 4]);
        assert_eq!(at(0, 6), [0xff; 4]);
        assert_eq!(at(0, 0), [0; 4]);
        assert_eq!(at(12, 12), [0; 4]);
    }

    /// The renderer keeps the pointer where the plane cannot show it: an
    /// image larger than the plane, and a viewport, which scales it with
    /// the scene. A private screen and a hidden cursor show none at all.
    #[test]
    fn the_pointer_falls_back_to_the_frame_where_the_plane_cannot_show_it() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.set_cursor_plane(Some(PLANE_64));
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(1, 2)));
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 64, 64)));
        let PlaneCursor::Shown {
            image,
            corner,
            identity,
        } = scene.plane_cursor()
        else {
            panic!("a 64-pixel cursor is not on a 64-pixel plane");
        };
        assert_eq!((image.width, image.height), (64, 64));
        assert!(image.opaque, "an XRGB cursor is opaque");
        assert_eq!(corner, (39, 58));
        scene.render(&mut frame, width, height, stride);
        assert_ne!(pixel(&frame, stride, 40, 60), INK);

        // Motion keeps the identity, and so does a commit to a surface not
        // drawn; a new commit of the drawn one, even of the same pixels,
        // does not.
        scene.pointer_x = 41;
        assert!(!scene.commit_cursor(cursor_key(7, CURSOR_SURFACE + 1), surface(INK, 4, 4)));
        assert!(!scene.detach_cursor(cursor_key(7, CURSOR_SURFACE + 1)));
        assert!(matches!(
            scene.plane_cursor(),
            PlaneCursor::Shown { identity: same, .. } if same == identity
        ));
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 64, 64)));
        let PlaneCursor::Shown {
            identity: committed,
            ..
        } = scene.plane_cursor()
        else {
            panic!("the recommitted cursor left the plane");
        };
        assert_ne!(committed, identity);
        // Unselected and selected again with the same request, its pixels
        // changed meanwhile: a different image, whatever the selection says.
        assert!(scene.focus_cursor(None));
        assert!(!scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(OTHER_INK, 64, 64)));
        assert!(scene.set_cursor(7, Some(aim(1, 2))));
        assert!(matches!(
            scene.plane_cursor(),
            PlaneCursor::Shown { identity: again, .. } if again != committed
        ));

        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 65, 65)));
        assert!(matches!(scene.plane_cursor(), PlaneCursor::Software));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 41, 60), INK);

        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        let screen = crate::output::OutputDimensions { width, height };
        let admission = crate::allocation::Alloc::UNLIMITED;
        scene.viewport = Some(
            crate::desktop_viewport::Viewport::new(
                &admission,
                crate::output::OutputDimensions {
                    width: 640,
                    height: 480,
                },
                screen,
            )
            .unwrap(),
        );
        assert!(matches!(scene.plane_cursor(), PlaneCursor::Software));
        scene.viewport = None;
        assert!(matches!(scene.plane_cursor(), PlaneCursor::Shown { .. }));

        scene.set_cursor(7, None);
        assert!(matches!(scene.plane_cursor(), PlaneCursor::Hidden));
        scene.set_cursor(7, Some(aim(1, 2)));
        scene.set_attention(true);
        assert!(matches!(scene.plane_cursor(), PlaneCursor::Hidden));
        scene.set_attention(false);
        scene.lock();
        assert!(matches!(scene.plane_cursor(), PlaneCursor::Hidden));
    }

    /// A premultiplied ARGB cursor goes to the plane as it is, alpha kept.
    #[test]
    fn a_translucent_cursor_keeps_its_alpha_on_the_plane() {
        let mut scene = Scene::new();
        scene.set_cursor_plane(Some(PLANE_64));
        scene.set_cursor(7, Some(aim(0, 0)));
        let pixels = [0x10, 0x20, 0x30, 0x40].repeat(4);
        let image = Surface::from_shm_pixels(2, 2, pixels.clone(), SHM_ARGB8888).unwrap();
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), image));
        let PlaneCursor::Shown { image, .. } = scene.plane_cursor() else {
            panic!("an ARGB cursor is not on the plane");
        };
        assert!(!image.opaque);
        assert_eq!(image.pixels, pixels.as_slice());
    }

    #[test]
    fn an_oversized_cursor_is_refused_and_tds_own_stands() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(0, 0)));
        let over = MAX_CURSOR_DIMENSION.saturating_add(1);
        // One side over the bound is enough, and it is checked on both: a
        // check on the area alone would admit a 1x100000 image.
        assert!(!scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, over, 1)));
        assert!(!scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 1, over)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), CROSS);
        // The bound itself is admitted rather than being off by one.
        assert!(scene.commit_cursor(
            cursor_key(7, CURSOR_SURFACE),
            surface(INK, MAX_CURSOR_DIMENSION, MAX_CURSOR_DIMENSION)
        ));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);

        // An oversized image REPLACES a drawable one rather than being
        // dropped beside it: the surface's content is now something td will
        // not draw, and the previous frame is one the client has replaced.
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, over, over)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), CROSS);
    }

    #[test]
    fn a_re_aimed_cursor_keeps_the_pixels_already_committed() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(0, 0)));
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        // A second request moves the image the client already sent, so this
        // one DOES owe a paint where the first owed none.
        assert!(scene.set_cursor(7, Some(aim(3, 0))));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 37, 60), INK);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);
        assert_eq!(pixel(&frame, stride, 41, 60), BACKGROUND);
        // Re-asking for the same hotspot moves nothing, which is the request
        // a toolkit makes on every enter.
        assert!(!scene.set_cursor(7, Some(aim(3, 0))));
        // Hiding draws nothing, and naming the surface again draws it again:
        // what the SURFACE holds is not the cursor's to discard, and a
        // client that hides and re-shows sends no second copy of it.
        assert!(scene.set_cursor(7, None));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), BACKGROUND);
        assert!(scene.set_cursor(7, Some(aim(3, 0))));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), INK);
    }

    /// An attach's x and y ARE the surface offset at the version td
    /// advertises — `wl_surface.offset` replaces those arguments only from
    /// version 5 — so they are what `wl_pointer.set_cursor` decrements the
    /// hotspot by.
    #[test]
    fn an_attach_offset_moves_the_hotspot_of_the_cursor_it_draws() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(2, 3)));
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 38, 57), INK);

        // DECREMENTED, so the image moves the way the offset points: the
        // client slid its contents down and right, and the pointer — which has
        // not moved — is that much nearer their top-left corner. An offset
        // ADDED moves the image the same distance the other way, which is why
        // the corner it left is asserted beside the one it reached.
        assert!(scene.offset_cursor(cursor_key(7, CURSOR_SURFACE), (1, 2)));
        assert_eq!(scene.cursor_image(), Some((1, 1, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 39, 59), INK);
        assert_eq!(pixel(&frame, stride, 38, 57), BACKGROUND);

        // It ACCUMULATES rather than replacing, because an offset is measured
        // from the buffer it replaces and not from the surface's origin.
        assert!(scene.offset_cursor(cursor_key(7, CURSOR_SURFACE), (-1, -2)));
        assert_eq!(scene.cursor_image(), Some((2, 3, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 38, 57), INK);
    }

    /// A hotspot is the POINTER's state rather than the surface's: it arrives
    /// with `set_cursor`, so a surface nobody is pointing with has none to
    /// move. That is the limit of what an offset can reach rather than an
    /// approximation of it — a client that names such a surface later supplies
    /// a hotspot with the request.
    #[test]
    fn an_offset_to_a_surface_nobody_points_with_moves_no_hotspot() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(2, 3)));
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        // Another surface of the same client, and the same surface of another
        // client: a key compared on one half alone would take one of them.
        assert!(!scene.offset_cursor(cursor_key(7, CURSOR_SURFACE.saturating_add(1)), (1, 2)));
        assert!(!scene.offset_cursor(cursor_key(9, CURSOR_SURFACE), (1, 2)));
        // And a zero offset is the ordinary attach, which owes no paint.
        assert!(!scene.offset_cursor(cursor_key(7, CURSOR_SURFACE), (0, 0)));
        assert_eq!(scene.cursor_image(), Some((2, 3, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 38, 57), INK);

        // A HIDDEN cursor has no hotspot either, and re-showing the surface
        // supplies one rather than resuming whatever an offset had left.
        assert!(scene.set_cursor(7, None));
        assert!(!scene.offset_cursor(cursor_key(7, CURSOR_SURFACE), (1, 2)));
        assert!(scene.set_cursor(7, Some(aim(2, 3))));
        assert_eq!(scene.cursor_image(), Some((2, 3, 4, 4)));
    }

    /// An offset with no pixels under it owes no paint — td's own cross is
    /// what is drawn and it does not move — but it is not discarded either:
    /// the image that arrives next lands where the offset left the hotspot.
    #[test]
    fn an_offset_before_the_pixels_owes_no_paint_and_is_not_forgotten() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(2, 3)));
        assert!(!scene.offset_cursor(cursor_key(7, CURSOR_SURFACE), (1, 2)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), CROSS);

        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));
        assert_eq!(scene.cursor_image(), Some((1, 1, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 39, 59), INK);
        assert_eq!(pixel(&frame, stride, 38, 57), BACKGROUND);
    }

    /// The hotspot is an ACCUMULATOR: `set_cursor` names one in the protocol's
    /// own `int` and every attach after that decrements it, so three attaches a
    /// client can send in one breath take it outside that range and bring it
    /// back. It is held wider for exactly this — clamped at the `i32` ends the
    /// excursion loses a pixel on the way home, and the cursor comes back
    /// beside where the client put it with nothing saying why.
    #[test]
    fn a_hotspot_leaves_the_range_a_client_can_name_and_comes_back_exactly() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 40;
        scene.pointer_y = 60;
        scene.set_cursor(7, Some(aim(0, 0)));
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 4, 4)));

        assert!(scene.offset_cursor(cursor_key(7, CURSOR_SURFACE), (i32::MAX, 0)));
        // Drawn NOWHERE while it is out there, and not as a cross either: a
        // client's image is what the pointer paints, wherever that lands.
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 40, 60), BACKGROUND);
        assert_eq!(pixel(&frame, stride, 0, 60), BACKGROUND);
        assert_eq!(pixel(&frame, stride, width - 1, 60), BACKGROUND);

        // One step further out than the way home, so the exact answer is -1
        // where a hotspot clamped at the `i32` ends comes back 0.
        assert!(scene.offset_cursor(cursor_key(7, CURSOR_SURFACE), (2, 0)));
        assert!(scene.offset_cursor(cursor_key(7, CURSOR_SURFACE), (i32::MIN, 0)));
        assert_eq!(scene.cursor_image(), Some((-1, 0, 4, 4)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 41, 60), INK);
        assert_eq!(pixel(&frame, stride, 40, 60), BACKGROUND);
    }

    #[test]
    fn a_cursor_past_the_corner_is_clipped_rather_than_wrapped() {
        let (mut scene, mut frame, width, height, stride) = bare_output();
        scene.pointer_x = 2;
        scene.pointer_y = 50;
        // A hotspot deeper into the image than the pointer is into the
        // output, so the image's corner lands at a NEGATIVE column — the
        // ordinary case at a screen edge rather than something to refuse.
        scene.set_cursor(7, Some(aim(10, 10)));
        assert!(scene.commit_cursor(cursor_key(7, CURSOR_SURFACE), surface(INK, 16, 16)));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, 0, 40), INK);
        assert_eq!(pixel(&frame, stride, 7, 40), INK);
        assert_eq!(pixel(&frame, stride, 8, 40), BACKGROUND);
        // The columns that fell off the left are not on the right: an origin
        // taken as unsigned would wrap them to the far edge of the row.
        assert_eq!(pixel(&frame, stride, width - 1, 40), BACKGROUND);
    }

    #[test]
    fn committing_an_existing_surface_updates_without_mapping_twice() {
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 9,
        };
        scene.commit(key, surface([1, 2, 3, 0], 1, 1)).unwrap();
        scene.commit(key, surface([4, 5, 6, 0], 2, 2)).unwrap();
        assert_eq!(scene.surfaces.len(), 1);
        assert_eq!(scene.layout.placements(100, 100, 0, 0).len(), 1);
        assert_eq!(scene.surface_charge.host_bytes(), 16);
        assert!(scene.layout.check_invariants().is_ok());
    }

    #[test]
    fn agent_context_withholds_overlaid_and_asynchronous_text() {
        let mut scene = Scene::new();
        let key = popup_key(9);
        let mut tile = surface(WINDOW, 100, 100);
        tile.description = Some("Visible".into());
        scene.commit(key, tile).unwrap();
        assert!(scene.agent_context(800, 600).contains("Visible"));
        let menu = popup_key(20);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        assert!(!scene.agent_context(800, 600).contains("Visible"));
        scene.unmap_popup(menu);
        assert!(scene.agent_context(800, 600).contains("Visible"));
        let child = popup_key(21);
        scene
            .commit_subsurface(child, surface(MENU, 10, 10))
            .unwrap();
        scene.associate_subsurface(child, key, 2, 3);
        scene.stack_subsurfaces(key, vec![None, Some(child)]);
        assert!(!scene.agent_context(800, 600).contains("Visible"));
        scene.remove_subsurface(child);
        assert!(scene.agent_context(800, 600).contains("Visible"));

        let mut buffer = Surface::dmabuf_for_test(100, 100, 40000);
        buffer.description = Some("New text".into());
        scene.commit(key, buffer).unwrap();
        assert!(!scene.agent_context(800, 600).contains("New text"));
        let (slot, bytes) = scene
            .surface_mut(key)
            .unwrap()
            .snapshot_target(100, 100)
            .unwrap();
        *slot = Some(vec![1; bytes]);
        assert!(!scene.agent_context(800, 600).contains("New text"));
    }

    #[test]
    fn agent_context_follows_visible_workspace_and_geometry() {
        let mut scene = Scene::new();
        let first = SurfaceKey {
            client: 1,
            object: 1,
        };
        let second = SurfaceKey {
            client: 1,
            object: 2,
        };
        for (key, name) in [(first, "Mail"), (second, "News")] {
            let mut pixels = surface([1, 2, 3, 0], 100, 100);
            pixels.description = Some(format!("{name} body"));
            scene.commit(key, pixels).unwrap();
            scene.set_title(key, name.into());
        }
        let context = scene.agent_context(800, 600);
        assert!(context.starts_with("\nWindow x="));
        assert!(context.contains("focused=true"));
        assert!(context.contains("News body") && context.contains("Mail body"));
        let small = scene.agent_context(110, 125);
        assert!(!small.contains("Mail body") && !small.contains("News body"));
        scene.command(Command::MoveToWorkspace(2));
        scene.command(Command::SwitchWorkspace(1));
        let context = scene.agent_context(800, 600);
        assert!(context.contains("Mail body") && !context.contains("News"));
        scene.set_window_geometry(
            first,
            Some(WindowGeometry {
                x: 0,
                y: 0,
                width: 50,
                height: 50,
            }),
        );
        assert!(!scene.agent_context(800, 600).contains("Mail body"));
    }

    #[test]
    fn workspaces_render_only_their_own_surfaces() {
        let mut scene = Scene::new();
        scene
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([1, 2, 3, 0], 100, 100),
            )
            .unwrap();
        scene
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 2,
                },
                surface([4, 5, 6, 0], 100, 100),
            )
            .unwrap();
        scene.command(Command::MoveToWorkspace(2));
        let mut frame = vec![0; 100 * 100 * 4];
        scene.command(Command::SwitchWorkspace(2));
        scene.render(&mut frame, 100, 100, 100 * 4);
        assert!(frame.as_chunks::<4>().0.contains(&[4, 5, 6, 0]));
        assert!(!frame.as_chunks::<4>().0.contains(&[1, 2, 3, 0]));
        scene.command(Command::SwitchWorkspace(1));
        scene.render(&mut frame, 100, 100, 100 * 4);
        assert!(frame.as_chunks::<4>().0.contains(&[1, 2, 3, 0]));
        assert!(!frame.as_chunks::<4>().0.contains(&[4, 5, 6, 0]));
    }

    #[test]
    fn pointer_motion_clamps_to_the_output() {
        let mut scene = Scene::new();
        // The answer is whether the pointer MOVED, not whether one was asked
        // for: everything downstream — the paint owed, the focus re-answered,
        // the drop re-derived — turns on the position having changed.
        assert!(!scene.move_pointer(-9, -4, 10, 8));
        assert_eq!((scene.pointer_x, scene.pointer_y), (0, 0));
        assert!(scene.move_pointer(i32::MAX, i32::MAX, 10, 8));
        assert_eq!((scene.pointer_x, scene.pointer_y), (9, 7));
        // Asked for, clamped away, and so not a move.
        assert!(!scene.move_pointer(i32::MAX, i32::MAX, 10, 8));
        assert_eq!((scene.pointer_x, scene.pointer_y), (9, 7));
        // One axis alone is enough to be one.
        assert!(scene.move_pointer(0, -1, 10, 8));
        assert!(!scene.move_pointer(0, 0, 10, 8));
        assert!(scene.move_pointer(1, 1, 0, 0));
        assert_eq!((scene.pointer_x, scene.pointer_y), (0, 0));
    }

    #[test]
    fn an_absolute_pointer_reaches_both_edges_of_the_output() {
        let mut scene = Scene::new();
        let tablet = |numerator| Fraction {
            numerator,
            denominator: 32767,
        };
        // The far edge EXACTLY, which is what this exists for: a relative
        // device on a host that warps its own cursor cannot be relied on to
        // arrive at the last column, and the operator sees a strip of screen
        // they cannot reach.
        assert!(scene.place_pointer(tablet(32767), tablet(32767), 800, 600));
        assert_eq!((scene.pointer_x, scene.pointer_y), (799, 599));
        // And back to the near one.
        assert!(scene.place_pointer(tablet(0), tablet(0), 800, 600));
        assert_eq!((scene.pointer_x, scene.pointer_y), (0, 0));

        // Halfway is halfway on both axes at once — the pair always arrives
        // together, the reader having completed whichever the device left out.
        assert!(scene.place_pointer(tablet(16384), tablet(16384), 800, 600));
        assert_eq!((scene.pointer_x, scene.pointer_y), (400, 300));
        // Reporting the position it already has is not a move — and an
        // absolute device re-sends one far more readily than a relative one
        // sends a zero delta, so this is the common case rather than a
        // curiosity.
        assert!(!scene.place_pointer(tablet(16384), tablet(16384), 800, 600));

        // Degenerate inputs answer the near edge rather than dividing or
        // running off: no output to be anywhere on, and no span to be
        // anywhere along.
        assert_eq!(across(tablet(32767), 0), 0);
        assert_eq!(
            across(
                Fraction {
                    numerator: 5,
                    denominator: 0
                },
                800
            ),
            0
        );
        // Past the end is the end, not past the screen.
        assert_eq!(across(tablet(999_999), 800), 799);
    }

    /// Exercise the worst-case flooring producer, the viewer's nearest
    /// coordinate and the boot test's upward rounding at its fixed width.
    #[test]
    fn every_host_column_survives_pointer_scaling() {
        // These are samples of a property that is total over the
        // supported range: the round trip returns every column exactly while
        // the width is at most 16384, which is `MAX_UI_DIMENSION`. That bound
        // is asserted beside `across` at compile time rather than here,
        // because raising it would cost a column at widths no sample names.
        for extent in [640usize, 800, 1024, 1280, 1920, 3840] {
            for column in 0..extent {
                let check = |value: usize| {
                    let value = u32::try_from(value).unwrap();
                    let landed = across(
                        Fraction {
                            numerator: value,
                            denominator: 32767,
                        },
                        extent,
                    );
                    assert_eq!(
                        landed,
                        i32::try_from(column).unwrap(),
                        "column {column} of {extent} left as {value} and came back as {landed}"
                    );
                };
                check(column * 32767 / extent);
                check((column * 32767 + extent / 2) / extent);
                if extent == 1280 {
                    check((column * 32768).div_ceil(extent));
                }
            }
        }
    }

    #[test]
    fn pointer_hit_testing_uses_visible_surface_pixels_and_local_coordinates() {
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 4,
            object: 9,
        };
        scene
            .commit(
                key,
                Surface::from_shm_pixels(10, 8, vec![0; 10 * 8 * 4], SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let view = scene
            .views(100, least_output_height(8))
            .first()
            .copied()
            .unwrap();
        let x = i32::try_from(view.rect.x.saturating_add(3)).unwrap();
        let y = i32::try_from(view.rect.y.saturating_add(4)).unwrap();
        scene.move_pointer(x, y, 100, least_output_height(8));
        assert_eq!(
            scene.pointer_target(100, least_output_height(8)),
            Some(SurfacePoint { key, x: 3, y: 4 })
        );

        scene.move_pointer(20, 0, 100, least_output_height(8));
        assert_eq!(scene.pointer_target(100, least_output_height(8)), None);
        assert_eq!(
            scene.pointer_target_for(key, 100, least_output_height(8)),
            Some(SurfacePoint { key, x: 23, y: 4 })
        );
        scene.unmap(key);
        assert_eq!(
            scene.pointer_target_for(key, 100, least_output_height(8)),
            None
        );
    }

    #[test]
    fn subsurface_trees_draw_and_hit_test_in_compound_stack_order() {
        let mut scene = Scene::new();
        let root = SurfaceKey {
            client: 4,
            object: 20,
        };
        let below = SurfaceKey {
            client: 4,
            object: 21,
        };
        let child = SurfaceKey {
            client: 4,
            object: 22,
        };
        let grandchild = SurfaceKey {
            client: 4,
            object: 23,
        };
        let blue = [1, 2, 90, 0];
        let yellow = [3, 80, 90, 0];
        let red = [90, 4, 5, 0];
        let green = [6, 90, 7, 0];
        scene.commit(root, surface(blue, 20, 20)).unwrap();
        scene
            .commit_subsurface(below, surface(yellow, 4, 4))
            .unwrap();
        scene.commit_subsurface(child, surface(red, 4, 4)).unwrap();
        scene
            .commit_subsurface(grandchild, surface(green, 2, 2))
            .unwrap();
        scene.associate_subsurface(below, root, 2, 3);
        scene.associate_subsurface(child, root, 2, 3);
        scene.associate_subsurface(grandchild, child, 1, 1);
        scene.stack_subsurfaces(root, vec![Some(below), None, Some(child)]);
        scene.stack_subsurfaces(child, vec![None, Some(grandchild)]);

        let width = 80;
        let height = least_output_height(8);
        let stride = width * 4;
        let mut frame = vec![0; stride * height];
        scene.render(&mut frame, width, height, stride);
        assert!(frame.as_chunks::<4>().0.contains(&blue));
        assert!(!frame.as_chunks::<4>().0.contains(&yellow));
        assert!(frame.as_chunks::<4>().0.contains(&red));
        assert!(frame.as_chunks::<4>().0.contains(&green));

        let view = scene.views(width, height).first().copied().unwrap();
        let x = i32::try_from(view.rect.x.saturating_add(4)).unwrap();
        let y = i32::try_from(view.rect.y.saturating_add(5)).unwrap();
        scene.move_pointer(x, y, width, height);
        assert_eq!(
            scene.pointer_target(width, height),
            Some(SurfacePoint {
                key: grandchild,
                x: 1,
                y: 1,
            })
        );

        scene.stack_subsurfaces(root, vec![None, Some(child), Some(below)]);
        scene.render(&mut frame, width, height, stride);
        assert!(frame.as_chunks::<4>().0.contains(&yellow));
        assert_eq!(
            scene.pointer_target(width, height),
            Some(SurfacePoint {
                key: below,
                x: 2,
                y: 2,
            })
        );

        assert!(scene.detach_subsurface(below));
        assert_eq!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(grandchild)
        );
        scene
            .commit_subsurface(below, surface(yellow, 4, 4))
            .unwrap();
        assert!(scene.remove_subsurface(below));
        assert_eq!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(grandchild)
        );
    }

    /// Tabs and other workspaces keep whole-output pixels, so the shared
    /// ceiling follows the output instead of ending at four UHD windows.
    #[test]
    fn the_scene_ceiling_holds_sixteen_windows_of_any_output() {
        let window = |object| SurfaceKey { client: 1, object };
        for (width, height, limit) in [
            (1280, 800, MIN_SCENE_BYTES),
            (2880, 1800, 16 * 2880 * 1800 * 4),
            (3840, 2160, 16 * 3840 * 2160 * 4),
            (16_384, 16_384, 16 * crate::MAX_UI_FRAME_BYTES),
        ] {
            let mut scene = Scene::new();
            scene.bound_to_output(crate::output::OutputDimensions { width, height });
            assert_eq!(scene.surface_limit, limit, "{width}x{height}");
            let frame = (width * height * 4).min(crate::MAX_UI_FRAME_BYTES);
            for object in 0..16 {
                scene
                    .replace_inactive_surface(window(object), BufferCharge::shm(frame))
                    .unwrap();
            }
            scene
                .replace_inactive_surface(window(16), BufferCharge::shm(limit - 16 * frame))
                .unwrap();
            assert!(scene
                .replace_inactive_surface(window(17), BufferCharge::shm(4))
                .is_err());
        }
        // The lease ceiling on client device memory does not follow it.
        assert_eq!(MAX_SCENE_DEVICE_BYTES, 512 * 1024 * 1024);
    }

    #[test]
    fn unroled_reservations_share_scene_budget_without_creating_tiles() {
        let mut scene = Scene::new();
        let first = SurfaceKey {
            client: 4,
            object: 20,
        };
        let second = SurfaceKey {
            client: 5,
            object: 20,
        };
        scene
            .replace_inactive_surface(first, BufferCharge::shm(MIN_SCENE_BYTES))
            .unwrap();
        assert!(!scene.layout.contains(first));
        assert!(!scene.surfaces.contains_key(&first));
        assert!(scene
            .replace_inactive_surface(second, BufferCharge::shm(4))
            .is_err());
        assert_eq!(scene.surface_charge.host_bytes(), MIN_SCENE_BYTES);
        scene
            .replace_inactive_surface(first, BufferCharge::shm(4))
            .unwrap();
        scene
            .replace_inactive_surface(second, BufferCharge::shm(4))
            .unwrap();
        assert_eq!(scene.surface_charge.host_bytes(), 8);
        scene.remove(first);
        assert_eq!(scene.surface_charge.host_bytes(), 4);
        scene.remove_client(5);
        assert_eq!(scene.surface_charge.host_bytes(), 0);
        assert!(scene.inactive_surface_charges.is_empty());
    }

    #[test]
    fn inactive_subsurface_pixels_remain_inside_the_scene_byte_ceiling() {
        let mut scene = Scene::new();
        let parent = SurfaceKey {
            client: 4,
            object: 20,
        };
        let child = SurfaceKey {
            client: 4,
            object: 21,
        };
        scene.commit(parent, surface([1, 2, 3, 0], 1, 1)).unwrap();
        scene
            .commit_subsurface(child, surface([4, 5, 6, 0], 4, 4))
            .unwrap();
        scene.associate_subsurface(child, parent, 0, 0);
        let active_bytes = scene.surface_charge.host_bytes();
        let held = scene.take_subsurface(child).unwrap().unwrap();
        assert_eq!(scene.surface_charge.host_bytes(), active_bytes);
        assert_eq!(
            scene
                .inactive_surface_charges
                .get(&child)
                .copied()
                .map(BufferCharge::host_bytes),
            Some(64)
        );
        assert!(!scene.surfaces.contains_key(&child));
        drop(held);

        scene
            .replace_inactive_surface(child, BufferCharge::shm(16))
            .unwrap();
        assert_eq!(
            scene.surface_charge.host_bytes(),
            active_bytes.saturating_sub(48)
        );
        assert!(scene
            .replace_inactive_surface(child, BufferCharge::shm(MIN_SCENE_BYTES))
            .is_err());
        assert_eq!(
            scene
                .inactive_surface_charges
                .get(&child)
                .copied()
                .map(BufferCharge::host_bytes),
            Some(16)
        );
        scene
            .restore_inactive_subsurface(child, surface([7, 8, 9, 0], 2, 2))
            .unwrap();
        assert_eq!(
            scene.surface_charge.host_bytes(),
            active_bytes.saturating_sub(48)
        );
        assert!(!scene.inactive_surface_charges.contains_key(&child));
        assert!(scene.surfaces.contains_key(&child));

        let held = scene.take_subsurface(child).unwrap().unwrap();
        assert!(!scene.remove_subsurface(child));
        assert_eq!(scene.surface_charge.host_bytes(), 4);
        drop(held);
    }

    #[test]
    fn client_departure_refunds_inactive_subsurface_pixels() {
        let mut scene = Scene::new();
        let parent = SurfaceKey {
            client: 4,
            object: 20,
        };
        let child = SurfaceKey {
            client: 4,
            object: 21,
        };
        scene.commit(parent, surface([1, 2, 3, 0], 1, 1)).unwrap();
        scene
            .commit_subsurface(child, surface([4, 5, 6, 0], 4, 4))
            .unwrap();
        scene.associate_subsurface(child, parent, 0, 0);
        let held = scene.take_subsurface(child).unwrap().unwrap();
        assert_eq!(scene.surface_charge.host_bytes(), 68);
        assert_eq!(
            scene
                .inactive_surface_charges
                .get(&child)
                .copied()
                .map(BufferCharge::host_bytes),
            Some(64)
        );

        assert!(scene.remove_client(4));
        assert_eq!(scene.surface_charge.host_bytes(), 0);
        assert!(!scene.inactive_surface_charges.contains_key(&child));
        drop(held);
    }

    #[test]
    fn subsurface_trees_cannot_escape_their_owned_client_tile() {
        let mut scene = Scene::new();
        let first = SurfaceKey {
            client: 4,
            object: 30,
        };
        let second = SurfaceKey {
            client: 5,
            object: 31,
        };
        let child = SurfaceKey {
            client: 5,
            object: 32,
        };
        let blue = [1, 2, 90, 0];
        let green = [4, 90, 5, 0];
        let red = [90, 6, 7, 0];
        let clipped_edge = [80, 9, 10, 0];
        scene.commit(first, surface(blue, 400, 200)).unwrap();
        scene.commit(second, surface(green, 400, 200)).unwrap();

        let width = 240;
        let height = least_output_height(80);
        let placements = scene.tiled_placements(width, height);
        let first_placement = placements
            .iter()
            .find(|placement| placement.key == first)
            .copied()
            .unwrap();
        let second_placement = placements
            .iter()
            .find(|placement| placement.key == second)
            .copied()
            .unwrap();
        let x = i64::try_from(first_placement.rect.x).unwrap()
            - i64::try_from(second_placement.rect.x).unwrap();
        let x = i32::try_from(x).unwrap();
        let y = -i32::try_from(TITLE_HEIGHT).unwrap();
        let source_x = usize::try_from(-i64::from(x)).unwrap();
        let source_y = TITLE_HEIGHT;
        let mut child_surface = surface(red, 400, 200);
        let source_offset = source_y
            .saturating_mul(child_surface.width())
            .saturating_add(source_x)
            .saturating_mul(4);
        child_surface
            .linear_bytes_mut()
            .unwrap()
            .get_mut(source_offset..source_offset.saturating_add(4))
            .unwrap()
            .copy_from_slice(&clipped_edge);
        scene.commit_subsurface(child, child_surface).unwrap();
        scene.associate_subsurface(child, second, x, y);
        scene.stack_subsurfaces(second, vec![None, Some(child)]);

        let stride = width * 4;
        let mut frame = vec![0; stride * height];
        scene.render(&mut frame, width, height, stride);
        let pixel = |x: usize, y: usize| {
            let offset = y.saturating_mul(stride).saturating_add(x.saturating_mul(4));
            frame.get(offset..offset.saturating_add(4)).unwrap()
        };
        assert_eq!(pixel(first_placement.rect.x, first_placement.rect.y), blue);
        assert_ne!(pixel(second_placement.band.x, second_placement.band.y), red);
        assert_eq!(
            pixel(second_placement.rect.x, second_placement.rect.y),
            clipped_edge
        );

        scene.pointer_x = i32::try_from(first_placement.rect.x).unwrap();
        scene.pointer_y = i32::try_from(first_placement.rect.y).unwrap();
        assert_eq!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(first)
        );
        scene.pointer_x = i32::try_from(second_placement.band.x).unwrap();
        scene.pointer_y = i32::try_from(second_placement.band.y).unwrap();
        assert_ne!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(child)
        );
        scene.pointer_x = i32::try_from(second_placement.rect.x).unwrap();
        scene.pointer_y = i32::try_from(second_placement.rect.y).unwrap();
        assert_eq!(
            scene.pointer_target(width, height),
            Some(SurfacePoint {
                key: child,
                x: i32::try_from(source_x).unwrap(),
                y: i32::try_from(source_y).unwrap(),
            })
        );
    }

    #[test]
    fn deepest_admitted_subsurface_renders_hits_and_resolves_to_its_root() {
        let mut scene = Scene::new();
        let root = SurfaceKey {
            client: 4,
            object: 100,
        };
        scene.commit(root, surface([1, 2, 3, 0], 1, 1)).unwrap();
        let mut parent = root;
        for depth in 1..=MAX_SUBSURFACE_DEPTH {
            let key = SurfaceKey {
                client: 4,
                object: 100 + u32::try_from(depth).unwrap(),
            };
            let color = if depth == MAX_SUBSURFACE_DEPTH {
                [90, 8, 9, 0]
            } else {
                [4, 5, 6, 0]
            };
            scene.commit_subsurface(key, surface(color, 1, 1)).unwrap();
            scene.associate_subsurface(key, parent, 0, 0);
            scene.stack_subsurfaces(parent, vec![None, Some(key)]);
            parent = key;
        }
        assert_eq!(scene.subsurface_root(parent), Some(root));
        assert_eq!(scene.mapped_subsurface_root(parent), Some(root));

        let width = 80;
        let height = least_output_height(8);
        let stride = width * 4;
        let mut frame = vec![0; stride * height];
        scene.render(&mut frame, width, height, stride);
        assert!(frame.as_chunks::<4>().0.contains(&[90, 8, 9, 0]));
        let view = scene.views(width, height).first().copied().unwrap();
        scene.move_pointer(
            i32::try_from(view.rect.x).unwrap(),
            i32::try_from(view.rect.y).unwrap(),
            width,
            height,
        );
        assert_eq!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(parent)
        );
    }

    #[test]
    fn a_subsurface_root_is_drawable_only_through_a_fully_mapped_chain() {
        let mut scene = Scene::new();
        let root = SurfaceKey {
            client: 4,
            object: 100,
        };
        let middle = SurfaceKey {
            client: 4,
            object: 101,
        };
        let content = SurfaceKey {
            client: 4,
            object: 102,
        };
        scene.commit(root, surface([1, 2, 3, 0], 1, 1)).unwrap();
        scene
            .commit_subsurface(content, surface([7, 8, 9, 0], 1, 1))
            .unwrap();
        scene.associate_subsurface(middle, root, 0, 0);
        scene.associate_subsurface(content, middle, 0, 0);
        assert_eq!(scene.subsurface_root(content), Some(root));
        assert_eq!(scene.mapped_subsurface_root(content), None);

        scene
            .commit_subsurface(middle, surface([4, 5, 6, 0], 1, 1))
            .unwrap();
        assert_eq!(scene.mapped_subsurface_root(content), Some(root));
        scene.detach_subsurface(middle);
        assert_eq!(scene.mapped_subsurface_root(content), None);
    }

    /// `covers` is exact over additions, subtractions and their order, and
    /// answers "not covered" — blending, never wrong pixels — rather than
    /// work past its bound.
    #[test]
    fn a_region_covers_a_buffer_exactly_or_says_it_does_not() {
        let region = |operations: &[(bool, [i32; 4])]| {
            let mut region = InputRegion::new();
            for (add, [x, y, width, height]) in operations {
                if *add {
                    region.add(*x, *y, *width, *height);
                } else {
                    region.subtract(*x, *y, *width, *height);
                }
            }
            region
        };
        assert!(region(&[(true, [0, 0, 10, 10])]).covers(10, 10));
        assert!(region(&[(true, [-5, -5, 20, 20])]).covers(10, 10));
        assert!(!region(&[(true, [0, 0, 10, 9])]).covers(10, 10));
        assert!(!region(&[(true, [1, 0, 10, 10])]).covers(10, 10));
        assert!(!InputRegion::new().covers(10, 10));
        // Two additions tiling the buffer, in either order.
        assert!(region(&[(true, [0, 0, 5, 10]), (true, [5, 0, 5, 10])]).covers(10, 10));
        assert!(region(&[(true, [5, 0, 5, 10]), (true, [0, 0, 5, 10])]).covers(10, 10));
        // A hole, then the same hole filled by a later addition.
        let holed = [(true, [0, 0, 10, 10]), (false, [4, 4, 1, 1])];
        assert!(!region(&holed).covers(10, 10));
        let mut filled = holed.to_vec();
        filled.push((true, [4, 4, 1, 1]));
        assert!(region(&filled).covers(10, 10));
        // A subtraction outside the buffer takes nothing from it.
        assert!(region(&[(true, [0, 0, 10, 10]), (false, [10, 0, 5, 5])]).covers(10, 10));
        // A subtraction a later addition entirely covers is overridden.
        assert!(region(&[(false, [0, 0, 10, 10]), (true, [0, 0, 10, 10])]).covers(10, 10));
        // A checkerboard of one-pixel additions needs more undecided pieces
        // than the bound keeps: answered "not covered", though it covers.
        // The light squares are added last, so they are walked first and
        // leave the dark ones as scattered pieces.
        let mut checkers = Vec::new();
        for light in [false, true] {
            for y in 0..12 {
                for x in 0..12 {
                    if ((x + y) % 2 == 0) == light {
                        checkers.push((true, [x, y, 1, 1]));
                    }
                }
            }
        }
        assert!(!region(&checkers).covers(12, 12));
        assert!(region(&checkers).covers(2, 2), "small enough to decide");
    }

    #[test]
    fn input_regions_include_additions_exclude_holes_and_reset_to_infinite() {
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 4,
            object: 9,
        };
        scene.commit(key, surface([1, 2, 3, 0], 10, 8)).unwrap();
        let view = scene
            .views(100, least_output_height(8))
            .first()
            .copied()
            .unwrap();
        let x = i32::try_from(view.rect.x.saturating_add(3)).unwrap();
        let y = i32::try_from(view.rect.y.saturating_add(4)).unwrap();
        scene.move_pointer(x, y, 100, least_output_height(8));

        let empty = InputRegion::new();
        assert!(scene.set_input_region(key, Some(Arc::new(empty))));
        assert_eq!(scene.pointer_target(100, least_output_height(8)), None);

        let mut region = InputRegion::new();
        assert!(region.add(0, 0, 10, 8));
        assert!(region.subtract(2, 3, 3, 3));
        assert!(scene.set_input_region(key, Some(Arc::new(region))));
        assert_eq!(scene.pointer_target(100, least_output_height(8)), None);
        scene.move_pointer(-2, -3, 100, least_output_height(8));
        assert_eq!(
            scene.pointer_target(100, least_output_height(8)),
            Some(SurfacePoint { key, x: 1, y: 1 })
        );

        assert!(scene.set_input_region(key, None));
        scene.move_pointer(2, 3, 100, least_output_height(8));
        assert_eq!(
            scene.pointer_target(100, least_output_height(8)),
            Some(SurfacePoint { key, x: 3, y: 4 })
        );
        let mut bounded = InputRegion::new();
        assert!(!bounded.add(0, 0, 0, 1));
        for x in 0..MAX_INPUT_REGION_OPERATIONS {
            assert!(bounded.add(i32::try_from(x).unwrap(), 0, 1, 1));
        }
        assert!(!bounded.add(0, 0, 1, 1));
        assert_eq!(bounded.len(), MAX_INPUT_REGION_OPERATIONS);
    }

    #[test]
    fn tiny_split_preserves_client_pixels_and_zero_area_tiles_draw_nothing() {
        let mut scene = Scene::new();
        for (object, color) in [(1, [1, 2, 3, 0]), (2, [4, 5, 6, 0]), (3, [7, 8, 9, 0])] {
            scene
                .commit(SurfaceKey { client: 1, object }, surface(color, 2, 2))
                .unwrap();
        }
        let height = least_output_height(2);
        let mut frame = vec![0; 2 * height * 4];
        scene.render(&mut frame, 2, height, 2 * 4);
        assert_eq!(tiled(&frame, 2 * 4, 0, GAP + TITLE_HEIGHT), [1, 2, 3, 0]);
        assert_eq!(tiled(&frame, 2 * 4, 1, GAP + TITLE_HEIGHT), [4, 5, 6, 0]);
        assert!(!frame.as_chunks::<4>().0.contains(&[7, 8, 9, 0]));
    }

    #[test]
    fn transient_unmap_remembers_workspace_while_remove_forgets_it() {
        let mut scene = Scene::new();
        let key = SurfaceKey {
            client: 1,
            object: 4,
        };
        scene.commit(key, surface([1, 2, 3, 0], 1, 1)).unwrap();
        scene.command(Command::MoveToWorkspace(2));
        assert!(scene.unmap(key).0);
        assert!(!scene.unmap(key).0);
        scene.commit(key, surface([1, 2, 3, 0], 1, 1)).unwrap();
        assert!(scene.layout.placements(100, 100, 0, 0).is_empty());
        assert!(scene.remove(key).0);
        assert!(!scene.remove(key).0);
        scene.commit(key, surface([1, 2, 3, 0], 1, 1)).unwrap();
        assert_eq!(scene.layout.placements(100, 100, 0, 0).len(), 1);
        assert!(scene.layout.check_invariants().is_ok());
    }

    /// `H[1, V[2, 3]]` — a window beside a column of two — on an output tall
    /// enough that a client area is taller than its own band, which is what
    /// keeps a drop onto a tile distinguishable from one onto a band.
    fn a_window_beside_a_column() -> Scene {
        let mut scene = Scene::new();
        for object in 1..=2 {
            scene
                .commit(
                    SurfaceKey { client: 1, object },
                    surface([1, 1, 1, 0], 8, 8),
                )
                .unwrap();
        }
        scene
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 3,
                },
                surface([1, 1, 1, 0], 8, 8),
            )
            .unwrap();
        below(&mut scene, 3);
        scene
    }

    /// `H[1, 2, 3, 4]` — a row of four, which is what it takes for the
    /// neighbour that grows into a dragged window's place to lie almost
    /// entirely underneath it.
    fn a_row_of_four() -> Scene {
        let mut scene = Scene::new();
        for object in 1..=4 {
            scene
                .commit(
                    SurfaceKey { client: 1, object },
                    surface([1, 1, 1, 0], 8, 8),
                )
                .unwrap();
        }
        scene
    }

    fn tile_order(scene: &Scene, width: usize, height: usize) -> Vec<u32> {
        scene
            .tiled_placements(width, height)
            .iter()
            .map(|placement| placement.key.object)
            .collect()
    }

    /// Put the window just committed BELOW the one that was focused before it,
    /// splitting that window's tile rather than joining its container — the
    /// drop an operator makes on a bottom edge. `SetSplit(Axis::Vertical)`
    /// before a commit used to do this, and there is no such mode now: a new
    /// window joins whatever container it opens in.
    fn below(scene: &mut Scene, object: u32) {
        let moved = SurfaceKey { client: 1, object };
        let over = SurfaceKey {
            client: 1,
            object: object.saturating_sub(1),
        };
        assert!(
            scene.layout.drop_onto(
                moved,
                over,
                DropKind::Beside {
                    axis: Axis::Vertical,
                    before: false,
                },
            ),
            "the drop that opens a window below another moved nothing"
        );
    }

    fn tile(scene: &Scene, width: usize, height: usize, object: u32) -> Placement {
        let placements = scene.tiled_placements(width, height);
        let at = placements
            .iter()
            .position(|placement| placement.key.object == object)
            .unwrap();
        *placements.get(at).unwrap()
    }

    fn painted(scene: &Scene, width: usize, height: usize) -> Vec<u8> {
        let mut frame = vec![0u8; width.saturating_mul(height).saturating_mul(4)];
        scene.render(&mut frame, width, height, width.saturating_mul(4));
        frame
    }

    #[test]
    fn a_drag_draws_a_block_and_moves_nothing_until_the_release() {
        // The whole of the new drag, asserted where the operator reads it: the
        // FRAME. Aiming paints a block over the arrangement and changes
        // NOTHING underneath — not the tiles, not the map the clients are
        // configured for — and the release is what moves the window.
        //
        // The previous drag re-flowed the arrangement live and committed
        // whatever was drawn. That is what this replaces: an operator aiming
        // at a tile could push it out from under the pointer on the way.
        let mut scene = a_window_beside_a_column();
        let (width, height) = (240, 600);
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        assert!(
            tile(&scene, width, height, 3).rect.height > tile(&scene, width, height, 3).band.height,
            "the output is too short to tell a tile from its band"
        );
        let undragged = painted(&scene, width, height);
        let undragged_views = scene.views(width, height);
        let undragged_order = tile_order(&scene, width, height);

        // The bottom half of 3, which in a COLUMN means below it.
        let target = tile(&scene, width, height, 3).rect;
        scene.pointer_x = i32::try_from(target.x + 2).unwrap();
        scene.pointer_y = i32::try_from(target.y + target.height - 2).unwrap();
        assert!(scene.aim_drop(dragged, width, height), "no block went up");
        let aiming = painted(&scene, width, height);
        assert_ne!(aiming, undragged, "the block never reached the screen");
        assert_eq!(
            tile_order(&scene, width, height),
            undragged_order,
            "aiming moved a window"
        );
        assert_eq!(
            scene.views(width, height),
            undragged_views,
            "aiming told the clients something"
        );

        // The release, which is the first thing here that moves anything.
        assert_eq!(scene.commit_drop(dragged), Some(true));
        assert_eq!(tile_order(&scene, width, height), [2, 3, 1]);
        assert_ne!(
            scene.views(width, height),
            undragged_views,
            "the drop never reached the clients"
        );
        // And the block is down: what is drawn now is the arrangement itself.
        assert!(!scene.hint_is_live());
        assert_ne!(painted(&scene, width, height), aiming);
        scene.layout.check_invariants().unwrap();
    }

    /// The middle of the cell the strip draws for `number`, which is where an
    /// operator dragging to a desktop aims.
    fn aim_at_desk(scene: &mut Scene, number: u8) {
        let desks = scene.desks();
        let (left, width) = bar::desk_cell(&desks, number)
            .unwrap_or_else(|| panic!("the strip is not showing workspace {number}: {desks:?}"));
        scene.pointer_x = i32::try_from(left + width / 2).unwrap();
        scene.pointer_y = i32::try_from(BAR_HEIGHT / 2).unwrap();
    }

    #[test]
    fn the_strip_answers_a_press_on_a_cell_and_a_wheel_anywhere_on_the_bar() {
        // One workspace in use, so the strip is the number in use and the
        // spare beside it — the machine an operator switching by pointer for
        // the first time is sitting at.
        let mut scene = a_window_beside_a_column();
        assert_eq!(scene.desks(), [1, 2]);

        aim_at_desk(&mut scene, 2);
        assert_eq!(scene.desk_pressed(), Some(2));
        // A notch either way from the same spot, which is the wheel's whole
        // asymmetry with the press: it reads the ACTIVE workspace rather than
        // the cell under the pointer, so it answers 2 from a cell naming 2,
        // and nothing at the end of the range it is turning toward.
        assert_eq!(scene.desk_scrolled(1), Some(2));
        assert_eq!(scene.desk_scrolled(-1), None);
        // Past the cells the strip is showing, which the wheel walks and the
        // strip does not bound: nine workspaces exist whether or not the bar
        // is naming them, and the one this lands on is a cell as soon as it
        // is active.
        assert_eq!(scene.desk_scrolled(4), Some(5));
        assert_eq!(scene.desk_scrolled(20), Some(9));

        // The cell an operator is already standing on switches nothing, for
        // the reason a drop on it moves nothing: there is no switch to make.
        aim_at_desk(&mut scene, 1);
        assert_eq!(scene.desk_pressed(), None);
        assert_eq!(scene.desk_scrolled(1), Some(2));

        // Past the last cell is the status line. It names no workspace, so a
        // press there is a press on the bar; a notch names a direction rather
        // than a target, so the whole row answers one.
        let (left, width) = bar::desk_cell(&scene.desks(), 2)
            .unwrap_or_else(|| panic!("the strip is not showing workspace 2"));
        scene.pointer_x = i32::try_from(left + width + 4).unwrap();
        scene.pointer_y = i32::try_from(BAR_HEIGHT / 2).unwrap();
        assert_eq!(scene.desk_pressed(), None);
        assert_eq!(scene.desk_scrolled(1), Some(2));

        // Below the bar is a window, and neither gesture belongs to the strip
        // there — the wheel is the client's.
        aim_at_desk(&mut scene, 2);
        scene.pointer_y = i32::try_from(BAR_HEIGHT).unwrap();
        assert_eq!(scene.desk_pressed(), None);
        assert_eq!(scene.desk_scrolled(1), None);
        assert_eq!(scene.desk_scrolled(-1), None);
    }

    #[test]
    fn a_window_dragged_onto_the_strip_moves_to_that_workspace() {
        // The whole feature, end to end: a machine using ONE workspace still
        // offers a second on the bar, and dropping a window there sends it —
        // which before this was reachable only from the keyboard.
        let mut scene = a_window_beside_a_column();
        let (width, height) = (240, 600);
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        assert_eq!(scene.layout.occupied_workspaces(), [1]);
        assert_eq!(
            scene.desks(),
            [1, 2],
            "one workspace in use, and a spare to drag to"
        );

        let before = tile_order(&scene, width, height);
        assert!(before.contains(&1), "the window starts on the workspace");

        aim_at_desk(&mut scene, 2);
        assert!(scene.aim_drop(dragged, width, height), "no block went up");
        // Aiming promises and moves nothing, as it does over a tile.
        assert_eq!(tile_order(&scene, width, height), before, "aiming moved it");

        assert_eq!(scene.commit_drop(dragged), Some(true));
        assert_eq!(scene.layout.workspace_of(dragged), Some(2));
        assert!(
            !tile_order(&scene, width, height).contains(&1),
            "the window is still on the workspace it was dragged off"
        );
        assert_eq!(scene.layout.occupied_workspaces(), [1, 2]);
        // And the strip has grown a NEW spare, so the next window has
        // somewhere to go too.
        assert_eq!(scene.desks(), [1, 2, 3]);
        scene.layout.check_invariants().unwrap();
    }

    #[test]
    fn a_drop_on_the_workspace_a_window_is_already_on_promises_nothing() {
        // The strip's version of "a window cannot be moved beside itself": the
        // active cell names where the window already is, so there is no move
        // to promise and no block to take down.
        let mut scene = a_window_beside_a_column();
        let (width, height) = (240, 600);
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        aim_at_desk(&mut scene, 1);
        assert!(!scene.aim_drop(dragged, width, height));
        assert!(!scene.hint_is_live(), "a block promised a move to nowhere");
        assert_eq!(scene.commit_drop(dragged), None);
    }

    #[test]
    fn a_release_beside_the_cells_is_a_cancelled_drag() {
        // The bar spans the output but only its cells are workspaces. A drop
        // on the status line must not fall through to the last number drawn —
        // nor to the window the bar is covering.
        let mut scene = a_window_beside_a_column();
        let (width, height) = (240, 600);
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        let desks = scene.desks();
        let (left, cell) = bar::desk_cell(&desks, 2).unwrap();
        scene.pointer_x = i32::try_from(left + cell + 1).unwrap();
        scene.pointer_y = i32::try_from(BAR_HEIGHT / 2).unwrap();
        assert!(!scene.aim_drop(dragged, width, height));
        assert_eq!(scene.commit_drop(dragged), None);
        assert_eq!(scene.layout.workspace_of(dragged), Some(1));
    }

    #[test]
    fn the_bar_covers_no_tile_so_a_drop_beside_the_cells_reaches_none() {
        // `drop_hint` asks the strip and, when it answers nothing, falls
        // through to the tiles. That is a CANCELLED drag on the status line
        // only because there is no tile up there to reach — which is
        // `tiled_placements` offsetting every rect and band past the bar, a
        // different function from the one the behaviour is claimed in. So the
        // invariant is asserted where the drop depends on it.
        //
        // A FULLSCREEN window is the case that would otherwise reach: the
        // layout gives it the whole output, and only the offset keeps it out
        // from under the bar.
        let mut scene = a_window_beside_a_column();
        let (width, height) = (240, 600);
        scene.command(Command::ToggleFullscreen);
        let placements = scene.tiled_placements(width, height);
        assert!(!placements.is_empty(), "nothing to check");
        for placement in &placements {
            assert!(
                placement.rect.y >= BAR_HEIGHT,
                "a tile reaches under the bar: {:?}",
                placement.rect
            );
            assert!(
                placement.band.y >= BAR_HEIGHT,
                "a band reaches under the bar: {:?}",
                placement.band
            );
        }

        // And the drop agrees, with the fullscreen window up: the status line
        // is past every cell, so it names no workspace and finds no tile.
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        let desks = scene.desks();
        let last = desks.last().copied().unwrap();
        let (left, cell) = bar::desk_cell(&desks, last).unwrap();
        scene.pointer_x = i32::try_from(left + cell + 1).unwrap();
        scene.pointer_y = i32::try_from(BAR_HEIGHT / 2).unwrap();
        assert!(!scene.aim_drop(dragged, width, height));
        assert!(!scene.hint_is_live());
    }

    #[test]
    fn the_block_for_a_workspace_drop_is_drawn_over_the_bar() {
        // The one thing a workspace block does differently from a tile block,
        // and it is the difference between a promise and an invisible one: the
        // bar is painted after the tile hint deliberately, so a block drawn in
        // that order would be painted away by the very strip it is promising.
        let mut scene = a_window_beside_a_column();
        let (width, height) = (240, 600);
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        // The control frame is painted with the pointer ALREADY on the cell,
        // so the only thing that differs is the block. Painting it before the
        // pointer moved would compare the cursor against itself: an earlier
        // version of this test did, and passed with the block deleted.
        aim_at_desk(&mut scene, 2);
        let quiet = painted(&scene, width, height);
        assert!(scene.aim_drop(dragged, width, height));
        let aiming = painted(&scene, width, height);

        let desks = scene.desks();
        let (left, cell) = bar::desk_cell(&desks, 2).unwrap();
        let stride = width.saturating_mul(4);
        // Scanned over the whole cell rather than at one pixel, because the
        // cursor is drawn last and over the block: any single pixel might be
        // under it, and under it the two frames agree.
        let mut tinted = 0usize;
        for y in 0..BAR_HEIGHT {
            for x in left..left.saturating_add(cell) {
                let at = y.saturating_mul(stride).saturating_add(x.saturating_mul(4));
                if aiming.get(at..at + 3) != quiet.get(at..at + 3) {
                    tinted = tinted.saturating_add(1);
                }
            }
        }
        assert!(
            tinted > 0,
            "the block never reached the cell it was promising"
        );
    }

    #[test]
    fn a_window_trades_with_the_neighbour_under_the_pointer() {
        // The middle ninth of a tile is the TRADE zone, and with the picture
        // static it is simply the tile the operator can see. This used to be
        // the hard case: the aim was computed with the dragged window taken
        // out, so the neighbour that grew into its place lay under it and a
        // dead zone over the dragged window's own tile swallowed most of the
        // neighbour's trade zone — measured across a 1600-wide output, all of
        // it from four windows on. Neither the aim geometry nor the dead zone
        // exists now.
        let mut scene = a_row_of_four();
        let (width, height) = (1600, 600);
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        let onto = tile(&scene, width, height, 2).rect;
        scene.pointer_x = i32::try_from(onto.x + onto.width / 2).unwrap();
        scene.pointer_y = i32::try_from(onto.y + onto.height / 2).unwrap();
        assert!(scene.aim_drop(dragged, width, height), "no block went up");
        assert_eq!(
            scene.hint_area(),
            Some(frame_rect(&tile(&scene, width, height, 2))),
            "a trade promises the whole tile it trades with"
        );
        assert_eq!(scene.commit_drop(dragged), Some(true));
        assert_eq!(tile_order(&scene, width, height), [2, 1, 3, 4]);
        scene.layout.check_invariants().unwrap();
    }

    #[test]
    fn a_drop_into_a_stack_marks_the_band_it_would_go_in_at() {
        // A stack's container is a LIST, so `insert_beside` refuses the axis
        // inside one and every drop but a swap becomes a plain insert into the
        // run. The block has to say the same thing the tree does: the new band
        // appears in the RUN, not in the content rectangle every leaf shares.
        //
        // Drawn on the content rect it would be doubly wrong — a `Beside`
        // promising half an area the window is not going to take, and an
        // `InRun` bar marking an edge of a rectangle nowhere near the band the
        // operator is pointing at. Measured on the stack below: aiming at the
        // top of leaf 3's band put the bar at y=128 rather than y=88, and
        // aiming at the bottom of it put the bar at the foot of the content
        // rectangle, most of the output away.
        let mut scene = a_row_of_four();
        let (width, height) = (1600, 600);
        scene.command(Command::ToggleGrouped);
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        // Leaf 3's band, which is a stacked-AWAY one: it is not the leaf
        // showing the content, so the two rectangles cannot be confused.
        let onto = tile(&scene, width, height, 3);
        assert!(onto.run.is_some(), "the column did not stack");
        assert!(
            onto.band.y + onto.band.height <= onto.rect.y,
            "the band and the content rect overlap"
        );
        for (dy, before) in [(1, true), (onto.band.height - 1, false)] {
            scene.pointer_x = i32::try_from(onto.band.x + onto.band.width / 2).unwrap();
            scene.pointer_y = i32::try_from(onto.band.y + dy).unwrap();
            assert!(scene.aim_drop(dragged, width, height), "no block went up");
            assert_eq!(
                scene.hint_area(),
                Some(hint_bar(onto.band, Axis::Vertical, before)),
                "the block for a drop into a stack is not on its band"
            );
            // The bar is INSIDE the band it was aimed at, which is the
            // property an operator reads and the one the content rect fails.
            let block = scene.hint_area().unwrap();
            assert!(
                block.y >= onto.band.y && block.y + block.height <= onto.band.y + onto.band.height,
                "the block left the band"
            );
        }

        // And the swap keeps the content rect, since it really does put the
        // dragged window in that slot. Read off the leaf the stack is SHOWING,
        // the only one whose content rect answers the pointer.
        let shown = scene
            .tiled_placements(width, height)
            .iter()
            .position(|placement| placement.visible)
            .and_then(|at| scene.tiled_placements(width, height).get(at).copied())
            .unwrap();
        scene.pointer_x = i32::try_from(shown.rect.x + shown.rect.width / 2).unwrap();
        scene.pointer_y = i32::try_from(shown.rect.y + shown.rect.height / 2).unwrap();
        assert!(scene.aim_drop(dragged, width, height));
        assert_eq!(
            scene.hint_area(),
            Some(shown.rect),
            "a trade with a stacked leaf promises the content it would take"
        );
        scene.layout.check_invariants().unwrap();
    }

    #[test]
    fn the_block_is_two_parts_screen_to_one_part_blue_inside_its_own_rect() {
        // The block's PIXELS, which nothing else looks at: every other test
        // asks only whether the frame changed, so a swapped channel order, a
        // wrong ratio, or an off-by-one at the rect's edge would ship green.
        // Expected values are computed from the frame underneath rather than
        // written down, so this stays a statement about the blend rather than
        // about what happens to be behind it.
        let mut scene = a_row_of_four();
        let (width, height) = (1600, 600);
        let stride: usize = width * 4;
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        let onto = tile(&scene, width, height, 3);
        scene.pointer_x = i32::try_from(onto.rect.x + onto.rect.width / 2).unwrap();
        scene.pointer_y = i32::try_from(onto.rect.y + onto.rect.height / 2).unwrap();
        let before = painted(&scene, width, height);
        assert!(scene.aim_drop(dragged, width, height), "no block went up");
        let area = scene.hint_area().expect("no block to read");
        let after = painted(&scene, width, height);

        let blend = |was: [u8; 4]| {
            let mut want = was;
            for (channel, tint) in want.iter_mut().zip([0xf0u16, 0x90, 0x30].iter()) {
                *channel =
                    u8::try_from((u16::from(*channel).saturating_mul(2).saturating_add(*tint)) / 3)
                        .unwrap();
            }
            want
        };
        // Inside, and at both extreme corners of the rect rather than only in
        // the middle: an off-by-one shows at the edge and nowhere else.
        for (x, y) in [
            (area.x + area.width / 2, area.y + area.height / 2),
            (area.x, area.y),
            (area.x + area.width - 1, area.y + area.height - 1),
        ] {
            assert_eq!(
                pixel(&after, stride, x, y),
                blend(pixel(&before, stride, x, y)),
                "the block did not blend at {x},{y}"
            );
        }
        // And just outside each of those corners, which is what says the rect
        // is the rect rather than one pixel bigger.
        for (x, y) in [
            (area.x.saturating_sub(1), area.y),
            (area.x, area.y.saturating_sub(1)),
            (area.x + area.width, area.y),
            (area.x, area.y + area.height),
        ] {
            assert_eq!(
                pixel(&after, stride, x, y),
                pixel(&before, stride, x, y),
                "the block leaked past its rect at {x},{y}"
            );
        }
    }

    #[test]
    fn a_drop_along_the_target_s_own_axis_marks_the_edge_rather_than_a_half() {
        // `insert_beside` splits only where the asked-for axis DIFFERS from
        // the target's own container: dropping "to the right of" a window in
        // a ROW is a plain insert into that row, so the dragged window takes
        // a whole slot and every sibling shrinks. It never occupies the half
        // the pointer was over, so promising that half is a picture the
        // release cannot keep.
        let mut scene = a_row_of_four();
        let (width, height) = (1600, 600);
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        let onto = tile(&scene, width, height, 3);
        let frame = frame_rect(&onto);

        // The right edge of 3, along the row's OWN axis: an insert, and the
        // bar marks the side it goes in at.
        scene.pointer_x = i32::try_from(frame.x + frame.width - 2).unwrap();
        scene.pointer_y = i32::try_from(frame.y + frame.height / 2).unwrap();
        assert!(scene.aim_drop(dragged, width, height), "no block went up");
        assert_eq!(
            scene.hint_area(),
            Some(hint_bar(frame, Axis::Horizontal, false)),
            "a same-axis drop promised a half it cannot take"
        );

        // The CONTROL, and what keeps this a statement about the AXIS rather
        // than about edges: the top third of the same tile asks for a Vertical
        // split inside a Horizontal row, which really does halve that tile.
        // Read off the CLIENT area, since the band above it has two zones
        // rather than five and would answer `InRun` whatever the axis.
        scene.pointer_x = i32::try_from(onto.rect.x + onto.rect.width / 2).unwrap();
        scene.pointer_y = i32::try_from(onto.rect.y + onto.rect.height / 6).unwrap();
        assert!(scene.aim_drop(dragged, width, height));
        assert_eq!(
            scene.hint_area(),
            Some(hint_half(frame, Axis::Vertical, true)),
            "a cross-axis drop promised a bar where it splits the tile"
        );

        // And the tree agrees with the first of those: the row gains a member
        // rather than 3 gaining a sibling inside its own slot.
        scene.pointer_x = i32::try_from(frame.x + frame.width - 2).unwrap();
        scene.pointer_y = i32::try_from(frame.y + frame.height / 2).unwrap();
        assert!(scene.aim_drop(dragged, width, height));
        assert!(scene.commit_drop(dragged).is_some_and(|moved| moved));
        assert_eq!(tile_order(&scene, width, height), [2, 3, 1, 4]);
        assert_eq!(
            scene.layout.parent_axis(dragged),
            Some(Axis::Horizontal),
            "the drop made a container instead of joining the row"
        );
        scene.layout.check_invariants().unwrap();
    }

    #[test]
    fn an_aim_held_still_keeps_answering_the_same_block() {
        // The arrangement does not move while a drag is in flight, so a
        // pointer that has not moved cannot be over a different tile on the
        // next frame. That used to take a second geometry to promise: the
        // picture re-flowed around the drop, so aiming at it would push the
        // target away and the answer could alternate between two tiles with
        // the mouse held still. Now it is a property of doing nothing.
        let mut scene = a_window_beside_a_column();
        let (width, height) = (240, 600);
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        let settled = tile_order(&scene, width, height);
        let target = tile(&scene, width, height, 3).rect;
        scene.pointer_x = i32::try_from(target.x + 2).unwrap();
        scene.pointer_y = i32::try_from(target.y + 2).unwrap();
        assert!(scene.aim_drop(dragged, width, height));
        let block = scene.hint_area();
        assert!(block.is_some(), "no block went up");
        for again in 0..4 {
            assert!(
                !scene.aim_drop(dragged, width, height),
                "the block moved on frame {again} with the pointer still"
            );
            assert_eq!(scene.hint_area(), block);
            assert_eq!(tile_order(&scene, width, height), settled);
        }
    }

    #[test]
    fn a_window_arriving_or_leaving_under_a_drag_drops_the_block() {
        // The block is derived from the arrangement, so it may not outlive a
        // change to it: a stale one would promise a landing beside a window
        // that has gone, or sit over a tile that has since moved.
        let (width, height) = (240, 600);
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        let aim = |scene: &mut Scene| {
            let target = tile(scene, width, height, 3).rect;
            scene.pointer_x = i32::try_from(target.x + 2).unwrap();
            scene.pointer_y = i32::try_from(target.y + 2).unwrap();
            assert!(scene.aim_drop(dragged, width, height));
        };

        let mut scene = a_window_beside_a_column();
        aim(&mut scene);
        let neighbour = SurfaceKey {
            client: 1,
            object: 2,
        };
        assert!(scene.unmap(neighbour).0);
        assert!(!scene.hint_is_live(), "the block outlived an unmap");

        let mut scene = a_window_beside_a_column();
        aim(&mut scene);
        scene
            .commit(
                SurfaceKey {
                    client: 2,
                    object: 1,
                },
                surface([1, 1, 1, 0], 8, 8),
            )
            .unwrap();
        assert!(!scene.hint_is_live(), "the block outlived a new window");

        let mut scene = a_window_beside_a_column();
        aim(&mut scene);
        scene.command(Command::Focus(crate::layout::Direction::Up));
        assert!(!scene.hint_is_live(), "the block outlived a command");
    }

    #[test]
    fn an_aim_leaves_the_focus_alone_and_the_drop_takes_it() {
        // Focus follows the ARRANGEMENT, and the arrangement does not move
        // while a block is up — so aiming changes nothing about what the
        // keyboard is pointed at, and a drag abandoned mid-flight leaves the
        // operator exactly where they were.
        //
        // The preview this replaces had to carry its own focus, because the
        // map published to clients was the previewed one and marking a
        // different window active would have aimed the keyboard at one window
        // while telling every client about another. Nothing is published until
        // the release now, so there is no second answer to keep in step.
        let mut scene = a_window_beside_a_column();
        let (width, height) = (240, 600);
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        // 3 was mapped last and so is focused; move focus off it, or the
        // assertions below would hold by accident.
        let elsewhere = SurfaceKey {
            client: 1,
            object: 2,
        };
        assert!(scene.focus_key(elsewhere));
        assert_eq!(scene.focused(), Some(elsewhere));

        let target = tile(&scene, width, height, 2).rect;
        scene.pointer_x = i32::try_from(target.x + 2).unwrap();
        scene.pointer_y = i32::try_from(target.y + 2).unwrap();
        assert!(scene.aim_drop(dragged, width, height));
        assert_eq!(
            scene.focused(),
            Some(elsewhere),
            "aiming moved the keyboard"
        );
        // Abandoned: the block goes and nothing else moved.
        assert!(scene.clear_hint());
        assert_eq!(scene.focused(), Some(elsewhere));

        // Taken: the drop focuses what it moved, as every other way of moving
        // a window does.
        assert!(scene.aim_drop(dragged, width, height));
        assert_eq!(scene.commit_drop(dragged), Some(true));
        assert_eq!(scene.focused(), Some(dragged));
    }

    #[test]
    fn dropping_a_block_is_not_a_layout_change() {
        // These answer whether the LAYOUT moved, which is what gates the round
        // of configures their one caller sends; it repaints either way. A
        // block is drawn over the arrangement rather than replacing it, so
        // taking one down owes that repaint and nothing else — reporting it as
        // a layout change would reconfigure every client for a rectangle none
        // of them was ever told about.
        let (width, height) = (240, 600);
        let dragged = SurfaceKey {
            client: 1,
            object: 1,
        };
        let stranger = SurfaceKey {
            client: 9,
            object: 9,
        };
        let aim = |scene: &mut Scene| {
            let target = tile(scene, width, height, 3).rect;
            scene.pointer_x = i32::try_from(target.x + 2).unwrap();
            scene.pointer_y = i32::try_from(target.y + 2).unwrap();
            assert!(scene.aim_drop(dragged, width, height));
        };

        // A surface that is not in the layout at all, so the mutation itself
        // moves nothing and the block is the only thing that changes.
        for mutate in [
            (|scene: &mut Scene, key: SurfaceKey| scene.unmap(key).0)
                as fn(&mut Scene, SurfaceKey) -> bool,
            |scene: &mut Scene, key: SurfaceKey| scene.remove(key).0,
            |scene: &mut Scene, key: SurfaceKey| scene.remove_client(key.client),
        ] {
            let mut scene = a_window_beside_a_column();
            assert!(
                !mutate(&mut scene, stranger),
                "the stranger was in the layout"
            );
            aim(&mut scene);
            assert!(
                !mutate(&mut scene, stranger),
                "a dropped block asked for configures"
            );
            assert!(!scene.hint_is_live(), "the block outlived its base");
        }
    }

    const SHADOW: [u8; 4] = [9, 9, 9, 0];
    const WINDOW: [u8; 4] = [1, 2, 3, 0];
    const MARGIN: usize = 12;
    const INNER: usize = 40;

    /// What a client-side-decorated toolkit commits: an invisible margin all
    /// round the window a person sees. The margin is exactly what a window
    /// geometry exists to take back off, so it is a colour here and the tests
    /// below count it.
    fn shadowed() -> Surface {
        let side = INNER.saturating_add(MARGIN.saturating_mul(2));
        let mut image = surface(SHADOW, side, side);
        for y in MARGIN..MARGIN.saturating_add(INNER) {
            for x in MARGIN..MARGIN.saturating_add(INNER) {
                let offset = y.saturating_mul(side).saturating_add(x).saturating_mul(4);
                image
                    .linear_bytes_mut()
                    .unwrap()
                    .get_mut(offset..offset.saturating_add(4))
                    .unwrap()
                    .copy_from_slice(&WINDOW);
            }
        }
        image
    }

    fn inner_geometry() -> WindowGeometry {
        WindowGeometry {
            x: i32::try_from(MARGIN).unwrap(),
            y: i32::try_from(MARGIN).unwrap(),
            width: i32::try_from(INNER).unwrap(),
            height: i32::try_from(INNER).unwrap(),
        }
    }

    /// One shadowed window on an output with room to spare all round it, so a
    /// crop shows up as background rather than as a neighbour.
    fn shadowed_output() -> (Scene, Vec<u8>, usize, usize, usize, SurfaceKey, Rect) {
        let key = SurfaceKey {
            client: 4,
            object: 9,
        };
        let width = 240usize;
        let height = least_output_height(100);
        let stride = width.saturating_mul(4);
        let mut scene = Scene::new();
        scene.commit(key, shadowed()).unwrap();
        let rect = scene
            .tiled_placements(width, height)
            .first()
            .map(|placement| placement.rect)
            .unwrap();
        (
            scene,
            vec![0; stride.saturating_mul(height)],
            width,
            height,
            stride,
            key,
            rect,
        )
    }

    #[test]
    fn a_window_geometry_crops_the_margin_a_client_draws_around_itself() {
        let (mut scene, mut frame, width, height, stride, key, rect) = shadowed_output();
        scene.render(&mut frame, width, height, stride);
        // Unset, the whole buffer is the window: the margin tiles as a dead
        // border and the client's own corner is 12 pixels inside its tile.
        assert_eq!(pixel(&frame, stride, rect.x, rect.y), SHADOW);
        assert_eq!(
            pixel(&frame, stride, rect.x + MARGIN, rect.y + MARGIN),
            WINDOW
        );

        assert!(scene.set_window_geometry(key, Some(inner_geometry())));
        // Answers whether the rectangle CHANGED, since a client re-sending the
        // one it already sent owes no repaint.
        assert!(!scene.set_window_geometry(key, Some(inner_geometry())));
        scene.render(&mut frame, width, height, stride);
        // The geometry's own origin is what the tile's corner shows now, and
        // the margin is nowhere in the tile: not shifted off one edge and
        // still drawn at the other, which is what a crop that offset the
        // source without shortening the run would leave.
        assert_eq!(pixel(&frame, stride, rect.x, rect.y), WINDOW);
        assert_eq!(count_color(&frame, stride, rect, SHADOW), 0);
        assert_eq!(
            count_color(&frame, stride, rect, WINDOW),
            INNER.saturating_mul(INNER)
        );
    }

    #[test]
    fn the_pointer_reaches_a_cropped_window_in_the_clients_own_coordinates() {
        let (mut scene, _frame, width, height, _stride, key, rect) = shadowed_output();
        assert!(scene.set_window_geometry(key, Some(inner_geometry())));
        // A region over the WINDOW and not over the margin, which is what a
        // toolkit sends: it is read in the surface's own coordinates, so a
        // pointer that arrived as tile-local would fall outside it and the
        // press would reach nothing at all.
        let mut region = InputRegion::new();
        assert!(region.add(
            i32::try_from(MARGIN).unwrap(),
            i32::try_from(MARGIN).unwrap(),
            i32::try_from(INNER).unwrap(),
            i32::try_from(INNER).unwrap(),
        ));
        assert!(scene.set_input_region(key, Some(Arc::new(region))));

        assert!(scene.move_pointer(
            i32::try_from(rect.x).unwrap(),
            i32::try_from(rect.y).unwrap(),
            width,
            height,
        ));
        assert_eq!(
            scene.pointer_targets(Some(key), width, height),
            (
                Some(SurfacePoint {
                    key,
                    x: i32::try_from(MARGIN).unwrap(),
                    y: i32::try_from(MARGIN).unwrap(),
                }),
                Some(SurfacePoint {
                    key,
                    x: i32::try_from(MARGIN).unwrap(),
                    y: i32::try_from(MARGIN).unwrap(),
                })
            )
        );

        // One pixel past the window's own last column, which is inside the
        // tile and inside the BUFFER — the margin the crop took away. Nothing
        // is drawn there, so nothing may be aimed there either.
        assert!(scene.move_pointer(i32::try_from(INNER).unwrap(), 0, width, height));
        assert_eq!(scene.pointer_targets(None, width, height).0, None);
    }

    #[test]
    fn a_geometry_reaching_outside_the_surface_is_clipped_to_what_was_committed() {
        let (mut scene, mut frame, width, height, stride, key, rect) = shadowed_output();
        let side = INNER.saturating_add(MARGIN.saturating_mul(2));
        // Every side outside the buffer, which the protocol allows: a geometry
        // may name a rectangle reaching past the surface, and only the pixels
        // that exist can be drawn.
        assert!(scene.set_window_geometry(
            key,
            Some(WindowGeometry {
                x: -8,
                y: -8,
                width: i32::try_from(side).unwrap() + 100,
                height: i32::try_from(side).unwrap() + 100,
            })
        ));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, rect.x, rect.y), SHADOW);
        assert_eq!(
            count_color(&frame, stride, rect, WINDOW),
            INNER.saturating_mul(INNER)
        );
        // The other direction: a geometry whose far corner is outside keeps
        // only the part that is inside, four columns and four rows of margin.
        assert!(scene.set_window_geometry(
            key,
            Some(WindowGeometry {
                x: i32::try_from(side).unwrap() - 4,
                y: i32::try_from(side).unwrap() - 4,
                width: 100,
                height: 100,
            })
        ));
        scene.render(&mut frame, width, height, stride);
        assert_eq!(count_color(&frame, stride, rect, SHADOW), 16);
        assert_eq!(count_color(&frame, stride, rect, WINDOW), 0);
        // The clip bounds the AIM as well as the ink: the geometry asked for a
        // hundred pixels and four exist, so a pointer at the tenth is over
        // nothing rather than over a window drawn four pixels wide. One probe
        // per AXIS, each inside the crop on the other one — a diagonal probe is
        // refused by either bound alone and so cannot tell them apart.
        for (dx, dy) in [(10, 2), (2, 10)] {
            let (at_x, at_y) = scene.pointer_at();
            assert!(scene.move_pointer(
                i32::try_from(rect.x.saturating_add(dx)).unwrap() - at_x,
                i32::try_from(rect.y.saturating_add(dy)).unwrap() - at_y,
                width,
                height,
            ));
            assert_eq!(
                scene.pointer_targets(None, width, height).0,
                None,
                "the aim reached {dx},{dy} into a crop four pixels wide"
            );
        }

        // Clipped to the whole surface is the same as no geometry at all, and
        // the pointer says so: the tile's corner is the buffer's own corner.
        // Last, because the pointer is drawn where it is and a cross over the
        // tile would be counted above.
        assert!(scene.set_window_geometry(
            key,
            Some(WindowGeometry {
                x: -8,
                y: -8,
                width: i32::try_from(side).unwrap() + 100,
                height: i32::try_from(side).unwrap() + 100,
            })
        ));
        // A DELTA, back to the tile's own corner from the last probe above,
        // since that is what this takes.
        assert!(scene.move_pointer(-2, -10, width, height));
        assert_eq!(
            scene.pointer_targets(None, width, height).0,
            Some(SurfacePoint { key, x: 0, y: 0 })
        );
    }

    #[test]
    fn a_geometry_naming_no_part_of_the_surface_leaves_the_whole_of_it() {
        let (mut scene, mut frame, width, height, stride, key, rect) = shadowed_output();
        let side = i32::try_from(INNER.saturating_add(MARGIN.saturating_mul(2))).unwrap();
        // Reachable without any client mistake: the geometry outlives the
        // buffer it was measured against, so a client that commits a smaller
        // one has said nothing about where its window is. A crop to nothing
        // would be a black tile with nothing on screen saying why.
        // The last two are not reachable from the wire — the server refuses a
        // side that is not positive before recording one — so the guard in
        // `crop_of` is what stands between this type's own public fields and a
        // crop running to the far edge of the surface.
        for away in [
            WindowGeometry {
                x: side + 10,
                y: 0,
                width: 20,
                height: 20,
            },
            WindowGeometry {
                x: 0,
                y: side + 10,
                width: 20,
                height: 20,
            },
            WindowGeometry {
                x: 0,
                y: 0,
                width: -20,
                height: 20,
            },
            WindowGeometry {
                x: 0,
                y: 0,
                width: 20,
                height: -20,
            },
        ] {
            assert!(scene.set_window_geometry(key, Some(away)));
            scene.render(&mut frame, width, height, stride);
            assert_eq!(pixel(&frame, stride, rect.x, rect.y), SHADOW);
            assert_eq!(
                count_color(&frame, stride, rect, WINDOW),
                INNER.saturating_mul(INNER)
            );
        }
    }

    /// A crop wider and taller than the tile it lands in stops at the tile, in
    /// the ink and in the aim alike. That is what the pair of `min`s against
    /// `placement.rect` is for, and it is the case the whole feature rests on:
    /// a client's buffer is routinely bigger than the window inside it, so a
    /// crop that reached past its tile would paint over the neighbour and
    /// swallow the neighbour's clicks — the tile list is walked in order, so the
    /// first match wins.
    #[test]
    fn a_crop_larger_than_its_tile_stops_at_the_tile_in_ink_and_in_aim() {
        let left = SurfaceKey {
            client: 4,
            object: 9,
        };
        let right = SurfaceKey {
            client: 4,
            object: 10,
        };
        let width = 240usize;
        let height = least_output_height(40);
        let stride = width.saturating_mul(4);
        let mut scene = Scene::new();
        scene.commit(left, surface(SHADOW, 200, 200)).unwrap();
        // SMALLER than its tile, deliberately: a neighbour that fills its own
        // tile would paint over whatever the left one spilled into it, and the
        // spill is what this test is looking for.
        scene.commit(right, surface(WINDOW, 8, 8)).unwrap();
        // Shifted AND oversized, so the origin the crop adds back and the extent
        // the tile takes off are both in play.
        assert!(scene.set_window_geometry(
            left,
            Some(WindowGeometry {
                x: 10,
                y: 10,
                width: 180,
                height: 180,
            })
        ));
        let placements = scene.tiled_placements(width, height);
        let mut left_rect = None;
        let mut right_rect = None;
        for placement in &placements {
            if placement.key == left {
                left_rect = Some(placement.rect);
            }
            if placement.key == right {
                right_rect = Some(placement.rect);
            }
        }
        let left_rect = left_rect.unwrap();
        let right_rect = right_rect.unwrap();
        assert!(left_rect.x < right_rect.x, "the row came out the other way");
        assert!(
            left_rect.width < 180 && left_rect.height < 180,
            "the tile was big enough to hold the crop, so nothing was clamped"
        );

        let mut frame = vec![0; stride.saturating_mul(height)];
        scene.render(&mut frame, width, height, stride);
        assert!(count_color(&frame, stride, left_rect, SHADOW) > 0);
        assert_eq!(
            count_color(&frame, stride, right_rect, SHADOW),
            0,
            "the left window's crop painted into its neighbour's tile"
        );
        // Below it as well as beside it: the crop is oversized in both axes, and
        // an axis clamped only across would run down through the gap the
        // arrangement leaves under the tile.
        let below = Rect {
            x: left_rect.x,
            y: left_rect.y.saturating_add(left_rect.height),
            width: left_rect.width,
            height: height.saturating_sub(left_rect.y.saturating_add(left_rect.height)),
        };
        assert!(
            below.height > 0,
            "nothing was left under the tile to spill into"
        );
        assert_eq!(
            count_color(&frame, stride, below, SHADOW),
            0,
            "the left window's crop painted under its own tile"
        );

        let probe = |scene: &mut Scene, x: usize, y: usize| {
            let (at_x, at_y) = scene.pointer_at();
            scene.move_pointer(
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
                width,
                height,
            );
            scene.pointer_targets(None, width, height).0
        };
        assert_eq!(
            probe(&mut scene, left_rect.x + 2, left_rect.y + 3),
            Some(SurfacePoint {
                key: left,
                x: 12,
                y: 13,
            })
        );
        assert_eq!(
            probe(&mut scene, right_rect.x + 2, right_rect.y + 3),
            Some(SurfacePoint {
                key: right,
                x: 2,
                y: 3,
            })
        );
        // The gaps beside and below the tile, which the left buffer reaches
        // across both of: over nothing, because a tile is where a window ends.
        // One probe per axis, each inside the tile on the other, since a probe
        // outside on both is refused by either clamp alone.
        assert_eq!(
            probe(
                &mut scene,
                left_rect.x + left_rect.width + 1,
                left_rect.y + 3
            ),
            None,
            "the aim reached across the gap beside the tile"
        );
        assert_eq!(
            probe(
                &mut scene,
                left_rect.x + 2,
                left_rect.y + left_rect.height + 1
            ),
            None,
            "the aim reached down through the gap under the tile"
        );
    }

    #[test]
    fn a_geometry_dies_with_its_surface_and_with_its_client() {
        for take in [
            (|scene: &mut Scene, key: SurfaceKey| scene.remove(key).0)
                as fn(&mut Scene, SurfaceKey) -> bool,
            |scene: &mut Scene, key: SurfaceKey| scene.remove_client(key.client),
        ] {
            let (mut scene, mut frame, width, height, stride, key, rect) = shadowed_output();
            assert!(scene.set_window_geometry(key, Some(inner_geometry())));
            take(&mut scene, key);
            // The surface came back — a client reconnecting on the same ids, or
            // one that destroyed the window and opened another. It has said
            // nothing about a geometry, so it gets the whole buffer.
            scene.commit(key, shadowed()).unwrap();
            scene.render(&mut frame, width, height, stride);
            assert_eq!(pixel(&frame, stride, rect.x, rect.y), SHADOW);
        }

        // An UNMAP is the other way round, and deliberately: a null-buffer
        // attach is the opening of every handshake as well as a transient
        // unmap, and a client re-mapping does not re-send a geometry it
        // already sent.
        let (mut scene, mut frame, width, height, stride, key, rect) = shadowed_output();
        assert!(scene.set_window_geometry(key, Some(inner_geometry())));
        scene.unmap(key);
        scene.commit(key, shadowed()).unwrap();
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, rect.x, rect.y), WINDOW);
    }

    const MENU: [u8; 4] = [0x0b, 0x0c, 0x0d, 0];
    const SUBMENU: [u8; 4] = [0x1b, 0x1c, 0x1d, 0];

    /// Replay the fixed dispatch arguments, including the actual offsets
    /// and pitches sent to the GPU. No device or shader execution here.
    #[allow(clippy::indexing_slicing)]
    fn replay_desktop(
        scene: &Scene,
        frame: &mut [u8],
        target: (usize, usize, usize),
        damage: td_gpu::scene::Rect,
    ) -> crate::gpu::Stats {
        use crate::gpu::{Batch, Stats, COMPUTE_CODE};
        let (width, height, stride) = target;
        let output = td_gpu::Target {
            base: COMPUTE_CODE + (64 << 20),
            bytes: frame.len() as u64,
            pitch: stride as u32,
            width: width as u16,
            height: height as u16,
        };
        let mut arena = vec![0; 8192 + 2 * frame.len()];
        let mut stats = Stats::default();
        let before = frame.to_vec();
        let (bytes, fg) = Batch::compose(
            &mut arena,
            output,
            frame,
            scene,
            damage,
            &mut stats,
            &mut crate::gpu::Resident::default(),
        )
        .unwrap();
        assert!(frame == before);
        assert!(!fg.bar);
        let words = arena[4096..4096 + bytes as usize].as_chunks::<4>().0;
        let mut start = td_gpu::COMPUTE_PREAMBLE.len();
        loop {
            let word = |i: usize| u32::from_le_bytes(words[start + i]);
            let address = |i| u64::from(word(i)) | (u64::from(word(i + 1)) << 32);
            let slot = (address(2) << 8) - COMPUTE_CODE;
            let dst = (address(18) - output.base) as usize;
            let fill = slot == 0;
            let len = if fill { 28 } else { 30 };
            let row = word(len - 6) as usize * 4;
            let pitch = word(if fill { 21 } else { 22 }) as usize;
            assert_eq!(pitch, stride);
            for y in 0..word(len - 3) as usize {
                let at = dst + y * pitch;
                let out = &mut frame[at..at + row];
                if fill {
                    out.as_chunks_mut::<4>().0.fill(word(20).to_le_bytes());
                } else {
                    let input = (address(20) - COMPUTE_CODE) as usize + y * word(23) as usize;
                    assert!(matches!(slot, 256 | 512) && input >= 8192);
                    composite_row(
                        out,
                        &arena[input..input + row],
                        if slot == 256 {
                            Opacity::Opaque
                        } else {
                            Opacity::Alpha
                        },
                    );
                }
            }
            if word(len) != 0xc000_4600 {
                break;
            }
            start += len + 10;
        }
        scene.finish_clients(frame, target, fg);
        stats
    }

    #[test]
    fn staged_empty_desktop_repairs_a_cold_slot_and_background_damage() {
        let scene = Scene::new();
        let (w, h, stride) = (451, 257, 451 * 4 + 12);
        let mut expected = vec![0xab; h * stride];
        scene.render(&mut expected, w, h, stride);
        let mut got = vec![0xab; h * stride];
        let full = td_gpu::scene::Rect {
            x: 0,
            y: 0,
            width: w as u16,
            height: h as u16,
        };
        let stats = replay_desktop(&scene, &mut got, (w, h, stride), full);
        assert_eq!(stats.upload_bytes, 0);
        assert!(got == expected);

        // The last window disappeared. Its old pixels must not survive
        // even when this repair misses the status strip entirely.
        let damage = td_gpu::scene::Rect {
            x: 23,
            y: 117,
            width: 67,
            height: 45,
        };
        for row in got.chunks_exact_mut(stride).skip(117).take(45) {
            row.get_mut(23 * 4..90 * 4).unwrap().fill(0xed);
        }
        let stats = replay_desktop(&scene, &mut got, (w, h, stride), damage);
        assert_eq!(stats.upload_bytes, 0);
        assert!(got == expected);
    }

    #[test]
    fn retained_background_retries_compact_when_a_new_layer_needs_space() {
        use crate::gpu::{Batch, Resident, Stats, COMPUTE_CODE};
        let mut scene = Scene::new();
        let root = SurfaceKey {
            client: 1,
            object: 1,
        };
        let child = SurfaceKey {
            client: 1,
            object: 2,
        };
        scene
            .commit(root, surface([12, 34, 56, 0], 320, 240))
            .unwrap();
        let mut arena = vec![0; 8192 + 80 * 80 * 4];
        let mut frame = vec![0; 320 * 240 * 4];
        let output = td_gpu::Target {
            base: COMPUTE_CODE + (64 << 20),
            bytes: frame.len() as u64,
            pitch: 320 * 4,
            width: 320,
            height: 240,
        };
        let mut resident = Resident::default();
        let mut draw = |scene: &Scene, side| {
            let mut stats = Stats::default();
            let damage = td_gpu::scene::Rect {
                x: 40,
                y: 100,
                width: side,
                height: side,
            };
            Batch::compose(
                &mut arena,
                output,
                &mut frame,
                scene,
                damage,
                &mut stats,
                &mut resident,
            )
            .unwrap();
            stats
        };
        assert_eq!(draw(&scene, 80).upload_bytes, 80 * 80 * 4);
        scene
            .commit_subsurface(child, surface([77, 33, 99, 0], 200, 150))
            .unwrap();
        scene.associate_subsurface(child, root, 0, 0);
        scene.stack_subsurfaces(root, vec![None, Some(child)]);
        let stats = draw(&scene, 20);
        assert_eq!(stats.shm_reuse_bytes, 20 * 20 * 4);
        assert_eq!(stats.upload_bytes, 2 * 20 * 20 * 4);
        assert_eq!(draw(&scene, 20).upload_bytes, 0);
    }

    #[test]
    fn staged_windows_fill_only_matching_rows_of_opaque_shm() {
        let (width, height) = (800, 480);
        let stride = width * 4;
        for format in [SHM_XRGB8888, SHM_ARGB8888] {
            let mut scene = Scene::new();
            let key = SurfaceKey {
                client: 1,
                object: 1,
            };
            let mut pixels = [11, 23, 7, 128].repeat(width * height);
            // Include a different pixel at the far end of a row.
            for row in [12, 33, 370, 399] {
                let at = row * stride + 4 * (width - 24);
                *pixels.get_mut(at).unwrap() = 91;
            }
            let surface = Surface::from_shm_pixels(width, height, pixels, format).unwrap();
            scene.commit(key, surface).unwrap();
            let mut expected = vec![0; stride * height];
            let mut got = expected.clone();
            scene.render(&mut expected, width, height, stride);
            let stats = replay_desktop(
                &scene,
                &mut got,
                (width, height, stride),
                td_gpu::scene::Rect {
                    x: 0,
                    y: 0,
                    width: width as u16,
                    height: height as u16,
                },
            );
            assert_eq!(got.iter().zip(&expected).position(|(a, b)| a != b), None);
            if format == SHM_XRGB8888 {
                assert_eq!(stats.shm_fill_bytes, 336 * 796 * 4);
                assert_eq!(stats.upload_bytes, (432 - 336) * 796 * 4);
            } else {
                assert_eq!(stats.shm_fill_bytes, 0);
                assert!(stats.upload_bytes > 1_000_000);
            }
        }
    }

    #[test]
    fn staged_windows_include_titles_and_shared_borders_in_paint_order() {
        let mut scene = Scene::new();
        let (w, h, stride) = (451, 257, 451 * 4 + 12);
        for (object, title) in [(1, "td-term"), (2, "td-web")] {
            let key = SurfaceKey { client: 1, object };
            scene
                .commit(key, surface([object as u8, 77, 99, 255], 178, 140))
                .unwrap();
            scene.set_title(key, title.into());
        }
        for layout in [
            None,
            Some(Presentation::Stacked),
            Some(Presentation::Tabbed),
        ] {
            if let Some(p) = layout {
                scene.command(Command::SetPresentation(p));
            }
            let mut expected = vec![0xab; h * stride];
            let mut got = expected.clone();
            scene.render(&mut expected, w, h, stride);
            replay_desktop(
                &scene,
                &mut got,
                (w, h, stride),
                td_gpu::scene::Rect {
                    x: 0,
                    y: 0,
                    width: w as u16,
                    height: h as u16,
                },
            );
            assert_eq!(
                got.iter().zip(&expected).position(|(a, b)| a != b),
                None,
                "{layout:?}"
            );
        }
    }

    #[test]
    fn staged_windows_and_popup_match_cpu_before_and_after_partial_damage() {
        let (mut scene, mut frame, width, height, stride, key, rect) = popup_output();
        let (_, mut expected, ..) = popup_output();
        let menu = popup_key(20);
        let target = (width, height, stride);
        let mut gpu = frame.clone();
        for (x, y, w, h, color) in [
            (0, 0, width, height, [5, 6, 7, 128]),
            (rect.x + 5, rect.y + 7, 10, 10, [13, 2, 8, 90]),
        ] {
            let popup = Surface::from_shm_pixels(10, 10, color.repeat(100), SHM_ARGB8888).unwrap();
            scene
                .commit_popup(menu, popup, placed(key, 5, 7, 10))
                .unwrap();
            scene.render(&mut expected, width, height, stride);
            let damage = td_gpu::scene::Rect {
                x: x as i32,
                y: y as i32,
                width: w as u16,
                height: h as u16,
            };
            let mut layers = [(0, 0, 0, 0, 0, 0); 2];
            replay_desktop(&scene, &mut gpu, target, damage);
            assert_eq!(gpu.iter().zip(&expected).position(|(a, b)| a != b), None);
            let mut count = 0;
            let fg = scene
                .stage_clients(
                    &mut frame,
                    target,
                    damage,
                    &mut Stage {
                        desktop: false,
                        draw: &mut |part| {
                            let Paint::Client(layer) = part else {
                                return false;
                            };
                            let (x, y) = layer.destination;
                            let (sx, sy) = layer.source;
                            let (w, h) = layer.size;
                            *layers.get_mut(count).unwrap() = (x, y, sx, sy, w, h);
                            count += 1;
                            true
                        },
                    },
                )
                .unwrap();
            assert_eq!(count, 2);
            for ((x, y, sx, sy, w, h), key) in layers.into_iter().zip([key, menu]) {
                let surface = scene.surfaces.get(&key).unwrap();
                draw_surface(
                    &mut frame,
                    width,
                    height,
                    stride,
                    ImageRect {
                        x: x as i64,
                        y: y as i64,
                        width: w,
                        height: h,
                    },
                    surface,
                    Crop {
                        x: sx,
                        y: sy,
                        width: w,
                        height: h,
                    },
                );
            }
            scene.finish_clients(&mut frame, target, fg);
            assert_eq!(
                frame.iter().zip(&expected).position(|(a, b)| a != b),
                None,
                "damage {damage:?}"
            );
            // A refused stage may have painted the base. Do not use
            // that abandoned slot as the next damage test's front.
            assert!(scene
                .stage_clients(
                    &mut expected,
                    target,
                    damage,
                    &mut Stage {
                        desktop: false,
                        draw: &mut |_| false
                    }
                )
                .is_none());
        }
        scene.set_attention(true);
        let damage = td_gpu::scene::Rect {
            x: 0,
            y: 0,
            width: 32,
            height: 32,
        };
        assert!(scene
            .stage_clients(
                &mut frame,
                target,
                damage,
                &mut Stage {
                    desktop: true,
                    draw: &mut |_| true
                }
            )
            .is_none());
    }

    fn popup_key(object: u32) -> SurfaceKey {
        SurfaceKey { client: 4, object }
    }

    /// One PLAIN window with room round it — no shadow margin, so a popup drawn
    /// over it shows as its own colour against a single flat parent and the
    /// placement arithmetic is the only thing under test.
    fn popup_output() -> (Scene, Vec<u8>, usize, usize, usize, SurfaceKey, Rect) {
        let key = SurfaceKey {
            client: 4,
            object: 9,
        };
        let width = 240usize;
        let height = least_output_height(100);
        let stride = width.saturating_mul(4);
        let mut scene = Scene::new();
        scene.commit(key, surface(WINDOW, width, 100)).unwrap();
        let rect = scene
            .tiled_placements(width, height)
            .first()
            .map(|placement| placement.rect)
            .unwrap();
        (
            scene,
            vec![0; stride.saturating_mul(height)],
            width,
            height,
            stride,
            key,
            rect,
        )
    }

    fn placed(parent: SurfaceKey, x: i32, y: i32, side: usize) -> PopupPlacement {
        PopupPlacement {
            parent,
            x,
            y,
            width: i32::try_from(side).unwrap(),
            height: i32::try_from(side).unwrap(),
        }
    }

    #[test]
    fn a_portal_dialog_draws_and_hits_above_application_popups() {
        const APP_POPUP: [u8; 4] = [0x31, 0x32, 0x33, 0];
        const DIALOG: [u8; 4] = [0x41, 0x42, 0x43, 0];
        const DIALOG_POPUP: [u8; 4] = [0x51, 0x52, 0x53, 0];
        let width = 240usize;
        let height = least_output_height(120);
        let stride = width.saturating_mul(4);
        let parent = SurfaceKey {
            client: 1,
            object: 4,
        };
        let dialog = SurfaceKey {
            client: 2,
            object: 5,
        };
        let app_popup = SurfaceKey {
            client: 1,
            object: 6,
        };
        let dialog_popup = SurfaceKey {
            client: 2,
            object: 7,
        };
        let mut scene = Scene::new();
        scene
            .commit(parent, surface(WINDOW, width, height))
            .unwrap();
        let parent_rect = scene.tiled_placements(width, height).first().unwrap().rect;
        let dialog_place = scene.portal_dialog_placement(dialog, width, height);
        let popup_x = i32::try_from(dialog_place.rect.x.saturating_sub(parent_rect.x)).unwrap();
        let popup_y = i32::try_from(dialog_place.rect.y.saturating_sub(parent_rect.y)).unwrap();
        scene
            .commit_popup(
                app_popup,
                surface(APP_POPUP, dialog_place.rect.width, dialog_place.rect.height),
                PopupPlacement {
                    parent,
                    x: popup_x,
                    y: popup_y,
                    width: i32::try_from(dialog_place.rect.width).unwrap(),
                    height: i32::try_from(dialog_place.rect.height).unwrap(),
                },
            )
            .unwrap();
        assert!(scene.set_portal_dialog(dialog, Some(parent)));
        scene
            .commit_parented(
                dialog,
                surface(DIALOG, dialog_place.rect.width, dialog_place.rect.height),
                Some(parent),
            )
            .unwrap();

        let mut frame = vec![0; stride.saturating_mul(height)];
        scene.render(&mut frame, width, height, stride);
        assert_eq!(
            pixel(&frame, stride, dialog_place.rect.x, dialog_place.rect.y),
            DIALOG
        );
        scene.pointer_x = i32::try_from(dialog_place.rect.x).unwrap();
        scene.pointer_y = i32::try_from(dialog_place.rect.y).unwrap();
        assert_eq!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(dialog)
        );

        scene
            .commit_popup(
                dialog_popup,
                surface(DIALOG_POPUP, 1, 1),
                PopupPlacement {
                    parent: dialog,
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
            )
            .unwrap();
        frame.fill(0);
        scene.pointer_x = 0;
        scene.pointer_y = 0;
        scene.render(&mut frame, width, height, stride);
        assert_eq!(
            pixel(&frame, stride, dialog_place.rect.x, dialog_place.rect.y),
            DIALOG_POPUP
        );
        scene.pointer_x = i32::try_from(dialog_place.rect.x).unwrap();
        scene.pointer_y = i32::try_from(dialog_place.rect.y).unwrap();
        assert_eq!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(dialog_popup)
        );
    }

    #[test]
    fn a_pre_admitted_dialog_preserves_fullscreen_focus_and_lone_presentation() {
        let parent = SurfaceKey {
            client: 1,
            object: 4,
        };
        let dialog = SurfaceKey {
            client: 2,
            object: 5,
        };
        let neighbour = SurfaceKey {
            client: 1,
            object: 6,
        };
        let mut scene = Scene::new();
        scene.commit(parent, surface(WINDOW, 1, 1)).unwrap();
        scene.command(Command::SetPresentation(Presentation::Tabbed));
        scene.command(Command::ToggleFullscreen);

        assert!(scene.set_portal_dialog(dialog, Some(parent)));
        scene
            .commit_parented(dialog, surface(WINDOW, 1, 1), Some(parent))
            .unwrap();
        assert_eq!(scene.focused(), Some(parent));
        assert!(scene
            .views(80, 60)
            .iter()
            .any(|view| view.key == parent && view.fullscreen));

        scene.command(Command::ToggleFullscreen);
        scene.commit(neighbour, surface(WINDOW, 1, 1)).unwrap();
        assert!(scene
            .tiled_placements(80, 60)
            .iter()
            .filter(|placement| placement.key != dialog)
            .all(|placement| placement.presented == Presentation::Tabbed));
        scene.layout.check_invariants().unwrap();
    }

    #[test]
    fn a_dialog_only_workspace_remains_in_the_strip_until_unmap() {
        let application = SurfaceKey {
            client: 1,
            object: 4,
        };
        let dialog = SurfaceKey {
            client: 2,
            object: 5,
        };
        let mut scene = Scene::new();
        scene.commit(application, surface(WINDOW, 1, 1)).unwrap();
        scene.command(Command::SwitchWorkspace(2));
        scene.commit(dialog, surface(WINDOW, 1, 1)).unwrap();
        assert!(scene.set_portal_dialog(dialog, None));
        scene.command(Command::SwitchWorkspace(1));

        assert_eq!(scene.desks(), [1, 2, 3]);
        scene.unmap(dialog);
        assert_eq!(scene.desks(), [1, 2]);
        scene.layout.check_invariants().unwrap();
    }

    /// A popup is drawn OVER the window it belongs to, at the offset its client
    /// was told, and the window keeps the whole tile underneath: a popup that
    /// entered the layout would have taken half the screen off its parent.
    #[test]
    fn a_popup_floats_over_its_parents_tile_without_joining_the_layout() {
        let (mut scene, mut frame, width, height, stride, key, rect) = popup_output();
        let menu = popup_key(20);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        // The arrangement is untouched: still one placement, still the same
        // rectangle it had before the menu existed.
        let placements = scene.tiled_placements(width, height);
        assert_eq!(placements.len(), 1);
        assert_eq!(placements.first().unwrap().rect, rect);

        scene.render(&mut frame, width, height, stride);
        // Measured from the parent's TILE, which is where its window geometry
        // starts — the placement is in the parent's own coordinates.
        assert_eq!(pixel(&frame, stride, rect.x + 5, rect.y + 7), MENU);
        assert_eq!(pixel(&frame, stride, rect.x + 14, rect.y + 16), MENU);
        // And it stops where it said it would, in both directions: the pixel
        // past each far edge is the parent's own.
        assert_eq!(pixel(&frame, stride, rect.x + 15, rect.y + 7), WINDOW);
        assert_eq!(pixel(&frame, stride, rect.x + 5, rect.y + 17), WINDOW);
        // The corner BEFORE it too, which an offset dropped or applied to the
        // wrong axis would have covered.
        assert_eq!(pixel(&frame, stride, rect.x + 4, rect.y + 6), WINDOW);
    }

    /// A submenu hangs off the menu that opened it, so its placement is
    /// measured from THAT popup rather than from the tile: the chain is walked
    /// back and the offsets accumulate.
    #[test]
    fn a_popups_own_popup_is_placed_from_the_popup_it_hangs_off() {
        let (mut scene, mut frame, width, height, stride, key, rect) = popup_output();
        let menu = popup_key(20);
        let submenu = popup_key(21);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        scene
            .commit_popup(submenu, surface(SUBMENU, 6, 6), placed(menu, 10, 2, 6))
            .unwrap();
        scene.render(&mut frame, width, height, stride);
        // 5 + 10 and 7 + 2: hung off the menu's right edge, where a submenu
        // goes — touching the menu and overlapping it by nothing, which is the
        // ADJACENT half of what the protocol allows. A chain that stopped at
        // the tile would put it at (10, 2), above the menu entirely.
        assert_eq!(pixel(&frame, stride, rect.x + 15, rect.y + 9), SUBMENU);
        // The pixel before it is the menu's last column, so the two abut with
        // nothing between them.
        assert_eq!(pixel(&frame, stride, rect.x + 14, rect.y + 9), MENU);
        // A submenu is created after the menu, so its key is higher and it is
        // drawn LAST. Overlapping them is what makes that observable.
        let over = popup_key(22);
        scene
            .commit_popup(over, surface(SUBMENU, 4, 4), placed(menu, 0, 0, 4))
            .unwrap();
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, rect.x + 5, rect.y + 7), SUBMENU);
        // And the pointer reaches the one on TOP, which is the same order read
        // the other way: whichever is drawn last is what a click lands on, and
        // the two answers disagreeing is a menu you can see but cannot press.
        scene.move_pointer(
            i32::try_from(rect.x + 6).unwrap(),
            i32::try_from(rect.y + 8).unwrap(),
            width,
            height,
        );
        assert_eq!(
            scene.pointer_target(width, height),
            Some(SurfacePoint {
                key: over,
                x: 1,
                y: 1
            })
        );
    }

    #[test]
    fn popup_constraints_are_the_usable_output_in_the_parents_coordinates() {
        let (mut scene, _frame, width, height, _stride, key, rect) = popup_output();
        assert_eq!(
            scene.popup_constraint(key, width, height),
            Some(PopupConstraint {
                x: i32::try_from(rect.x).unwrap().saturating_neg(),
                y: i32::try_from(BAR_HEIGHT)
                    .unwrap()
                    .saturating_sub(i32::try_from(rect.y).unwrap()),
                width: i32::try_from(width).unwrap(),
                height: i32::try_from(height.saturating_sub(BAR_HEIGHT)).unwrap(),
            })
        );

        let menu = popup_key(20);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        assert_eq!(
            scene.popup_constraint(menu, width, height),
            Some(PopupConstraint {
                x: i32::try_from(rect.x.saturating_add(5))
                    .unwrap()
                    .saturating_neg(),
                y: i32::try_from(BAR_HEIGHT)
                    .unwrap()
                    .saturating_sub(i32::try_from(rect.y.saturating_add(7)).unwrap()),
                width: i32::try_from(width).unwrap(),
                height: i32::try_from(height.saturating_sub(BAR_HEIGHT)).unwrap(),
            })
        );
    }

    /// The pointer reaches a popup BEFORE the window under it, in the popup's
    /// own surface coordinates. A menu the click went through would activate
    /// whatever it is covering.
    #[test]
    fn the_pointer_reaches_a_popup_before_the_window_it_covers() {
        let (mut scene, _frame, width, height, _stride, key, rect) = popup_output();
        let menu = popup_key(20);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        scene.move_pointer(
            i32::try_from(rect.x + 6).unwrap(),
            i32::try_from(rect.y + 9).unwrap(),
            width,
            height,
        );
        assert_eq!(
            scene.pointer_target(width, height),
            Some(SurfacePoint {
                key: menu,
                x: 1,
                y: 2
            })
        );
        // One pixel off the menu is the window again, and in the WINDOW's
        // coordinates — the crop's origin added back, as for any tile.
        scene.move_pointer(-1, -3, width, height);
        assert_eq!(
            scene.pointer_target(width, height),
            Some(SurfacePoint { key, x: 5, y: 6 })
        );
    }

    /// A popup goes when it is unmapped, when its parent is destroyed, and when
    /// its client leaves. The middle one is the one worth having: a menu whose
    /// window has gone would float over whatever tile the layout gives that
    /// space to next.
    #[test]
    fn a_popup_dies_with_its_unmap_with_its_parent_and_with_its_client() {
        let (mut scene, mut frame, width, height, stride, key, rect) = popup_output();
        let menu = popup_key(20);
        let place = placed(key, 5, 7, 10);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), place)
            .unwrap();
        assert_eq!(scene.popup_placement(menu), Some(place));
        let held = scene.surface_charge.host_bytes();
        assert!(scene.unmap_popup(menu).0);
        assert_eq!(scene.popup_placement(menu), None);
        // Its PIXELS go with it, which nothing on screen would show: a menu
        // that kept them would spend the scene's byte ceiling on every popup a
        // client ever opened.
        assert_eq!(
            scene.surface_charge.host_bytes(),
            held.saturating_sub(10 * 10 * 4)
        );
        // Nothing left to draw either: an unmapped popup is a dismissed menu
        // rather than a window that might come back to the same tile.
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, rect.x + 5, rect.y + 7), WINDOW);
        // And a second unmap takes nothing, so it owes no paint.
        assert!(!scene.unmap_popup(menu).0);

        scene
            .commit_popup(menu, surface(MENU, 10, 10), place)
            .unwrap();
        scene.remove(key);
        assert_eq!(scene.popup_placement(menu), None);

        let (mut scene, _frame, _width, _height, _stride, key, _rect) = popup_output();
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        scene.remove_client(key.client);
        assert_eq!(scene.popup_placement(menu), None);
    }

    /// The seat goes to the topmost GRABBING popup, which is not the topmost
    /// popup. A submenu opened without a grab is drawn over the menu that has
    /// one and the menu keeps the keyboard — reading the stack alone would
    /// hand it to a surface that asked for nothing.
    #[test]
    fn the_seats_grab_is_the_topmost_menu_that_took_one() {
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        let menu = popup_key(20);
        let submenu = popup_key(21);
        assert_eq!(scene.topmost_grab(width, height), None);

        assert!(scene.grab_popup(menu));
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        assert_eq!(scene.topmost_grab(width, height), Some(menu));

        // Drawn over the menu — `popup_stack` is placement order and puts it
        // last — and holding nothing.
        scene
            .commit_popup(submenu, surface(SUBMENU, 6, 6), placed(menu, 10, 2, 6))
            .unwrap();
        assert_eq!(scene.popup_stack(), vec![menu, submenu]);
        assert_eq!(scene.topmost_grab(width, height), Some(menu));

        // And when it does take one it takes the seat with it, because now it
        // is both the topmost popup and the topmost grabbing one.
        assert!(scene.grab_popup(submenu));
        assert_eq!(scene.topmost_grab(width, height), Some(submenu));
        // A second grab from the same popup is not news, which is what lets a
        // caller skip re-answering focus for it.
        assert!(!scene.grab_popup(submenu));
    }

    /// A grab is taken before the popup maps — the protocol refuses one after
    /// — so between the request and the first buffer there is a grab with no
    /// pixels. It holds the seat for nobody: focusing a menu that is not on
    /// screen would take the keyboard off the window behind for something the
    /// operator cannot see or type into.
    #[test]
    fn a_menu_that_grabbed_before_it_mapped_holds_nothing_yet() {
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        let menu = popup_key(20);
        assert!(scene.grab_popup(menu));
        assert_eq!(scene.topmost_grab(width, height), None);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        assert_eq!(scene.topmost_grab(width, height), Some(menu));

        // A take-down of a popup that was never MAPPED keeps the grab, and
        // this leg asserted the opposite until review found the client
        // sequence it breaks. `grab` must precede the first buffer, and a
        // client may legally attach a null buffer and commit in between — an
        // initial commit, not a dismissal — which reaches `unmap_popup` with
        // nothing mapped. Dropping the grab there loses it for a menu that
        // has not opened yet.
        //
        // The reasoning that got it wrong was about a real hazard aimed at
        // the wrong call: a wl_surface outlives its xdg_popup and may be
        // given another. That belongs to `release_grab`, which the object's
        // destroy and the surface's both go through, and is covered below.
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        assert!(scene.grab_popup(menu));
        assert!(!scene.unmap_popup(menu).0, "an undrawn popup was drawn");
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        assert_eq!(scene.topmost_grab(width, height), Some(menu));

        // What DOES take it before the first buffer is the object going, by
        // either road, since the key can come back wearing another popup.
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        assert!(scene.grab_popup(menu));
        assert!(scene.release_grab(menu));
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        assert_eq!(scene.topmost_grab(width, height), None);

        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        assert!(scene.grab_popup(menu));
        scene.remove(menu);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        assert_eq!(scene.topmost_grab(width, height), None);
    }

    /// Every road off the screen takes the grab with it. Each is a separate
    /// leg because each is a separate removal in this file, and a grab left
    /// behind by any one of them is the keyboard pointed at a menu that is
    /// gone.
    #[test]
    fn a_menu_that_left_the_screen_left_its_grab_there() {
        let menu = popup_key(20);
        let submenu = popup_key(21);
        let open = |scene: &mut Scene, key: SurfaceKey, width: usize, height: usize| {
            scene.grab_popup(menu);
            scene
                .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
                .unwrap();
            scene.grab_popup(submenu);
            scene
                .commit_popup(submenu, surface(SUBMENU, 6, 6), placed(menu, 10, 2, 6))
                .unwrap();
            assert_eq!(scene.topmost_grab(width, height), Some(submenu));
        };

        // Its own unmap, and the CASCADE with it: the submenu is dropped by
        // the menu going, not by a call naming it, so the grab has to be
        // dropped where the popup is rather than where the caller is.
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        open(&mut scene, key, width, height);
        scene.unmap_popup(submenu);
        assert_eq!(scene.topmost_grab(width, height), Some(menu));
        open(&mut scene, key, width, height);
        scene.unmap_popup(menu);
        assert_eq!(scene.topmost_grab(width, height), None);

        // The parent window unmapped, which drops both through the same
        // cascade from a different door.
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        open(&mut scene, key, width, height);
        scene.unmap(key);
        assert_eq!(scene.topmost_grab(width, height), None);

        // The parent window destroyed.
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        open(&mut scene, key, width, height);
        scene.remove(key);
        assert_eq!(scene.topmost_grab(width, height), None);

        // The menu's OWN surface destroyed, which reaches `remove` by the
        // arm that is not the cascade.
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        open(&mut scene, key, width, height);
        scene.remove(submenu);
        assert_eq!(scene.topmost_grab(width, height), Some(menu));

        // The client gone, which sweeps by client rather than by key. Its
        // keys can never come back — a client id is issued once — so the
        // stack alone cannot tell a swept set from a kept one, and the count
        // is what says the record went rather than merely being unreachable.
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        open(&mut scene, key, width, height);
        assert_eq!(scene.grabs_held(), 2);
        scene.remove_client(key.client);
        assert_eq!(scene.topmost_grab(width, height), None);
        assert_eq!(scene.grabs_held(), 0);
    }

    /// A menu the CASCADE took down does not come back holding its grab. The
    /// submenu here is dropped by its parent going rather than by any call
    /// naming it, and its surface outlives that: a client may commit it again,
    /// and the protocol will not let it grab again, so a grab left in the set
    /// by the cascade is one the second mapping never asked for.
    #[test]
    fn a_submenu_the_cascade_took_down_comes_back_holding_nothing() {
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        let menu = popup_key(20);
        let submenu = popup_key(21);
        let menu_place = placed(key, 5, 7, 10);
        let submenu_place = placed(menu, 10, 2, 6);
        scene.grab_popup(menu);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), menu_place)
            .unwrap();
        scene.grab_popup(submenu);
        scene
            .commit_popup(submenu, surface(SUBMENU, 6, 6), submenu_place)
            .unwrap();
        assert_eq!(scene.topmost_grab(width, height), Some(submenu));

        // One call, two popups off the screen: the submenu is in the returned
        // cascade rather than named by the caller.
        let (drawn, dropped) = scene.unmap_popup(menu);
        assert!(drawn);
        assert_eq!(dropped, vec![submenu]);
        assert_eq!(scene.grabs_held(), 0);

        scene
            .commit_popup(menu, surface(MENU, 10, 10), menu_place)
            .unwrap();
        scene
            .commit_popup(submenu, surface(SUBMENU, 6, 6), submenu_place)
            .unwrap();
        assert_eq!(scene.popup_stack(), vec![menu, submenu]);
        assert_eq!(scene.topmost_grab(width, height), None);
    }

    /// A menu painted back does not get the seat back. td supports committing
    /// a popup that unmapped itself, and the protocol refuses a grab from a
    /// popup that has mapped — `invalid_grab` is exactly "tried to grab after
    /// being mapped" — so a second mapping is a menu that can never hold one
    /// again. A grab kept beside the popup rather than dropped with it would
    /// hand the keyboard to precisely that menu.
    #[test]
    fn a_menu_painted_back_does_not_take_the_keyboard_again() {
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        let menu = popup_key(20);
        let place = placed(key, 5, 7, 10);
        assert!(scene.grab_popup(menu));
        scene
            .commit_popup(menu, surface(MENU, 10, 10), place)
            .unwrap();
        assert_eq!(scene.topmost_grab(width, height), Some(menu));
        scene.unmap_popup(menu);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), place)
            .unwrap();
        assert_eq!(scene.popup_stack(), vec![menu]);
        assert_eq!(scene.topmost_grab(width, height), None);
    }

    /// A menu the screen is not showing holds no keyboard. A workspace switch
    /// or a stacked sibling RETAINS a popup rather than dismissing it — the
    /// client was told nothing and the menu is still its own — so the grab is
    /// still recorded, and answering with it would leave the window the
    /// operator IS looking at unable to be typed into.
    ///
    /// Both of those hide a menu by hiding its PARENT, and the focus bound
    /// covers a hidden parent already, so the first half of this test pins
    /// the retention rather than the drawn check. The leg that isolates the
    /// drawn check is the last one, where the parent is focused and shown.
    ///
    /// SHOWN is `popup_rect`'s question, the same one the paint and the press
    /// ask through the one order `popups_stacked` keeps. It is not the whole
    /// predicate: `on_screen` clips what `popup_rect` resolves, and the hit
    /// test additionally asks about the input region, so a menu that takes no
    /// clicks can still take keys.
    #[test]
    fn a_menu_the_screen_is_not_showing_holds_no_keyboard() {
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        let menu = popup_key(20);
        assert!(scene.grab_popup(menu));
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        assert_eq!(scene.topmost_grab(width, height), Some(menu));

        // STACKED AWAY is the case worth having, as it is for the paint: the
        // parent is still in the arrangement with a rectangle of its own, and
        // only `visible` says the sibling in front is what that space shows.
        scene.command(Command::SetPresentation(
            crate::layout::Presentation::Stacked,
        ));
        let sibling = SurfaceKey {
            client: 4,
            object: 10,
        };
        scene.commit(sibling, surface(SUBMENU, 40, 40)).unwrap();

        assert_eq!(scene.topmost_grab(width, height), None);

        // Both bounds answer that, and NEITHER can be held still while the
        // other moves: a stacked container shows the leaf it has focused, so
        // mapping the sibling hid the parent by focusing the sibling, and
        // putting focus back is what would show it again. Measured, not
        // reasoned — an earlier draft of this leg refocused the parent first
        // to isolate visibility, and the menu came back with the keyboard.
        //
        // Which is a fact about the two bounds rather than about this test.
        // `Layout::focused` is the ACTIVE workspace's focused leaf, so the
        // other way a parent hides — being on another workspace — is under
        // the focus bound too. The drawn check earns its place below, where
        // the parent is focused and shown and the MENU is the thing that is
        // not drawn.
        assert_eq!(scene.grabs_held(), 1);
        assert!(scene.focus_key(key));
        assert_eq!(scene.topmost_grab(width, height), Some(menu));

        // A menu placed clear of its parent is the same answer by the same
        // road: `popup_rect` reaches no abutting rectangle, so it is drawn
        // nowhere and typed into by nobody.
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        assert!(scene.grab_popup(menu));
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 4000, 10))
            .unwrap();
        assert_eq!(scene.topmost_grab(width, height), None);
    }

    /// A menu on a window that is not FOCUSED holds no keyboard, and a menu
    /// that holds it loses it the moment the operator focuses something else.
    ///
    /// This is the escape hatch, and without it a grab is a keystroke sink.
    /// The override beats click-to-focus and `Super+arrow` alike, a grab
    /// suspends focus-follows-mouse, and nothing yet closes a menu on a click
    /// outside — so a background client with any visible tile could take
    /// every key typed until the operator closed its window. Review
    /// demonstrated that against the first draft.
    #[test]
    fn a_menu_on_a_window_that_is_not_focused_holds_no_keyboard() {
        let (mut scene, _frame, width, height, _stride, key, _rect) = popup_output();
        let other = SurfaceKey {
            client: 5,
            object: 30,
        };
        let menu = popup_key(20);
        scene.commit(other, surface(SUBMENU, 40, 40)).unwrap();
        assert_eq!(scene.focused(), Some(other));

        // A background client's menu, on its own visible tile, taking a grab
        // the operator never asked for.
        assert!(scene.grab_popup(menu));
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        assert_eq!(scene.topmost_grab(width, height), None);

        // Focused, and it is in charge — which is the case the protocol is
        // about, a menu on the window being used.
        assert!(scene.focus_key(key));
        assert_eq!(scene.topmost_grab(width, height), Some(menu));

        // And the operator takes the seat back by focusing elsewhere, which
        // is the gesture `Super+arrow` and a click on another tile both make.
        // The grab is still RECORDED: nothing dismissed the menu, and
        // focusing its window again puts it back in charge.
        assert!(scene.focus_key(other));
        assert_eq!(scene.topmost_grab(width, height), None);
        assert_eq!(scene.grabs_held(), 1);
        assert!(scene.focus_key(key));
        assert_eq!(scene.topmost_grab(width, height), Some(menu));
    }

    /// A menu with a rectangle and no PIXELS holds no keyboard either.
    /// `popup_rect` resolves a chain without clipping it, so a rectangle can
    /// be entirely past the output edge and still resolve. Review caught it.
    ///
    /// Two shapes reach that state, which is worth writing down because it
    /// bounds how much the check is worth. A CHAIN does: a TILED leaf is
    /// inset from the output by the gap and a popup must abut its parent, so
    /// a menu hanging off one always keeps a pixel, and it takes a menu at
    /// the edge with a submenu hung off the part of it already outside. A
    /// popup on a FULLSCREEN window does too, which the confirmation pass
    /// pointed out — that leaf is flush with the output on three sides and
    /// with the bar on the fourth, which `on_screen` measures alike, so a
    /// single menu abutting it has nowhere inside to land. The chain is what
    /// this test builds, being the harder of the two to arrive at.
    #[test]
    fn a_menu_with_a_rectangle_and_no_pixels_holds_no_keyboard() {
        let (mut scene, _frame, width, height, _stride, key, rect) = popup_output();
        let menu = popup_key(20);
        let submenu = popup_key(21);
        let reach = i32::try_from(rect.width).unwrap() - 2;
        scene
            .commit_popup(menu, surface(MENU, 100, 10), placed(key, reach, 0, 100))
            .unwrap();
        assert!(scene.grab_popup(submenu));
        scene
            .commit_popup(submenu, surface(SUBMENU, 40, 10), placed(menu, 100, 0, 40))
            .unwrap();
        assert_eq!(
            scene.topmost_grab(width, height),
            None,
            "a submenu drawn nowhere took the keyboard"
        );

        // Pulled back inside the output, the same submenu does hold it, so
        // what is measured is the clipping rather than the chain being
        // refused somewhere along the way.
        scene
            .commit_popup(submenu, surface(SUBMENU, 40, 10), placed(menu, -40, 0, 40))
            .unwrap();
        assert_eq!(scene.topmost_grab(width, height), Some(submenu));
    }

    /// A chain of grabbing menus, and where the pointer is when a press
    /// arrives. Returns the menu, the submenu standing on it, and the scene.
    fn grabbing_chain() -> (Scene, usize, usize, Rect, SurfaceKey, SurfaceKey) {
        let (mut scene, _frame, width, height, _stride, key, rect) = popup_output();
        let menu = popup_key(20);
        let submenu = popup_key(21);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        scene
            .commit_popup(submenu, surface(SUBMENU, 10, 10), placed(menu, 10, 0, 10))
            .unwrap();
        (scene, width, height, rect, menu, submenu)
    }

    /// A press with nothing of the chain under it takes ALL of it, deepest
    /// first — the order the protocol destroys a chain in, so a client that
    /// obeys what it hears never has to destroy a menu before the submenu
    /// standing on it.
    #[test]
    fn a_press_outside_the_menus_takes_the_whole_chain_down() {
        let (mut scene, width, height, rect, menu, submenu) = grabbing_chain();
        assert!(scene.grab_popup(menu));
        assert!(scene.grab_popup(submenu));

        // On the WINDOW and clear of both menus, which is the ordinary way to
        // close one: the operator goes back to what the menu was covering.
        scene.move_pointer(
            i32::try_from(rect.x + 100).unwrap(),
            i32::try_from(rect.y + 50).unwrap(),
            width,
            height,
        );
        assert_eq!(
            scene.grabs_dismissed_by_pointer(width, height),
            vec![submenu, menu]
        );
    }

    /// A press ON a grabbing menu keeps it and takes what stands on it, which
    /// is a submenu closing as the pointer goes back to its parent. The menu
    /// shelters ITSELF, so the press is not outside it.
    #[test]
    fn a_press_on_a_menu_takes_only_what_stands_on_it() {
        let (mut scene, width, height, rect, menu, submenu) = grabbing_chain();
        assert!(scene.grab_popup(menu));
        assert!(scene.grab_popup(submenu));
        scene.move_pointer(
            i32::try_from(rect.x + 6).unwrap(),
            i32::try_from(rect.y + 9).unwrap(),
            width,
            height,
        );
        assert_eq!(
            scene.grabs_dismissed_by_pointer(width, height),
            vec![submenu]
        );
    }

    /// A press on a submenu is not a press outside the menu it hangs off, and
    /// that is the whole of why "outside" is a question about the CHAIN rather
    /// than about one rectangle. A menu whose own submenu took the press would
    /// close as the pointer reached the item that opened it.
    ///
    /// The submenu here holds no grab of its own, which is the ordinary case:
    /// a toolkit takes one grab for the menu and hangs the rest off it.
    #[test]
    fn a_press_on_a_submenu_leaves_the_menu_it_hangs_off_alone() {
        let (mut scene, width, height, rect, menu, _submenu) = grabbing_chain();
        assert!(scene.grab_popup(menu));
        scene.move_pointer(
            i32::try_from(rect.x + 16).unwrap(),
            i32::try_from(rect.y + 9).unwrap(),
            width,
            height,
        );
        assert!(scene.grabs_dismissed_by_pointer(width, height).is_empty());
    }

    /// A menu holding no KEYBOARD is still a menu a press dismisses, and the
    /// two questions are deliberately different. `topmost_grab` asks which
    /// menu the seat answers to and bounds that hard; this asks which menus
    /// the client believes are open, and every one of them ends on a press
    /// elsewhere. Leaving one recorded would leave a grab nothing can reach.
    #[test]
    fn a_menu_the_seat_does_not_answer_to_is_still_dismissed() {
        let (mut scene, width, height, rect, menu, _submenu) = grabbing_chain();
        assert!(scene.grab_popup(menu));
        let elsewhere = SurfaceKey {
            client: 4,
            object: 11,
        };
        // Mapping it FOCUSES it, which is what takes the seat off the menu.
        scene.commit(elsewhere, surface(WINDOW, 40, 40)).unwrap();
        assert_eq!(scene.focused(), Some(elsewhere));
        assert_eq!(scene.topmost_grab(width, height), None, "it holds the seat");

        // The pointer is over the window that took focus, which is outside the
        // menu wherever that menu now is.
        scene.move_pointer(
            i32::try_from(rect.x + 100).unwrap(),
            i32::try_from(rect.y + 50).unwrap(),
            width,
            height,
        );
        assert_eq!(scene.grabs_dismissed_by_pointer(width, height), vec![menu]);
    }

    /// No grab, nothing to dismiss — the shortcut that keeps every press on a
    /// menuless desktop from walking the arrangement.
    #[test]
    fn a_press_with_no_menu_holding_a_grab_dismisses_nothing() {
        let (scene, width, height, _rect, _menu, _submenu) = grabbing_chain();
        assert!(scene.grabs_dismissed_by_pointer(width, height).is_empty());
    }

    /// A popup whose parent is not on screen is not drawn. The parent may be on
    /// another workspace or stacked away behind a sibling, and a menu drawn
    /// over the tile that took its place would belong to a window nobody can
    /// see.
    #[test]
    fn a_popup_whose_parent_is_not_on_screen_is_drawn_nowhere() {
        let (mut scene, mut frame, width, height, stride, key, rect) = popup_output();
        let menu = popup_key(20);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, rect.x + 5, rect.y + 7), MENU);

        // STACKED AWAY is the case worth having, because the parent is still
        // in the arrangement: it has a placement and a rectangle, and only its
        // `visible` says the sibling in front of it is what that space shows.
        // A menu drawn over it would be painted across another window.
        scene.command(Command::SetPresentation(
            crate::layout::Presentation::Stacked,
        ));
        let sibling = SurfaceKey {
            client: 4,
            object: 10,
        };
        scene.commit(sibling, surface(SUBMENU, 40, 40)).unwrap();
        let hidden = scene
            .tiled_placements(width, height)
            .into_iter()
            .fold(None, |found, placement| {
                if placement.key == key {
                    return Some(placement);
                }
                found
            })
            .expect("the parent is still in the arrangement");
        assert!(!hidden.visible, "the parent was not stacked away");
        scene.render(&mut frame, width, height, stride);
        assert_ne!(
            pixel(&frame, stride, hidden.rect.x + 5, hidden.rect.y + 7),
            MENU
        );

        // And with the parent's pixels gone entirely — a workspace switch
        // leaves it in the same state — there is nothing to draw or aim at.
        let (mut scene, mut frame, width, height, stride, key, rect) = popup_output();
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        scene.unmap(key);
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, rect.x + 5, rect.y + 7), BACKGROUND);
        scene.move_pointer(
            i32::try_from(rect.x + 6).unwrap(),
            i32::try_from(rect.y + 9).unwrap(),
            width,
            height,
        );
        assert_eq!(scene.pointer_target(width, height), None);
    }

    /// A menu as a toolkit commits one: an invisible margin all round the part
    /// a person sees, which the window geometry takes back off.
    fn shadowed_menu() -> Surface {
        let side = 18usize;
        let mut image = surface(SUBMENU, side, side);
        for y in 4..14usize {
            for x in 4..14usize {
                let offset = y.saturating_mul(side).saturating_add(x).saturating_mul(4);
                image
                    .linear_bytes_mut()
                    .unwrap()
                    .get_mut(offset..offset.saturating_add(4))
                    .unwrap()
                    .copy_from_slice(&MENU);
            }
        }
        image
    }

    /// What the placement puts at its corner is the WINDOW GEOMETRY's origin,
    /// not the buffer's. A toolkit draws its menu's shadow outside that
    /// rectangle, so a popup that ignored the geometry would anchor the
    /// SHADOW's corner where the client asked the menu to be — the menu itself
    /// offset down and right by the margin, and clipped away at the far edge
    /// by a rectangle the positioner sized for the menu alone.
    #[test]
    fn a_menus_window_geometry_is_what_its_placement_puts_at_the_corner() {
        let (mut scene, mut frame, width, height, stride, key, rect) = popup_output();
        let menu = popup_key(20);
        scene.set_window_geometry(
            menu,
            Some(WindowGeometry {
                x: 4,
                y: 4,
                width: 10,
                height: 10,
            }),
        );
        scene
            .commit_popup(menu, shadowed_menu(), placed(key, 5, 7, 10))
            .unwrap();
        scene.render(&mut frame, width, height, stride);
        // The menu's own top-left corner, at the point the client was told.
        assert_eq!(pixel(&frame, stride, rect.x + 5, rect.y + 7), MENU);
        // And its far corner, nine pixels on: the whole 10x10 is there rather
        // than the seven columns a buffer anchored by its shadow would leave.
        assert_eq!(pixel(&frame, stride, rect.x + 14, rect.y + 16), MENU);
        // The margin is drawn nowhere: it is not part of the window.
        assert_eq!(pixel(&frame, stride, rect.x + 4, rect.y + 6), WINDOW);
        assert_eq!(pixel(&frame, stride, rect.x + 15, rect.y + 17), WINDOW);
        // The pointer agrees with the paint, and reports the menu in the
        // SURFACE's coordinates — the crop's origin added back, so a click on
        // the menu's own corner is (4, 4) to the client and not (0, 0).
        scene.move_pointer(
            i32::try_from(rect.x + 5).unwrap(),
            i32::try_from(rect.y + 7).unwrap(),
            width,
            height,
        );
        assert_eq!(
            scene.pointer_target(width, height),
            Some(SurfacePoint {
                key: menu,
                x: 4,
                y: 4
            })
        );
    }

    /// Stacking is the scene's own order, not the object id's. libwayland
    /// recycles ids — td retires them with `wl_display.delete_id` precisely so
    /// a client may — so a submenu opened after its menu can arrive on a LOWER
    /// id, and one stacked by id would be drawn under the menu it hangs off
    /// and lose every click to it.
    #[test]
    fn a_submenu_is_stacked_over_its_menu_whatever_id_it_got() {
        let (mut scene, mut frame, width, height, stride, key, rect) = popup_output();
        let menu = popup_key(20);
        let submenu = popup_key(19);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        scene
            .commit_popup(submenu, surface(SUBMENU, 4, 4), placed(menu, 0, 0, 4))
            .unwrap();
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, rect.x + 5, rect.y + 7), SUBMENU);
        scene.move_pointer(
            i32::try_from(rect.x + 6).unwrap(),
            i32::try_from(rect.y + 8).unwrap(),
            width,
            height,
        );
        assert_eq!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(submenu)
        );
    }

    /// A menu that repaints keeps its place in the stack. Nothing about a
    /// buffer says the menu was RAISED — and a toolkit recommits one on every
    /// hover, to draw the item under the pointer — so an order taken afresh on
    /// each commit would put the menu over the submenu it opened, which then
    /// vanishes behind it and stops taking clicks.
    #[test]
    fn a_menu_that_repaints_does_not_rise_over_its_own_submenu() {
        let (mut scene, mut frame, width, height, stride, key, rect) = popup_output();
        let menu = popup_key(20);
        let submenu = popup_key(21);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        scene
            .commit_popup(submenu, surface(SUBMENU, 4, 4), placed(menu, 0, 0, 4))
            .unwrap();
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, rect.x + 5, rect.y + 7), SUBMENU);
        scene.move_pointer(
            i32::try_from(rect.x + 6).unwrap(),
            i32::try_from(rect.y + 8).unwrap(),
            width,
            height,
        );
        assert_eq!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(submenu)
        );
    }

    /// A menu that goes takes its submenus and their pixels with it. One left
    /// behind holds the scene's byte ceiling for a rectangle no chain reaches,
    /// and comes back the moment anything remaps its parent.
    #[test]
    fn an_unmapped_menu_takes_its_submenus_and_their_pixels_with_it() {
        let (mut scene, _, _, _, _, key, _) = popup_output();
        let menu = popup_key(20);
        let submenu = popup_key(21);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        scene
            .commit_popup(submenu, surface(SUBMENU, 6, 6), placed(menu, 10, 2, 6))
            .unwrap();
        let held = scene.surface_charge.host_bytes();
        assert!(scene.unmap_popup(menu).0);
        assert_eq!(scene.popup_placement(menu), None);
        assert_eq!(scene.popup_placement(submenu), None);
        assert_eq!(
            scene.surface_charge.host_bytes(),
            held.saturating_sub(10 * 10 * 4 + 6 * 6 * 4)
        );

        // And the same from the other end: a WINDOW that unmaps takes the
        // whole chain hanging off it, not just the menu one level down.
        let (mut scene, _, _, _, _, key, _) = popup_output();
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        scene
            .commit_popup(submenu, surface(SUBMENU, 6, 6), placed(menu, 10, 2, 6))
            .unwrap();
        let held = scene.surface_charge.host_bytes();
        scene.unmap(key);
        assert_eq!(scene.popup_placement(submenu), None);
        assert_eq!(
            scene.surface_charge.host_bytes(),
            held.saturating_sub(10 * 10 * 4 + 6 * 6 * 4 + 240 * 100 * 4)
        );
    }

    /// A menu tall enough to reach into the status bar takes no clicks there.
    /// The bar is painted after the popups, so those pixels are td's own and
    /// a popup answering for them would take clicks over something nothing on
    /// screen says is its. Tiles get that for free — every rect is offset
    /// below the bar — and popups are placed by their client instead.
    #[test]
    fn a_menu_reaching_into_the_bar_takes_no_clicks_there() {
        let (mut scene, _, width, height, _, key, rect) = popup_output();
        let menu = popup_key(20);
        let up = i32::try_from(rect.y).unwrap();
        // From four pixels into the bar down past the tile's own top, so it
        // really does overlap its parent and is not refused as adrift.
        let side = rect.y.saturating_add(10);
        scene
            .commit_popup(
                menu,
                surface(MENU, side, side),
                placed(key, 5, -up.saturating_add(4), side),
            )
            .unwrap();
        scene.move_pointer(
            i32::try_from(rect.x + 6).unwrap(),
            i32::try_from(BAR_HEIGHT - 1).unwrap(),
            width,
            height,
        );
        assert_eq!(scene.pointer_target(width, height), None);
        // One row lower is the menu, so the refusal above is the bar's edge
        // rather than the menu being missing.
        scene.move_pointer(0, 1, width, height);
        assert_eq!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(menu)
        );
    }

    /// The protocol requires a popup to intersect its parent or be adjacent to
    /// it, and td checks it. Without the check a client may drop an
    /// input-taking rectangle anywhere on screen — and since popups are asked
    /// BEFORE the tiles, over another client's window, whose clicks it would
    /// then take.
    #[test]
    fn a_menu_adrift_of_its_parent_is_drawn_nowhere_and_takes_no_clicks() {
        let (mut scene, mut frame, width, height, stride, key, rect) = popup_output();
        let menu = popup_key(20);
        let adrift = popup_key(21);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        // Clear of the menu it names as its parent by thirty pixels.
        scene
            .commit_popup(adrift, surface(SUBMENU, 10, 10), placed(menu, 40, 40, 10))
            .unwrap();
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, rect.x + 46, rect.y + 48), WINDOW);
        scene.move_pointer(
            i32::try_from(rect.x + 46).unwrap(),
            i32::try_from(rect.y + 48).unwrap(),
            width,
            height,
        );
        assert_eq!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(key)
        );
        // Moved back against the menu's edge it is placed as any submenu is,
        // so what the check refuses is the DISTANCE rather than the shape.
        scene
            .commit_popup(adrift, surface(SUBMENU, 10, 10), placed(menu, 10, 0, 10))
            .unwrap();
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, rect.x + 15, rect.y + 7), SUBMENU);
    }

    /// A press on a menu establishes a grab on the menu, and the grab has to
    /// keep resolving to it or `Pointer::reconcile_grab` reads the surface as
    /// gone: it drops the grab and both button sets, and the RELEASE — which
    /// is what a toolkit activates a menu item on — is never delivered.
    #[test]
    fn a_grab_on_a_menu_resolves_to_the_menu_rather_than_reporting_it_gone() {
        let (mut scene, _, width, height, _, key, rect) = popup_output();
        let menu = popup_key(20);
        scene
            .commit_popup(menu, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        scene.move_pointer(
            i32::try_from(rect.x + 6).unwrap(),
            i32::try_from(rect.y + 9).unwrap(),
            width,
            height,
        );
        assert_eq!(
            scene.pointer_target_for(menu, width, height),
            Some(SurfacePoint {
                key: menu,
                x: 1,
                y: 2
            })
        );
        // And it keeps resolving with the pointer OUTSIDE the menu, which is
        // what a drag down a menu and off it is: a grab follows the pointer
        // wherever it goes.
        scene.move_pointer(54, 51, width, height);
        assert_eq!(
            scene.pointer_target_for(menu, width, height),
            Some(SurfacePoint {
                key: menu,
                x: 55,
                y: 53
            })
        );
    }

    /// The pointer over a menu is over the WINDOW that opened it. Focus
    /// follows the mouse, so answering the tile the menu happens to overhang
    /// would deactivate the window that owns the menu — and a toolkit told its
    /// window was deactivated closes the menu, so it would shut as the pointer
    /// moved onto it.
    #[test]
    fn hovering_a_menu_is_hovering_the_window_that_opened_it() {
        let (mut scene, _, width, height, _, key, _) = popup_output();
        let neighbour = SurfaceKey {
            client: 4,
            object: 10,
        };
        scene.commit(neighbour, surface(SUBMENU, 40, 40)).unwrap();
        let placements = scene.tiled_placements(width, height);
        let rect_of = |wanted: SurfaceKey| {
            placements
                .iter()
                .fold(None, |found, placement| {
                    if placement.key == wanted {
                        return Some(placement.rect);
                    }
                    found
                })
                .unwrap()
        };
        let mine = rect_of(key);
        let theirs = rect_of(neighbour);
        // Wide enough to reach out of its own tile and into the neighbour's,
        // which is what a menu bigger than a small window does.
        let over = theirs.x.saturating_sub(mine.x).saturating_add(20);
        let menu = popup_key(20);
        scene
            .commit_popup(menu, surface(MENU, over, 20), placed(key, 0, 0, over))
            .unwrap();
        scene.move_pointer(
            i32::try_from(theirs.x + 10).unwrap(),
            i32::try_from(mine.y + 5).unwrap(),
            width,
            height,
        );
        // The pointer is over the neighbour's TILE and over the menu.
        assert_eq!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(menu)
        );
        assert_eq!(scene.hover_focus_at_pointer(width, height), Some(key));
    }

    /// A chain deeper than the bound is drawn nowhere rather than walked
    /// forever. The protocol cannot build the cycle below: DESIGN.md §3's six
    /// legs pin each popup parent edge to the role object already there when
    /// it was made, and the server's
    /// `a_recreated_popup_role_object_cannot_close_a_cycle` drives the
    /// closest shape. These placements go through `commit_popup` directly,
    /// below the protocol, because that is the only way to hand the renderer
    /// one. The bound is defence in depth for an argument spanning two modules.
    #[test]
    fn a_chain_of_menus_past_the_bound_is_drawn_nowhere() {
        let (mut scene, _, width, height, _, key, rect) = popup_output();
        let mut parent = key;
        for step in 0..40u32 {
            let popup = popup_key(100u32.saturating_add(step));
            scene
                .commit_popup(popup, surface(MENU, 10, 10), placed(parent, 0, 0, 10))
                .unwrap();
            parent = popup;
        }
        // The last one is forty deep, past the bound, so nothing places it.
        scene.move_pointer(
            i32::try_from(rect.x + 2).unwrap(),
            i32::try_from(rect.y + 2).unwrap(),
            width,
            height,
        );
        assert_eq!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(popup_key(131))
        );

        // A CYCLE terminates too, and by the same bound.
        let (mut scene, mut frame, width, height, stride, key, rect) = popup_output();
        let first = popup_key(20);
        let second = popup_key(21);
        scene
            .commit_popup(first, surface(MENU, 10, 10), placed(key, 5, 7, 10))
            .unwrap();
        scene
            .commit_popup(second, surface(SUBMENU, 10, 10), placed(first, 0, 0, 10))
            .unwrap();
        scene
            .commit_popup(first, surface(MENU, 10, 10), placed(second, 0, 0, 10))
            .unwrap();
        scene.render(&mut frame, width, height, stride);
        assert_eq!(pixel(&frame, stride, rect.x + 5, rect.y + 7), WINDOW);
        scene.move_pointer(
            i32::try_from(rect.x + 6).unwrap(),
            i32::try_from(rect.y + 8).unwrap(),
            width,
            height,
        );
        assert_eq!(
            scene.pointer_target(width, height).map(|point| point.key),
            Some(key)
        );
    }

    #[test]
    fn argb_channels_are_premultiplied_before_they_reach_the_compositor() {
        let mut frame = vec![100, 100, 100, 0];
        blend_pixel(&mut frame, 1, 1, 4, 0, 0, [50, 25, 0, 128]);
        assert_eq!(frame, [99, 74, 49, 0]);
    }
    /// The menu's `H` row is root's last `9f` answer as the screen opens,
    /// kept for that lifetime; the next opening reads it again. The lock
    /// surface's lifetime shows no menu.
    #[test]
    fn the_menu_opens_with_the_hostname_intake_root_last_described() {
        use crate::attention::Notice;
        use crate::authority::{HostnameIntake, Hostnames};
        let mut scene = Scene::new();
        scene.set_attention(true);
        assert_eq!(scene.attention_shown(), Some(Notice::default()));
        scene.set_attention(false);
        let hostnames = Hostnames::default();
        scene.set_hostnames(hostnames.clone());
        hostnames.answer(&[0x9f, 1, 2]).unwrap();
        scene.set_attention(true);
        let waiting = Notice::Menu(HostnameIntake::decode(&[0x9f, 1, 2]).unwrap());
        assert_eq!(scene.attention_shown(), Some(waiting));
        hostnames.answer(&[0x9f, 0, 3]).unwrap();
        assert_eq!(scene.attention_shown(), Some(waiting));
        scene.set_attention(false);
        scene.set_attention(true);
        assert_eq!(
            scene.attention_shown(),
            Some(Notice::Menu(HostnameIntake::decode(&[0x9f, 0, 3]).unwrap()))
        );
        scene.set_attention(false);
        scene.lock();
        scene.set_attention(true);
        assert_eq!(scene.attention_shown(), Some(Notice::Pending));
    }

    #[test]
    fn trusted_pixels_are_display_only_and_cover_the_whole_scene() {
        let mut scene = Scene::new();
        scene
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([8, 9, 10, 0], 100, 100),
            )
            .unwrap();
        let mut ordinary = vec![0; 320 * 200 * 4];
        scene.render(&mut ordinary, 320, 200, 320 * 4);
        scene.set_attention(true);
        let mut capture = vec![0; ordinary.len()];
        scene.render(&mut capture, 320, 200, 320 * 4);
        assert_eq!(capture, ordinary);
        let mut display = vec![0xff; ordinary.len()];
        scene
            .render_display(&mut display, 320, 200, 320 * 4)
            .unwrap();
        assert_ne!(display, ordinary);
        assert_eq!(&display[..4], &[0x28, 0x20, 0x18, 0]);
        assert_eq!(&display[display.len() - 4..], &[0x28, 0x20, 0x18, 0]);
    }

    /// A login prompt is replaced only by its step's one legal successor,
    /// under consent's shape check; anything else consumes the slot.
    #[test]
    fn a_login_prompt_admits_only_its_successor() {
        use crate::authority::consent::{LoginStep, Operation, Request};
        let step = |step| {
            Request::new(
                [7; 32],
                1000,
                Operation::LoginUnlock {
                    account: 1000,
                    before: 2,
                    after: 2,
                    step,
                },
            )
            .unwrap()
        };
        let unlock = step(LoginStep::Unlock {
            key: [1; 4],
            retries: 8,
        });
        for (next, admitted) in [
            (unlock.clone(), true),
            (
                step(LoginStep::Unlock {
                    key: [1; 4],
                    retries: 0,
                }),
                false,
            ),
            (step(LoginStep::Identify), false),
        ] {
            let mut scene = Scene::new();
            scene.set_attention(true);
            scene
                .prepare_attention_request_with_time(
                    &crate::allocation::Alloc::UNLIMITED,
                    step(LoginStep::Identify),
                    800,
                    600,
                    3200,
                    Some(120),
                )
                .unwrap();
            assert_eq!(
                scene
                    .prepare_attention_request_with_time(
                        &crate::allocation::Alloc::UNLIMITED,
                        next,
                        800,
                        600,
                        3200,
                        Some(119)
                    )
                    .is_ok(),
                admitted
            );
            // The unlock step is the operation's last: nothing follows it,
            // and a refused successor leaves no predecessor to retry.
            assert!(scene
                .prepare_attention_request_with_time(
                    &crate::allocation::Alloc::UNLIMITED,
                    unlock.clone(),
                    800,
                    600,
                    3200,
                    Some(118)
                )
                .is_err());
        }
    }

    /// A removal's choose step is replaced only by its proof's first step
    /// carrying a chosen position, under tag 20's rule.
    #[test]
    fn a_protector_prompt_admits_only_its_successor() {
        use crate::authority::consent::{
            DiskRole, DiskToken, LoginStep, Operation, Proof, Removal, Request, UpgradeShape,
        };
        let step = |chosen, step| {
            Request::new(
                [7; 32],
                1000,
                Operation::ProtectorRemove {
                    account: 1000,
                    proof: Proof::DiskKey,
                    removal: Removal {
                        shape: UpgradeShape::Fido2,
                        marker: true,
                        tpm_pin: false,
                        tokens: vec![
                            DiskToken {
                                role: DiskRole::Primary,
                                key: [1; 4],
                            },
                            DiskToken {
                                role: DiskRole::Primary,
                                key: [2; 4],
                            },
                        ],
                        chosen,
                    },
                    step,
                },
            )
            .unwrap()
        };
        let authorize = LoginStep::DiskAuthorize {
            key: [2; 4],
            retries: 8,
        };
        for (next, admitted) in [
            (step(1, LoginStep::DiskIdentify), true),
            (step(1, authorize), false),
            (step(0, LoginStep::Choose), false),
        ] {
            let mut scene = Scene::new();
            scene.set_attention(true);
            scene
                .prepare_attention_request_with_time(
                    &crate::allocation::Alloc::UNLIMITED,
                    step(0, LoginStep::Choose),
                    1280,
                    800,
                    5120,
                    Some(360),
                )
                .unwrap();
            assert_eq!(
                scene
                    .prepare_attention_request_with_time(
                        &crate::allocation::Alloc::UNLIMITED,
                        next,
                        1280,
                        800,
                        5120,
                        Some(359)
                    )
                    .is_ok(),
                admitted
            );
        }
    }

    /// Tag 21's keyed identify step is replaced only by its authorize step,
    /// and an addition's connect step only by its create step.
    #[test]
    fn a_recovery_removal_and_an_addition_admit_only_their_successors() {
        use crate::authority::consent::{DiskRole, LoginStep, Operation, Proof, Request};
        let authorize = LoginStep::DiskAuthorize {
            key: [2; 4],
            retries: 8,
        };
        let recovery = |step: LoginStep| {
            Request::new(
                [7; 32],
                1000,
                Operation::RecoveryRemove {
                    account: 1000,
                    step,
                },
            )
            .unwrap()
        };
        let add = |step| {
            Request::new(
                [7; 32],
                1000,
                Operation::ProtectorAdd {
                    account: 1000,
                    proof: Proof::RecoveryKey,
                    role: DiskRole::Recovery,
                    step,
                },
            )
            .unwrap()
        };
        let prove = LoginStep::Prove {
            key: [9; 4],
            retries: 8,
        };
        for (first, next, admitted) in [
            (recovery(LoginStep::DiskIdentify), recovery(authorize), true),
            (
                recovery(LoginStep::DiskIdentify),
                recovery(LoginStep::DiskIdentify),
                false,
            ),
            (
                add(LoginStep::Connect),
                add(LoginStep::Create { retries: 8 }),
                true,
            ),
            (add(LoginStep::Connect), add(prove), false),
        ] {
            let mut scene = Scene::new();
            scene.set_attention(true);
            scene
                .prepare_attention_request_with_time(
                    &crate::allocation::Alloc::UNLIMITED,
                    first,
                    1280,
                    800,
                    5120,
                    Some(360),
                )
                .unwrap();
            assert_eq!(
                scene
                    .prepare_attention_request_with_time(
                        &crate::allocation::Alloc::UNLIMITED,
                        next,
                        1280,
                        800,
                        5120,
                        Some(359)
                    )
                    .is_ok(),
                admitted
            );
        }
    }

    /// An upgrade's review is replaced only by its first key's connect step,
    /// and each key step by its successor, under tag 17's rule.
    #[test]
    fn an_upgrade_prompt_admits_only_its_successor() {
        use crate::authority::consent::{LoginStep, Operation, Request, UpgradeShape, UpgradeStep};
        let step = |step| {
            Request::new(
                [7; 32],
                1000,
                Operation::Upgrade {
                    account: 1000,
                    shape: UpgradeShape::Tpm,
                    count: 1,
                    current: "ab".repeat(32),
                    step,
                },
            )
            .unwrap()
        };
        let key = |step| UpgradeStep::Key { key: 1, step };
        let connect = step(key(LoginStep::Connect));
        for (next, admitted) in [
            (connect.clone(), true),
            (step(key(LoginStep::Create { retries: 8 })), false),
            (step(UpgradeStep::Review), false),
        ] {
            let mut scene = Scene::new();
            scene.set_attention(true);
            scene
                .prepare_attention_request_with_time(
                    &crate::allocation::Alloc::UNLIMITED,
                    step(UpgradeStep::Review),
                    1280,
                    800,
                    5120,
                    Some(360),
                )
                .unwrap();
            assert_eq!(
                scene
                    .prepare_attention_request_with_time(
                        &crate::allocation::Alloc::UNLIMITED,
                        next,
                        1280,
                        800,
                        5120,
                        Some(359)
                    )
                    .is_ok(),
                admitted
            );
        }
        let mut scene = Scene::new();
        scene.set_attention(true);
        scene
            .prepare_attention_request_with_time(
                &crate::allocation::Alloc::UNLIMITED,
                connect,
                1280,
                800,
                5120,
                Some(300),
            )
            .unwrap();
        assert!(scene
            .prepare_attention_request_with_time(
                &crate::allocation::Alloc::UNLIMITED,
                step(key(LoginStep::Create { retries: 8 })),
                1280,
                800,
                5120,
                Some(299),
            )
            .is_ok());
    }

    /// A deterministic xorshift, so a failing case replays.
    struct Noise(u64);

    impl Noise {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: usize) -> usize {
            usize::try_from(self.next() % u64::try_from(bound.max(1)).unwrap()).unwrap()
        }

        fn signed(&mut self, span: usize) -> i64 {
            i64::try_from(self.below(span.saturating_mul(2))).unwrap()
                - i64::try_from(span).unwrap()
        }

        /// A row pitch: usually padded by whole pixels, sometimes by a
        /// stray byte, sometimes shorter than the row so rows overlap.
        fn stride(&mut self, width: usize) -> usize {
            match self.below(6) {
                0 => self.below(width * 4),
                1 => width * 4 + 1 + self.below(3),
                _ => width * 4 + 4 * self.below(3),
            }
        }

        /// A placement near the output, or now and then at an extreme.
        fn origin(&mut self) -> i64 {
            match self.below(16) {
                0 => [i64::MIN, i64::MAX, -(1 << 40), 1 << 40][self.below(4)],
                _ => self.signed(40),
            }
        }

        fn bytes(&mut self, length: usize) -> Vec<u8> {
            (0..length).map(|_| self.next() as u8).collect()
        }
    }

    /// The surface draw one pixel at a time through `put_pixel` and
    /// `blend_pixel`: the reference the row paths must equal.
    fn draw_surface_per_pixel(
        frame: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
        at: ImageRect,
        surface: &Surface,
        from: Crop,
    ) {
        let (x, y) = (at.x, at.y);
        let draw_width = from.width.min(at.width);
        let draw_height = from.height.min(at.height);
        let Some((source_x_start, visible_columns)) = visible_span(x, draw_width, width) else {
            return;
        };
        let Some((source_y_start, visible_rows)) = visible_span(y, draw_height, height) else {
            return;
        };
        let pixels = surface.linear_bytes().unwrap();
        for (source_y, row) in pixels
            .chunks_exact(surface.width() * 4)
            .take(surface.height())
            .skip(from.y)
            .enumerate()
            .skip(source_y_start)
            .take(visible_rows)
        {
            let target_y = y.saturating_add(i64::try_from(source_y).unwrap());
            for (source_x, pixel) in row
                .as_chunks::<4>()
                .0
                .iter()
                .skip(from.x)
                .enumerate()
                .skip(source_x_start)
                .take(visible_columns)
            {
                let target_x = x.saturating_add(i64::try_from(source_x).unwrap());
                let [blue, green, red, alpha] = *pixel;
                if surface.pixel_is_opaque(alpha) {
                    put_pixel(
                        frame,
                        width,
                        height,
                        stride,
                        target_x,
                        target_y,
                        [blue, green, red, 0],
                    );
                } else {
                    blend_pixel(frame, width, height, stride, target_x, target_y, *pixel);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_rect_per_pixel(
        frame: &mut [u8],
        width: usize,
        height: usize,
        stride: usize,
        x: i64,
        y: i64,
        rect_width: usize,
        rect_height: usize,
        color: [u8; 4],
    ) {
        let Some((source_x, columns)) = visible_span(x, rect_width, width) else {
            return;
        };
        let Some((source_y, rows)) = visible_span(y, rect_height, height) else {
            return;
        };
        let start_x = x.saturating_add(i64::try_from(source_x).unwrap());
        let start_y = y.saturating_add(i64::try_from(source_y).unwrap());
        for row in 0..rows {
            for column in 0..columns {
                put_pixel(
                    frame,
                    width,
                    height,
                    stride,
                    start_x.saturating_add(i64::try_from(column).unwrap()),
                    start_y.saturating_add(i64::try_from(row).unwrap()),
                    color,
                );
            }
        }
    }

    /// Surface pixels whose alpha is all opaque, all translucent, or
    /// mixed by row and by pixel, so every row path is taken.
    fn noisy_surface(noise: &mut Noise, format: u32) -> Surface {
        let width = 1 + noise.below(24);
        let height = 1 + noise.below(24);
        let mut pixels = noise.bytes(width * height * 4);
        let style = noise.below(4);
        for (index, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let row = index / width;
            pixel[3] = match style {
                0 => u8::MAX,
                1 => pixel[3],
                2 if row.is_multiple_of(2) => u8::MAX,
                _ => [0, 1, 0x80, 0xfe, u8::MAX][noise.below(5)],
            };
            // Premultiplied, as a client must send it; an XRGB pixel's
            // fourth byte is noise either way.
            if format == SHM_ARGB8888 {
                let alpha = pixel[3];
                for channel in &mut pixel[..3] {
                    *channel = (*channel).min(alpha);
                }
            }
        }
        Surface::from_shm_pixels(width, height, pixels, format).unwrap()
    }

    #[test]
    fn packed_rows_clear_only_opaque_alpha_bytes_and_blend_the_tail() {
        for pixels in 0..=13 {
            for translucent in 0..=pixels {
                let mut source = vec![0x77; 1 + 4 * pixels];
                for (i, p) in source[1..].as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    *p = [i as u8, 13, 17, if i == translucent { 85 } else { 255 }];
                }
                for opacity in [Opacity::Opaque, Opacity::Alpha] {
                    let mut frame = vec![30; 4 * pixels + 5];
                    let mut expected = frame.clone();
                    let row = &mut expected[3..3 + 4 * pixels];
                    for (i, p) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        *p = if i == translucent && opacity == Opacity::Alpha {
                            [i as u8 + 20, 33, 37, 30]
                        } else {
                            [i as u8, 13, 17, 0]
                        };
                    }
                    composite_row(&mut frame[3..3 + 4 * pixels], &source[1..], opacity);
                    assert_eq!(frame, expected, "{pixels}, {translucent}, {opacity:?}");
                }
            }
        }
    }

    #[test]
    fn mixed_groups_and_tail_saturate_even_for_nonpremultiplied_input() {
        for alpha in 0..=u8::MAX {
            let mut source = [[7, 11, 13, 255]; 13];
            for i in [0, 3, 9, 12] {
                source[i] = [255, 10, 0, alpha];
            }
            let mut frame = [[211, 129, 255, 73]; 13];
            composite_row(
                frame.as_flattened_mut(),
                source.as_flattened(),
                Opacity::Alpha,
            );
            for (pixel, [b, g, r, a]) in frame.into_iter().zip(source) {
                let blend = |dst: u16, src: u8| {
                    (u16::from(src) + dst * u16::from(255 - a) / 255).min(255) as u8
                };
                assert_eq!(
                    pixel,
                    [
                        blend(211, b),
                        blend(129, g),
                        blend(255, r),
                        if a == 255 { 0 } else { 73 }
                    ]
                );
            }
        }
    }

    #[test]
    fn gpu_row_fallback_preserves_crops_blends_and_short_tails() {
        let mut noise = Noise(0x5ab0_3aa7_6bfe_d421);
        let pixels = noise.bytes(4 * 4133);
        let mut scratch = [0; 8192];
        for width in [0, 1, 1916, 2047, 2048, 2049, 4130] {
            for opacity in [Opacity::Opaque, Opacity::Alpha] {
                let mut expected = noise.bytes(pixels.len());
                let mut actual = expected.clone();
                let source = &pixels[4..4 + width * 4];
                composite_row(&mut expected[8..], source, opacity);
                composite_gpu_row(&mut actual[8..], source, opacity, &mut scratch);
                assert_eq!(actual, expected, "{width}, {opacity:?}");
            }
        }
    }

    #[test]
    fn packed_rows_stop_at_the_shorter_slice() {
        for (dst_len, src_len) in [(20, 32), (32, 20), (0, 32), (32, 0)] {
            for opacity in [Opacity::Opaque, Opacity::Alpha] {
                let mut frame = [30; 36];
                let mut expected = frame;
                for pixel in expected[..dst_len.min(src_len)].as_chunks_mut::<4>().0 {
                    *pixel = [255, 255, 255, 0];
                }
                composite_row(&mut frame[..dst_len], &[255; 32][..src_len], opacity);
                assert_eq!(frame, expected, "{dst_len}, {src_len}, {opacity:?}");
            }
        }
    }

    #[test]
    fn row_compositing_draws_exactly_what_the_per_pixel_path_draws() {
        let mut noise = Noise(0x9e37_79b9_7f4a_7c15);
        for case in 0..4000 {
            let format = if noise.below(2) == 0 {
                SHM_XRGB8888
            } else {
                SHM_ARGB8888
            };
            let surface = noisy_surface(&mut noise, format);
            let width = 1 + noise.below(32);
            let height = 1 + noise.below(32);
            let stride = noise.stride(width);
            // Sometimes short, so the last rows take the per-pixel fallback.
            let length = if noise.below(8) == 0 {
                noise.below(stride * height)
            } else {
                stride * height
            };
            // Crops inside the surface, as `crop_of` makes them, and
            // sometimes past it, which the draw must still clip.
            let crop_x = noise.below(surface.width() + 2);
            let crop_y = noise.below(surface.height() + 2);
            let from = Crop {
                x: crop_x,
                y: crop_y,
                width: noise.below(surface.width() + 4),
                height: noise.below(surface.height() + 4),
            };
            let at = ImageRect {
                x: noise.origin(),
                y: noise.origin(),
                width: noise.below(48),
                height: noise.below(48),
            };
            let before = noise.bytes(length);
            let mut fast = before.clone();
            let mut slow = before;
            draw_surface(&mut fast, width, height, stride, at, &surface, from);
            draw_surface_per_pixel(&mut slow, width, height, stride, at, &surface, from);
            assert_eq!(
                fast, slow,
                "case {case}: {at:?} {from:?} {width}x{height}/{stride}"
            );
        }
    }

    #[test]
    fn wide_fills_stop_at_the_clip_and_preserve_every_color_byte() {
        let color = [0x21, 0x43, 0x65, 0x87];
        for width in 60..=96 {
            let mut actual = [0xaa; 401];
            let mut expected = actual;
            let end = 3 + width * 4;
            fill_pixels(actual[3..end].as_chunks_mut::<4>().0, color);
            for (i, byte) in expected[3..end].iter_mut().enumerate() {
                *byte = color[i % 4];
            }
            assert_eq!(actual, expected, "width {width}");
        }
    }

    #[test]
    fn row_fills_paint_exactly_what_the_per_pixel_path_paints() {
        let mut noise = Noise(0x2545_f491_4f6c_dd1d);
        for case in 0..4000 {
            let width = 1 + noise.below(128);
            let height = 1 + noise.below(32);
            let stride = noise.stride(width);
            let length = if noise.below(8) == 0 {
                noise.below(stride * height)
            } else {
                stride * height
            };
            let (x, y) = (noise.origin(), noise.origin());
            let (rect_width, rect_height) = (noise.below(144), noise.below(48));
            let color = [
                noise.next() as u8,
                noise.next() as u8,
                noise.next() as u8,
                0,
            ];
            let before = noise.bytes(length);
            let mut fast = before.clone();
            let mut slow = before;
            fill_rect(
                &mut fast,
                width,
                height,
                stride,
                x,
                y,
                rect_width,
                rect_height,
                color,
            );
            fill_rect_per_pixel(
                &mut slow,
                width,
                height,
                stride,
                x,
                y,
                rect_width,
                rect_height,
                color,
            );
            assert_eq!(
                fast, slow,
                "case {case}: {x},{y} {rect_width}x{rect_height}"
            );
        }
    }

    /// A full render owes nothing to what the frame held before: over two
    /// frames of different noise its visible bytes must agree. A pixel the
    /// background skipped and no opaque layer then overwrote whole keeps
    /// noise, so it differs. Answers how many areas the skip covered.
    fn assert_render_ignores_prior_bytes(
        scene: &Scene,
        width: usize,
        height: usize,
        noise: &mut Noise,
    ) -> usize {
        let stride = width * 4 + 4 * noise.below(3);
        let mut keys = vec![None];
        keys.extend(scene.surfaces.keys().copied().map(Some));
        let mut covered = 0;
        for omitted in keys {
            for furniture in [Furniture::Drawn, Furniture::Omitted] {
                let mut first = noise.bytes(stride * height);
                let mut second = noise.bytes(stride * height);
                for frame in [&mut first, &mut second] {
                    scene.paint_scene(frame, width, height, stride, omitted, furniture);
                }
                for (row, (a, b)) in first
                    .chunks_exact(stride)
                    .zip(second.chunks_exact(stride))
                    .enumerate()
                {
                    assert!(
                        a[..width * 4] == b[..width * 4],
                        "{width}x{height}/{stride} row {row} omitting {omitted:?}"
                    );
                }
            }
            let placements = scene.tiled_placements(width, height);
            covered += scene
                .covered_areas(&placements, scene.portal_modal(), omitted, width, height)
                .count;
        }
        covered
    }

    #[test]
    fn covered_areas_are_skipped_and_everything_else_is_filled() {
        let mut noise = Noise(0x3c6e_f372_fe94_f82b);
        for case in 0..2000 {
            let mut covered = Covered::default();
            let width = 1 + noise.below(128);
            for _ in 0..noise.below(COVERED + 4) {
                covered.add(Rect {
                    x: noise.below(144),
                    y: noise.below(8),
                    width: noise.below(24),
                    height: noise.below(8),
                });
            }
            assert!(covered.count <= COVERED);
            let y = noise.below(8);
            let before = noise.bytes(width * 4);
            let mut row = before.clone();
            covered.fill_uncovered(&mut row, y, 0..width, BACKGROUND);
            let areas = &covered.areas[..covered.count];
            for (x, (pixel, was)) in row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(before.as_chunks::<4>().0)
                .enumerate()
            {
                let inside = areas.iter().any(|area| contains(*area, x, y));
                let expected = if inside { *was } else { BACKGROUND };
                assert_eq!(*pixel, expected, "case {case} column {x} row {y}");
            }
        }
    }

    #[test]
    fn the_background_is_skipped_only_where_an_opaque_layer_overwrites_it() {
        let mut noise = Noise(0x6a09_e667_f3bc_c909);
        let key = |object| SurfaceKey { client: 1, object };
        let mut covered = 0;
        for case in 0..60 {
            let (width, height) = (
                64 + noise.below(96),
                least_output_height(40) + noise.below(64),
            );
            let mut scene = Scene::new();
            // Now and then more opaque layers than `COVERED` remembers.
            let windows = 1 + noise.below(if case % 5 == 0 { 10 } else { 3 });
            for object in 1..=windows {
                let format = if noise.below(3) == 0 {
                    SHM_ARGB8888
                } else {
                    SHM_XRGB8888
                };
                let (w, h) = (8 + noise.below(120), 8 + noise.below(120));
                let mut pixels = noise.bytes(w * h * 4);
                if format == SHM_ARGB8888 {
                    for pixel in pixels.as_chunks_mut::<4>().0 {
                        pixel[3] = if noise.below(2) == 0 {
                            u8::MAX
                        } else {
                            pixel[3]
                        };
                        let alpha = pixel[3];
                        for channel in &mut pixel[..3] {
                            *channel = (*channel).min(alpha);
                        }
                    }
                }
                let object = u32::try_from(object).unwrap();
                scene
                    .commit(
                        key(object),
                        Surface::from_shm_pixels(w, h, pixels, format).unwrap(),
                    )
                    .unwrap();
                if noise.below(2) == 0 {
                    scene.set_window_geometry(
                        key(object),
                        Some(WindowGeometry {
                            x: i32::try_from(noise.below(8)).unwrap(),
                            y: i32::try_from(noise.below(8)).unwrap(),
                            width: i32::try_from(1 + noise.below(w)).unwrap(),
                            height: i32::try_from(1 + noise.below(h)).unwrap(),
                        }),
                    );
                }
                // A translucent subsurface above or below, and an opaque one.
                if noise.below(2) == 0 {
                    let (below, above) = (key(object + 100), key(object + 200));
                    let child = |noise: &mut Noise, format| {
                        let (w, h) = (1 + noise.below(30), 1 + noise.below(30));
                        let mut pixels = noise.bytes(w * h * 4);
                        for pixel in pixels.as_chunks_mut::<4>().0 {
                            let alpha = pixel[3];
                            for channel in &mut pixel[..3] {
                                *channel = (*channel).min(alpha);
                            }
                        }
                        Surface::from_shm_pixels(w, h, pixels, format).unwrap()
                    };
                    scene
                        .commit_subsurface(below, child(&mut noise, SHM_ARGB8888))
                        .unwrap();
                    scene
                        .commit_subsurface(above, child(&mut noise, SHM_XRGB8888))
                        .unwrap();
                    let offset = |noise: &mut Noise| i32::try_from(noise.signed(12)).unwrap();
                    scene.associate_subsurface(
                        below,
                        key(object),
                        offset(&mut noise),
                        offset(&mut noise),
                    );
                    scene.associate_subsurface(
                        above,
                        key(object),
                        offset(&mut noise),
                        offset(&mut noise),
                    );
                    let stack = if case % 2 == 0 {
                        vec![Some(below), None, Some(above)]
                    } else {
                        vec![Some(above), None, Some(below)]
                    };
                    scene.stack_subsurfaces(key(object), stack);
                }
            }
            // An opaque menu over the first window.
            if noise.below(2) == 0 {
                let (w, h) = (1 + noise.below(40), 1 + noise.below(40));
                let menu =
                    Surface::from_shm_pixels(w, h, noise.bytes(w * h * 4), SHM_XRGB8888).unwrap();
                let placement = PopupPlacement {
                    parent: key(1),
                    x: i32::try_from(noise.signed(20)).unwrap(),
                    y: i32::try_from(noise.signed(20)).unwrap(),
                    width: i32::try_from(w).unwrap(),
                    height: i32::try_from(h).unwrap(),
                };
                scene.commit_popup(key(400), menu, placement).unwrap();
            }
            covered += assert_render_ignores_prior_bytes(&scene, width, height, &mut noise);
        }
        assert!(covered > 0, "no case skipped any background");
    }

    fn noisy_pixels(noise: &mut Noise, width: usize, height: usize, format: u32) -> Vec<u8> {
        let mut pixels = noise.bytes(width * height * 4);
        if format == SHM_ARGB8888 {
            for pixel in pixels.as_chunks_mut::<4>().0 {
                if noise.below(2) == 0 {
                    pixel[3] = u8::MAX;
                }
                let alpha = pixel[3];
                for channel in &mut pixel[..3] {
                    *channel = (*channel).min(alpha);
                }
            }
        }
        pixels
    }

    /// A scene of tiles, cropped windows, translucent and opaque
    /// subsurfaces, a menu (sometimes over the bar) and a drawn pointer,
    /// sometimes a client's translucent cursor.
    fn noisy_scene(noise: &mut Noise, width: usize, height: usize) -> Scene {
        let key = |object| SurfaceKey { client: 1, object };
        let mut scene = Scene::new();
        for object in 1..=1 + noise.below(3) {
            let object = u32::try_from(object).unwrap();
            let format = [SHM_XRGB8888, SHM_ARGB8888][noise.below(2)];
            let (w, h) = (8 + noise.below(120), 8 + noise.below(120));
            let pixels = noisy_pixels(noise, w, h, format);
            scene
                .commit(
                    key(object),
                    Surface::from_shm_pixels(w, h, pixels, format).unwrap(),
                )
                .unwrap();
            if noise.below(2) == 0 {
                scene.set_window_geometry(
                    key(object),
                    Some(WindowGeometry {
                        x: i32::try_from(noise.below(8)).unwrap(),
                        y: i32::try_from(noise.below(8)).unwrap(),
                        width: i32::try_from(1 + noise.below(w)).unwrap(),
                        height: i32::try_from(1 + noise.below(h)).unwrap(),
                    }),
                );
            }
            if noise.below(2) == 0 {
                let mut stack = vec![None];
                for (child, format) in [(100, SHM_ARGB8888), (200, SHM_XRGB8888)] {
                    let child = key(object + child);
                    let (w, h) = (1 + noise.below(30), 1 + noise.below(30));
                    let pixels = noisy_pixels(noise, w, h, format);
                    scene
                        .commit_subsurface(
                            child,
                            Surface::from_shm_pixels(w, h, pixels, format).unwrap(),
                        )
                        .unwrap();
                    let offset = |noise: &mut Noise| i32::try_from(noise.signed(12)).unwrap();
                    scene.associate_subsurface(child, key(object), offset(noise), offset(noise));
                    if noise.below(2) == 0 {
                        stack.insert(0, Some(child));
                    } else {
                        stack.push(Some(child));
                    }
                }
                scene.stack_subsurfaces(key(object), stack);
            }
        }
        if noise.below(2) == 0 {
            let (w, h) = (1 + noise.below(40), 1 + noise.below(40));
            let format = [SHM_XRGB8888, SHM_ARGB8888][noise.below(2)];
            let menu =
                Surface::from_shm_pixels(w, h, noisy_pixels(noise, w, h, format), format).unwrap();
            let placement = PopupPlacement {
                parent: key(1),
                x: i32::try_from(noise.signed(30)).unwrap(),
                y: i32::try_from(noise.signed(30)).unwrap(),
                width: i32::try_from(w).unwrap(),
                height: i32::try_from(h).unwrap(),
            };
            scene.commit_popup(key(400), menu, placement).unwrap();
        }
        if noise.below(2) == 0 {
            let (w, h) = (1 + noise.below(16), 1 + noise.below(16));
            let image = Surface::from_shm_pixels(
                w,
                h,
                noisy_pixels(noise, w, h, SHM_ARGB8888),
                SHM_ARGB8888,
            )
            .unwrap();
            scene.commit_cursor(key(900), image);
            scene.set_cursor(
                1,
                Some(CursorRequest {
                    surface: 900,
                    hotspot_x: i32::try_from(noise.signed(8)).unwrap(),
                    hotspot_y: i32::try_from(noise.signed(8)).unwrap(),
                }),
            );
        }
        // Stacked and tabbed runs, whose bands and borders overlap, a
        // fullscreen window, focus moves and a window sent away.
        for _ in 0..noise.below(4) {
            let command = match noise.below(7) {
                0 => Command::SetPresentation(layout::Presentation::Stacked),
                1 => Command::SetPresentation(layout::Presentation::Tabbed),
                2 => Command::ToggleGrouped,
                3 => Command::ToggleFullscreen,
                4 => Command::Focus(layout::Direction::Left),
                5 => Command::Move(layout::Direction::Right),
                _ => Command::MoveToWorkspace(2),
            };
            scene.command(command);
        }
        // Over the bar a third of the time, where the bar is drawn under it.
        let rows = if noise.below(3) == 0 {
            BAR_HEIGHT + 4
        } else {
            height
        };
        let (x, y) = (noise.below(width), noise.below(rows));
        scene.move_pointer(
            i32::try_from(x).unwrap(),
            i32::try_from(y).unwrap(),
            width,
            height,
        );
        scene
    }

    /// A menu reaching up over the bar redraws the whole bar, and with it a
    /// pointer drawn on the bar away from the menu.
    #[test]
    fn a_clip_touching_the_bar_redraws_all_of_it_and_what_lies_on_it() {
        let (width, height) = (160, least_output_height(60));
        let key = |object| SurfaceKey { client: 1, object };
        let mut scene = Scene::new();
        scene
            .commit(key(1), surface([1, 2, 3, 0], 100, 100))
            .unwrap();
        let menu =
            Surface::from_shm_pixels(20, 40, [9u8, 9, 9, 0].repeat(800), SHM_XRGB8888).unwrap();
        let placement = PopupPlacement {
            parent: key(1),
            x: 4,
            y: -31,
            width: 20,
            height: 40,
        };
        scene.commit_popup(key(400), menu, placement).unwrap();
        scene.move_pointer(150, 2, width, height);
        let stride = width * 4;
        let mut retained = vec![0u8; stride * height];
        scene.render(&mut retained, width, height, stride);
        let rect = scene
            .popup_rect(key(400), &scene.tiled_placements(width, height))
            .unwrap();
        assert!(
            rect.y < i64::try_from(BAR_HEIGHT).unwrap(),
            "the menu is not over the bar"
        );
        scene
            .refill_target(key(400), 20, 40, SHM_XRGB8888)
            .unwrap()
            .fill(5);
        let mut damage = DamageRegion::default();
        scene.damage_on_output(
            key(400),
            &DamageRegion::whole(20, 40),
            width,
            height,
            &mut damage,
        );
        scene
            .render_clipped(&mut retained, width, height, stride, &damage)
            .unwrap();
        let mut full = vec![0u8; stride * height];
        scene.render(&mut full, width, height, stride);
        assert!(retained == full);
    }

    #[test]
    fn a_clipped_render_of_changed_contents_equals_a_full_render() {
        let mut noise = Noise(0xbb67_ae85_84ca_a73b);
        let mut clipped_pixels = 0usize;
        for case in 0..800 {
            let (width, height) = (
                64 + noise.below(96),
                least_output_height(40) + noise.below(64),
            );
            let mut scene = noisy_scene(&mut noise, width, height);
            let stride = width * 4;
            let mut retained = noise.bytes(stride * height);
            scene.render(&mut retained, width, height, stride);
            // New contents for some surfaces, read only inside their damage.
            let mut output = DamageRegion::default();
            let keys: Vec<SurfaceKey> = scene.surfaces.keys().copied().collect();
            for key in keys {
                if noise.below(2) == 0 {
                    continue;
                }
                let surface = scene.surface(key).unwrap();
                let (w, h, format) = (surface.width(), surface.height(), surface.format());
                let mut damage = DamageRegion::default();
                for _ in 0..1 + noise.below(4) {
                    damage.add(DamageRect::from_request(
                        i32::try_from(noise.signed(w + 4)).unwrap(),
                        i32::try_from(noise.signed(h + 4)).unwrap(),
                        i32::try_from(noise.below(w + 8)).unwrap(),
                        i32::try_from(noise.below(h + 8)).unwrap(),
                    ));
                }
                let damage = damage.clipped(w, h);
                let fresh = noisy_pixels(&mut noise, w, h, format);
                let pixels = scene.refill_target(key, w, h, format).unwrap();
                for rect in damage.rects() {
                    for y in rect.y0..rect.y1 {
                        let row = usize::try_from(y).unwrap() * w * 4;
                        let span = row + usize::try_from(rect.x0).unwrap() * 4
                            ..row + usize::try_from(rect.x1).unwrap() * 4;
                        pixels[span.clone()].copy_from_slice(&fresh[span]);
                    }
                }
                scene.damage_on_output(key, &damage, width, height, &mut output);
            }
            for rect in output.rects() {
                clipped_pixels +=
                    usize::try_from((rect.x1 - rect.x0) * (rect.y1 - rect.y0)).unwrap();
            }
            scene
                .render_clipped(&mut retained, width, height, stride, &output)
                .unwrap();
            let mut full = noise.bytes(stride * height);
            scene.render(&mut full, width, height, stride);
            let wrong: Vec<(usize, usize)> = retained
                .chunks(4)
                .zip(full.chunks(4))
                .enumerate()
                .filter(|(_, (a, b))| a != b)
                .map(|(i, _)| (i % width, i / width))
                .take(8)
                .collect();
            assert!(
                retained == full,
                "case {case}: {width}x{height} wrong {wrong:?} damage {:?} pointer {:?}",
                output.rects(),
                scene.pointer_area(width, height)
            );
        }
        assert!(clipped_pixels > 0, "no case damaged anything on screen");
    }
}
