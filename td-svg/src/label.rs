//! Local object bounds for simple SVG graphics, in user units.
//! Text uses one horizontal run of fixed-width cells.
use crate::{attribute, number, style, Error, Rect, Work};
use td_alloc::Budget;
use td_css::syntax::{self, Component, Token};
use td_html::document::{Document, Element, Namespace, NodeId};

/// The most work one synchronous measurement may take.
pub const MAX_BOUNDS_WORK: u64 = 1 << 17;

/// Whether the label may need its page's variables. A probe that
/// exhausts the bound can skip the page lookup: measurement will fail
/// reading the same attributes.
pub fn label_uses_variables(element: &Element) -> (bool, u64) {
    let (result, spent) = measure(|work| {
        for key in ["font-size", "style"] {
            if attribute::get(element, key, work)?.is_some_and(td_css::variables::may_reference) {
                return Ok(true);
            }
        }
        Ok(false)
    });
    (result.unwrap_or(false), spent)
}

/// The object's own untransformed box, excluding stroke and filters.
/// No box for an unsupported element. Return the charge even on refusal.
pub fn object_bounds(
    doc: &Document,
    id: NodeId,
    memory: &Budget,
    properties: Option<&crate::CustomProperties>,
) -> (Result<Option<Rect>, Error>, u64) {
    measure(|work| bounds(doc, id, memory, work, properties))
}

/// Size in user units, including when the text has no ink or is empty.
pub fn label_font_size(
    element: &Element,
    memory: &Budget,
    properties: Option<&crate::CustomProperties>,
) -> (Result<f64, Error>, u64) {
    measure(|work| metrics(element, memory, work, properties, false).map(|(size, _)| size))
}

fn measure<T>(read: impl FnOnce(&Work) -> Result<T, Error>) -> (Result<T, Error>, u64) {
    let work = Work {
        used: core::cell::Cell::new(0),
        limit: MAX_BOUNDS_WORK,
    };
    let result = read(&work);
    (result, work.used().min(MAX_BOUNDS_WORK))
}

fn coordinate(element: &Element, name: &str, work: &Work) -> Result<f64, Error> {
    Ok(attribute::get(element, name, work)?
        .and_then(number::absolute)
        .unwrap_or(0.0))
}

fn bounds(
    doc: &Document,
    id: NodeId,
    memory: &Budget,
    work: &Work,
    properties: Option<&crate::CustomProperties>,
) -> Result<Option<Rect>, Error> {
    let Some(e) = doc
        .node(id)
        .and_then(|n| n.element())
        .filter(|e| e.namespace == Namespace::Svg)
    else {
        return Ok(None);
    };
    let length = |name| coordinate(e, name, work);
    let (x, y, width, height) = match e.name.as_str() {
        "text" => return run(doc, id, e, memory, work, properties).map(|(rect, _)| Some(rect)),
        "rect" => (
            length("x")?,
            length("y")?,
            length("width")?,
            length("height")?,
        ),
        "circle" | "ellipse" => {
            let (rx, ry) = if e.name.as_str() == "circle" {
                let r = length("r")?;
                (r, r)
            } else {
                let radius =
                    |name| attribute::get(e, name, work).map(|s| s.and_then(number::absolute));
                let (rx, ry) = (radius("rx")?, radius("ry")?);
                (rx.or(ry).unwrap_or(0.0), ry.or(rx).unwrap_or(0.0))
            };
            (length("cx")? - rx, length("cy")? - ry, 2.0 * rx, 2.0 * ry)
        }
        "line" => {
            let (x1, x2, y1, y2) = (length("x1")?, length("x2")?, length("y1")?, length("y2")?);
            (x1.min(x2), y1.min(y2), (x2 - x1).abs(), (y2 - y1).abs())
        }
        _ => return Ok(None),
    };
    Ok(Some(if width < 0.0 || height < 0.0 {
        Rect::ZERO
    } else {
        Rect {
            x: x as f32,
            y: y as f32,
            width: width as f32,
            height: height as f32,
        }
        .clamped()
    }))
}

fn anchor(text: &str) -> Option<f64> {
    if text.eq_ignore_ascii_case("start") {
        Some(0.0)
    } else if text.eq_ignore_ascii_case("middle") {
        Some(0.5)
    } else if text.eq_ignore_ascii_case("end") {
        Some(1.0)
    } else {
        None
    }
}

fn css_size(value: &Component, presentation: bool) -> Option<f64> {
    let (number, scale) = match value {
        Component::Token(Token::Dimension(n, unit)) => (n, number::unit_px(unit)?),
        Component::Token(Token::Percentage(n)) => (n, 0.16),
        Component::Token(Token::Number(n)) if presentation => (n, 1.),
        Component::Token(Token::Number(n)) if n.representation.parse::<f64>().ok()? == 0.0 => {
            return Some(0.0)
        }
        _ => return None,
    };
    let size = number.representation.parse::<f64>().ok()? * scale;
    (size >= 0.0 && size.is_finite()).then_some(number::clamp(size))
}

fn variable_size(
    values: &[Component],
    presentation: bool,
    memory: &Budget,
    work: &Work,
    properties: Option<&crate::CustomProperties>,
) -> Result<Option<f64>, Error> {
    let td_css::variables::Substitution::Tokens(tokens) =
        style::substitute(memory, work, properties, values)?
    else {
        return Ok(None);
    };
    let [value] = style::trimmed(&tokens) else {
        return Ok(None);
    };
    Ok(css_size(value, presentation))
}

fn declared_size(
    element: &Element,
    memory: &Budget,
    work: &Work,
    properties: Option<&crate::CustomProperties>,
) -> Result<Option<f64>, Error> {
    let Some(text) = attribute::get(element, "font-size", work)? else {
        return Ok(None);
    };
    if td_css::variables::may_reference(text) {
        let value = syntax::parse_components_with_budget(text, memory).map_err(style::css)?;
        return variable_size(value.value(), true, memory, work, properties);
    }
    Ok(number::length(text).map(|n| n.of(16.)).filter(|s| *s >= 0.))
}

fn metrics(
    element: &Element,
    memory: &Budget,
    work: &Work,
    properties: Option<&crate::CustomProperties>,
    with_anchor: bool,
) -> Result<(f64, f64), Error> {
    let mut size = declared_size(element, memory, work, properties)?.unwrap_or(16.);
    let mut align = if with_anchor {
        attribute::get(element, "text-anchor", work)?
            .and_then(|s| anchor(s.trim()))
            .unwrap_or(0.0)
    } else {
        0.0
    };
    if let Some(text) = attribute::get(element, "style", work)? {
        let declarations =
            syntax::parse_declarations_with_budget(text, memory).map_err(style::css)?;
        let mut size_important = false;
        let mut align_important = false;
        for d in declarations.value().iter() {
            work.charge(1)?;
            let [value] = d.value() else { continue };
            if d.name().eq_ignore_ascii_case("font-size") && (d.important() || !size_important) {
                let px = if matches!(value, Component::Function { .. }) {
                    variable_size(d.value(), false, memory, work, properties)?
                } else {
                    css_size(value, false)
                };
                if let Some(px) = px {
                    size = px;
                    size_important = d.important();
                }
            } else if with_anchor
                && d.name().eq_ignore_ascii_case("text-anchor")
                && (d.important() || !align_important)
            {
                if let Component::Token(Token::Ident(word)) = value {
                    if let Some(a) = anchor(word) {
                        align = a;
                        align_important = d.important();
                    }
                }
            }
        }
    }
    Ok((size, align))
}

fn run(
    doc: &Document,
    id: NodeId,
    element: &Element,
    memory: &Budget,
    work: &Work,
    properties: Option<&crate::CustomProperties>,
) -> Result<(Rect, usize), Error> {
    let (size, align) = metrics(element, memory, work, properties, true)?;
    let mut count = 0usize;
    cells(doc, id, work, |_| {
        count += 1;
        Ok(())
    })?;
    if count == 0 || size == 0.0 {
        return Ok((Rect::ZERO, 0));
    }
    let x = coordinate(element, "x", work)? + coordinate(element, "dx", work)?;
    let y = coordinate(element, "y", work)? + coordinate(element, "dy", work)?;
    let width = size * 0.5 * count as f64;
    Ok((
        Rect {
            x: (x - width * align) as f32,
            y: (y - size * 13.0 / 16.0) as f32,
            width: width as f32,
            height: size as f32,
        }
        .clamped(),
        count,
    ))
}

/// A row run repeated down a band of equal scanlines becomes one
/// rectangle. The usual shape path handles fill, clip and transforms.
fn glyph(
    rows: &[u8; 16],
    x: f64,
    y: f64,
    px: f64,
    sink: &mut crate::path::Sink<'_>,
) -> Result<(), Error> {
    let mut top = 0;
    for band in rows.chunk_by(|a, b| a == b) {
        let Some(&bits) = band.first() else { continue };
        let mut col = 0;
        while col < 8 {
            if bits & (0x80 >> col) == 0 {
                col += 1;
                continue;
            }
            let left = col;
            while col < 8 && bits & (0x80 >> col) != 0 {
                col += 1;
            }
            crate::path::rect(
                (
                    x + f64::from(left) * px,
                    y + top as f64 * px,
                    f64::from(col - left) * px,
                    band.len() as f64 * px,
                ),
                (0., 0.),
                sink,
            )?;
        }
        top += band.len();
    }
    Ok(())
}

pub(crate) fn outline(
    doc: &Document,
    id: NodeId,
    element: &Element,
    memory: &Budget,
    face: &crate::LabelFace,
    properties: Option<&crate::CustomProperties>,
    sink: &mut crate::path::Sink<'_>,
) -> Result<(), Error> {
    let work = sink.work;
    let (rect, count) = run(doc, id, element, memory, work, properties)?;
    // At most four runs of ink on each of sixteen rows in a cell.
    if count > crate::MAX_LABEL_CELLS || rect.height <= 0.0 || rect.width <= 0.0 {
        return Ok(());
    }
    let px = f64::from(rect.height) / 16.;
    let mut x = f64::from(rect.x);
    cells(doc, id, work, |scalar| {
        work.charge(8 * 16)?;
        let pos = (scalar as usize).checked_sub(b' ' as usize);
        if let Some(rows) = pos
            .and_then(|i| face.get(i))
            .or_else(|| face.get(usize::from(b'?' - b' ')))
        {
            glyph(rows, x, f64::from(rect.y), px, sink)?;
        }
        x += 8. * px;
        Ok(())
    })
}

/// Collapse spaces across text node and tspan boundaries. Descriptive
/// elements are outside the run.
fn cells(
    doc: &Document,
    id: NodeId,
    work: &Work,
    mut visit: impl FnMut(char) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut started = false;
    let mut space = false;
    let mut next = doc.node(id).and_then(|n| n.first_child());
    while let Some(mut at) = next {
        work.charge(1)?;
        let Some(node) = doc.node(at) else { break };
        if let Some(text) = node.text() {
            work.charge(text.len())?;
            for c in text.chars() {
                if matches!(c, ' ' | '\t' | '\r' | '\n' | '\x0c') {
                    space = started;
                } else {
                    if space {
                        visit(' ')?;
                        space = false;
                    }
                    visit(c)?;
                    started = true;
                }
            }
        } else if node
            .element()
            .is_some_and(|e| e.namespace == Namespace::Svg && e.name.as_str() == "tspan")
            && node.first_child().is_some()
        {
            next = node.first_child();
            continue;
        }
        loop {
            let Some(n) = doc.node(at) else { return Ok(()) };
            if let Some(sibling) = n.next_sibling() {
                next = Some(sibling);
                break;
            }
            let Some(parent) = n.parent().filter(|p| *p != id) else {
                return Ok(());
            };
            at = parent;
        }
    }
    Ok(())
}
