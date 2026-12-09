//! `background-image` (Backgrounds 3 §2.2) and the images the
//! `background` shorthand names: linear and radial gradients (CSS
//! Images 3 §3), repeating or not, computed for td-page to paint; a
//! picture by URL, kept as written with the index of the sheet that
//! declared it, for the caller to resolve and fetch; and `none`. One
//! reader validates a value as it is parsed and computes it for an
//! element: a value needing no element computes once, as parsed; one
//! with a font-relative or viewport length or `currentcolor` keeps its
//! components and computes per element.
use super::*;

/// The most layers one value lists; more is invalid.
pub const MAX_LAYERS: usize = 16;
/// The most stops and hints one gradient lists; more is invalid.
pub const MAX_STOPS: usize = 64;

/// A length or percentage a gradient holds: px, and a percentage of the
/// basis the paint resolves it against.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Offset {
    pub px: f64,
    pub percent: f64,
}

impl Offset {
    pub(super) const fn percent(percent: f64) -> Self {
        Self { px: 0.0, percent }
    }
    /// Px against `basis`; 0 for a sum past f64.
    pub fn resolve(self, basis: f64) -> f64 {
        let n = self.px + self.percent / 100.0 * basis;
        if n.is_finite() {
            n.clamp(-MAX_ABSOLUTE_VALUE, MAX_ABSOLUTE_VALUE)
        } else {
            0.0
        }
    }
    fn same(self, other: Self) -> bool {
        self.px.to_bits() == other.px.to_bits() && self.percent.to_bits() == other.percent.to_bits()
    }
}

/// A linear gradient's direction: an angle in degrees clockwise from
/// up, or toward a corner, whose angle the box's shape gives.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Direction {
    Angle(f64),
    Corner { right: bool, bottom: bool },
}

/// A radial gradient's ending shape's size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Extent {
    ClosestSide,
    ClosestCorner,
    FarthestSide,
    FarthestCorner,
    /// Its radii, horizontal then vertical; a circle's are equal.
    Size(Offset, Offset),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shape {
    Linear(Direction),
    Radial {
        circle: bool,
        extent: Extent,
        x: Offset,
        y: Offset,
    },
}

/// A colour stop, or a hint where it has no colour; its position, if
/// written, along the gradient line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stop {
    pub color: Option<Color>,
    pub position: Option<Offset>,
}

/// One layer, the first listed topmost.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Layer {
    /// `none`, or a URL that names nothing (`url()`, or a `url()` or
    /// `src()` holding no string).
    Unpainted,
    /// A picture by URL: the index of its text among the value's
    /// (`Images::url`).
    Url(u16),
    Gradient {
        shape: Shape,
        repeating: bool,
        start: u16,
        len: u16,
    },
}

/// A `background-image` computed: its layers, their gradients' stops in
/// one list, their URLs as written, and the sheet that declared it.
#[derive(Debug, PartialEq)]
pub struct Images {
    layers: BudgetVec<Layer>,
    stops: BudgetVec<Stop>,
    urls: BudgetVec<Text>,
    sheet: Option<u16>,
}

impl Images {
    pub fn layers(&self) -> &[Layer] {
        &self.layers
    }
    /// A URL layer's text as written, escapes undone; none for another.
    pub fn url(&self, layer: &Layer) -> Option<&str> {
        match *layer {
            Layer::Url(at) => self.urls.get(usize::from(at)).map(Text::as_str),
            Layer::Unpainted | Layer::Gradient { .. } => None,
        }
    }
    /// The index of the sheet that declared it, in the list its style set
    /// was compiled from (`StyleSet::from_sheets`), which its URLs are
    /// resolved against; none for a `style` attribute's, resolved
    /// against the document's base.
    pub fn sheet(&self) -> Option<usize> {
        self.sheet.map(usize::from)
    }
    /// A gradient layer's stops; none for another.
    pub fn stops(&self, layer: &Layer) -> &[Stop] {
        match *layer {
            Layer::Gradient { start, len, .. } => {
                let start = usize::from(start);
                self.stops
                    .get(start..start + usize::from(len))
                    .unwrap_or(&[])
            }
            Layer::Unpainted | Layer::Url(_) => &[],
        }
    }
    /// Equal to the bit, as `ComputedValue::same` compares.
    pub(crate) fn same(&self, other: &Self) -> bool {
        let shape = |a: &Shape, b: &Shape| match (a, b) {
            (Shape::Linear(Direction::Angle(a)), Shape::Linear(Direction::Angle(b))) => {
                a.to_bits() == b.to_bits()
            }
            (
                Shape::Radial {
                    circle: c,
                    extent: e,
                    x,
                    y,
                },
                Shape::Radial {
                    circle: d,
                    extent: f,
                    x: u,
                    y: v,
                },
            ) => {
                c == d
                    && x.same(*u)
                    && y.same(*v)
                    && match (e, f) {
                        (Extent::Size(a, b), Extent::Size(c, d)) => a.same(*c) && b.same(*d),
                        _ => e == f,
                    }
            }
            _ => a == b,
        };
        let layer = |a: &Layer, b: &Layer| match (a, b) {
            (
                Layer::Gradient {
                    shape: s,
                    repeating: r,
                    start: a,
                    len: l,
                },
                Layer::Gradient {
                    shape: t,
                    repeating: q,
                    start: b,
                    len: m,
                },
            ) => shape(s, t) && r == q && a == b && l == m,
            _ => a == b,
        };
        let stop = |a: &Stop, b: &Stop| {
            a.color == b.color
                && match (a.position, b.position) {
                    (Some(a), Some(b)) => a.same(b),
                    (a, b) => a.is_none() && b.is_none(),
                }
        };
        self.layers.len() == other.layers.len()
            && self.stops.len() == other.stops.len()
            && self.sheet == other.sheet
            && self.urls == other.urls
            && self
                .layers
                .iter()
                .zip(other.layers.iter())
                .all(|(a, b)| layer(a, b))
            && self
                .stops
                .iter()
                .zip(other.stops.iter())
                .all(|(a, b)| stop(a, b))
    }
    /// Its layers and stops, and its URLs' bytes, as a pool's work.
    pub(crate) fn items(&self) -> usize {
        self.layers.len()
            + self.stops.len()
            + self.urls.iter().map(|url| url.len() + 1).sum::<usize>()
    }
    /// What its storage is charged in a pool: doubled, at capacity, each
    /// URL as a font family's name.
    pub(crate) fn charge(&self) -> usize {
        2 * (core::mem::size_of::<Self>()
            + self.layers.capacity() * core::mem::size_of::<Layer>()
            + self.stops.capacity() * core::mem::size_of::<Stop>()
            + self.urls.capacity() * core::mem::size_of::<Text>())
            + self
                .urls
                .iter()
                .map(|url| 2 * url.heap_capacity() + 32)
                .sum::<usize>()
    }
}

/// A value whose computation needs its element: each layer's image
/// component kept, and the components they hold, which a computation
/// reads again.
#[derive(Debug)]
pub(crate) struct Written {
    layers: BudgetVec<Option<Component>>,
    weight: usize,
    sheet: Option<u16>,
}

impl Written {
    pub(crate) fn weight(&self) -> usize {
        self.weight
    }
}

/// What a computation reads lengths and `currentcolor` against; none
/// while a value is parsed, when such a value is marked relative.
#[derive(Clone, Copy)]
pub(crate) struct Bases {
    pub em: f64,
    pub root: Root,
    pub color: Color,
}

/// What reads a value's lengths and colours: against `bases`, else
/// marking whether it needs them.
pub(super) struct Reader {
    pub(super) bases: Option<Bases>,
    pub(super) relative: bool,
}

impl Reader {
    /// A length or percentage, a calc() of them, of either sign.
    pub(super) fn offset(&mut self, c: &Component) -> Result<Option<Offset>, Error> {
        let bases = self.bases.unwrap_or(Bases {
            em: 0.0,
            root: Root {
                font_size: 0.0,
                viewport: Viewport::NONE,
            },
            color: Color::BLACK,
        });
        if let Component::Function { .. } = c {
            let Some(linear) = calc::parse(c, true)? else {
                return Ok(None);
            };
            self.relative |= linear.relative();
            let root = bases.root;
            return Ok(
                match linear.compute(bases.em, root.font_size, root.viewport, None, false) {
                    Length::Px(px) => Some(Offset { px, percent: 0.0 }),
                    Length::Calc { px, percent, .. } => Some(Offset { px, percent }),
                    _ => None,
                },
            );
        }
        let Some((n, unit)) = length(c) else {
            return Ok(None);
        };
        Ok(match unit {
            Unit::Auto => None,
            Unit::Percent => Some(Offset::percent(
                n.clamp(-MAX_ABSOLUTE_VALUE, MAX_ABSOLUTE_VALUE),
            )),
            unit => {
                self.relative |= matches!(
                    unit,
                    Unit::Em | Unit::Rem | Unit::Vw | Unit::Vh | Unit::Vmin | Unit::Vmax
                );
                let root = bases.root;
                let px = n * unit_px(unit, bases.em, root.font_size, root.viewport);
                Some(Offset {
                    px: px.clamp(-MAX_ABSOLUTE_VALUE, MAX_ABSOLUTE_VALUE),
                    percent: 0.0,
                })
            }
        })
    }
    fn color(&mut self, c: &Component) -> Result<Option<Color>, Error> {
        Ok(match parse_color(core::slice::from_ref(c))? {
            Some(Specified::Ready(ComputedValue::Color(color))) => Some(color),
            Some(Specified::CurrentColor) => {
                self.relative = true;
                Some(self.bases.map_or(Color::BLACK, |b| b.color))
            }
            _ => None,
        })
    }
}

/// An angle in degrees, within a turn: deg, grad, rad or turn, or a
/// bare zero.
fn angle(c: &Component) -> Option<f64> {
    let degrees = match c {
        Component::Token(Token::Number(n)) => number(&n.representation).filter(|n| *n == 0.0)?,
        Component::Token(Token::Dimension(n, unit)) => {
            let n = number(&n.representation)?;
            match syntax::keyword(unit, &["deg", "grad", "rad", "turn"])? {
                "deg" => n,
                "grad" => n * 0.9,
                "rad" => n.to_degrees(),
                _ => n * 360.0,
            }
        }
        _ => return None,
    };
    let degrees = match degrees % 360.0 {
        turned if turned < 0.0 => turned + 360.0,
        turned => turned,
    };
    degrees.is_finite().then_some(degrees)
}

fn word(c: &Component, words: &[&'static str]) -> Option<&'static str> {
    syntax::keyword(c.ident()?, words)
}

const SIDES: &[&str] = &["top", "right", "bottom", "left"];
const EXTENTS: &[&str] = &[
    "closest-side",
    "closest-corner",
    "farthest-side",
    "farthest-corner",
];

fn solid(part: &[Component]) -> impl Iterator<Item = &Component> {
    part.iter().filter(|c| !c.whitespace())
}

/// A linear gradient's first argument, if it is one: an angle, or `to`
/// one side or two at right angles.
fn direction(part: &[Component]) -> Option<Direction> {
    let mut items = solid(part);
    let first = items.next()?;
    if word(first, &["to"]).is_none() {
        let degrees = angle(first)?;
        return items.next().is_none().then_some(Direction::Angle(degrees));
    }
    let a = word(items.next()?, SIDES)?;
    let b = match items.next() {
        Some(c) => Some(word(c, SIDES)?),
        None => None,
    };
    if items.next().is_some() {
        return None;
    }
    let vertical = |s: &str| matches!(s, "top" | "bottom");
    match b {
        None => Some(Direction::Angle(match a {
            "top" => 0.0,
            "right" => 90.0,
            "bottom" => 180.0,
            _ => 270.0,
        })),
        Some(b) if vertical(a) != vertical(b) => {
            let (h, v) = if vertical(a) { (b, a) } else { (a, b) };
            Some(Direction::Corner {
                right: h == "right",
                bottom: v == "bottom",
            })
        }
        Some(_) => None,
    }
}

/// `at`'s position: one or two keywords or offsets, as an offset from
/// the left and one from the top.
fn at(reader: &mut Reader, given: &[&Component]) -> Result<Option<(Offset, Offset)>, Error> {
    #[derive(Clone, Copy)]
    enum Spot {
        Horizontal(f64),
        Vertical(f64),
        Center,
        Length(Offset),
    }
    let mut spots = [Spot::Center; 2];
    for (slot, c) in spots.iter_mut().zip(given) {
        *slot = match word(c, &["left", "right", "top", "bottom", "center"]) {
            Some("left") => Spot::Horizontal(0.0),
            Some("right") => Spot::Horizontal(100.0),
            Some("top") => Spot::Vertical(0.0),
            Some("bottom") => Spot::Vertical(100.0),
            Some(_) => Spot::Center,
            None => match reader.offset(c)? {
                Some(offset) => Spot::Length(offset),
                None => return Ok(None),
            },
        };
    }
    let centre = Offset::percent(50.0);
    let along = |spot: Spot| match spot {
        Spot::Horizontal(p) | Spot::Vertical(p) => Offset::percent(p),
        Spot::Center => centre,
        Spot::Length(offset) => offset,
    };
    let [a, b] = spots;
    Ok(match (given.len(), a, b) {
        (1, Spot::Vertical(_), _) => Some((centre, along(a))),
        (1, ..) => Some((along(a), centre)),
        // Two: the horizontal first, but for keywords the other way.
        (2, Spot::Vertical(_), Spot::Horizontal(_) | Spot::Center)
        | (2, Spot::Center, Spot::Horizontal(_)) => Some((along(b), along(a))),
        (2, Spot::Vertical(_), _) | (2, _, Spot::Horizontal(_)) => None,
        (2, ..) => Some((along(a), along(b))),
        _ => None,
    })
}

/// A radial gradient's first argument, if it is one: a shape and a size
/// in either order, each optional, then optionally `at` a position.
fn radial(reader: &mut Reader, part: &[Component]) -> Result<Option<Shape>, Error> {
    let mut shape = None;
    let mut keyword = None;
    let mut lengths = [Offset::default(); 2];
    let mut count = 0usize;
    let mut percent = false;
    let mut any = false;
    let mut items = solid(part);
    let mut position: Option<(Offset, Offset)> = None;
    while let Some(c) = items.next() {
        any = true;
        if word(c, &["at"]).is_some() {
            let mut given = [c; 2];
            let mut n = 0usize;
            for c in items.by_ref() {
                let Some(slot) = given.get_mut(n) else {
                    return Ok(None);
                };
                *slot = c;
                n += 1;
            }
            let Some(spot) = at(reader, given.get(..n).unwrap_or(&[]))? else {
                return Ok(None);
            };
            position = Some(spot);
            break;
        }
        if let Some(name) = word(c, &["circle", "ellipse"]) {
            if Option::replace(&mut shape, name == "circle").is_some() {
                return Ok(None);
            }
            continue;
        }
        if let Some(name) = word(c, EXTENTS) {
            if Option::replace(&mut keyword, name).is_some() || count > 0 {
                return Ok(None);
            }
            continue;
        }
        // A size written negative is invalid, whatever it computes to;
        // a calc() is kept, and paint holds it at none where it resolves
        // negative.
        if length(c).is_some_and(|(n, _)| n < 0.0) {
            return Ok(None);
        }
        let Some(offset) = reader.offset(c)? else {
            return Ok(None);
        };
        percent |= offset.percent != 0.0 || matches!(c, Component::Token(Token::Percentage(_)));
        let Some(slot) = lengths.get_mut(count).filter(|_| keyword.is_none()) else {
            return Ok(None);
        };
        *slot = offset;
        count += 1;
    }
    if !any {
        return Ok(None);
    }
    // One length is a circle's radius, two an ellipse's; a circle's is
    // no percentage, and an ellipse's lengths are not past a keyword.
    let circle = match (shape, count) {
        (Some(true), 2) | (Some(false), 1) => return Ok(None),
        (Some(circle), _) => circle,
        (None, 1) => true,
        (None, _) => false,
    };
    if circle && percent {
        return Ok(None);
    }
    let [rx, ry] = lengths;
    let extent = match (count, keyword) {
        (1, _) => Extent::Size(rx, rx),
        (2, _) => Extent::Size(rx, ry),
        (_, Some("closest-side")) => Extent::ClosestSide,
        (_, Some("closest-corner")) => Extent::ClosestCorner,
        (_, Some("farthest-side")) => Extent::FarthestSide,
        _ => Extent::FarthestCorner,
    };
    let centre = Offset::percent(50.0);
    let (x, y) = position.unwrap_or((centre, centre));
    Ok(Some(Shape::Radial {
        circle,
        extent,
        x,
        y,
    }))
}

/// A stop appended, at most `MAX_STOPS` a gradient.
fn push(
    stops: &mut BudgetVec<Stop>,
    start: usize,
    color: Option<Color>,
    position: Option<Offset>,
) -> Result<bool, Error> {
    if stops.len().saturating_sub(start) >= MAX_STOPS {
        return Ok(false);
    }
    stops.try_push(Stop { color, position })?;
    Ok(true)
}

/// One gradient function, its stops appended to `stops`; None for no
/// gradient td-css computes or an invalid one.
fn gradient(
    reader: &mut Reader,
    name: &str,
    values: &[Component],
    stops: &mut BudgetVec<Stop>,
) -> Result<Option<Layer>, Error> {
    let Some(function) = syntax::keyword(
        name,
        &[
            "linear-gradient",
            "repeating-linear-gradient",
            "radial-gradient",
            "repeating-radial-gradient",
        ],
    ) else {
        return Ok(None);
    };
    let repeating = function.starts_with("repeating-");
    let linear = function.ends_with("linear-gradient");
    let mut parts = values.split(|c| c.delim(','));
    let Some(head) = parts.next() else {
        return Ok(None);
    };
    let prelude = if linear {
        direction(head).map(Shape::Linear)
    } else {
        radial(reader, head)?
    };
    let shape = prelude.unwrap_or(if linear {
        Shape::Linear(Direction::Angle(180.0))
    } else {
        Shape::Radial {
            circle: false,
            extent: Extent::FarthestCorner,
            x: Offset::percent(50.0),
            y: Offset::percent(50.0),
        }
    });
    let start = stops.len();
    let mut colours = 0usize;
    let mut hint_last = false;
    let first = core::iter::once(head).filter(|_| prelude.is_none());
    for part in first.chain(parts) {
        let mut color = None;
        let mut positions = [None; 2];
        let mut count = 0usize;
        for c in solid(part) {
            if let Some(found) = reader.color(c)? {
                if Option::replace(&mut color, found).is_some() {
                    return Ok(None);
                }
                continue;
            }
            let Some(offset) = reader.offset(c)? else {
                return Ok(None);
            };
            let Some(slot) = positions.get_mut(count) else {
                return Ok(None);
            };
            *slot = Some(offset);
            count += 1;
        }
        let pushed = match (color, positions) {
            // A hint: one position between two colour stops.
            (None, [Some(position), None]) if colours > 0 && !hint_last => {
                hint_last = true;
                push(stops, start, None, Some(position))?
            }
            (Some(color), [a, b]) => {
                hint_last = false;
                colours += 1;
                push(stops, start, Some(color), a)?
                    && (b.is_none() || push(stops, start, Some(color), b)?)
            }
            _ => false,
        };
        if !pushed {
            return Ok(None);
        }
    }
    if colours < 2 || hint_last {
        return Ok(None);
    }
    let (Ok(start), Ok(len)) = (
        u16::try_from(start),
        u16::try_from(stops.len().saturating_sub(start)),
    ) else {
        return Ok(None);
    };
    Ok(Some(Layer::Gradient {
        shape,
        repeating,
        start,
        len,
    }))
}

/// A URL's text: a URL token's, or the string a `url()` or `src()`
/// holds first, any modifiers after it passed by (CSS Values 4 §4.5).
/// None for one naming nothing, which paints nothing.
fn url_text(c: &Component) -> Option<&Text> {
    let text = match c {
        Component::Token(Token::Url(text)) => text,
        Component::Function { values, .. } => match solid(values).next() {
            Some(Component::Token(Token::String(text))) => text,
            _ => return None,
        },
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

/// One layer's image: `none`, a URL, or a gradient td-css computes; a
/// URL's text appended to `urls`.
fn image(
    reader: &mut Reader,
    c: &Component,
    stops: &mut BudgetVec<Stop>,
    urls: &mut BudgetVec<Text>,
) -> Result<Option<Layer>, Error> {
    let url = match c {
        Component::Token(Token::Url(_)) => true,
        Component::Function { name, .. } => syntax::keyword(name, &["url", "src"]).is_some(),
        _ => false,
    };
    if url {
        let Some(text) = url_text(c) else {
            return Ok(Some(Layer::Unpainted));
        };
        // At most MAX_LAYERS, so within u16.
        let Ok(at) = u16::try_from(urls.len()) else {
            return Ok(None);
        };
        urls.try_push(text.try_clone()?)?;
        return Ok(Some(Layer::Url(at)));
    }
    Ok(match c {
        Component::Token(Token::Ident(name)) if name.eq_ignore_ascii_case("none") => {
            Some(Layer::Unpainted)
        }
        Component::Function { name, values } => gradient(reader, name, values, stops)?,
        _ => None,
    })
}

/// Each layer's image computed, against `bases` when given, `sheet` the
/// one declaring them; the images, and whether they need an element.
/// None for an invalid layer. Its callers hold at most `MAX_LAYERS`
/// layers.
fn read<'a>(
    layers: impl Iterator<Item = Option<&'a Component>>,
    bases: Option<Bases>,
    sheet: Option<u16>,
    memory: &Budget,
) -> Result<Option<(Images, bool)>, Error> {
    let mut reader = Reader {
        bases,
        relative: false,
    };
    let mut images = Images {
        layers: td_alloc::BudgetVec::new(memory)?,
        stops: td_alloc::BudgetVec::new(memory)?,
        urls: td_alloc::BudgetVec::new(memory)?,
        sheet,
    };
    for c in layers {
        let layer = match c {
            Some(c) => image(&mut reader, c, &mut images.stops, &mut images.urls)?,
            None => Some(Layer::Unpainted),
        };
        let Some(layer) = layer else {
            return Ok(None);
        };
        images.layers.try_push(layer)?;
    }
    Ok(Some((images, reader.relative)))
}

/// The components a value's layers hold, nested ones included.
pub(super) fn weight(c: &Component) -> usize {
    match c {
        Component::Token(_) => 1,
        Component::Function { values, .. } | Component::Block { values, .. } => {
            values.iter().map(weight).sum::<usize>() + 1
        }
    }
}

/// The value for `layers`' images, each a component or none, `sheet`
/// the one declaring them: computed now when it needs no element, else
/// kept to compute per element; `none` where no layer paints. A layer
/// given none is `none`, so the other longhands' lists stay matched to
/// the layers. None for an invalid one.
pub(super) fn specified(
    layers: &[Option<&Component>],
    sheet: Option<u16>,
    memory: &Budget,
) -> Result<Option<Specified>, Error> {
    let given = || layers.iter().copied();
    let Some((images, relative)) = read(given(), None, sheet, memory)? else {
        return Ok(None);
    };
    if !relative {
        let none = images
            .layers()
            .iter()
            .all(|layer| *layer == Layer::Unpainted);
        return Ok(Some(Specified::Ready(if none {
            ComputedValue::Keyword("none")
        } else {
            ComputedValue::Images(BudgetShared::new(memory, images)?)
        })));
    }
    let mut kept = td_alloc::BudgetVec::with_capacity(memory, layers.len())?;
    let mut total = 0usize;
    for c in given() {
        total = total.saturating_add(c.map_or(0, weight));
        kept.try_push(c.map(Component::try_clone).transpose()?)?;
    }
    Ok(Some(Specified::Images(BudgetShared::new(
        memory,
        Written {
            layers: kept,
            weight: total,
            sheet,
        },
    )?)))
}

/// `background-image`: `none`, or images apart by commas, each one
/// component; `sheet` the one declaring it.
pub(super) fn longhand(
    v: &[Component],
    sheet: Option<u16>,
    memory: &Budget,
) -> Result<Option<Specified>, Error> {
    let mut layers: [Option<&Component>; MAX_LAYERS] = [None; MAX_LAYERS];
    let mut count = 0usize;
    for part in v.split(|c| c.delim(',')) {
        let mut items = solid(part);
        let (Some(one), None) = (items.next(), items.next()) else {
            return Ok(None);
        };
        let Some(slot) = layers.get_mut(count) else {
            return Ok(None);
        };
        *slot = Some(one);
        count += 1;
    }
    specified(layers.get(..count).unwrap_or(&[]), sheet, memory)
}

/// A kept value computed for an element.
pub(super) fn compute(
    written: &Written,
    bases: Bases,
    memory: &Budget,
) -> Result<ComputedValue, Error> {
    let layers = written.layers.iter().map(Option::as_ref);
    match read(layers, Some(bases), written.sheet, memory)? {
        Some((images, _)) => Ok(ComputedValue::Images(BudgetShared::new(memory, images)?)),
        None => Ok(ComputedValue::Keyword("none")),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::test_tree::{tree, Handle};
    use crate::{Origin, StyleSet};

    fn style(css: &str, inline: &str) -> ComputedStyle {
        let nodes = tree();
        let parent = ComputedStyle::new(&crate::memory().unwrap()).unwrap();
        StyleSet::new(&[(Origin::Author, css)])
            .unwrap()
            .compute(
                &Handle {
                    nodes: &nodes,
                    index: 3,
                },
                Some(&parent),
                16.0,
                inline,
            )
            .unwrap()
    }

    /// Each layer's shape, whether it repeats, and its stops.
    type Painted = (Option<(Shape, bool)>, Vec<Stop>);

    fn layers(style: &ComputedStyle) -> Vec<Painted> {
        match style.get(Property::BackgroundImage) {
            Some(ComputedValue::Images(images)) => images
                .layers()
                .iter()
                .map(|layer| {
                    let shape = match *layer {
                        Layer::Gradient {
                            shape, repeating, ..
                        } => Some((shape, repeating)),
                        Layer::Unpainted | Layer::Url(_) => None,
                    };
                    (shape, images.stops(layer).to_vec())
                })
                .collect(),
            Some(ComputedValue::Keyword("none")) => Vec::new(),
            other => panic!("{other:?}"),
        }
    }

    fn rgb(red: u8, green: u8, blue: u8) -> Option<Color> {
        Some(Color {
            red,
            green,
            blue,
            alpha: 255,
        })
    }
    fn at(percent: f64) -> Option<Offset> {
        Some(Offset::percent(percent))
    }
    fn px(px: f64) -> Option<Offset> {
        Some(Offset { px, percent: 0.0 })
    }
    fn stop(color: Option<Color>, position: Option<Offset>) -> Stop {
        Stop { color, position }
    }
    fn linear(direction: Direction) -> Option<(Shape, bool)> {
        Some((Shape::Linear(direction), false))
    }

    /// A linear gradient's direction and stops, as CSS Images 3 §3.1
    /// writes them.
    #[test]
    fn linear_gradients_compute_their_direction_and_stops() {
        let one = |value: &str| {
            let style = style("", value);
            let mut layers = layers(&style);
            assert_eq!(layers.len(), 1, "{value}");
            layers.remove(0)
        };
        let (red, blue) = (rgb(255, 0, 0), rgb(0, 0, 255));
        assert_eq!(
            one("background-image: linear-gradient(red, blue)"),
            (
                linear(Direction::Angle(180.0)),
                vec![stop(red, None), stop(blue, None)]
            )
        );
        for (written, direction) in [
            ("to right", Direction::Angle(90.0)),
            ("to top", Direction::Angle(0.0)),
            ("45deg", Direction::Angle(45.0)),
            ("-90deg", Direction::Angle(270.0)),
            ("0.25turn", Direction::Angle(90.0)),
            ("100grad", Direction::Angle(90.0)),
            ("0", Direction::Angle(0.0)),
            (
                "to top left",
                Direction::Corner {
                    right: false,
                    bottom: false,
                },
            ),
            (
                "to right bottom",
                Direction::Corner {
                    right: true,
                    bottom: true,
                },
            ),
        ] {
            let value = format!("background-image: linear-gradient({written}, red, blue)");
            assert_eq!(one(&value).0, linear(direction), "{written}");
        }
        // Positions, two on one stop, a hint, and a calc().
        assert_eq!(
            one(
                "background-image: repeating-linear-gradient(red 10%, 20px, blue 5px 50%, \
                 #0f0 calc(50% + 2px))"
            ),
            (
                Some((Shape::Linear(Direction::Angle(180.0)), true)),
                vec![
                    stop(red, at(10.0)),
                    stop(None, px(20.0)),
                    stop(blue, px(5.0)),
                    stop(blue, at(50.0)),
                    stop(
                        rgb(0, 255, 0),
                        Some(Offset {
                            px: 2.0,
                            percent: 50.0
                        })
                    )
                ]
            )
        );
        // The position before the colour as well.
        assert_eq!(
            one("background-image: linear-gradient(0% red, blue)").1[0],
            stop(red, at(0.0))
        );
    }

    /// A radial gradient's shape, size and centre.
    #[test]
    fn radial_gradients_compute_their_shape_size_and_centre() {
        let shape = |value: &str| {
            let style = style("", &format!("background-image: {value}"));
            layers(&style)[0].0.unwrap().0
        };
        let centre = Offset::percent(50.0);
        let radial = |circle, extent, x, y| Shape::Radial {
            circle,
            extent,
            x,
            y,
        };
        assert_eq!(
            shape("radial-gradient(red, blue)"),
            radial(false, Extent::FarthestCorner, centre, centre)
        );
        assert_eq!(
            shape("radial-gradient(circle at top left, red, blue)"),
            radial(
                true,
                Extent::FarthestCorner,
                Offset::percent(0.0),
                Offset::percent(0.0)
            )
        );
        assert_eq!(
            shape("radial-gradient(closest-side ellipse at 30% 4px, red, blue)"),
            radial(
                false,
                Extent::ClosestSide,
                Offset::percent(30.0),
                Offset {
                    px: 4.0,
                    percent: 0.0
                }
            )
        );
        let ten = Offset {
            px: 10.0,
            percent: 0.0,
        };
        assert_eq!(
            shape("radial-gradient(10px, red, blue)"),
            radial(true, Extent::Size(ten, ten), centre, centre)
        );
        assert_eq!(
            shape("radial-gradient(10px 20%, red, blue)"),
            radial(
                false,
                Extent::Size(ten, Offset::percent(20.0)),
                centre,
                centre
            )
        );
        assert_eq!(
            shape("radial-gradient(at bottom, red, blue)"),
            radial(
                false,
                Extent::FarthestCorner,
                centre,
                Offset::percent(100.0)
            )
        );
    }

    /// An invalid image drops the declaration; layers paint nothing for
    /// `none` and a URL, and a list of those alone is `none`.
    #[test]
    fn invalid_images_are_dropped_and_urls_paint_nothing() {
        let kept = "* { background-image: linear-gradient(red, blue) }";
        for invalid in [
            "background-image: linear-gradient(red)",
            "background-image: linear-gradient(10%, red, blue)",
            "background-image: linear-gradient(red, blue, 10%)",
            "background-image: linear-gradient(red, 10%, 20%, blue)",
            "background-image: linear-gradient(45, red, blue)",
            "background-image: linear-gradient(to top bottom, red, blue)",
            "background-image: linear-gradient(red red, blue)",
            "background-image: linear-gradient(red 1px 2px 3px, blue)",
            "background-image: radial-gradient(circle 10%, red, blue)",
            "background-image: radial-gradient(ellipse 10px, red, blue)",
            "background-image: radial-gradient(circle 1px 2px, red, blue)",
            "background-image: radial-gradient(at left right, red, blue)",
            "background-image: radial-gradient(-10px, red, blue)",
            "background-image: radial-gradient(10px -5%, red, blue)",
            "background-image: radial-gradient(-1em, red, blue)",
            "background-image: radial-gradient(10px -1vw, red, blue)",
            "background-image: conic-gradient(red, blue)",
            "background-image: -webkit-linear-gradient(top, red, blue)",
            "background-image: linear-gradient(red, blue) linear-gradient(red, blue)",
            "background-image: red",
        ] {
            let style = style(kept, invalid);
            // What the kept rule set, not what the invalid value names.
            let red_blue = [stop(rgb(255, 0, 0), None), stop(rgb(0, 0, 255), None)];
            assert_eq!(
                layers(&style),
                [(linear(Direction::Angle(180.0)), red_blue.to_vec())],
                "{invalid}"
            );
        }
        // A calc() is kept however it computes.
        let kept_calc = style(
            kept,
            "background-image: radial-gradient(calc(0px - 1em), red, blue)",
        );
        let calc_layers = layers(&kept_calc);
        assert_eq!(calc_layers.len(), 1);
        assert!(calc_layers[0].0 != linear(Direction::Angle(180.0)));
        let mut stops = String::from("background-image: linear-gradient(red");
        for _ in 1..MAX_STOPS {
            stops.push_str(", red");
        }
        assert_eq!(layers(&style("", &format!("{stops})"))).len(), 1);
        assert_eq!(
            layers(&style(kept, &format!("{stops}, red)")))[0].1.len(),
            2
        );
        let mut many = String::from("background-image: none");
        for _ in 1..MAX_LAYERS {
            many.push_str(", linear-gradient(red, blue)");
        }
        assert_eq!(layers(&style("", &many)).len(), MAX_LAYERS);
        many.push_str(", none");
        assert_eq!(layers(&style(kept, &many)).len(), 1);
        // A URL and `none` keep their places beside a gradient; `none`
        // alone is `none`, and a URL is a layer as a gradient is.
        let mixed = layers(&style(
            "",
            "background-image: url(a.png), linear-gradient(red, blue), none",
        ));
        assert_eq!(mixed.len(), 3);
        assert!(mixed[0].0.is_none() && mixed[1].0.is_some() && mixed[2].0.is_none());
        assert_eq!(layers(&style("", "background-image: none, none")), []);
        assert_eq!(
            layers(&style("", "background-image: url(a.png), none")).len(),
            2
        );
    }

    /// A value with `currentcolor` or a font-relative or viewport length
    /// computes for each element; one without is computed once.
    #[test]
    fn relative_images_compute_per_element() {
        let red = rgb(255, 0, 0);
        let style = style(
            "* { color: red; background-image: linear-gradient(currentcolor 1em, blue 2vw) }",
            "",
        );
        assert_eq!(
            layers(&style)[0].1,
            [stop(red, px(16.0)), stop(rgb(0, 0, 255), px(25.6))]
        );
        // Each computation is cascade work, a unit a component read again.
        let nodes = tree();
        let e = Handle {
            nodes: &nodes,
            index: 3,
        };
        let work = |css: &str| {
            let set = StyleSet::new(&[(Origin::Author, css)]).unwrap();
            let mut stats = crate::ComputeStats::default();
            set.compute_with_stats(&e, None, 16.0, "", &mut stats)
                .unwrap();
            stats.grid_items
        };
        // The function and the six components in it, white space included.
        assert_eq!(
            work("* { background-image: linear-gradient(red 1em, blue) }"),
            7
        );
        assert_eq!(
            work("* { background-image: linear-gradient(red 1px, blue) }"),
            0
        );
        let memory = crate::memory().unwrap();
        let parsed = |text: &str| {
            let v = syntax::parse_components(text).unwrap();
            longhand(v.value(), None, &memory).unwrap().unwrap()
        };
        for relative in [
            "linear-gradient(red 1em, blue)",
            "linear-gradient(currentcolor, blue)",
            "radial-gradient(1vw, red, blue)",
        ] {
            assert!(
                matches!(parsed(relative), Specified::Images(_)),
                "{relative}"
            );
        }
        for fixed in [
            "linear-gradient(red 1px, blue 50%)",
            "radial-gradient(circle at 10px 20%, red, blue)",
        ] {
            assert!(
                matches!(parsed(fixed), Specified::Ready(ComputedValue::Images(_))),
                "{fixed}"
            );
        }
    }
}
