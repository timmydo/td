//! Form controls as a page lays and paints them (td-web/DESIGN.md §10,
//! "Form controls"): an `input`, a `select` and a `textarea` are replaced
//! boxes (td-layout), each sized here from its attributes and the page's
//! font, and painted in the state the markup gives it, its value or
//! placeholder, a box checked, an option chosen.

use td_css::ComputedStyle;
use td_html::document::{Document, Namespace, NodeId};
use td_layout::block::IntrinsicSize;
use td_layout::inline::{FontMetrics, UNIT};

use crate::tree::Tree;

/// The widest `size`, `cols` and `rows` a control is laid at.
const MAX_CHARACTERS: u32 = 1000;
/// The most of a select's children and its groups' children looked at,
/// options or not, and of an option's children: work bounded however
/// many nodes a page puts there.
const MAX_SELECT_NODES: usize = 1024;
const MAX_OPTION_NODES: usize = 64;
/// The most scalars of a label measured or painted; a text field's
/// value has `MAX_FIELD`.
pub const MAX_LABEL: usize = 256;
/// The most scalars of an option's text read for its label, white space
/// that collapses to nothing among them.
const MAX_LABEL_SCAN: usize = 4 * MAX_LABEL;
/// A field's border and its padding across and down, in CSS px.
pub const BORDER: u32 = 1;
pub const FIELD_PADDING: (u32, u32) = (2, 1);
pub const BUTTON_PADDING: (u32, u32) = (6, 1);
/// A check box's or radio button's side, and a select's arrow's room.
pub const CHECK: u32 = 13;
pub const ARROW: u32 = 16;

/// What a control shows, as its markup gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control<'a> {
    /// A one-line field: its value, else its placeholder, `size`
    /// characters wide; a password's value shown as bullets.
    Field {
        value: &'a str,
        placeholder: &'a str,
        size: u32,
        masked: bool,
    },
    /// A check box or radio button.
    Check { radio: bool, checked: bool },
    /// A button `input`: its label.
    Button { label: &'a str },
    /// A drop-down list: the option it shows, if any.
    Select { chosen: Option<NodeId> },
    /// A text area: its text, else its placeholder, `cols` wide and
    /// `rows` high.
    Area {
        text: &'a str,
        placeholder: &'a str,
        cols: u32,
        rows: u32,
    },
}

/// What a page's controls hold that their markup does not, as the person
/// changed them: a box checked or cleared, an option chosen, a field's
/// text typed and, focused, edited. A caller's;
/// none by default.
pub trait State: core::fmt::Debug {
    /// Whether check box or radio button `node` is checked, if changed.
    fn checked(&self, _document: &Document, _node: NodeId) -> Option<bool> {
        None
    }
    /// The option select `node` shows, if changed.
    fn chosen(&self, _document: &Document, _node: NodeId) -> Option<NodeId> {
        None
    }
    /// The text field `node` holds as the person typed it, if changed.
    fn typed(&self, _node: NodeId) -> Option<&str> {
        None
    }
    /// Text field `node`'s caret and selection, while it is edited.
    fn editing(&self, _node: NodeId) -> Option<Editing> {
        None
    }
}

/// A text field being edited: its caret and the selection's other end,
/// in scalar columns of its text, and whether a password's characters
/// are shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Editing {
    pub caret: usize,
    pub anchor: Option<usize>,
    pub shown: bool,
}

/// The most bytes a text field's value holds as edited; the scalars a
/// field's measures walk.
pub const MAX_FIELD: usize = 4096;

/// The caret's width, in 1/64 CSS px: one CSS px.
pub const CARET: u32 = UNIT;

/// The most scalars of a field's value looked at for its text: what a
/// value of control characters costs a walk.
pub const MAX_FIELD_SCAN: usize = 4 * MAX_FIELD;

/// A value's scalars as a text field holds them, the one rule paint, a
/// click and td-web's editor share: what one line and HTML's value
/// sanitization drop (control characters, line breaks among them, and
/// line and paragraph separators) passed by, at most `MAX_FIELD` bytes
/// kept of the first `MAX_FIELD_SCAN` scalars.
pub fn field_scalars(value: &str) -> impl Iterator<Item = char> + '_ {
    let mut bytes = 0usize;
    value
        .chars()
        .take(MAX_FIELD_SCAN)
        .filter(|&c| field_keeps(c))
        .take_while(move |c| {
            bytes += c.len_utf8();
            bytes <= MAX_FIELD
        })
}

/// Whether a text field keeps scalar `c`: not a control character nor a
/// line or paragraph separator.
pub fn field_keeps(c: char) -> bool {
    !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}')
}

/// A field's scalars as shown, each with its advance in 1/64 CSS px, a
/// masked one's as bullets.
fn shown_advances<'a>(
    measure: &'a mut dyn FontMetrics,
    style: &'a ComputedStyle,
    text: &'a str,
    masked: bool,
) -> impl Iterator<Item = (char, u32)> + 'a {
    field_scalars(text).map(move |c| {
        let shown = if masked { '•' } else { c };
        (shown, measure.advance(style, shown))
    })
}

/// The width of a field's first `columns` scalars as shown, in 1/64 CSS
/// px.
pub fn field_advance(
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
    text: &str,
    masked: bool,
    columns: usize,
) -> u32 {
    shown_advances(measure, style, text, masked)
        .take(columns)
        .fold(0u32, |sum, (_, advance)| sum.saturating_add(advance))
}

/// How far a field's text is scrolled left, in 1/64 CSS px, its caret at
/// `caret` and `room` across for its text: none while the caret fits,
/// else so far that it stands at the right edge.
pub fn field_scroll(
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
    text: &str,
    masked: bool,
    caret: usize,
    room: u32,
) -> u32 {
    let at = field_advance(measure, style, text, masked, caret);
    at.saturating_add(CARET).saturating_sub(room)
}

/// The column nearest `x` along a field's text, in 1/64 CSS px from its
/// first scalar's left edge: where a click puts the caret.
pub fn field_column(
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
    text: &str,
    masked: bool,
    x: u32,
) -> usize {
    let mut left = 0u32;
    let mut column = 0;
    for (_, advance) in shown_advances(measure, style, text, masked) {
        if x < left.saturating_add(advance / 2) {
            return column;
        }
        left = left.saturating_add(advance);
        column += 1;
    }
    column
}

/// The column a click puts a field's caret at: `x` CSS px from the left
/// of its box `width` CSS px wide, its text scrolled as paint scrolls it
/// for the caret at `caret`.
pub fn field_hit(
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
    text: &str,
    masked: bool,
    caret: usize,
    (width, x): (f64, f64),
) -> usize {
    let inset = f64::from(BORDER + FIELD_PADDING.0);
    let room = ((width - 2.0 * inset).max(0.0) * f64::from(UNIT)) as u32;
    let scroll = field_scroll(measure, style, text, masked, caret, room);
    let along = ((x - inset).max(0.0) * f64::from(UNIT)) as u32;
    field_column(measure, style, text, masked, along.saturating_add(scroll))
}

/// The first column of a field's text whose right edge lies past
/// `scroll`, with its left edge, in 1/64 CSS px: where drawing a scrolled
/// field starts.
pub fn field_first(
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
    text: &str,
    masked: bool,
    scroll: u32,
) -> (usize, u32) {
    let mut left = 0u32;
    for (column, (_, advance)) in shown_advances(measure, style, text, masked).enumerate() {
        let right = left.saturating_add(advance);
        if right > scroll {
            return (column, left);
        }
        left = right;
    }
    (field_scalars(text).count(), left)
}

/// No control changed: each as its markup gives it.
#[derive(Debug)]
pub struct Unchanged;

impl State for Unchanged {}

impl Control<'_> {
    /// The control `node` as `state` holds it.
    pub fn with(self, document: &Document, node: NodeId, state: &dyn State) -> Self {
        match self {
            Control::Check { radio, checked } => Control::Check {
                radio,
                checked: state.checked(document, node).unwrap_or(checked),
            },
            Control::Select { chosen } => Control::Select {
                chosen: state.chosen(document, node).or(chosen),
            },
            other => other,
        }
    }
}

/// The option of select `node` after `from` (`forward`) or before it,
/// passing by disabled ones, itself or by its group; from none, the
/// first or the last. None past either end: a select does not wrap.
pub fn step_option(
    document: &Document,
    node: NodeId,
    from: Option<NodeId>,
    forward: bool,
) -> Option<NodeId> {
    let enabled = |&(id, group): &(NodeId, bool)| !group && !has(document, id, "disabled");
    let mut previous = None;
    let mut passed = from.is_none();
    for (id, group) in options(document, node) {
        if Some(id) == from {
            if !forward {
                return previous;
            }
            passed = true;
            continue;
        }
        if !enabled(&(id, group)) {
            continue;
        }
        if forward && passed {
            return Some(id);
        }
        previous = Some(id);
    }
    // Backward from none: the last enabled one.
    (!forward && from.is_none()).then_some(previous).flatten()
}

/// The deepest a form owner is looked for above a control.
const MAX_OWNER_DEPTH: usize = 1024;

/// The form `node` belongs to: its nearest `form` ancestor, looked for at
/// most `MAX_OWNER_DEPTH` up; none outside any.
pub fn form_owner(document: &Document, node: NodeId) -> Option<NodeId> {
    let mut at = document.node(node)?.parent();
    for _ in 0..MAX_OWNER_DEPTH {
        let id = at?;
        if named(document, id, "form") {
            return Some(id);
        }
        at = document.node(id)?.parent();
    }
    None
}

/// Whether `node` is an element `control` gives a control for, found
/// without reading its options or text.
pub fn is_control(document: &Document, node: NodeId) -> bool {
    document
        .node(node)
        .and_then(|n| n.element())
        .is_some_and(|e| {
            let hidden = || {
                e.attribute("type")
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("hidden"))
            };
            e.namespace == Namespace::Html
                && match e.name.as_str() {
                    "input" => !hidden(),
                    "select" | "textarea" => true,
                    _ => false,
                }
        })
}

/// Whether control `node` is disabled, so takes neither focus nor input
/// (HTML §4.10.18.5): its own `disabled`, or a disabled `fieldset` above
/// it unless it lies in that fieldset's first `legend` child, which the
/// tree found in its one walk (`Tree::fieldset_disabled`): no ancestor
/// or sibling is looked at here, so layout and paint may ask it of every
/// control.
pub fn disabled(tree: &Tree, node: NodeId) -> bool {
    has(tree.document(), node, "disabled") || tree.fieldset_disabled(node)
}

/// Whether radio buttons `a` and `b` are one group, so checking one
/// clears the other: the same non-empty `name`, as written, and the same
/// form, or none (HTML §4.10.5.1.16). A radio with no name is alone.
pub fn same_group(document: &Document, a: NodeId, b: NodeId) -> bool {
    match (radio_name(document, a), radio_name(document, b)) {
        (Some(x), Some(y)) => x == y && form_owner(document, a) == form_owner(document, b),
        _ => false,
    }
}

/// The `name` of HTML radio button `node`, if it has a non-empty one: a
/// radio with none is in no group.
pub fn radio_name(document: &Document, node: NodeId) -> Option<&str> {
    let element = document.node(node)?.element()?;
    let radio = element.namespace == Namespace::Html
        && element.name == "input"
        && element
            .attribute("type")
            .is_some_and(|kind| kind.eq_ignore_ascii_case("radio"));
    element
        .attribute("name")
        .filter(|name| radio && !name.is_empty())
}

/// The control `node` is, if it is one td-layout lays as replaced.
pub fn control(document: &Document, node: NodeId) -> Option<Control<'_>> {
    let element = document.node(node)?.element()?;
    if element.namespace != Namespace::Html {
        return None;
    }
    let attribute = |name| element.attribute(name).unwrap_or("");
    match element.name.as_str() {
        "input" => {
            // An enumerated attribute, matched in any case and never
            // trimmed: ` hidden ` is no type, so a text field.
            let kind = attribute("type");
            let is = |name: &str| kind.eq_ignore_ascii_case(name);
            let button = |fallback| Control::Button {
                label: element.attribute("value").unwrap_or(fallback),
            };
            Some(if is("checkbox") || is("radio") {
                Control::Check {
                    radio: is("radio"),
                    checked: element.attribute("checked").is_some(),
                }
            } else if is("submit") {
                button("Submit")
            } else if is("reset") {
                button("Reset")
            } else if is("button") {
                button("")
            } else if is("image") {
                Control::Button {
                    label: element
                        .attribute("alt")
                        .or(element.attribute("value"))
                        .unwrap_or("Submit"),
                }
            } else if is("file") {
                Control::Button {
                    label: "Choose file",
                }
            } else if is("hidden") {
                return None;
            } else {
                Control::Field {
                    value: attribute("value"),
                    placeholder: attribute("placeholder"),
                    size: count(element.attribute("size"), 20),
                    masked: is("password"),
                }
            })
        }
        "select" => Some(Control::Select {
            chosen: chosen(document, node),
        }),
        "textarea" => Some(Control::Area {
            text: document
                .children(node)
                .find_map(|(_, child)| child.text())
                .unwrap_or(""),
            placeholder: attribute("placeholder"),
            cols: count(element.attribute("cols"), 20),
            rows: count(element.attribute("rows"), 2),
        }),
        _ => None,
    }
}

/// A positive integer attribute, within `MAX_CHARACTERS`, else `default`
/// (HTML's rules for parsing non-negative integers: leading white space
/// and a `+` skipped, digits up to anything else, zero refused here).
fn count(value: Option<&str>, default: u32) -> u32 {
    match value.and_then(non_negative) {
        None | Some(0) => default,
        Some(n) => u32::try_from(n).unwrap_or(u32::MAX).min(MAX_CHARACTERS),
    }
}

/// An attribute read by HTML's rules for parsing non-negative integers
/// (§2.3.4.1): ASCII white space and a `+` skipped, then digits up to
/// anything else; none without a digit, and past `usize` the most.
pub fn non_negative(value: &str) -> Option<usize> {
    let rest = value.trim_start_matches([' ', '\t', '\n', '\x0c', '\r']);
    // A `-` is the integer rules' sign: only a negative value fails, so
    // `-0` is zero.
    let (negative, digits) = match rest.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, rest.strip_prefix('+').unwrap_or(rest)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let d = digits.get(..end).filter(|d| !d.is_empty())?;
    let n = d.parse::<usize>().unwrap_or(usize::MAX);
    (!negative || n == 0).then_some(n)
}

/// Whether `id` is an HTML element named `name`.
fn named(document: &Document, id: NodeId, name: &str) -> bool {
    document
        .node(id)
        .and_then(|n| n.element())
        .is_some_and(|e| e.namespace == Namespace::Html && e.name == name)
}

/// Whether `id` has the attribute `name`.
fn has(document: &Document, id: NodeId, name: &str) -> bool {
    document
        .node(id)
        .and_then(|n| n.element())
        .is_some_and(|e| e.attribute(name).is_some())
}

/// Each option of select `node`, its own and its groups', in order, with
/// whether its group is disabled; at most `MAX_SELECT_NODES` nodes looked
/// at, options or not.
fn options(document: &Document, node: NodeId) -> impl Iterator<Item = (NodeId, bool)> + '_ {
    document
        .children(node)
        .flat_map(move |(id, _)| {
            let group = named(document, id, "optgroup");
            // A group is yielded too, so it counts against the bound,
            // then passed by as no option.
            let own = core::iter::once((id, false));
            let disabled = group && has(document, id, "disabled");
            let grouped = group
                .then(|| {
                    document
                        .children(id)
                        .map(move |(child, _)| (child, disabled))
                })
                .into_iter()
                .flatten();
            own.chain(grouped)
        })
        .take(MAX_SELECT_NODES)
        .filter(move |&(id, _)| named(document, id, "option"))
}

/// The option a select shows: the last marked `selected`, else the first
/// not disabled, itself or by its group (HTML §4.10.7's selectedness for
/// a drop-down box), else none.
fn chosen(document: &Document, node: NodeId) -> Option<NodeId> {
    let (mut selected, mut enabled) = (None, None);
    for (id, group) in options(document, node) {
        if has(document, id, "selected") {
            selected = Some(id);
        } else if enabled.is_none() && !group && !has(document, id, "disabled") {
            enabled = Some(id);
        }
    }
    selected.or(enabled)
}

/// An option's label as scalars: its `label` attribute as written when
/// it is not empty, else its text (its text children, comments passed
/// by), its ASCII white space stripped and collapsed to single spaces
/// (HTML §4.10.10). At most `MAX_LABEL`.
pub fn label(document: &Document, option: NodeId) -> impl Iterator<Item = char> + '_ {
    let written = document
        .node(option)
        .and_then(|n| n.element())
        .and_then(|e| e.attribute("label"))
        .filter(|label| !label.is_empty());
    let text = written.is_none().then(|| {
        Collapsed::new(
            document
                .children(option)
                .take(MAX_OPTION_NODES)
                .filter_map(|(_, child)| child.text())
                .flat_map(str::chars)
                .take(MAX_LABEL_SCAN),
        )
    });
    written
        .into_iter()
        .flat_map(str::chars)
        .chain(text.into_iter().flatten())
        .take(MAX_LABEL)
}

/// Scalars with ASCII white space stripped from both ends and each run of
/// it within made one space.
struct Collapsed<I> {
    inner: I,
    /// A space owed before the next scalar that is not one.
    owed: bool,
    /// Some scalar has been given: a leading run is not owed.
    begun: bool,
    /// A scalar read past a run, given after its space.
    next: Option<char>,
}

impl<I: Iterator<Item = char>> Collapsed<I> {
    fn new(inner: I) -> Self {
        Self {
            inner,
            owed: false,
            begun: false,
            next: None,
        }
    }
}

impl<I: Iterator<Item = char>> Iterator for Collapsed<I> {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        if let Some(c) = self.next.take() {
            return Some(c);
        }
        loop {
            let c = self.inner.next()?;
            if c.is_ascii_whitespace() {
                self.owed = self.begun;
                continue;
            }
            self.begun = true;
            if core::mem::take(&mut self.owed) {
                self.next = Some(c);
                return Some(' ');
            }
            return Some(c);
        }
    }
}

/// The width of `scalars` in `style`'s font, in 1/64 CSS px: the first
/// `MAX_LABEL` taken, then control characters passed by, as `paint`
/// draws them.
pub fn width(
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
    scalars: impl Iterator<Item = char>,
) -> u32 {
    scalars
        .take(MAX_LABEL)
        .filter(|c| !c.is_control())
        .fold(0u32, |sum, c| sum.saturating_add(measure.advance(style, c)))
}

/// CSS px in 1/64.
const fn units(px: u32) -> u32 {
    px * UNIT
}

/// The baseline of a one-line control's text below the top of its box,
/// in 1/64 CSS px, its line centred down its content: what td-layout
/// aligns it by.
pub fn baseline(padding: (u32, u32), line: u32, ascent: u32, height: u32) -> u32 {
    let inset = units(BORDER + padding.1);
    let room = height.saturating_sub(2 * inset);
    inset + room.saturating_sub(line) / 2 + ascent
}

/// A one-line control's own baseline at its intrinsic height, below its
/// box's top, in 1/64 CSS px, which td-layout aligns its line's by: a
/// field's, a button input's and a select's, the text's. A check box and
/// a text area have none, their bottom on the line's baseline.
pub fn own_baseline(
    control: &Control<'_>,
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
) -> Option<u32> {
    let padding = match control {
        Control::Field { .. } | Control::Select { .. } => FIELD_PADDING,
        Control::Button { .. } => BUTTON_PADDING,
        Control::Check { .. } | Control::Area { .. } => return None,
    };
    Some(units(BORDER + padding.1).saturating_add(measure.line(style).baseline))
}

/// `control`'s intrinsic size, its border and padding within it, in
/// `style`'s font; a select's as wide as its widest option.
pub fn intrinsic(
    control: &Control<'_>,
    document: &Document,
    node: NodeId,
    measure: &mut dyn FontMetrics,
    style: &ComputedStyle,
) -> IntrinsicSize {
    let line = measure.line(style).height;
    let digit = measure.advance(style, '0');
    let framed = |inner_width: u32, inner_height: u32, padding: (u32, u32)| IntrinsicSize {
        width: Some(inner_width.saturating_add(units(2 * (BORDER + padding.0)))),
        height: Some(inner_height.saturating_add(units(2 * (BORDER + padding.1)))),
        ratio: None,
    };
    match *control {
        Control::Field { size, .. } => framed(digit.saturating_mul(size), line, FIELD_PADDING),
        Control::Check { .. } => IntrinsicSize {
            width: Some(units(CHECK)),
            height: Some(units(CHECK)),
            ratio: None,
        },
        Control::Button { label } => {
            framed(width(measure, style, label.chars()), line, BUTTON_PADDING)
        }
        Control::Select { .. } => {
            let widest = options(document, node)
                .map(|(option, _)| width(measure, style, label(document, option)))
                .max()
                .unwrap_or(0);
            framed(widest.saturating_add(units(ARROW)), line, FIELD_PADDING)
        }
        Control::Area { cols, rows, .. } => framed(
            digit.saturating_mul(cols),
            line.saturating_mul(rows),
            FIELD_PADDING,
        ),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn first(html: &str, name: &str) -> (td_html::document::Document, NodeId) {
        let document = td_html::document::parse(html).unwrap();
        let node = document
            .nodes()
            .find(|(_, n)| n.element().is_some_and(|e| e.name == name))
            .map(|(id, _)| id)
            .unwrap();
        (document, node)
    }

    fn of(html: &str, name: &str) -> Option<String> {
        let (document, node) = first(html, name);
        control(&document, node).map(|c| format!("{c:?}"))
    }

    #[test]
    fn each_input_type_is_its_control() {
        let field = |value: &str, placeholder: &str, size, masked| {
            Some(format!(
                "{:?}",
                Control::Field {
                    value,
                    placeholder,
                    size,
                    masked
                }
            ))
        };
        assert_eq!(
            of("<input value=v placeholder=p>", "input"),
            field("v", "p", 20, false)
        );
        assert_eq!(
            of("<input type=PassWord size=8>", "input"),
            field("", "", 8, true)
        );
        assert_eq!(
            of("<input type=whatever size=0>", "input"),
            field("", "", 20, false)
        );
        assert_eq!(
            of("<input type=search size=' +5x'>", "input"),
            field("", "", 5, false)
        );
        assert_eq!(
            of("<input type=text size=99999>", "input"),
            field("", "", MAX_CHARACTERS, false)
        );
        assert_eq!(
            of("<input size=99999999999999>", "input"),
            field("", "", MAX_CHARACTERS, false)
        );
        assert_eq!(of("<input size=-3>", "input"), field("", "", 20, false));
        // Never trimmed: no type, so a field, not hidden.
        assert_eq!(
            of("<input type=' hidden ' value=v>", "input"),
            field("v", "", 20, false)
        );
        let check = |radio, checked| Some(format!("{:?}", Control::Check { radio, checked }));
        assert_eq!(
            of("<input type=checkbox checked>", "input"),
            check(false, true)
        );
        assert_eq!(of("<input type=radio>", "input"), check(true, false));
        let button = |label| Some(format!("{:?}", Control::Button { label }));
        assert_eq!(of("<input type=submit>", "input"), button("Submit"));
        assert_eq!(of("<input type=submit value=Go>", "input"), button("Go"));
        assert_eq!(of("<input type=reset>", "input"), button("Reset"));
        assert_eq!(of("<input type=button>", "input"), button(""));
        assert_eq!(
            of("<input type=image alt=Search>", "input"),
            button("Search")
        );
        assert_eq!(of("<input type=file>", "input"), button("Choose file"));
        assert_eq!(of("<input type=hidden value=x>", "input"), None);
        assert_eq!(of("<p>not one</p>", "p"), None);
    }

    /// The label of the option a select shows, if any.
    fn shown(html: &str) -> Option<String> {
        let (document, node) = first(html, "select");
        match control(&document, node) {
            Some(Control::Select { chosen }) => chosen.map(|id| label(&document, id).collect()),
            _ => None,
        }
    }

    #[test]
    fn a_select_shows_the_last_option_marked_selected_else_its_first_enabled() {
        assert_eq!(
            shown("<select><option> one <option>two</select>").as_deref(),
            Some("one")
        );
        assert_eq!(
            shown(
                "<select><optgroup label=g><option>a<option selected>b</optgroup>\
                 <option selected label=' C '>c</select>"
            )
            .as_deref(),
            Some(" C "),
            "a label as written"
        );
        assert_eq!(
            shown("<select><option label=''>text</select>").as_deref(),
            Some("text"),
            "an empty label is none"
        );
        assert_eq!(
            shown(
                "<select><option disabled>Choose<optgroup disabled><option>x</optgroup>\
                 <option>Alpha</select>"
            )
            .as_deref(),
            Some("Alpha")
        );
        assert_eq!(shown("<select><option disabled>only</select>"), None);
        assert_eq!(shown("<select></select>"), None);
    }

    #[test]
    fn an_options_text_is_its_text_children_collapsed_comments_passed_by() {
        assert_eq!(
            shown("<select><option>\n  United\n\t  States <!-- c -->of<!--x--> America\n</select>")
                .as_deref(),
            Some("United States of America")
        );
        assert_eq!(
            shown("<select><option> <!-- c -->One</select>").as_deref(),
            Some("One")
        );
    }

    #[test]
    fn a_selects_walk_is_bounded_however_many_nodes_it_holds() {
        let comments = "<!---->".repeat(MAX_SELECT_NODES);
        let html = format!("<select>{comments}<option>late</select>");
        assert_eq!(shown(&html), None, "past the bound: not looked at");
        let html = format!("<select><option>early{comments}</select>");
        assert_eq!(shown(&html).as_deref(), Some("early"));
        // Empty groups count against it as any node does.
        let groups = "<optgroup>".repeat(MAX_SELECT_NODES);
        let html = format!("<select>{groups}</optgroup><option>late</select>");
        assert_eq!(shown(&html), None, "past the bound: not looked at");
        // An option's white space read only to a bound.
        let spaces = " ".repeat(4 * MAX_LABEL_SCAN);
        let html = format!("<select><option>{spaces}late</select>");
        assert_eq!(shown(&html).as_deref(), Some(""));
    }

    #[test]
    fn stepping_a_select_passes_disabled_options_and_stops_at_its_ends() {
        let html = "<select><option>a<option disabled>b<optgroup disabled><option>c</optgroup>\
                    <option>d<option>e</select>";
        let (document, node) = first(html, "select");
        let named = |text: &str| {
            options(&document, node)
                .map(|(id, _)| id)
                .find(|&id| label(&document, id).eq(text.chars()))
        };
        let name = |id: Option<NodeId>| id.map(|id| label(&document, id).collect::<String>());
        let step = |from: Option<&str>, forward| {
            name(step_option(&document, node, from.and_then(named), forward))
        };
        assert_eq!(step(Some("a"), true).as_deref(), Some("d"));
        assert_eq!(step(Some("d"), true).as_deref(), Some("e"));
        assert_eq!(step(Some("e"), true), None, "no wrapping");
        assert_eq!(step(Some("d"), false).as_deref(), Some("a"));
        assert_eq!(step(Some("a"), false), None);
        assert_eq!(step(None, true).as_deref(), Some("a"));
        assert_eq!(step(None, false).as_deref(), Some("e"));
    }

    /// A caller's state over two controls.
    #[derive(Debug)]
    struct Changed(NodeId);
    impl State for Changed {
        fn checked(&self, _: &Document, _: NodeId) -> Option<bool> {
            Some(false)
        }
        fn chosen(&self, _: &Document, _: NodeId) -> Option<NodeId> {
            Some(self.0)
        }
    }

    #[test]
    fn a_control_is_as_its_state_holds_it_else_as_its_markup_gives_it() {
        let (document, node) = first("<input type=checkbox checked>", "input");
        let check = control(&document, node).unwrap();
        assert_eq!(
            check.with(&document, node, &Changed(node)),
            Control::Check {
                radio: false,
                checked: false
            }
        );
        assert_eq!(check.with(&document, node, &Unchanged), check);
        let (document, node) = first("<select><option>a<option>b</select>", "select");
        let select = control(&document, node).unwrap();
        let b = step_option(&document, node, None, false).unwrap();
        assert_eq!(
            select.with(&document, node, &Changed(b)),
            Control::Select { chosen: Some(b) }
        );
        let field = control(&document, node)
            .map(|_| Control::Button { label: "x" })
            .unwrap();
        assert_eq!(
            field.with(&document, node, &Changed(b)),
            field,
            "nothing else changes"
        );
    }

    #[test]
    fn a_control_is_disabled_by_itself_or_a_disabled_fieldset_but_its_first_legend() {
        let html = "<input id=a disabled><input id=b>\
                    <fieldset disabled><legend><input id=c></legend>\
                    <legend><input id=d></legend><p><input id=e></fieldset>\
                    <fieldset disabled><p><legend><input id=f></legend></fieldset>\
                    <fieldset disabled><fieldset><legend><input id=g></legend></fieldset>\
                    </fieldset><fieldset><input id=h></fieldset>\
                    <fieldset disabled><p>x</p><legend><input id=i></legend></fieldset>\
                    <fieldset disabled><legend><fieldset disabled><legend><input id=j>\
                    </legend></fieldset></legend></fieldset>\
                    <fieldset disabled><fieldset disabled><legend><input id=k>\
                    </legend></fieldset></fieldset>";
        let page = td_alloc::Budget::new(1 << 20).unwrap();
        let tree = Tree::parse(html, crate::tree::Source::Markup, &page).unwrap();
        let document = tree.document();
        let id = |name: &str| {
            document
                .nodes()
                .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(name))
                .map(|(id, _)| id)
                .unwrap()
        };
        let off = |name: &str| disabled(&tree, id(name));
        assert!(off("a"));
        assert!(!off("b"));
        assert!(!off("c"), "in the first legend");
        assert!(off("d"), "in the second");
        assert!(off("e"));
        assert!(off("f"), "a legend not the fieldset's child");
        assert!(off("g"), "an inner fieldset's legend");
        assert!(!off("h"), "an enabled fieldset");
        assert!(!off("i"), "the first legend after other children");
        assert!(!off("j"), "each fieldset's first legend");
        assert!(
            off("k"),
            "an inner first legend, the outer fieldset still disabling"
        );
    }

    /// `is_control` is `control` found without reading a select's options.
    #[test]
    fn is_control_agrees_with_control() {
        let html = "<input><input type=hidden><input type=checkbox><select></select>\
                    <textarea></textarea><button>b</button><p>p<img alt=i>\
                    <svg><input></input><select></select></svg>";
        let document = td_html::document::parse(html).unwrap();
        let mut controls = 0;
        for (node, _) in document.nodes() {
            assert_eq!(
                is_control(&document, node),
                control(&document, node).is_some()
            );
            controls += usize::from(is_control(&document, node));
        }
        assert_eq!(controls, 4);
    }

    #[test]
    fn radios_are_one_group_by_name_within_one_form() {
        let html = "<form><input type=radio id=a name=n><input type=radio id=b name=n>\
                    <input type=radio id=c name=N><input type=radio id=d>\
                    <input type=checkbox id=e name=n></form>\
                    <form><input type=radio id=f name=n></form>\
                    <input type=radio id=g name=n><input type=radio id=h name=n>\
                    <svg><input type=radio id=z name=n></input></svg>";
        let document = td_html::document::parse(html).unwrap();
        let id = |name: &str| {
            document
                .nodes()
                .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(name))
                .map(|(id, _)| id)
                .unwrap()
        };
        let same = |a: &str, b: &str| same_group(&document, id(a), id(b));
        assert!(same("a", "b"));
        assert!(!same("a", "c"), "names compared as written");
        assert!(!same("d", "d"), "no name: alone");
        assert!(!same("a", "e"), "a check box is in no group");
        assert!(!same("a", "f"), "another form");
        assert!(!same("a", "g"), "no form against a form");
        assert!(same("g", "h"), "both in no form");
        assert!(!same("g", "z"), "a foreign radio");
        assert_eq!(form_owner(&document, id("g")), None);
        assert!(form_owner(&document, id("a")).is_some());
    }

    #[test]
    fn a_textarea_keeps_its_text_placeholder_and_size() {
        let area = |text, placeholder, cols, rows| {
            Some(format!(
                "{:?}",
                Control::Area {
                    text,
                    placeholder,
                    cols,
                    rows
                }
            ))
        };
        assert_eq!(
            of(
                "<textarea cols=30 rows=4>\nline one\nline two</textarea>",
                "textarea"
            ),
            area("line one\nline two", "", 30, 4)
        );
        assert_eq!(
            of("<textarea placeholder=Note></textarea>", "textarea"),
            area("", "Note", 20, 2)
        );
    }

    /// Every scalar 8 px, a line 16 px.
    struct Fixed;
    impl FontMetrics for Fixed {
        fn advance(&mut self, _: &ComputedStyle, _: char) -> u32 {
            units(8)
        }
        fn line(&mut self, _: &ComputedStyle) -> td_layout::inline::FontLine {
            td_layout::inline::FontLine {
                height: units(16),
                baseline: units(12),
            }
        }
    }

    #[derive(Clone, Copy)]
    struct P;
    impl td_css::selectors::Element for P {
        fn tag_name(&self) -> &str {
            "p"
        }
        fn attribute(&self, _: &str) -> Option<&str> {
            None
        }
        fn parent(&self) -> Option<Self> {
            None
        }
        fn previous_sibling(&self) -> Option<Self> {
            None
        }
        fn next_sibling(&self) -> Option<Self> {
            None
        }
        fn first_child(&self) -> Option<Self> {
            None
        }
        fn has_text(&self) -> bool {
            true
        }
        fn is_link(&self) -> bool {
            false
        }
    }

    /// With every scalar 8 px: the advance to a column, the scroll that
    /// keeps the caret's px in a field's room, the column nearest a point
    /// (the nearer edge of the scalar under it), the first column a
    /// scroll leaves in sight, and a click's column through a box's inset
    /// and its scroll; a control character none of them counts.
    #[test]
    fn a_fields_measures_agree_on_columns_scroll_and_clicks() {
        let style = td_css::StyleSet::new(&[])
            .unwrap()
            .compute(&P, None, 16.0, "")
            .unwrap();
        let m = &mut Fixed;
        let s = &style;
        assert_eq!(field_advance(m, s, "abcd", false, 3), units(24));
        assert_eq!(
            field_advance(m, s, "a\nb", false, 3),
            units(16),
            "a break none"
        );
        // Room for 40 px: the caret at column 4 (32 px + 1) fits, at 5 not.
        assert_eq!(field_scroll(m, s, "abcdefgh", false, 4, units(40)), 0);
        assert_eq!(
            field_scroll(m, s, "abcdefgh", false, 5, units(40)),
            units(1)
        );
        assert_eq!(
            field_scroll(m, s, "abcdefgh", false, 8, units(40)),
            units(25)
        );
        assert_eq!(field_column(m, s, "abcd", false, units(3)), 0);
        assert_eq!(field_column(m, s, "abcd", false, units(4)), 1);
        assert_eq!(field_column(m, s, "abcd", false, units(20)), 3);
        assert_eq!(field_column(m, s, "abcd", false, units(99)), 4);
        assert_eq!(
            field_first(m, s, "abcdefgh", false, units(25)),
            (3, units(24))
        );
        assert_eq!(field_first(m, s, "abcdefgh", false, 0), (0, 0));
        assert_eq!(field_first(m, s, "ab", false, units(99)), (2, units(16)));
        // A box 60 px wide, its inset 3 px: room 54 px, the caret at 8 so
        // scrolled 11 px; a click 3 + 20 px in is 31 px along, column 4.
        let inset = f64::from(BORDER + FIELD_PADDING.0);
        assert_eq!(inset, 3.0);
        assert_eq!(
            field_hit(m, s, "abcdefgh", false, 8, (60.0, inset + 20.0)),
            4
        );
        assert_eq!(field_hit(m, s, "abcdefgh", false, 0, (60.0, 0.0)), 0);
    }

    /// HTML's rules for non-negative integers, and a field's scalars: no
    /// control character, line or paragraph separator, at most
    /// `MAX_FIELD` bytes, and the raw scan bounded.
    #[test]
    fn integers_and_a_fields_scalars_are_read_as_html_reads_them() {
        for (text, want) in [
            ("3", Some(3)),
            ("3px", Some(3)),
            (" \t+4.5", Some(4)),
            ("-0", Some(0)),
            ("-1", None),
            ("x", None),
            ("", None),
            ("\u{a0}3", None),
            ("99999999999999999999999", Some(usize::MAX)),
        ] {
            assert_eq!(non_negative(text), want, "{text:?}");
        }
        let kept: String = field_scalars("a\nb\tc\u{2028}d\u{2029}e\u{7}f").collect();
        assert_eq!(kept, "abcdef");
        let wide = "é".repeat(MAX_FIELD);
        assert_eq!(
            field_scalars(&wide).count(),
            MAX_FIELD / 2,
            "bytes, not scalars"
        );
        let noise = format!("{}abc", "\u{1}".repeat(MAX_FIELD_SCAN));
        assert_eq!(field_scalars(&noise).count(), 0, "the scan bounded");
    }

    #[test]
    fn each_control_is_sized_from_its_attributes_and_the_font() {
        let style = td_css::StyleSet::new(&[])
            .unwrap()
            .compute(&P, None, 16.0, "")
            .unwrap();
        let size = |html: &str, name: &str| {
            let (document, node) = first(html, name);
            let control = control(&document, node).unwrap();
            let size = intrinsic(&control, &document, node, &mut Fixed, &style);
            (size.width.unwrap() / UNIT, size.height.unwrap() / UNIT)
        };
        // 10 digits of 8 px, 2 px padding and 1 px border each side; a
        // line of 16 px, 1 px padding and 1 px border each side.
        assert_eq!(size("<input size=10>", "input"), (86, 20));
        assert_eq!(size("<input type=checkbox>", "input"), (13, 13));
        assert_eq!(size("<input type=submit value=Go>", "input"), (30, 20));
        // Its widest option, `three`, and the arrow's 16 px.
        assert_eq!(
            size("<select><option>a<option>three</select>", "select"),
            (62, 20)
        );
        assert_eq!(
            size("<textarea cols=5 rows=3></textarea>", "textarea"),
            (46, 52)
        );
        // A label's first `MAX_LABEL` scalars, control characters among
        // them passed by.
        let long = format!("<input type=submit value='{}x'>", "\u{1}".repeat(MAX_LABEL));
        assert_eq!(size(&long, "input"), (14, 20));
    }

    #[test]
    fn a_one_line_controls_text_is_its_baseline_and_no_other_has_one() {
        let style = td_css::StyleSet::new(&[])
            .unwrap()
            .compute(&P, None, 16.0, "")
            .unwrap();
        let of = |html: &str, name: &str| {
            let (document, node) = first(html, name);
            let control = control(&document, node).unwrap();
            own_baseline(&control, &mut Fixed, &style).map(|at| at / UNIT)
        };
        // Its 1 px border and 1 px padding, and the font's 12 px ascent.
        assert_eq!(of("<input>", "input"), Some(14));
        assert_eq!(of("<input type=submit>", "input"), Some(14));
        assert_eq!(of("<select><option>a</select>", "select"), Some(14));
        // Its bottom on the line's baseline, as a picture's.
        assert_eq!(of("<input type=checkbox>", "input"), None);
        assert_eq!(of("<input type=radio>", "input"), None);
        assert_eq!(of("<textarea></textarea>", "textarea"), None);
    }

    #[test]
    fn a_lines_baseline_is_centred_down_the_box() {
        // A 20 px box: 2 px inset, its 16 px line, a 12 px ascent.
        assert_eq!(
            baseline(FIELD_PADDING, units(16), units(12), units(20)),
            units(14)
        );
        // 20 px taller: the line 10 px lower.
        assert_eq!(
            baseline(FIELD_PADDING, units(16), units(12), units(40)),
            units(24)
        );
        // Shorter than its line: the line at the inset.
        assert_eq!(
            baseline(FIELD_PADDING, units(16), units(12), units(10)),
            units(14)
        );
    }
}
