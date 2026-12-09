//! Background pictures by URL laid as tiles (td-web/DESIGN.md §10,
//! "Painting", "Background pictures"): each URL layer whose picture has
//! come sized, positioned and repeated over its box as CSS Backgrounds 3
//! §2.3–§2.9 place it, in device pixels, and the picture it is drawn
//! from fitted once to the tile's size with the layout, on the render
//! thread, as an inline picture's copy is.

use core::sync::atomic::{AtomicBool, Ordering};
use td_math::f64 as math;

use crate::inline::{FitCopy, Grid, Inline, Set, MAX_URL_WORK};
use crate::page::{copy_factor, invisible, Styled};
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetVec};
use td_css::values::{
    BoxArea, ComputedValue, Images, Layer, LayerGeometry, LayerSize, Property, RepeatStyle,
};
use td_css::ComputedStyle;
use td_html::document::{Document, Namespace, NodeId};
use td_layout::block::{BoxGeometry, IntrinsicSize, Layout};
use td_pixels::{Fitted, MAX_PICTURE_AXIS, MAX_PICTURE_PIXELS};

/// The most layers a layout lays with a picture; those past it draw
/// none.
pub const MAX_TILES: usize = 4096;
/// The most copies a layout fits for its background pictures; a tile
/// needing one past it draws none.
pub const MAX_COPIES: usize = 1024;
/// The least side, in device pixels, a repeating tile is drawn from: a
/// smaller one is laid side by side into one copy of at least this, so a
/// pane of a 1 px tile is some hundreds of draws, not millions.
pub const UNIT: usize = 64;

/// How many values a walk over the boxes remembers (`Lately`).
const LATELY: usize = 64;

/// Values a walk over a layout's boxes met lately, by key, so boxes
/// sharing one computed value (td-css shares an equal style's) read it
/// once while it recurs: a direct-mapped table of `LATELY` entries.
pub(crate) struct Lately<V> {
    slots: [Option<((usize, usize), V)>; LATELY],
}

impl<V: Copy> Lately<V> {
    pub(crate) fn new() -> Self {
        Self {
            slots: [None; LATELY],
        }
    }

    fn slot(key: (usize, usize)) -> usize {
        const MIX: u64 = 0x9e37_79b9_7f4a_7c15;
        let mixed = (key.0 as u64 ^ (key.1 as u64).wrapping_mul(MIX)).wrapping_mul(MIX);
        (mixed >> 58) as usize % LATELY
    }

    pub(crate) fn get(&self, key: (usize, usize)) -> Option<V> {
        match self.slots.get(Self::slot(key)) {
            Some(Some((held, value))) if *held == key => Some(*value),
            _ => None,
        }
    }

    pub(crate) fn put(&mut self, key: (usize, usize), value: V) {
        if let Some(slot) = self.slots.get_mut(Self::slot(key)) {
            *slot = Some((key, value));
        }
    }
}

/// What names a computed `background-image` value while the layout
/// holding it lives: its address.
pub(crate) fn address(images: &Images) -> usize {
    core::ptr::from_ref(images) as usize
}

/// Whether box `g` is a form control that draws itself over its border
/// box (`paint_box`), its background and pictures not drawn.
pub(crate) fn draws_itself(document: &Document, g: &BoxGeometry) -> bool {
    g.replaced && crate::controls::control(document, g.node).is_some()
}

/// The canvas's background (Backgrounds 3 §2.11.2), by computed values:
/// `from`, the geometry whose background it takes, and `root`, the
/// root element's, which its layers are positioned in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Canvas {
    pub(crate) from: u32,
    pub(crate) root: u32,
}

/// The root element's background where its `background-color` is not
/// transparent or its `background-image` not `none`; else, under an HTML
/// `html` root, its first `body` or `frameset` child's, whose own
/// background is then drawn as its initial values. None where the root,
/// or that child, lays no box.
pub(crate) fn canvas_source(layout: &Layout, styled: &Styled) -> Option<Canvas> {
    let document = styled.tree().document();
    let html = |id: NodeId, names: &[&str]| {
        document
            .node(id)
            .and_then(|n| n.element())
            .is_some_and(|e| e.namespace == Namespace::Html && names.contains(&e.name.as_str()))
    };
    let geometry = |node: NodeId| {
        let at = layout
            .boxes
            .iter()
            .position(|g| g.node == node && g.pseudo.is_none())?;
        u32::try_from(at).ok()
    };
    let root_node = document
        .children(document.root())
        .find(|(_, n)| n.element().is_some())
        .map(|(id, _)| id)?;
    let root = geometry(root_node)?;
    let shows = layout
        .boxes
        .get(root as usize)
        .and_then(|g| styled.style(g.style))
        .is_some_and(|style| {
            let colour = crate::paint::colour_of(style, Property::BackgroundColor);
            colour.is_some_and(|c| c.alpha > 0)
                || matches!(
                    style.get(Property::BackgroundImage),
                    Some(ComputedValue::Images(_))
                )
        });
    if shows || !html(root_node, &["html"]) {
        return Some(Canvas { from: root, root });
    }
    let body = document
        .children(root_node)
        .map(|(id, _)| id)
        .find(|&id| html(id, &["body", "frameset"]))?;
    Some(Canvas {
        from: geometry(body)?,
        root,
    })
}

/// A layer laid: where its units fall, in device pixels from the page's
/// origin, and what each draws.
pub struct Tile {
    /// The geometry it is a layer of.
    pub(crate) at: u32,
    /// Its place in its list, the first topmost.
    pub(crate) layer: u8,
    /// Unit 0's top left.
    pub(crate) x: f64,
    pub(crate) y: f64,
    /// From one unit to the next across and down; none on an axis it
    /// does not repeat along.
    pub(crate) step_x: Option<f64>,
    pub(crate) step_y: Option<f64>,
    /// A unit's size.
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// What it is painted within: its clip box, left, top, right and
    /// bottom, on whole device pixels; none for the canvas's, painted
    /// over the whole pane.
    pub(crate) clip: Option<[i64; 4]>,
    pub(crate) drawn: Drawn,
}

/// What a unit draws: the picture at a whole multiple of its size, or a
/// copy fitted to the unit, drawn at the multiple `copy_factor` gives.
pub(crate) enum Drawn {
    Scaled(BudgetShared<Inline>, usize),
    Copy(BudgetShared<FitCopy>, usize),
}

impl Drawn {
    pub(crate) fn fitted(&self) -> (&Fitted, usize) {
        match self {
            Self::Scaled(inline, factor) => (inline.picture(), *factor),
            Self::Copy(copy, factor) => (copy.fitted(), *factor),
        }
    }
    pub(crate) fn opaque(&self) -> bool {
        match self {
            Self::Scaled(inline, _) => inline.opaque(),
            Self::Copy(copy, _) => copy.opaque(),
        }
    }
}

/// A copy made, by the picture it was fitted from and its `Key`.
pub(crate) struct Made {
    serial: u64,
    key: Key,
    copy: BudgetShared<FitCopy>,
}

/// What a copy is made at: its tile's size, how many tiles it lays
/// across and down and their pitches' bits.
#[derive(Clone, Copy, PartialEq)]
struct Key {
    size: (usize, usize),
    across: usize,
    down: usize,
    pitch: (u64, u64),
}

/// A box's four edges in CSS px: left, top, right, bottom.
type Edges = [f64; 4];

/// `area` of `g`'s boxes: its border, padding or content box.
fn edges(g: &BoxGeometry, area: BoxArea) -> Edges {
    let b = g.border;
    let border = [b.x, b.y, b.x + b.width, b.y + b.height];
    let w = g.border_widths;
    let padding = [
        border[0] + w.left,
        border[1] + w.top,
        border[2] - w.right,
        border[3] - w.bottom,
    ];
    match area {
        BoxArea::BorderBox => border,
        BoxArea::PaddingBox => padding,
        BoxArea::ContentBox => {
            let c = g.content;
            [c.x, c.y, c.x + c.width, c.y + c.height]
        }
    }
}

/// Whether a box draws its border side: a width, a style that draws and
/// a colour that shows (`top`, `right`, `bottom`, `left`).
fn side_drawn(style: &ComputedStyle, side: usize, width: f64) -> bool {
    const SIDES: &[(Property, Property)] = &[
        (Property::BorderTopStyle, Property::BorderTopColor),
        (Property::BorderRightStyle, Property::BorderRightColor),
        (Property::BorderBottomStyle, Property::BorderBottomColor),
        (Property::BorderLeftStyle, Property::BorderLeftColor),
    ];
    let Some(&(style_of, colour)) = SIDES.get(side) else {
        return false;
    };
    let shows = match style.get(colour) {
        Some(ComputedValue::Color(c)) => c.alpha > 0,
        _ => style.color().alpha > 0,
    };
    width > 0.0
        && shows
        && !matches!(
            style.get(style_of),
            None | Some(ComputedValue::Keyword("none" | "hidden"))
        )
}

/// The box a layer is painted within: its clip box, but within the
/// padding edge on a side whose border is drawn, which td-ui draws opaque
/// before the picture, so the picture shows beneath it as CSS paints it.
fn clip_box(g: &BoxGeometry, style: &ComputedStyle, area: BoxArea) -> Edges {
    let clip = edges(g, area);
    if area != BoxArea::BorderBox {
        return clip;
    }
    let padding = edges(g, BoxArea::PaddingBox);
    let w = g.border_widths;
    let mut out = clip;
    for (side, width) in [w.top, w.right, w.bottom, w.left].into_iter().enumerate() {
        if !side_drawn(style, side, width) {
            continue;
        }
        // Edges are left, top, right, bottom; sides top, right, bottom, left.
        let edge = [1, 2, 3, 0].get(side).copied().unwrap_or(0);
        if let (Some(slot), Some(&inner)) = (out.get_mut(edge), padding.get(edge)) {
            *slot = inner;
        }
    }
    out
}

/// A picture's natural width and height in CSS px, each where it has
/// one, and its ratio, width over height, where it has one.
fn natural(size: IntrinsicSize) -> (Option<f64>, Option<f64>, Option<f64>) {
    let px = |units: Option<u32>| units.map(crate::page::px);
    let ratio = size
        .ratio
        .filter(|&(w, h)| w > 0 && h > 0)
        .map(|(w, h)| f64::from(w) / f64::from(h));
    (px(size.width), px(size.height), ratio)
}

/// A layer's image's size in CSS px in a positioning area `area`
/// (Backgrounds 3 §2.9 and CSS Images 3 §5.3's default sizing), its
/// natural size and ratio `natural`.
fn tile_size(
    size: LayerSize,
    natural: (Option<f64>, Option<f64>, Option<f64>),
    area: (f64, f64),
) -> (f64, f64) {
    let (aw, ah) = area;
    let (nw, nh, ratio) = natural;
    let fit = |cover: bool| match ratio {
        Some(r) => {
            let w = if cover {
                aw.max(ah * r)
            } else {
                aw.min(ah * r)
            };
            (w, w / r)
        }
        None => (aw, ah),
    };
    match size {
        LayerSize::Cover => fit(true),
        LayerSize::Contain => fit(false),
        LayerSize::Given(w, h) => {
            let w = w.map(|o| o.resolve(aw).max(0.0));
            let h = h.map(|o| o.resolve(ah).max(0.0));
            match (w, h) {
                (Some(w), Some(h)) => (w, h),
                (Some(w), None) => (w, ratio.map(|r| w / r).or(nh).unwrap_or(ah)),
                (None, Some(h)) => (ratio.map(|r| h * r).or(nw).unwrap_or(aw), h),
                (None, None) => match (nw, nh) {
                    (Some(w), Some(h)) => (w, h),
                    (Some(w), None) => (w, ratio.map(|r| w / r).unwrap_or(ah)),
                    (None, Some(h)) => (ratio.map(|r| h * r).unwrap_or(aw), h),
                    (None, None) => fit(false),
                },
            }
        }
    }
}

/// One axis laid: unit 0's place and the step between units, in CSS
/// px, or none for a tile that does not repeat along it.
fn axis(
    repeat: RepeatStyle,
    start: f64,
    length: f64,
    tile: f64,
    offset: f64,
) -> (f64, Option<f64>) {
    let at = start + offset;
    match repeat {
        RepeatStyle::NoRepeat => (at, None),
        RepeatStyle::Repeat | RepeatStyle::Round => (at, Some(tile)),
        // As many as fit whole, the first and last at the area's edges
        // and the rest spread between; one alone is placed as positioned.
        RepeatStyle::Space => {
            let count = math::floor(length / tile);
            if count >= 2.0 && count.is_finite() {
                let gap = (length - count * tile) / (count - 1.0);
                (start, Some(tile + gap))
            } else {
                (at, None)
            }
        }
    }
}

/// Each URL layer of `layout`'s boxes whose picture `set` holds, laid at
/// `scale`: its copies fitted within `work` steps and charged to the
/// pictures term, a copy `reuse` holds of the same picture at the same
/// size shared, those past `MAX_TILES` or `MAX_COPIES` or refused
/// drawing nothing. The `canvas` box's layers are positioned in the
/// root's box and painted over the whole canvas, whatever its own area
/// or visibility; any other box laid but not shown (`visibility:
/// hidden`), or a form control that draws itself, lays none. Each
/// layer's picture is found once while its value recurs (`Lately`), the
/// URL text read within `MAX_URL_WORK`. Ordered by geometry and layer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lay(
    layout: &Layout,
    styled: &Styled,
    set: &Set,
    canvas: Option<Canvas>,
    reuse: &[Made],
    scale: f64,
    work: &mut u64,
    cancel: &AtomicBool,
    memory: &Budget,
) -> Result<(BudgetVec<Tile>, BudgetVec<Made>), BudgetError> {
    let mut tiles = BudgetVec::new(memory)?;
    let mut made: BudgetVec<Made> = BudgetVec::new(memory)?;
    if !set.has_backdrops() {
        return Ok((tiles, made));
    }
    let term = set.term();
    let document = styled.tree().document();
    let mut lately: Lately<Option<usize>> = Lately::new();
    let mut url_work = MAX_URL_WORK;
    for (at, g) in layout.boxes.iter().enumerate() {
        if cancel.load(Ordering::SeqCst) || tiles.len() >= MAX_TILES {
            break;
        }
        let Some(style) = styled.style(g.style) else {
            continue;
        };
        let Some(ComputedValue::Images(images)) = style.get(Property::BackgroundImage) else {
            continue;
        };
        let Ok(at) = u32::try_from(at) else {
            continue;
        };
        // The canvas's positioned in the root's box, painted unclipped.
        let within = match canvas.filter(|canvas| canvas.from == at) {
            Some(canvas) => match layout.boxes.get(canvas.root as usize) {
                Some(root) => Within::Canvas(root),
                None => continue,
            },
            None if draws_itself(document, g) || invisible(styled, g.style) => continue,
            None => Within::Own(g, style),
        };
        for (layer, image) in images.layers().iter().enumerate() {
            if !matches!(image, Layer::Url(_)) || tiles.len() >= MAX_TILES {
                continue;
            }
            let key = (address(images), layer);
            let found = match lately.get(key) {
                Some(found) => found,
                None => {
                    let found = images
                        .url(image)
                        .and_then(|url| find(set, images.sheet(), url, &mut url_work));
                    lately.put(key, found);
                    found
                }
            };
            let Some(picture) = found.and_then(|found| set.backdrop(found)) else {
                continue;
            };
            if picture.blank().is_some() {
                continue;
            }
            let geometry = style.background_layer(layer);
            let Some(tile) = place(within, &geometry, picture.intrinsic(), scale) else {
                continue;
            };
            let Ok(layer) = u8::try_from(layer) else {
                continue;
            };
            let Some(drawn) = draw(picture, &tile, reuse, &mut made, term, work, cancel)? else {
                continue;
            };
            tiles.try_push(Tile {
                at,
                layer,
                x: tile.x,
                y: tile.y,
                step_x: tile.step_x,
                step_y: tile.step_y,
                width: tile.unit.0,
                height: tile.unit.1,
                clip: tile.clip,
                drawn,
            })?;
        }
    }
    tiles.sort_unstable_by_key(|tile| (tile.at, tile.layer));
    Ok((tiles, made))
}

#[cfg(test)]
thread_local! {
    /// How many times `find` was asked for a picture on this thread,
    /// whether or not the URL work left admitted the lookup.
    pub(crate) static FINDS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// The background picture `set` holds for `url` in `sheet`, within
/// `work` (`Set::find_backdrop`).
fn find(set: &Set, sheet: Option<usize>, url: &str, work: &mut usize) -> Option<usize> {
    #[cfg(test)]
    FINDS.with(|finds| finds.set(finds.get() + 1));
    set.find_backdrop(sheet, url, work)
}

/// Where a layer is laid: in its own box, clipped to its clip box; or,
/// the canvas's, in the root's, unclipped.
#[derive(Clone, Copy)]
enum Within<'a> {
    Own(&'a BoxGeometry, &'a ComputedStyle),
    Canvas(&'a BoxGeometry),
}

/// A layer placed, before its picture is fitted.
struct Placed {
    x: f64,
    y: f64,
    step_x: Option<f64>,
    step_y: Option<f64>,
    /// The tile in device pixels.
    tile: (usize, usize),
    /// How a unit lays its tiles.
    grid: Grid,
    /// A unit in device pixels.
    unit: (u32, u32),
    clip: Option<[i64; 4]>,
}

/// Whether a copy `width` by `height` device pixels is within td-ui's
/// bounds.
fn bounded(width: usize, height: usize) -> bool {
    width <= MAX_PICTURE_AXIS
        && height <= MAX_PICTURE_AXIS
        && width
            .checked_mul(height)
            .is_some_and(|n| n <= MAX_PICTURE_PIXELS)
}

/// Where layer `geometry` lies `within` its box, its picture of
/// intrinsic size `size`, at `scale` device pixels a CSS px; none for
/// one of no size, or one clipped to no area.
fn place(
    within: Within<'_>,
    geometry: &LayerGeometry,
    size: IntrinsicSize,
    scale: f64,
) -> Option<Placed> {
    let g = match within {
        Within::Own(g, _) | Within::Canvas(g) => g,
    };
    let [al, at, ar, ab] = edges(g, geometry.origin);
    let area = ((ar - al).max(0.0), (ab - at).max(0.0));
    let (mut w, mut h) = tile_size(geometry.size, natural(size), area);
    // `round` fits a whole number of tiles to the area, the other axis
    // scaled alike where its size is `auto`.
    let round = |tile: f64, length: f64| {
        let count = math::round(length / tile).max(1.0);
        length / count
    };
    let auto = |side: usize| match geometry.size {
        LayerSize::Given(width, height) => [width, height].get(side).is_some_and(Option::is_none),
        LayerSize::Cover | LayerSize::Contain => false,
    };
    let (rx, ry) = (geometry.repeat_x, geometry.repeat_y);
    if w > 0.0 && h > 0.0 && area.0 > 0.0 && area.1 > 0.0 {
        let (was_w, was_h) = (w, h);
        if rx == RepeatStyle::Round {
            w = round(w, area.0);
        }
        if ry == RepeatStyle::Round {
            h = round(h, area.1);
        }
        if rx == RepeatStyle::Round && ry != RepeatStyle::Round && auto(1) {
            h *= w / was_w;
        }
        if ry == RepeatStyle::Round && rx != RepeatStyle::Round && auto(0) {
            w *= h / was_h;
        }
    }
    if !(w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite()) {
        return None;
    }
    let ox = geometry.x.resolve(area.0 - w);
    let oy = geometry.y.resolve(area.1 - h);
    let (x, step_x) = axis(rx, al, area.0, w, ox);
    let (y, step_y) = axis(ry, at, area.1, h, oy);
    // The tile on whole device pixels, at least one.
    let device = |n: f64| math::round(n * scale).max(1.0);
    let (tw, th) = (device(w), device(h));
    if tw > f64::from(u32::MAX) || th > f64::from(u32::MAX) {
        return None;
    }
    let (tw, th) = (tw as usize, th as usize);
    // From one tile to the next in device pixels: the tile's side where
    // it repeats, so tiles abut on whole pixels, `space`'s step where it
    // spaces them.
    let pitch = |step: Option<f64>, repeat: RepeatStyle, tile: usize| match (step, repeat) {
        (Some(_), RepeatStyle::Repeat | RepeatStyle::Round) => Some(tile as f64),
        (Some(step), _) => Some(step * scale),
        (None, _) => None,
    };
    let (px, py) = (pitch(step_x, rx, tw), pitch(step_y, ry, th));
    // A repeating tile finer than `UNIT` is laid side by side into one
    // copy, spaced tiles with their gaps, within td-ui's bounds; a tile
    // past them is drawn one a unit from its soft copy (`draw`).
    let steps = |pitch: Option<f64>, tile: usize| match pitch {
        Some(pitch) if tile < UNIT && pitch > 0.0 => {
            math::ceil(UNIT as f64 / pitch).max(1.0) as usize
        }
        _ => 1,
    };
    let mut grid = Grid {
        across: steps(px, tw),
        down: steps(py, th),
        pitch: (px.unwrap_or(0.0), py.unwrap_or(0.0)),
    };
    let mut size = grid.size(tw, th)?;
    if !bounded(size.0, size.1) {
        grid = Grid::ONE;
        size = (tw, th);
    }
    let unit = (u32::try_from(size.0).ok()?, u32::try_from(size.1).ok()?);
    // A unit steps by its tiles' pitches.
    let step = |pitch: Option<f64>, n: usize| pitch.map(|pitch| pitch * n as f64);
    let clip = match within {
        Within::Own(g, style) => {
            let [cl, ct, cr, cb] = clip_box(g, style, geometry.clip);
            let pixel = |n: f64| math::round(n * scale) as i64;
            let clip = [pixel(cl), pixel(ct), pixel(cr), pixel(cb)];
            if clip[2] <= clip[0] || clip[3] <= clip[1] {
                return None;
            }
            Some(clip)
        }
        Within::Canvas(_) => None,
    };
    Some(Placed {
        x: math::round(x * scale),
        y: math::round(y * scale),
        step_x: step(px, grid.across),
        step_y: step(py, grid.down),
        tile: (tw, th),
        grid,
        unit,
        clip,
    })
}

/// What `tile`'s units draw of `picture`: the picture itself where a
/// unit is a whole multiple of its size, else a copy, one of `reuse` or
/// `made` of the same picture, size and grid shared, else one made and
/// kept in `made`. None where it is refused, for room, work or
/// `MAX_COPIES`.
fn draw(
    picture: &BudgetShared<Inline>,
    tile: &Placed,
    reuse: &[Made],
    made: &mut BudgetVec<Made>,
    term: &Budget,
    work: &mut u64,
    cancel: &AtomicBool,
) -> Result<Option<Drawn>, BudgetError> {
    let (tw, th) = tile.tile;
    let alone = tile.grid.across == 1 && tile.grid.down == 1;
    if alone {
        if let Some(factor) = picture.factor(tw, th) {
            return Ok(Some(Drawn::Scaled(picture.try_clone()?, factor)));
        }
    }
    // Past td-ui's bounds, a copy of each side over a factor, drawn at it.
    let factor = match alone {
        true => copy_factor(tw, th, term),
        false => 1,
    };
    let (w, h) = (tw.div_ceil(factor), th.div_ceil(factor));
    let grid = match alone {
        true => Grid::ONE,
        false => tile.grid,
    };
    let key = Key {
        size: (w, h),
        across: grid.across,
        down: grid.down,
        pitch: (grid.pitch.0.to_bits(), grid.pitch.1.to_bits()),
    };
    let serial = picture.serial();
    let found = made
        .iter()
        .chain(reuse)
        .find(|m| m.serial == serial && m.key == key)
        .map(|m| m.copy.try_clone())
        .transpose()?;
    if let Some(copy) = found {
        if !made.iter().any(|m| m.serial == serial && m.key == key) {
            made.try_push(Made {
                serial,
                key,
                copy: copy.try_clone()?,
            })?;
        }
        return Ok(Some(Drawn::Copy(copy, factor)));
    }
    if made.len() >= MAX_COPIES {
        return Ok(None);
    }
    let Some(copy) = picture.fit_tiled(w, h, grid, term, work, cancel) else {
        return Ok(None);
    };
    let Ok(copy) = BudgetShared::new(term, copy) else {
        return Ok(None);
    };
    made.try_push(Made {
        serial,
        key,
        copy: copy.try_clone()?,
    })?;
    Ok(Some(Drawn::Copy(copy, factor)))
}

#[cfg(test)]
#[path = "backdrop_tests.rs"]
mod tests;
