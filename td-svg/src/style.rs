//! The painting properties (SVG 2 §13, §15; CSS Masking's `clip-path`)
//! and their cascade: presentation attributes, then `<style>` rules by
//! specificity and order, then the `style` attribute, `!important` above
//! all of those (DESIGN.md §5).
//!
//! Every declaration is read once into a typed `Value`, independent of
//! where its element is drawn; an element's winning values are kept as a
//! short list, and drawing it again only resolves that list against its
//! parent's style and viewport.

use crate::model::{Cap, FillRule, Join, Rgba, Span};
use crate::number::{clamp, unit_px, MAX_COORDINATE};
use crate::{attribute, Error, Limit, Work, MAX_DASHES, MAX_SELECTORS};
use td_alloc::{Budget, BudgetVec};
use td_css::syntax::{Component, Parsed, Rule, Token};
use td_css::values::{color_value, ColorValue};
use td_html::document::{Element, NodeId};

/// A color, or the `color` property's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Color {
    Rgba(Rgba),
    Current,
}

/// `fill` or `stroke` as specified, its reference already looked up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PaintSpec {
    None,
    Color(Color),
    /// An element of the document, with the fallback used if it is no
    /// paint server; none if there is no fallback.
    Server(NodeId, Option<Color>),
}

/// The properties an element is drawn by.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Style {
    // Inherited.
    pub(crate) fill: PaintSpec,
    pub(crate) fill_opacity: f32,
    pub(crate) fill_rule: FillRule,
    pub(crate) stroke: PaintSpec,
    /// User units, or a percentage the shape resolves against its own
    /// viewport (SVG 2 inherits the percentage).
    pub(crate) stroke_width: Spec,
    pub(crate) stroke_opacity: f32,
    pub(crate) join: Join,
    pub(crate) cap: Cap,
    pub(crate) miter_limit: f32,
    /// The specified dash array in the dash pool, resolved as the offset
    /// and width are.
    pub(crate) dash_spec: Span,
    pub(crate) dash_offset: Spec,
    pub(crate) color: Rgba,
    pub(crate) visible: bool,
    pub(crate) pointer: bool,
    pub(crate) clip_rule: FillRule,
    // Not inherited.
    pub(crate) opacity: f32,
    pub(crate) display: bool,
    /// Whether an `svg` or `symbol` clips to its viewport: `overflow`
    /// other than visible or auto. Initially true, the UA sheet's
    /// `hidden` for the only elements that read it.
    pub(crate) clips: bool,
    pub(crate) stop_color: Color,
    pub(crate) stop_opacity: f32,
    /// A `clipPath`'s element, or an element that is none.
    pub(crate) clip_path: Option<NodeId>,
}

impl Style {
    /// The initial values, `color` the caller's.
    pub(crate) fn initial(color: Rgba) -> Self {
        Self {
            fill: PaintSpec::Color(Color::Rgba(Rgba::BLACK)),
            fill_opacity: 1.0,
            fill_rule: FillRule::NonZero,
            stroke: PaintSpec::None,
            stroke_width: Spec::user(1.0),
            stroke_opacity: 1.0,
            join: Join::Miter,
            cap: Cap::Butt,
            miter_limit: 4.0,
            dash_spec: Span::default(),
            dash_offset: Spec::user(0.0),
            color,
            visible: true,
            pointer: true,
            clip_rule: FillRule::NonZero,
            opacity: 1.0,
            display: true,
            clips: true,
            stop_color: Color::Rgba(Rgba::BLACK),
            stop_opacity: 1.0,
            clip_path: None,
        }
    }

    pub(crate) fn resolve(&self, color: Color) -> Rgba {
        match color {
            Color::Rgba(rgba) => rgba,
            Color::Current => self.color,
        }
    }

    /// The dash array against a viewport of `diagonal`, into `out`: none
    /// if its sum is not positive.
    pub(crate) fn dashes<'o>(
        &self,
        pool: &[(f32, bool)],
        diagonal: f32,
        out: &'o mut [f32; 2 * MAX_DASHES],
    ) -> &'o [f32] {
        let mut sum = 0.0f32;
        let mut count = 0;
        for (slot, &(value, percent)) in out.iter_mut().zip(self.dash_spec.slice(pool)) {
            *slot = Spec { value, percent }.of(diagonal);
            sum += *slot;
            count += 1;
        }
        let count = if sum > 0.0 && sum.is_finite() {
            count
        } else {
            0
        };
        out.get(..count).unwrap_or_default()
    }
}

/// A length as specified: user units, or a percentage of the viewport's
/// normalized diagonal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Spec {
    pub(crate) value: f32,
    pub(crate) percent: bool,
}

impl Spec {
    const fn user(value: f32) -> Self {
        Self {
            value,
            percent: false,
        }
    }

    /// In user units, of a viewport whose diagonal over √2 is `diagonal`.
    pub(crate) fn of(self, diagonal: f32) -> f32 {
        if self.percent {
            clamp(f64::from(self.value) / 100.0 * f64::from(diagonal)) as f32
        } else {
            self.value
        }
    }
}

/// The properties read, in the order `Dense` holds them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Property {
    Fill,
    FillOpacity,
    FillRule,
    Stroke,
    StrokeWidth,
    StrokeOpacity,
    LineJoin,
    LineCap,
    MiterLimit,
    DashArray,
    DashOffset,
    Color,
    Visibility,
    PointerEvents,
    ClipRule,
    Opacity,
    Display,
    Overflow,
    StopColor,
    StopOpacity,
    ClipPath,
}

/// How many `Property` has: `Dense` is read by position.
const COUNT: usize = 21;

const PROPERTIES: &[(&str, Property)] = &[
    ("fill", Property::Fill),
    ("fill-opacity", Property::FillOpacity),
    ("fill-rule", Property::FillRule),
    ("stroke", Property::Stroke),
    ("stroke-width", Property::StrokeWidth),
    ("stroke-opacity", Property::StrokeOpacity),
    ("stroke-linejoin", Property::LineJoin),
    ("stroke-linecap", Property::LineCap),
    ("stroke-miterlimit", Property::MiterLimit),
    ("stroke-dasharray", Property::DashArray),
    ("stroke-dashoffset", Property::DashOffset),
    ("color", Property::Color),
    ("visibility", Property::Visibility),
    ("pointer-events", Property::PointerEvents),
    ("clip-rule", Property::ClipRule),
    ("opacity", Property::Opacity),
    ("display", Property::Display),
    ("overflow", Property::Overflow),
    ("stop-color", Property::StopColor),
    ("stop-opacity", Property::StopOpacity),
    ("clip-path", Property::ClipPath),
];

impl Property {
    fn inherited(self) -> bool {
        !matches!(
            self,
            Self::Opacity
                | Self::Display
                | Self::Overflow
                | Self::StopColor
                | Self::StopOpacity
                | Self::ClipPath
        )
    }
}

/// A presentation attribute's property: its name exactly.
pub(crate) fn attribute_property(name: &str) -> Option<Property> {
    PROPERTIES
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, property)| *property)
}

/// A declaration's property: its name in any ASCII case.
fn declared_property(name: &str) -> Option<Property> {
    PROPERTIES
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(name))
        .map(|(_, property)| *property)
}

/// A declaration's value, read and valid; what it resolves to may still
/// depend on the element's parent and viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Value {
    Inherit,
    Initial,
    Unset,
    Paint(PaintSpec),
    /// An opacity (0 to 1) or a miter limit.
    Number(f32),
    Length(Spec),
    Rule(FillRule),
    Join(Join),
    Cap(Cap),
    Color(Color),
    /// Visible, a pointer target, displayed, or clipping overflow.
    Flag(bool),
    /// A dash array in the dash pool, already even; empty is none.
    Dashes(Span),
    Clip(Option<NodeId>),
}

/// One value per property, the winner so far.
#[derive(Clone, Copy)]
pub(crate) struct Dense([Option<Value>; COUNT]);

impl Dense {
    pub(crate) const EMPTY: Self = Self([None; COUNT]);

    fn set(&mut self, property: Property, value: Value) {
        if let Some(slot) = self.0.get_mut(property as usize) {
            *slot = Some(value);
        }
    }

    /// `entries` over what is here, each later one winning.
    pub(crate) fn over(&mut self, entries: &[(Property, Value)]) {
        for &(property, value) in entries {
            self.set(property, value);
        }
    }

    fn merge(&mut self, other: &Self) {
        for (slot, value) in self.0.iter_mut().zip(other.0.iter()) {
            if value.is_some() {
                *slot = *value;
            }
        }
    }

    /// The values set, as a run of `pool`.
    pub(crate) fn store(&self, pool: &mut BudgetVec<(Property, Value)>) -> Result<Span, Error> {
        let start = pool.len();
        for &(_, property) in PROPERTIES {
            if let Some(Some(value)) = self.0.get(property as usize) {
                pool.try_push((property, *value))
                    .map_err(|_| Error::Memory)?;
            }
        }
        Ok(Span::of(pool, start))
    }
}

/// What reading a value needs: the ids `url(#id)` names, the dash pool,
/// and the work counter.
pub(crate) struct Reader<'a> {
    pub(crate) properties: Option<&'a crate::CustomProperties>,
    pub(crate) memory: &'a Budget,
    pub(crate) ids: &'a [(&'a str, NodeId)],
    pub(crate) work: &'a Work,
    pub(crate) dashes: &'a mut BudgetVec<(f32, bool)>,
}

/// What a binary search for a key of `len` bytes among `count` costs:
/// a comparison of its bytes per step.
pub(crate) fn search(len: usize, count: usize) -> usize {
    let steps = (usize::BITS - count.leading_zeros()) as usize + 1;
    len.saturating_add(1).saturating_mul(steps)
}

/// What sorting `count` entries costs: a comparison per entry per step,
/// ⌈log2⌉ steps.
pub(crate) fn sorting(count: usize) -> usize {
    let steps = (usize::BITS - count.saturating_sub(1).leading_zeros()) as usize;
    count.saturating_mul(steps.max(1))
}

/// The element an `id` names, the first in tree order.
pub(crate) fn find(ids: &[(&str, NodeId)], id: &str, work: &Work) -> Result<Option<NodeId>, Error> {
    work.charge(search(id.len(), ids.len()))?;
    let at = ids.partition_point(|(name, _)| *name < id);
    Ok(ids
        .get(at)
        .filter(|(name, _)| *name == id)
        .map(|(_, node)| *node))
}

pub(crate) fn css(error: td_css::Error) -> Error {
    match error {
        td_css::Error::Memory(_) => Error::Memory,
        _ => Error::Limit(Limit::Style),
    }
}

fn space(component: &Component) -> bool {
    matches!(component, Component::Token(Token::Whitespace))
}

pub(crate) fn trimmed(value: &[Component]) -> &[Component] {
    let start = value.iter().position(|c| !space(c));
    let end = value.iter().rposition(|c| !space(c));
    match start.zip(end) {
        Some((start, end)) => value.get(start..=end).unwrap_or_default(),
        None => &[],
    }
}

fn keyword(value: &[Component]) -> Option<&str> {
    match value {
        [Component::Token(Token::Ident(name))] => Some(name),
        _ => None,
    }
}

/// A number, percentage or dimension, by its token.
fn number(component: &Component) -> Option<(f64, Option<&str>)> {
    let (number, unit) = match component {
        Component::Token(Token::Number(number)) => (number, None),
        Component::Token(Token::Percentage(number)) => (number, Some("%")),
        Component::Token(Token::Dimension(number, unit)) => (number, Some(&**unit)),
        _ => return None,
    };
    let value: f64 = number.representation.parse().ok()?;
    value.is_finite().then_some((value, unit))
}

/// An opacity: a number or percentage, clamped to 0 to 1.
fn opacity(value: &[Component]) -> Option<f32> {
    let [component] = value else {
        return None;
    };
    let (value, unit) = number(component)?;
    let value = match unit {
        None => value,
        Some("%") => value / 100.0,
        Some(_) => return None,
    };
    Some(value.clamp(0.0, 1.0) as f32)
}

/// A length: user units, or a percentage left to resolve.
fn length(component: &Component) -> Option<(f32, bool)> {
    let (value, unit) = number(component)?;
    Some(match unit {
        Some("%") => (clamp(value) as f32, true),
        Some(unit) => (clamp(value * unit_px(unit)?) as f32, false),
        None => (clamp(value) as f32, false),
    })
}

fn color(value: &[Component]) -> Result<Option<Color>, Error> {
    Ok(match color_value(value).map_err(css)? {
        Some(ColorValue::Color(c)) => Some(Color::Rgba(Rgba {
            red: c.red,
            green: c.green,
            blue: c.blue,
            alpha: c.alpha,
        })),
        Some(ColorValue::CurrentColor) => Some(Color::Current),
        None => None,
    })
}

/// A URL's text with the C0 controls and spaces about it removed, as a
/// URL parser removes them.
pub(crate) fn url_text(text: &str) -> &str {
    text.trim_matches(|c: char| c <= ' ')
}

/// `url(#id)`'s id; none for any other URL, which names nothing here.
fn reference(component: &Component) -> Option<&str> {
    let url: &str = match component {
        Component::Token(Token::Url(url)) => url,
        Component::Function { name, values } if name.eq_ignore_ascii_case("url") => {
            match trimmed(values) {
                [Component::Token(Token::String(url))] => url,
                _ => return None,
            }
        }
        _ => return None,
    };
    url_text(url).strip_prefix('#')
}

/// Whether `component` is a URL of any kind.
fn url(component: &Component) -> bool {
    match component {
        Component::Token(Token::Url(_) | Token::BadUrl) => true,
        Component::Function { name, .. } => name.eq_ignore_ascii_case("url"),
        _ => false,
    }
}

fn paint(
    value: &[Component],
    ids: &[(&str, NodeId)],
    work: &Work,
) -> Result<Option<PaintSpec>, Error> {
    if keyword(value).is_some_and(|k| k.eq_ignore_ascii_case("none")) {
        return Ok(Some(PaintSpec::None));
    }
    let Some(first) = value.first() else {
        return Ok(None);
    };
    if !url(first) {
        return Ok(color(value)?.map(PaintSpec::Color));
    }
    let rest = trimmed(value.get(1..).unwrap_or_default());
    let fallback = if rest.is_empty() {
        None
    } else if keyword(rest).is_some_and(|k| k.eq_ignore_ascii_case("none")) {
        Some(None)
    } else {
        match color(rest)? {
            Some(color) => Some(Some(color)),
            None => return Ok(None),
        }
    };
    let target = match reference(first) {
        Some(id) => find(ids, id, work)?,
        None => None,
    };
    Ok(Some(match (target, fallback) {
        (Some(node), fallback) => PaintSpec::Server(node, fallback.flatten()),
        // Naming nothing here: the fallback, else none.
        (None, Some(Some(color))) => PaintSpec::Color(color),
        (None, _) => PaintSpec::None,
    }))
}

/// A dash array, into the pool, repeated to an even count. More than
/// `MAX_DASHES` values, a negative value or anything not a length
/// invalidates the declaration.
fn dasharray(
    value: &[Component],
    pool: &mut BudgetVec<(f32, bool)>,
) -> Result<Option<Value>, Error> {
    if keyword(value).is_some_and(|k| k.eq_ignore_ascii_case("none")) {
        return Ok(Some(Value::Dashes(Span::default())));
    }
    let mut values = [(0.0f32, false); MAX_DASHES];
    let mut count = 0;
    for component in value {
        if space(component) || matches!(component, Component::Token(Token::Delim(','))) {
            continue;
        }
        let Some(length) = length(component).filter(|(l, _)| *l >= 0.0) else {
            return Ok(None);
        };
        let Some(slot) = values.get_mut(count) else {
            return Ok(None);
        };
        *slot = length;
        count += 1;
    }
    if count == 0 {
        return Ok(None);
    }
    let start = pool.len();
    let repeats = if count % 2 == 1 { 2 } else { 1 };
    for _ in 0..repeats {
        let run = values.get(..count).unwrap_or_default();
        pool.try_extend_from_slice(run).map_err(|_| Error::Memory)?;
    }
    Ok(Some(Value::Dashes(Span::of(pool, start))))
}

/// The values `display` takes (CSS Display 3), each drawn but `none`.
const DISPLAY: &[&str] = &[
    "inline",
    "block",
    "run-in",
    "flow",
    "flow-root",
    "table",
    "flex",
    "grid",
    "ruby",
    "list-item",
    "contents",
    "inline-block",
    "inline-table",
    "inline-flex",
    "inline-grid",
    "table-row-group",
    "table-header-group",
    "table-footer-group",
    "table-row",
    "table-cell",
    "table-column-group",
    "table-column",
    "table-caption",
    "ruby-base",
    "ruby-text",
    "ruby-base-container",
    "ruby-text-container",
];

pub(crate) fn substitute(
    memory: &Budget,
    work: &Work,
    properties: Option<&crate::CustomProperties>,
    value: &[Component],
) -> Result<td_css::variables::Substitution, Error> {
    let mut budget = td_css::variables::Budget::limited(memory, work.left()).map_err(css)?;
    let result = budget.resolve(properties, value);
    work.charge(budget.spent())?;
    result.map_err(css)
}

/// One declaration's value, valid or none (CSS ignores an invalid one).
pub(crate) fn declare(
    reader: &mut Reader<'_>,
    property: Property,
    value: &[Component],
) -> Result<Option<Value>, Error> {
    reader.work.charge(value.len().saturating_add(1))?;
    let value = trimmed(value);
    if matches!(
        property,
        Property::Fill | Property::Stroke | Property::Color | Property::StopColor
    ) && matches!(value, [Component::Function { .. }])
    {
        use td_css::variables::Substitution;
        match substitute(reader.memory, reader.work, reader.properties, value)? {
            Substitution::Unchanged => (),
            Substitution::Invalid => return Ok(None),
            Substitution::Tokens(tokens) => {
                let resolved = trimmed(&tokens);
                // The embedding style can supply a color, never a paint server.
                let paint = matches!(property, Property::Fill | Property::Stroke);
                if paint && keyword(resolved).is_some_and(|s| s.eq_ignore_ascii_case("none")) {
                    return Ok(Some(Value::Paint(PaintSpec::None)));
                }
                return Ok(color(resolved)?.map(|c| {
                    if paint {
                        Value::Paint(PaintSpec::Color(c))
                    } else {
                        Value::Color(c)
                    }
                }));
            }
        }
    }
    let word = keyword(value);
    let is = |name: &str| word.is_some_and(|w| w.eq_ignore_ascii_case(name));
    if is("inherit") {
        return Ok(Some(Value::Inherit));
    }
    if is("initial") {
        return Ok(Some(Value::Initial));
    }
    if is("unset") {
        return Ok(Some(Value::Unset));
    }
    let one = match value {
        [one] => Some(one),
        _ => None,
    };
    let rule = || {
        if is("nonzero") {
            Some(Value::Rule(FillRule::NonZero))
        } else if is("evenodd") {
            Some(Value::Rule(FillRule::EvenOdd))
        } else {
            None
        }
    };
    let length = |non_negative: bool| {
        one.and_then(length)
            .filter(|(v, _)| !non_negative || *v >= 0.0)
            .map(|(value, percent)| Value::Length(Spec { value, percent }))
    };
    Ok(match property {
        Property::Fill | Property::Stroke => {
            paint(value, reader.ids, reader.work)?.map(Value::Paint)
        }
        Property::FillOpacity
        | Property::StrokeOpacity
        | Property::Opacity
        | Property::StopOpacity => opacity(value).map(Value::Number),
        Property::FillRule | Property::ClipRule => rule(),
        Property::StrokeWidth => length(true),
        Property::DashOffset => length(false),
        Property::MiterLimit => match one.and_then(number) {
            Some((limit, None)) if limit >= 1.0 => {
                Some(Value::Number(limit.min(MAX_COORDINATE) as f32))
            }
            _ => None,
        },
        Property::DashArray => dasharray(value, reader.dashes)?,
        Property::LineJoin => {
            if is("miter") || is("miter-clip") || is("arcs") {
                Some(Value::Join(Join::Miter))
            } else if is("round") {
                Some(Value::Join(Join::Round))
            } else if is("bevel") {
                Some(Value::Join(Join::Bevel))
            } else {
                None
            }
        }
        Property::LineCap => {
            if is("butt") {
                Some(Value::Cap(Cap::Butt))
            } else if is("round") {
                Some(Value::Cap(Cap::Round))
            } else if is("square") {
                Some(Value::Cap(Cap::Square))
            } else {
                None
            }
        }
        Property::Color | Property::StopColor => color(value)?.map(Value::Color),
        Property::PointerEvents => {
            if is("auto") || is("visiblePainted") {
                Some(Value::Flag(true))
            } else if is("none") {
                Some(Value::Flag(false))
            } else {
                None
            }
        }
        Property::Visibility => {
            if is("visible") {
                Some(Value::Flag(true))
            } else if is("hidden") || is("collapse") {
                Some(Value::Flag(false))
            } else {
                None
            }
        }
        Property::Display => {
            if is("none") {
                Some(Value::Flag(false))
            } else if DISPLAY.iter().any(|name| is(name)) {
                Some(Value::Flag(true))
            } else {
                None
            }
        }
        Property::Overflow => {
            if is("visible") || is("auto") {
                Some(Value::Flag(false))
            } else if is("hidden") || is("scroll") || is("clip") {
                Some(Value::Flag(true))
            } else {
                None
            }
        }
        Property::ClipPath => {
            if is("none") {
                Some(Value::Clip(None))
            } else {
                match one.filter(|one| url(one)) {
                    Some(first) => Some(Value::Clip(match reference(first) {
                        Some(id) => find(reader.ids, id, reader.work)?,
                        None => None,
                    })),
                    None => None,
                }
            }
        }
    })
}

/// Copies one property from `from`.
fn copy(style: &mut Style, from: &Style, property: Property) {
    match property {
        Property::Fill => style.fill = from.fill,
        Property::FillOpacity => style.fill_opacity = from.fill_opacity,
        Property::FillRule => style.fill_rule = from.fill_rule,
        Property::Stroke => style.stroke = from.stroke,
        Property::StrokeWidth => style.stroke_width = from.stroke_width,
        Property::StrokeOpacity => style.stroke_opacity = from.stroke_opacity,
        Property::LineJoin => style.join = from.join,
        Property::LineCap => style.cap = from.cap,
        Property::MiterLimit => style.miter_limit = from.miter_limit,
        Property::DashArray => style.dash_spec = from.dash_spec,
        Property::DashOffset => style.dash_offset = from.dash_offset,
        Property::Color => style.color = from.color,
        Property::Visibility => style.visible = from.visible,
        Property::PointerEvents => style.pointer = from.pointer,
        Property::ClipRule => style.clip_rule = from.clip_rule,
        Property::Opacity => style.opacity = from.opacity,
        Property::Display => style.display = from.display,
        Property::Overflow => style.clips = from.clips,
        Property::StopColor => style.stop_color = from.stop_color,
        Property::StopOpacity => style.stop_opacity = from.stop_opacity,
        Property::ClipPath => style.clip_path = from.clip_path,
    }
}

/// The style an element with `entries` is drawn by, under `parent`. Its
/// lengths keep their percentages, which a shape resolves.
pub(crate) fn cascade(parent: &Style, initial: &Style, entries: &[(Property, Value)]) -> Style {
    let mut style = *parent;
    for &(_, property) in PROPERTIES {
        if !property.inherited() {
            copy(&mut style, initial, property);
        }
    }
    for &(property, value) in entries {
        match value {
            Value::Inherit => copy(&mut style, parent, property),
            Value::Initial => copy(&mut style, initial, property),
            Value::Unset if property.inherited() => copy(&mut style, parent, property),
            Value::Unset => copy(&mut style, initial, property),
            Value::Paint(paint) => match property {
                Property::Stroke => style.stroke = paint,
                _ => style.fill = paint,
            },
            Value::Number(n) => match property {
                Property::FillOpacity => style.fill_opacity = n,
                Property::StrokeOpacity => style.stroke_opacity = n,
                Property::StopOpacity => style.stop_opacity = n,
                Property::MiterLimit => style.miter_limit = n,
                _ => style.opacity = n,
            },
            Value::Length(spec) => match property {
                Property::DashOffset => style.dash_offset = spec,
                _ => style.stroke_width = spec,
            },
            Value::Rule(rule) => match property {
                Property::ClipRule => style.clip_rule = rule,
                _ => style.fill_rule = rule,
            },
            Value::Join(join) => style.join = join,
            Value::Cap(cap) => style.cap = cap,
            Value::Color(color) => match property {
                // `currentColor` as `color` is the parent's.
                Property::Color => style.color = parent.resolve(color),
                _ => style.stop_color = color,
            },
            Value::Flag(flag) => match property {
                Property::Display => style.display = flag,
                Property::PointerEvents => style.pointer = flag,
                Property::Overflow => style.clips = flag,
                _ => style.visible = flag,
            },
            Value::Dashes(span) => style.dash_spec = span,
            Value::Clip(clip) => style.clip_path = clip,
        }
    }
    style
}

/// A compound selector of the subset: a type or `*`, an id, classes.
#[derive(Clone, Copy, Debug)]
struct Compound<'s> {
    tag: Option<&'s str>,
    id: Option<&'s str>,
    classes: [Option<&'s str>; 4],
    specificity: (u16, u16, u16),
}

/// One selector, under the key an element finds it by: its id, else its
/// first class, else its type, else none.
struct Selector<'s> {
    kind: u8,
    key: &'s str,
    compound: Compound<'s>,
    rule: u32,
    order: u32,
}

/// Every `<style>` sheet's rules, read for matching: the selectors by
/// key, and each rule's normal and important values in the pool.
pub(crate) struct Sheets<'s> {
    selectors: BudgetVec<Selector<'s>>,
    rules: BudgetVec<(Span, Span)>,
}

fn root_palette(rule: &Rule) -> bool {
    matches!(trimmed(rule.prelude()),
        [Component::Token(Token::Delim(':')), Component::Token(Token::Ident(name))]
            if name.eq_ignore_ascii_case("root"))
}

/// Restrict variables to this drawing. Only plain :root declarations
/// set its palette, irrespective of where they appear in the sheets.
pub(crate) fn palette(
    sheets: &[Parsed<BudgetVec<Rule>>],
    inherited: Option<&crate::CustomProperties>,
    memory: &Budget,
    work: &Work,
) -> Result<Option<crate::CustomProperties>, Error> {
    let mut local = BudgetVec::new(memory).map_err(|_| Error::Memory)?;
    for rule in sheets.iter().flat_map(|sheet| sheet.value().iter()) {
        if rule.at_name().is_some() || rule.block().is_none() {
            continue;
        }
        work.charge(rule.prelude().len().saturating_add(1))?;
        if !root_palette(rule) {
            continue;
        }
        let declarations = rule.declarations().map_err(css)?.into_inner();
        work.charge(declarations.len())?;
        for d in declarations {
            if d.name().starts_with("--") {
                local.try_push(d).map_err(|_| Error::Memory)?;
            }
        }
    }
    if local.is_empty() {
        return Ok(None);
    }
    let mut budget = td_css::variables::Budget::limited(memory, work.left()).map_err(css)?;
    let result = budget.overlay(inherited, &local);
    work.charge(budget.spent())?;
    result.map(Some).map_err(css)
}

/// The sheets' qualified rules; at-rules (`@import` among them) are
/// dropped. Each rule's declarations are read here, once.
pub(crate) fn read_sheets<'s>(
    sheets: &'s [Parsed<BudgetVec<Rule>>],
    reader: &mut Reader<'_>,
    pool: &mut BudgetVec<(Property, Value)>,
) -> Result<Sheets<'s>, Error> {
    let mut selectors: BudgetVec<Selector<'s>> =
        BudgetVec::new(reader.memory).map_err(|_| Error::Memory)?;
    let mut rules = BudgetVec::new(reader.memory).map_err(|_| Error::Memory)?;
    let qualified = sheets
        .iter()
        .flat_map(|sheet| sheet.value().iter())
        .filter(|rule| rule.at_name().is_none() && rule.block().is_some() && !root_palette(rule));
    for rule in qualified {
        let declarations = rule.declarations().map_err(css)?;
        let (mut normal, mut important) = (Dense::EMPTY, Dense::EMPTY);
        for declaration in declarations.value().iter() {
            reader.work.charge(1)?;
            let Some(property) = declared_property(declaration.name()) else {
                continue;
            };
            if let Some(value) = declare(reader, property, declaration.value())? {
                if declaration.important() {
                    important.set(property, value);
                } else {
                    normal.set(property, value);
                }
            }
        }
        let index = u32::try_from(rules.len()).map_err(|_| Error::Limit(Limit::Selectors))?;
        rules
            .try_push((normal.store(pool)?, important.store(pool)?))
            .map_err(|_| Error::Memory)?;
        reader.work.charge(rule.prelude().len())?;
        for part in rule
            .prelude()
            .split(|c| matches!(c, Component::Token(Token::Delim(','))))
        {
            let Some(compound) = compound(part) else {
                continue;
            };
            if selectors.len() >= MAX_SELECTORS {
                return Err(Error::Limit(Limit::Selectors));
            }
            let (kind, key) = match (compound.id, compound.classes.first().copied().flatten()) {
                (Some(id), _) => (0, id),
                (None, Some(class)) => (1, class),
                (None, None) => match compound.tag {
                    Some(tag) => (2, tag),
                    None => (3, ""),
                },
            };
            let order = u32::try_from(selectors.len()).unwrap_or(u32::MAX);
            selectors
                .try_push(Selector {
                    kind,
                    key,
                    compound,
                    rule: index,
                    order,
                })
                .map_err(|_| Error::Memory)?;
        }
    }
    reader.work.charge(sorting(selectors.len()))?;
    selectors.sort_unstable_by(|a, b| (a.kind, a.key, a.order).cmp(&(b.kind, b.key, b.order)));
    Ok(Sheets { selectors, rules })
}

impl Sheets<'_> {
    pub(crate) fn len(&self) -> usize {
        self.selectors.len()
    }

    /// A rule's normal and important values.
    pub(crate) fn rule(&self, rule: u32) -> Option<(Span, Span)> {
        self.rules.get(rule as usize).copied()
    }
}

/// One selector of the subset, or none: a combinator, an attribute or
/// pseudo-class, or more than four classes leaves it unmatched.
fn compound(part: &[Component]) -> Option<Compound<'_>> {
    let part = trimmed(part);
    let mut out = Compound {
        tag: None,
        id: None,
        classes: [None; 4],
        specificity: (0, 0, 0),
    };
    let mut at = 0;
    match part.first()? {
        Component::Token(Token::Ident(name)) => {
            out.tag = Some(name);
            out.specificity.2 = 1;
            at = 1;
        }
        Component::Token(Token::Delim('*')) => at = 1,
        _ => {}
    }
    let mut classes = 0;
    while let Some(component) = part.get(at) {
        match component {
            Component::Token(Token::Hash { value, id: true }) if out.id.is_none() => {
                out.id = Some(value);
                out.specificity.0 = 1;
                at += 1;
            }
            Component::Token(Token::Delim('.')) => {
                let Some(Component::Token(Token::Ident(class))) = part.get(at + 1) else {
                    return None;
                };
                *out.classes.get_mut(classes)? = Some(class);
                classes += 1;
                out.specificity.1 += 1;
                at += 2;
            }
            _ => return None,
        }
    }
    Some(out)
}

/// An element's `id` and `class`, read once for matching.
#[derive(Clone, Copy)]
pub(crate) struct Names<'d> {
    pub(crate) id: Option<&'d str>,
    pub(crate) class: &'d str,
}

impl<'d> Names<'d> {
    pub(crate) fn of(element: &'d Element, work: &Work) -> Result<Self, Error> {
        Ok(Self {
            id: attribute::get(element, "id", work)?,
            class: attribute::get(element, "class", work)?.unwrap_or(""),
        })
    }
}

fn matches(
    compound: &Compound<'_>,
    element: &Element,
    names: Names<'_>,
    work: &Work,
) -> Result<bool, Error> {
    if compound.tag.is_some_and(|tag| element.name.as_str() != tag) {
        return Ok(false);
    }
    if compound.id.is_some_and(|id| names.id != Some(id)) {
        return Ok(false);
    }
    let class = names.class;
    for wanted in compound.classes.iter().flatten() {
        work.charge(class.len())?;
        if !class.split_ascii_whitespace().any(|c| c == *wanted) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Scratch for matching, kept across elements.
pub(crate) struct Matching {
    /// Rule, specificity and order of each selector matched.
    pub(crate) matched: BudgetVec<(u32, (u16, u16, u16), u32)>,
    /// Which element each selector was last tried for.
    tested: BudgetVec<u32>,
    stamp: u32,
}

impl Matching {
    pub(crate) fn new(memory: &Budget, selectors: usize) -> Result<Self, Error> {
        Ok(Self {
            matched: BudgetVec::new(memory).map_err(|_| Error::Memory)?,
            tested: BudgetVec::filled(memory, selectors, 0).map_err(|_| Error::Memory)?,
            stamp: 0,
        })
    }
}

/// The rules matching `element`, each once at its highest specificity and
/// order, in cascade order: only selectors keyed by its id, its classes,
/// its type or nothing are tried, each at most once.
pub(crate) fn match_rules(
    element: &Element,
    names: Names<'_>,
    sheets: &Sheets<'_>,
    scratch: &mut Matching,
    work: &Work,
) -> Result<(), Error> {
    scratch.matched.clear();
    if sheets.selectors.is_empty() {
        return Ok(());
    }
    scratch.stamp = scratch.stamp.wrapping_add(1);
    if scratch.stamp == 0 {
        scratch.tested.iter_mut().for_each(|s| *s = 0);
        scratch.stamp = 1;
    }
    let try_key = |kind: u8, key: &str, scratch: &mut Matching| -> Result<(), Error> {
        work.charge(search(key.len(), sheets.selectors.len()))?;
        let start = sheets
            .selectors
            .partition_point(|s| (s.kind, s.key) < (kind, key));
        for (index, selector) in sheets.selectors.iter().enumerate().skip(start) {
            if selector.kind != kind || selector.key != key {
                break;
            }
            work.charge(1)?;
            let Some(tested) = scratch.tested.get_mut(index) else {
                continue;
            };
            if *tested == scratch.stamp {
                continue;
            }
            *tested = scratch.stamp;
            if matches(&selector.compound, element, names, work)? {
                scratch
                    .matched
                    .try_push((selector.rule, selector.compound.specificity, selector.order))
                    .map_err(|_| Error::Memory)?;
            }
        }
        Ok(())
    };
    if let Some(id) = names.id {
        try_key(0, id, scratch)?;
    }
    for class in names.class.split_ascii_whitespace() {
        try_key(1, class, scratch)?;
    }
    try_key(2, element.name.as_str(), scratch)?;
    try_key(3, "", scratch)?;
    // One rule matched by several selectors applies once, at its last
    // place in the cascade.
    let matched = &mut scratch.matched;
    work.charge(sorting(matched.len()))?;
    matched.sort_unstable();
    let mut kept = 0;
    for index in 0..matched.len() {
        let next_same = matched
            .get(index + 1)
            .zip(matched.get(index))
            .is_some_and(|(next, this)| next.0 == this.0);
        if next_same {
            continue;
        }
        if let Some(entry) = matched.get(index).copied() {
            if let Some(slot) = matched.get_mut(kept) {
                *slot = entry;
            }
            kept += 1;
        }
    }
    matched.truncate(kept);
    work.charge(sorting(kept))?;
    matched.sort_unstable_by_key(|&(_, specificity, order)| (specificity, order));
    Ok(())
}

/// An element's own values, in cascade order: presentation attributes,
/// matched rules, the `style` attribute, then the important ones.
pub(crate) struct Own<'a> {
    pub(crate) presentation: Dense,
    pub(crate) inline: Option<&'a str>,
}

/// The winning values of `own` and the rules in `scratch`, stored.
pub(crate) fn winners(
    own: Own<'_>,
    sheets: &Sheets<'_>,
    scratch: &Matching,
    reader: &mut Reader<'_>,
    pool: &mut BudgetVec<(Property, Value)>,
) -> Result<Span, Error> {
    let mut dense = own.presentation;
    let (mut inline, mut inline_important) = (Dense::EMPTY, Dense::EMPTY);
    if let Some(text) = own.inline {
        let parsed =
            td_css::syntax::parse_declarations_with_budget(text, reader.memory).map_err(css)?;
        for declaration in parsed.value().iter() {
            reader.work.charge(1)?;
            let Some(property) = declared_property(declaration.name()) else {
                continue;
            };
            if let Some(value) = declare(reader, property, declaration.value())? {
                if declaration.important() {
                    inline_important.set(property, value);
                } else {
                    inline.set(property, value);
                }
            }
        }
    }
    for important in [false, true] {
        for &(rule, _, _) in scratch.matched.iter() {
            let Some((normal, strong)) = sheets.rule(rule) else {
                continue;
            };
            let span = if important { strong } else { normal };
            reader.work.charge(span.len as usize)?;
            dense.over(span.slice(pool));
        }
        dense.merge(if important {
            &inline_important
        } else {
            &inline
        });
    }
    dense.store(pool)
}

/// A presentation attribute's value, read; the accessor charged it.
pub(crate) fn presentation(
    dense: &mut Dense,
    reader: &mut Reader<'_>,
    property: Property,
    text: &str,
) -> Result<(), Error> {
    let parsed = td_css::syntax::parse_components_with_budget(text, reader.memory).map_err(css)?;
    if let Some(value) = declare(reader, property, parsed.value())? {
        dense.set(property, value);
    }
    Ok(())
}
