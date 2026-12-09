//! The background layers' geometry (CSS Backgrounds 3 §2.3–§2.8):
//! `background-position`, `-size`, `-repeat`, `-origin` and `-clip`,
//! each a list of a value a layer apart by commas, computed for td-page
//! to place `background-image`'s layers by. A list matches the layers
//! from the first, repeated where it is shorter (§2.1,
//! `ComputedStyle::background_layer`). Lengths are read as a gradient's
//! (`image::Reader`): a value needing no element computes once, as
//! parsed; one with a font-relative or viewport length keeps its
//! components and computes per element.
use super::image::{Bases, Reader};
use super::*;

/// The initial `background-position`'s keyword: `0% 0%`.
pub(super) const INITIAL_POSITION: &str = "0% 0%";

/// The most components one layer's value holds: a position's four.
const MOST: usize = 4;

/// How a layer's image repeats along one axis (§2.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatStyle {
    Repeat,
    Space,
    Round,
    NoRepeat,
}

/// A box a layer is positioned in (`background-origin`) or painted
/// within (`background-clip`), §2.7 and §2.8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoxArea {
    BorderBox,
    PaddingBox,
    ContentBox,
}

/// A layer's image's size (§2.9).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LayerSize {
    Cover,
    Contain,
    /// A width and a height, each `auto` where none; a percentage is of
    /// the positioning area's side. One a calc() computes negative is
    /// held at 0 in paint.
    Given(Option<Offset>, Option<Offset>),
}

/// One layer's value of one of the longhands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Placement {
    /// The image's offset from the left of its positioning area and from
    /// its top, a percentage of the area's side less the image's (§2.6).
    Position(Offset, Offset),
    Size(LayerSize),
    /// Across, then down.
    Repeat(RepeatStyle, RepeatStyle),
    Area(BoxArea),
}

/// A longhand other than its initial value: a value for each layer.
#[derive(Debug, PartialEq)]
pub struct Placements {
    items: BudgetVec<Placement>,
}

impl Placements {
    pub fn items(&self) -> &[Placement] {
        &self.items
    }
    /// Equal to the bit, as `ComputedValue::same` compares.
    pub(crate) fn same(&self, other: &Self) -> bool {
        let offset = |a: Offset, b: Offset| {
            a.px.to_bits() == b.px.to_bits() && a.percent.to_bits() == b.percent.to_bits()
        };
        let side = |a: Option<Offset>, b: Option<Offset>| match (a, b) {
            (Some(a), Some(b)) => offset(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        let item = |a: &Placement, b: &Placement| match (a, b) {
            (Placement::Position(x, y), Placement::Position(u, v)) => {
                offset(*x, *u) && offset(*y, *v)
            }
            (Placement::Size(LayerSize::Given(w, h)), Placement::Size(LayerSize::Given(u, v))) => {
                side(*w, *u) && side(*h, *v)
            }
            _ => a == b,
        };
        self.items.len() == other.items.len()
            && self
                .items
                .iter()
                .zip(other.items.iter())
                .all(|(a, b)| item(a, b))
    }
    /// What its storage is charged in a pool: doubled, at capacity.
    pub(crate) fn charge(&self) -> usize {
        2 * (core::mem::size_of::<Self>()
            + self.items.capacity() * core::mem::size_of::<Placement>())
    }
}

/// One layer's geometry, as a box paints it: each longhand's value for
/// that layer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayerGeometry {
    pub x: Offset,
    pub y: Offset,
    pub size: LayerSize,
    pub repeat_x: RepeatStyle,
    pub repeat_y: RepeatStyle,
    pub origin: BoxArea,
    pub clip: BoxArea,
}

impl LayerGeometry {
    /// Every longhand's initial value.
    pub const INITIAL: Self = Self {
        x: Offset::percent(0.0),
        y: Offset::percent(0.0),
        size: LayerSize::Given(None, None),
        repeat_x: RepeatStyle::Repeat,
        repeat_y: RepeatStyle::Repeat,
        origin: BoxArea::PaddingBox,
        clip: BoxArea::BorderBox,
    };
}

impl ComputedStyle {
    /// How many layers its background has: its `background-image`'s, one
    /// for `none`.
    pub fn background_layers(&self) -> usize {
        match self.get(Property::BackgroundImage) {
            Some(ComputedValue::Images(images)) => images.layers().len().max(1),
            _ => 1,
        }
    }
    /// Layer `layer`'s geometry: each longhand's value for it, its list
    /// repeated where it is shorter than the layers, as Backgrounds 3
    /// §2.1 matches lists to layers.
    pub fn background_layer(&self, layer: usize) -> LayerGeometry {
        let at = |property: Property| match self.get(property) {
            Some(ComputedValue::Placements(list)) => {
                let items = list.items();
                items.get(layer.checked_rem(items.len())?).copied()
            }
            _ => None,
        };
        let mut geometry = LayerGeometry::INITIAL;
        if let Some(Placement::Position(x, y)) = at(Property::BackgroundPosition) {
            geometry.x = x;
            geometry.y = y;
        }
        if let Some(Placement::Size(size)) = at(Property::BackgroundSize) {
            geometry.size = size;
        }
        if let Some(Placement::Repeat(x, y)) = at(Property::BackgroundRepeat) {
            geometry.repeat_x = x;
            geometry.repeat_y = y;
        }
        if let Some(Placement::Area(area)) = at(Property::BackgroundOrigin) {
            geometry.origin = area;
        }
        if let Some(Placement::Area(area)) = at(Property::BackgroundClip) {
            geometry.clip = area;
        }
        geometry
    }
}

/// A longhand's initial value for one layer.
fn initial(property: Property) -> Placement {
    match property {
        Property::BackgroundSize => Placement::Size(LayerSize::Given(None, None)),
        Property::BackgroundRepeat => Placement::Repeat(RepeatStyle::Repeat, RepeatStyle::Repeat),
        Property::BackgroundOrigin => Placement::Area(BoxArea::PaddingBox),
        Property::BackgroundClip => Placement::Area(BoxArea::BorderBox),
        _ => Placement::Position(Offset::percent(0.0), Offset::percent(0.0)),
    }
}

/// One layer's components, as written: at most `MOST`.
#[derive(Clone, Copy, Default)]
pub(super) struct Given<'a> {
    items: [Option<&'a Component>; MOST],
    len: usize,
}

impl<'a> Given<'a> {
    /// `c` appended; false past `MOST`.
    pub(super) fn add(&mut self, c: &'a Component) -> bool {
        let Some(slot) = self.items.get_mut(self.len) else {
            return false;
        };
        *slot = Some(c);
        self.len += 1;
        true
    }
    /// Its components as a slice, in a buffer of the caller's.
    fn refs(&self) -> Option<([&'a Component; MOST], usize)> {
        let first = self.items.first().copied().flatten()?;
        let mut out = [first; MOST];
        for (slot, item) in out.iter_mut().zip(self.items) {
            if let Some(c) = item {
                *slot = c;
            }
        }
        Some((out, self.len))
    }
}

#[derive(Clone, Copy)]
enum Place {
    Left,
    Right,
    Top,
    Bottom,
    Center,
    At(Offset),
}

fn place(reader: &mut Reader, c: &Component) -> Result<Option<Place>, Error> {
    if let Some(name) = c.ident() {
        return Ok(
            match syntax::keyword(name, &["left", "right", "top", "bottom", "center"]) {
                Some("left") => Some(Place::Left),
                Some("right") => Some(Place::Right),
                Some("top") => Some(Place::Top),
                Some("bottom") => Some(Place::Bottom),
                Some(_) => Some(Place::Center),
                None => None,
            },
        );
    }
    Ok(reader.offset(c)?.map(Place::At))
}

/// §2.6's `<bg-position>`: one to four places, as an offset from the
/// left and one from the top.
fn position(reader: &mut Reader, items: &[&Component]) -> Result<Option<(Offset, Offset)>, Error> {
    let mut places = [Place::Center; MOST];
    for (slot, c) in places.iter_mut().zip(items) {
        let Some(found) = place(reader, c)? else {
            return Ok(None);
        };
        *slot = found;
    }
    let centre = Offset::percent(50.0);
    let across = |p: Place| match p {
        Place::Left => Some(Offset::percent(0.0)),
        Place::Right => Some(Offset::percent(100.0)),
        Place::Center => Some(centre),
        Place::At(offset) => Some(offset),
        Place::Top | Place::Bottom => None,
    };
    let down = |p: Place| match p {
        Place::Top => Some(Offset::percent(0.0)),
        Place::Bottom => Some(Offset::percent(100.0)),
        Place::Center => Some(centre),
        Place::At(offset) => Some(offset),
        Place::Left | Place::Right => None,
    };
    let keyword = |p: Place| !matches!(p, Place::At(_));
    Ok(match places.get(..items.len()) {
        Some([a @ (Place::Top | Place::Bottom)]) => down(*a).map(|y| (centre, y)),
        Some([a]) => across(*a).map(|x| (x, centre)),
        // The horizontal first, but two keywords either way round.
        Some([a, b]) => match (across(*a), down(*b)) {
            (Some(x), Some(y)) => Some((x, y)),
            _ if keyword(*a) && keyword(*b) => across(*b).zip(down(*a)),
            _ => None,
        },
        Some(places @ ([_, _, _] | [_, _, _, _])) => edges(places),
        _ => None,
    })
}

/// Three or four places: a side keyword and its offset, or `center`, for
/// each axis, in either order.
fn edges(places: &[Place]) -> Option<(Offset, Offset)> {
    let (mut x, mut y, mut centres) = (None, None, 0usize);
    let mut rest = places;
    while let Some((&first, tail)) = rest.split_first() {
        rest = tail;
        let offset = match (first, rest.first()) {
            (Place::Center, _) => {
                centres += 1;
                continue;
            }
            (Place::At(_), _) => return None,
            (_, Some(&Place::At(offset))) => {
                rest = rest.get(1..)?;
                offset
            }
            _ => Offset::default(),
        };
        // From the far side: 100% less the offset.
        let far = Offset {
            px: 0.0 - offset.px,
            percent: 100.0 - offset.percent,
        };
        let (slot, value) = match first {
            Place::Left => (&mut x, offset),
            Place::Right => (&mut x, far),
            Place::Top => (&mut y, offset),
            _ => (&mut y, far),
        };
        if slot.is_some() {
            return None;
        }
        *slot = Some(value);
    }
    let centre = Offset::percent(50.0);
    match (x, y, centres) {
        (Some(x), Some(y), 0) => Some((x, y)),
        (Some(x), None, 1) => Some((x, centre)),
        (None, Some(y), 1) => Some((centre, y)),
        _ => None,
    }
}

/// A size's side: `auto`, or a length-percentage none written negative.
fn side(reader: &mut Reader, c: &Component) -> Result<Option<Option<Offset>>, Error> {
    if c.ident().is_some_and(|n| n.eq_ignore_ascii_case("auto")) {
        return Ok(Some(None));
    }
    if length(c).is_some_and(|(n, _)| n < 0.0) {
        return Ok(None);
    }
    Ok(reader.offset(c)?.map(Some))
}

/// §2.9's `<bg-size>`.
fn size(reader: &mut Reader, items: &[&Component]) -> Result<Option<LayerSize>, Error> {
    Ok(match items {
        [one] => match one
            .ident()
            .and_then(|n| syntax::keyword(n, &["cover", "contain"]))
        {
            Some("cover") => Some(LayerSize::Cover),
            Some(_) => Some(LayerSize::Contain),
            None => side(reader, one)?.map(|width| LayerSize::Given(width, None)),
        },
        [a, b] => match (side(reader, a)?, side(reader, b)?) {
            (Some(width), Some(height)) => Some(LayerSize::Given(width, height)),
            _ => None,
        },
        _ => None,
    })
}

/// §2.4's `<repeat-style>`.
fn repeat(items: &[&Component]) -> Option<(RepeatStyle, RepeatStyle)> {
    let style = |c: &Component| match syntax::keyword(
        c.ident()?,
        &["repeat", "space", "round", "no-repeat"],
    )? {
        "repeat" => Some(RepeatStyle::Repeat),
        "space" => Some(RepeatStyle::Space),
        "round" => Some(RepeatStyle::Round),
        _ => Some(RepeatStyle::NoRepeat),
    };
    match items {
        [one] => match one
            .ident()
            .and_then(|n| syntax::keyword(n, &["repeat-x", "repeat-y"]))
        {
            Some("repeat-x") => Some((RepeatStyle::Repeat, RepeatStyle::NoRepeat)),
            Some(_) => Some((RepeatStyle::NoRepeat, RepeatStyle::Repeat)),
            None => style(one).map(|s| (s, s)),
        },
        [a, b] => style(a).zip(style(b)),
        _ => None,
    }
}

/// A `<visual-box>`.
fn area(items: &[&Component]) -> Option<BoxArea> {
    let [one] = items else {
        return None;
    };
    match syntax::keyword(one.ident()?, &["border-box", "padding-box", "content-box"])? {
        "border-box" => Some(BoxArea::BorderBox),
        "padding-box" => Some(BoxArea::PaddingBox),
        _ => Some(BoxArea::ContentBox),
    }
}

/// One layer's value of `property`.
fn item(
    property: Property,
    reader: &mut Reader,
    items: &[&Component],
) -> Result<Option<Placement>, Error> {
    Ok(match property {
        Property::BackgroundPosition => {
            position(reader, items)?.map(|(x, y)| Placement::Position(x, y))
        }
        Property::BackgroundSize => size(reader, items)?.map(Placement::Size),
        Property::BackgroundRepeat => repeat(items).map(|(x, y)| Placement::Repeat(x, y)),
        _ => area(items).map(Placement::Area),
    })
}

/// Each layer's value of `property` computed, against `bases` when
/// given; the list, and whether it needs an element. `lenient`, the
/// `background` shorthand's, takes an empty layer, or one td-css cannot
/// compute, as the initial value; else either is invalid, None.
fn read(
    property: Property,
    parts: &[Given<'_>],
    lenient: bool,
    bases: Option<Bases>,
    memory: &Budget,
) -> Result<Option<(Placements, bool)>, Error> {
    let mut reader = Reader {
        bases,
        relative: false,
    };
    let mut items = td_alloc::BudgetVec::with_capacity(memory, parts.len())?;
    for part in parts {
        let parsed = match part.refs() {
            Some((buffer, len)) => {
                match item(property, &mut reader, buffer.get(..len).unwrap_or(&[])) {
                    Ok(found) => found,
                    // The shorthand steps over a calc() past its bounds,
                    // as one td-css does not compute (DESIGN.md §4).
                    Err(Error::Limit(_)) if lenient => None,
                    Err(error) => return Err(error),
                }
            }
            None => None,
        };
        let parsed = match parsed {
            Some(parsed) => parsed,
            None if lenient => initial(property),
            None => return Ok(None),
        };
        items.try_push(parsed)?;
    }
    if items.is_empty() {
        return Ok(None);
    }
    Ok(Some((Placements { items }, reader.relative)))
}

/// A value that needs its element: each layer's components kept, which
/// a computation reads again.
#[derive(Debug)]
pub(crate) struct Written {
    components: BudgetVec<Component>,
    /// How many of them each layer holds.
    lens: BudgetVec<u8>,
    lenient: bool,
    weight: usize,
}

impl Written {
    /// The components it holds, nested ones included: the cascade work
    /// each computation is charged.
    pub(crate) fn weight(&self) -> usize {
        self.weight
    }
}

/// The value of `property` for `parts`, one a layer: computed now when
/// it needs no element, else kept to compute per element; its initial
/// keyword when every layer's value is the initial one. None for an
/// invalid one.
pub(super) fn specified(
    property: Property,
    parts: &[Given<'_>],
    lenient: bool,
    memory: &Budget,
) -> Result<Option<Specified>, Error> {
    let Some((list, relative)) = read(property, parts, lenient, None, memory)? else {
        return Ok(None);
    };
    if !relative {
        let first = initial(property);
        if list.items().iter().all(|item| *item == first) {
            return Ok(Some(Specified::Ready(
                property.seed().ok_or(Error::InvalidContext)?,
            )));
        }
        return Ok(Some(Specified::Ready(ComputedValue::Placements(
            BudgetShared::new(memory, list)?,
        ))));
    }
    let mut components = td_alloc::BudgetVec::new(memory)?;
    let mut lens = td_alloc::BudgetVec::with_capacity(memory, parts.len())?;
    let mut weight = 0usize;
    for part in parts {
        for c in part.items.iter().flatten() {
            weight = weight.saturating_add(super::image::weight(c));
            components.try_push(c.try_clone()?)?;
        }
        lens.try_push(u8::try_from(part.len).map_err(|_| Error::InvalidContext)?)?;
    }
    Ok(Some(Specified::Placed(BudgetShared::new(
        memory,
        Written {
            components,
            lens,
            lenient,
            weight,
        },
    )?)))
}

/// `property`'s longhand: one value a layer, apart by commas, at most
/// `MAX_LAYERS`.
pub(super) fn longhand(
    property: Property,
    v: &[Component],
    memory: &Budget,
) -> Result<Option<Specified>, Error> {
    let mut parts = [Given::default(); MAX_LAYERS];
    let mut count = 0usize;
    for layer in v.split(|c| c.delim(',')) {
        let Some(part) = parts.get_mut(count) else {
            return Ok(None);
        };
        for c in layer.iter().filter(|c| !c.whitespace()) {
            if !part.add(c) {
                return Ok(None);
            }
        }
        count += 1;
    }
    specified(property, parts.get(..count).unwrap_or(&[]), false, memory)
}

/// A kept value computed for an element.
pub(super) fn compute(
    property: Property,
    written: &Written,
    bases: Bases,
    memory: &Budget,
) -> Result<ComputedValue, Error> {
    let mut parts = [Given::default(); MAX_LAYERS];
    let mut components = written.components.iter();
    for (part, &len) in parts.iter_mut().zip(written.lens.iter()) {
        for c in components.by_ref().take(usize::from(len)) {
            part.add(c);
        }
    }
    let count = written.lens.len().min(MAX_LAYERS);
    let parts = parts.get(..count).unwrap_or(&[]);
    match read(property, parts, written.lenient, Some(bases), memory)? {
        Some((list, _)) => Ok(ComputedValue::Placements(BudgetShared::new(memory, list)?)),
        None => property.seed().ok_or(Error::InvalidContext),
    }
}

#[cfg(test)]
#[path = "background_tests.rs"]
mod tests;
