//! A form's constraints checked before it is submitted (HTML §4.10.20,
//! "Constraints"; td-web/DESIGN.md "Form controls"): the first control
//! of a form, in tree order, that does not satisfy its constraints, and
//! why, in the words a browser's tooltip says it. A `pattern` is not
//! checked: it is a JavaScript regular expression, and no engine here
//! reads one.

use core::fmt;
use td_math::f64 as math;

use td_alloc::{Budget, BudgetError, BudgetVec};
use td_html::document::{Element, Namespace, NodeId};

use crate::controls::{self, State, MAX_FIELD};
use crate::tree::Tree;

/// Why a control does not satisfy its constraints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid<'a> {
    /// `required`, and a field or text area empty.
    Empty,
    /// `required`, and a check box not checked.
    Unchecked,
    /// `required` on a radio button of its group, and none checked.
    Unchosen,
    /// `required`, and a select's chosen option none or its placeholder.
    NoItem,
    /// Typed shorter than its `minlength`, in UTF-16 code units.
    TooShort { least: usize, has: usize },
    /// Typed longer than its `maxlength`.
    TooLong { most: usize, has: usize },
    /// A number field's text no number.
    NotNumber,
    /// A number below its `min`, as written.
    Under(&'a str),
    /// A number above its `max`, as written.
    Over(&'a str),
    /// A number not a whole count of its `step`s from its base, as
    /// written: its `min`, else its markup's `value`, else none for 0.
    Step {
        step: &'a str,
        base: Option<&'a str>,
    },
    /// An email field's text no email address, or list of them.
    Email,
    /// A URL field's text no absolute URL.
    Url,
}

impl fmt::Display for Invalid<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Invalid::Empty => f.write_str("fill out this field"),
            Invalid::Unchecked => f.write_str("check this box to go on"),
            Invalid::Unchosen => f.write_str("choose one of these options"),
            Invalid::NoItem => f.write_str("choose an item in the list"),
            Invalid::TooShort { least, has } => {
                write!(f, "use at least {least} characters (it has {has})")
            }
            Invalid::TooLong { most, has } => {
                write!(f, "use at most {most} characters (it has {has})")
            }
            Invalid::NotNumber => f.write_str("enter a number"),
            Invalid::Under(min) => write!(f, "the value must be {min} or more"),
            Invalid::Over(max) => write!(f, "the value must be {max} or less"),
            Invalid::Step { step, base } => {
                write!(f, "the value must be a whole number of steps of {step}")?;
                match base {
                    Some(base) => write!(f, " from {base}"),
                    None => Ok(()),
                }
            }
            Invalid::Email => f.write_str("enter an email address"),
            Invalid::Url => f.write_str("enter a URL"),
        }
    }
}

/// Whether submitting form `form` by `submitter` skips its constraints:
/// the form's `novalidate`, or the submitter's `formnovalidate`.
pub fn skips_validation(tree: &Tree, form: NodeId, submitter: Option<NodeId>) -> bool {
    let has = |node: NodeId, name: &str| controls::has(tree.document(), node, name);
    has(form, "novalidate") || submitter.is_some_and(|s| has(s, "formnovalidate"))
}

/// A radio button of the form, for its group's constraint.
#[derive(Clone, Copy)]
struct Radio<'a> {
    name: &'a str,
    rank: u32,
    node: NodeId,
    required: bool,
    checked: bool,
    /// Checked for its constraints: not disabled, nor in a `datalist`.
    candidate: bool,
}

/// Form `form`'s first control in tree order that does not satisfy its
/// constraints, as the person left it (`state`), and why; none when all
/// do. Only a candidate is checked: one neither disabled, in a
/// `datalist`, read-only (but a check box or radio button) nor a
/// hidden input or a button. A radio group is the form's radios of one
/// name, each alone with none; its first candidate is the one wanting a
/// choice. One walk of the form's controls, its radios kept in
/// `scratch` and sorted by name to find their groups.
pub fn first_invalid<'a>(
    tree: &'a Tree,
    form: NodeId,
    state: &'a dyn State,
    scratch: &Budget,
) -> Result<Option<(NodeId, Invalid<'a>)>, BudgetError> {
    let document = tree.document();
    let mut first: Option<(NodeId, Invalid<'a>)> = None;
    let mut radios: BudgetVec<Radio<'a>> = BudgetVec::new(scratch)?;
    for (id, barred) in controls::owned(tree, form) {
        let Some(element) = document
            .node(id)
            .and_then(|n| n.element())
            .filter(|e| e.namespace == Namespace::Html)
        else {
            continue;
        };
        let candidate = !barred && !controls::disabled(tree, id);
        if is_type(element, "radio") && element.name.as_str() == "input" {
            let markup = element.attribute("checked").is_some();
            radios.try_push(Radio {
                name: element.attribute("name").unwrap_or(""),
                rank: tree.rank(id),
                node: id,
                required: element.attribute("required").is_some(),
                checked: state.checked(tree, id).unwrap_or(markup),
                candidate,
            })?;
            continue;
        }
        if first.is_none() && candidate {
            if let Some(why) = check(tree, id, element, state) {
                first = Some((id, why));
            }
        }
    }
    // Each group's first candidate wants a choice when one of the group
    // is required and none is checked.
    radios.sort_unstable_by(|a, b| (a.name, a.rank).cmp(&(b.name, b.rank)));
    let mut unchosen: Option<Radio<'a>> = None;
    let mut at = 0;
    while let Some(lead) = radios.get(at) {
        // A radio with no name is a group alone.
        let group = if lead.name.is_empty() {
            1
        } else {
            let rest = radios.get(at..).unwrap_or(&[]);
            rest.iter()
                .take_while(|r| r.name == lead.name)
                .count()
                .max(1)
        };
        let members = radios.get(at..at + group).unwrap_or(&[]);
        let wanting = members.iter().any(|r| r.required) && !members.iter().any(|r| r.checked);
        if let Some(r) = members.iter().find(|r| r.candidate).filter(|_| wanting) {
            if unchosen.is_none_or(|u| r.rank < u.rank) {
                unchosen = Some(*r);
            }
        }
        at += group;
    }
    Ok(match (first, unchosen) {
        (Some((id, why)), Some(r)) if tree.rank(id) < r.rank => Some((id, why)),
        (_, Some(r)) => Some((r.node, Invalid::Unchosen)),
        (first, None) => first,
    })
}

/// Whether `element`'s `type` is `kind`, in any case.
fn is_type(element: &Element, kind: &str) -> bool {
    element
        .attribute("type")
        .is_some_and(|t| t.eq_ignore_ascii_case(kind))
}

/// The input types whose value is text, `minlength` and `maxlength`
/// holding on them (HTML §4.10.5.3.1).
const LENGTHED: &[&str] = &["text", "search", "url", "tel", "email", "password"];

/// The input types no constraint here holds on, or that are barred.
const UNCHECKED: &[&str] = &[
    "hidden", "submit", "image", "reset", "button", "file", "range", "color",
];

/// Native feedback for a public field whose invalid event was not
/// canceled. The window checks ownership and candidacy before use.
pub fn public_error<'a>(tree: &'a Tree, id: NodeId, state: &'a dyn State) -> Option<Invalid<'a>> {
    tree.public(id)?;
    check(tree, id, tree.document().node(id)?.element()?, state)
}

/// Why candidate control `id`, not a radio button, does not satisfy
/// its constraints, if it does not.
fn check<'a>(
    tree: &'a Tree,
    id: NodeId,
    element: &'a Element,
    state: &'a dyn State,
) -> Option<Invalid<'a>> {
    let document = tree.document();
    let required = element.attribute("required").is_some();
    let readonly = element.attribute("readonly").is_some();
    match element.name.as_str() {
        "select" => {
            if !required {
                return None;
            }
            select_missing(tree, id, state).then_some(Invalid::NoItem)
        }
        "textarea" => {
            if readonly {
                return None;
            }
            let markup = document
                .children(id)
                .find_map(|(_, child)| child.text())
                .unwrap_or("");
            let typed = state.typed(id);
            let text = typed.unwrap_or(markup);
            let length: usize = controls::area_scalars(text).map(char::len_utf16).sum();
            if length == 0 {
                return required.then_some(Invalid::Empty);
            }
            lengths(element, typed.is_some(), length)
        }
        "input" => {
            let kind = element.attribute("type").unwrap_or("");
            let is = |k: &str| kind.eq_ignore_ascii_case(k);
            if UNCHECKED.iter().any(|k| is(k)) {
                return None;
            }
            if is("checkbox") {
                let markup = element.attribute("checked").is_some();
                let checked = state.checked(tree, id).unwrap_or(markup);
                return (required && !checked).then_some(Invalid::Unchecked);
            }
            if readonly {
                return None;
            }
            let typed = state.typed(id);
            let raw = typed.or(element.attribute("value")).unwrap_or("");
            if COPIED.iter().any(|k| is(k)) {
                // Read through a copy, wiped as it goes.
                let mut buffer = [0u8; MAX_FIELD];
                let held = Held(&mut buffer);
                let value = sanitized(raw, !is("number"), &mut *held.0);
                if is("number") {
                    return number(element, value, typed.is_some(), required);
                }
                if value.is_empty() {
                    return required.then_some(Invalid::Empty);
                }
                let length = value.chars().map(char::len_utf16).sum();
                if let Some(why) = lengths(element, typed.is_some(), length) {
                    return Some(why);
                }
                if is("email") {
                    let multiple = element.attribute("multiple").is_some();
                    return (!emails(value, multiple)).then_some(Invalid::Email);
                }
                return (!absolute_url(value)).then_some(Invalid::Url);
            }
            // Any other value, a password's among them, is read where it
            // lies, as its field keeps it (`field_scalars`).
            if controls::field_scalars(raw).next().is_none() {
                return required.then_some(Invalid::Empty);
            }
            // Unknown types are text fields, as `control` lays them.
            let known = |k: &&str| is(k);
            let text = kind.is_empty() || LENGTHED.iter().any(known) || !KNOWN.iter().any(known);
            if !text {
                return None;
            }
            let length = controls::field_scalars(raw).map(char::len_utf16).sum();
            lengths(element, state.user_edit(id), length)
        }
        _ => None,
    }
}

/// The input types whose value is read through a copy: an email's and a
/// URL's, trimmed, and a number's, parsed. Never a password's, nor any
/// other text's, which are read where they lie, so a check leaves no
/// copy of what the person typed (td-web/DESIGN.md "Form controls").
const COPIED: &[&str] = &["email", "url", "number"];

/// A buffer holding a value's copy, wiped when this goes, best effort
/// as `forms.rs`'s typed buffers are.
struct Held<'b>(&'b mut [u8; MAX_FIELD]);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.fill(0);
        core::hint::black_box(&*self.0);
    }
}

/// The input types HTML defines, so not read as text: the text-like ones
/// are `LENGTHED`.
const KNOWN: &[&str] = &[
    "text",
    "search",
    "url",
    "tel",
    "email",
    "password",
    "date",
    "month",
    "week",
    "time",
    "datetime-local",
    "number",
    "range",
    "color",
    "checkbox",
    "radio",
    "file",
    "submit",
    "image",
    "reset",
    "button",
    "hidden",
];

/// `text` as its field's value: what one line and HTML's value
/// sanitization drop passed by (`field_scalars`), and for an email or a
/// URL its ASCII white space stripped from both ends; written into
/// `held`, which holds as much as a field.
fn sanitized<'b>(text: &str, trim: bool, held: &'b mut [u8; MAX_FIELD]) -> &'b str {
    let mut len = 0;
    for c in controls::field_scalars(text) {
        let mut utf8 = [0u8; 4];
        let bytes = c.encode_utf8(&mut utf8).as_bytes();
        match held.get_mut(len..len + bytes.len()) {
            Some(to) => to.copy_from_slice(bytes),
            None => break,
        }
        len += bytes.len();
    }
    let value = held
        .get(..len)
        .and_then(|bytes| core::str::from_utf8(bytes).ok())
        .unwrap_or("");
    if trim {
        value.trim_matches(|c: char| c.is_ascii_whitespace())
    } else {
        value
    }
}

/// A typed value's `minlength` and `maxlength`, read by HTML's rules for
/// non-negative integers: a value the person typed shorter or longer
/// (HTML §4.10.20, "tooShort" and "tooLong" hold only after an edit).
fn lengths<'a>(element: &Element, typed: bool, length: usize) -> Option<Invalid<'a>> {
    if !typed {
        return None;
    }
    let read = |name| element.attribute(name).and_then(controls::non_negative);
    if let Some(least) = read("minlength").filter(|&least| length < least) {
        return Some(Invalid::TooShort { least, has: length });
    }
    if let Some(most) = read("maxlength").filter(|&most| length > most) {
        return Some(Invalid::TooLong { most, has: length });
    }
    None
}

/// Whether required select `id` has no option chosen, or only its
/// placeholder (HTML §4.10.7): a `multiple` one or a list box (a `size`
/// past 1) no option the person chose or its markup selects; a
/// drop-down its chosen option none, or its first option when that is
/// the select's own child with an empty value.
fn select_missing(tree: &Tree, id: NodeId, state: &dyn State) -> bool {
    let document = tree.document();
    let Some(element) = document.node(id).and_then(|n| n.element()) else {
        return false;
    };
    let person = state.chosen(document, id);
    let list = element.attribute("multiple").is_some()
        || element
            .attribute("size")
            .and_then(controls::non_negative)
            .is_some_and(|size| size > 1);
    if list {
        // Selectedness is the markup's, a disabled option's too.
        let marked = controls::options(document, id)
            .any(|(option, _)| controls::has(document, option, "selected"));
        return person.is_none() && !marked;
    }
    let Some(chosen) = person.or_else(|| controls::chosen(document, id)) else {
        return true;
    };
    let first = controls::options(document, id).next();
    let placeholder = first.is_some_and(|(option, _)| {
        option == chosen
            && document.node(option).and_then(|n| n.parent()) == Some(id)
            && controls::option_value(document, option).next().is_none()
    });
    placeholder
}

/// A number field's constraints (HTML §4.10.5.1.13): its text a valid
/// floating-point number, else as empty, a text the person typed that
/// is none being no number; then `required`, `min`, `max` and `step`.
fn number<'a>(
    element: &'a Element,
    value: &str,
    typed: bool,
    required: bool,
) -> Option<Invalid<'a>> {
    let Some(v) = valid_float(value) else {
        if typed && !value.is_empty() {
            return Some(Invalid::NotNumber);
        }
        return required.then_some(Invalid::Empty);
    };
    let attribute = |name| {
        element
            .attribute(name)
            .map(|a| a.trim_matches(|c: char| c.is_ascii_whitespace()))
    };
    let min = attribute("min").and_then(|a| parse_float(a).map(|n| (a, n)));
    let max = attribute("max").and_then(|a| parse_float(a).map(|n| (a, n)));
    if let Some((written, _)) = min.filter(|&(_, n)| v < n) {
        return Some(Invalid::Under(written));
    }
    if let Some((written, _)) = max.filter(|&(_, n)| v > n) {
        return Some(Invalid::Over(written));
    }
    // The step: `any` none, else a positive number, else 1; its base the
    // `min`, else the markup's `value`, else 0.
    let written = attribute("step");
    if written.is_some_and(|s| s.eq_ignore_ascii_case("any")) {
        return None;
    }
    let (step_text, step) = match written.and_then(|s| parse_float(s).map(|n| (s, n))) {
        Some((s, n)) if n > 0.0 => (s, n),
        _ => ("1", 1.0),
    };
    let value_base = attribute("value").and_then(|a| parse_float(a).map(|n| (a, n)));
    let (base_text, base) = match min.or(value_base) {
        Some((text, n)) => (Some(text), n),
        None => (None, 0.0),
    };
    let steps = (v - base) / step;
    let off = (steps - math::round(steps)).abs();
    (off > 1e-9 * steps.abs().max(1.0)).then_some(Invalid::Step {
        step: step_text,
        base: base_text,
    })
}

/// `text` as a valid floating-point number (HTML §2.3.4.3): an optional
/// `-`, digits, a `.` and digits, either or both, and an optional
/// exponent; a finite one.
pub fn valid_float(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    let mut at = usize::from(bytes.first() == Some(&b'-'));
    let digits = |from: usize| {
        bytes.get(from..).map_or(0, |rest| {
            rest.iter().take_while(|b| b.is_ascii_digit()).count()
        })
    };
    let whole = digits(at);
    at += whole;
    let mut fraction = 0;
    if bytes.get(at) == Some(&b'.') {
        fraction = digits(at + 1);
        if fraction == 0 {
            return None;
        }
        at += 1 + fraction;
    }
    if whole == 0 && fraction == 0 {
        return None;
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        let exponent = digits(at);
        if exponent == 0 {
            return None;
        }
        at += exponent;
    }
    if at != bytes.len() {
        return None;
    }
    text.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// `text` by HTML's rules for parsing floating-point number values
/// (HTML §2.3.4.3): leading ASCII white space and a `+` passed by, then the
/// longest number it starts with; a finite one.
pub fn parse_float(text: &str) -> Option<f64> {
    let rest = text.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (negative, rest) = match rest.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, rest.strip_prefix('+').unwrap_or(rest)),
    };
    let bytes = rest.as_bytes();
    let digits = |from: usize| {
        bytes.get(from..).map_or(0, |rest| {
            rest.iter().take_while(|b| b.is_ascii_digit()).count()
        })
    };
    let whole = digits(0);
    let mut end = whole;
    let fraction = if bytes.get(end) == Some(&b'.') {
        digits(end + 1)
    } else {
        0
    };
    if fraction > 0 {
        end += 1 + fraction;
    }
    if whole == 0 && fraction == 0 {
        return None;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(end + 1 + sign);
        if exponent > 0 {
            end += 1 + sign + exponent;
        }
    }
    let n = rest.get(..end)?.parse::<f64>().ok()?;
    let n = if negative { -n } else { n };
    n.is_finite().then_some(n)
}

/// Whether `value` is a valid email address (HTML §4.10.5.1.5), or with
/// `multiple` a list of them split at commas, each with its ASCII white
/// space stripped; an empty list is one.
fn emails(value: &str, multiple: bool) -> bool {
    if !multiple {
        return email(value);
    }
    value.is_empty()
        || value
            .split(',')
            .all(|one| email(one.trim_matches(|c: char| c.is_ascii_whitespace())))
}

/// HTML's valid email address: a local part of letters, digits and
/// ``.!#$%&'*+/=?^_`{|}~-``, an `@`, and labels of letters, digits and
/// `-`, at most 63, starting and ending with a letter or digit, split by
/// dots.
fn email(value: &str) -> bool {
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    let local_ok = !local.is_empty()
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".!#$%&'*+/=?^_`{|}~-".contains(&b));
    let label = |label: &str| {
        let bytes = label.as_bytes();
        let ends = |b: Option<&u8>| b.is_some_and(u8::is_ascii_alphanumeric);
        (1..=63).contains(&bytes.len())
            && ends(bytes.first())
            && ends(bytes.last())
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
    };
    local_ok && domain.split('.').all(label)
}

/// Whether `value` reads as an absolute URL, leniently: a scheme (a
/// letter, then letters, digits, `+`, `-` and `.`) and a `:`, and after
/// it a host for `http`, `https`, `ws`, `wss` and `ftp`, whose
/// authority the parser takes after any slashes. A URL a parser would
/// refuse for less may pass: the server reads it again.
fn absolute_url(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once(':') else {
        return false;
    };
    let mut bytes = scheme.bytes();
    let scheme_ok = bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b));
    if !scheme_ok {
        return false;
    }
    let special = ["http", "https", "ws", "wss", "ftp"]
        .iter()
        .any(|s| scheme.eq_ignore_ascii_case(s));
    if !special {
        return true;
    }
    let authority = rest
        .trim_start_matches(['/', '\\'])
        .split(['/', '\\', '?', '#'])
        .next()
        .unwrap_or("");
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    // A port after the host's last `:`, but within an IPv6 literal's
    // brackets.
    let host = match host.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => name,
        _ => host,
    };
    !host.is_empty()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_html::document::Document;

    /// The person's changes: texts typed, boxes checked, options chosen.
    #[derive(Debug, Default)]
    struct Person {
        typed: Vec<(NodeId, &'static str)>,
        checked: Vec<NodeId>,
        chosen: Vec<(NodeId, NodeId)>,
    }
    impl State for Person {
        fn checked(&self, _: &Tree, node: NodeId) -> Option<bool> {
            self.checked.contains(&node).then_some(true)
        }
        fn chosen(&self, _: &Document, node: NodeId) -> Option<NodeId> {
            self.chosen
                .iter()
                .find(|(at, _)| *at == node)
                .map(|&(_, o)| o)
        }
        fn typed(&self, node: NodeId) -> Option<&str> {
            self.typed
                .iter()
                .find(|(at, _)| *at == node)
                .map(|&(_, t)| t)
        }
    }

    fn tree_of(html: &str) -> Tree {
        let page = Budget::new(1 << 22).unwrap();
        Tree::parse(html, crate::tree::Source::Markup, &page).unwrap()
    }

    fn id(tree: &Tree, name: &str) -> NodeId {
        tree.document()
            .nodes()
            .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(name))
            .map(|(node, _)| node)
            .unwrap()
    }

    /// The first invalid control of form `f` in `html`, by its `id`,
    /// and why, as the status row says it.
    fn first(html: &str, person: impl Fn(&Tree) -> Person) -> Option<(String, String)> {
        let tree = tree_of(html);
        let state = person(&tree);
        let scratch = Budget::new(1 << 16).unwrap();
        let found = first_invalid(&tree, id(&tree, "f"), &state, &scratch).unwrap();
        found.map(|(node, why)| {
            let element = tree.document().node(node).and_then(|n| n.element());
            let name = element.and_then(|e| e.attribute("id")).unwrap_or("?");
            (name.to_string(), why.to_string())
        })
    }

    fn none(_: &Tree) -> Person {
        Person::default()
    }

    fn says(control: &str, why: &str) -> Option<(String, String)> {
        Some((control.to_string(), why.to_string()))
    }

    fn typed_in(field: &'static str, text: &'static str) -> impl Fn(&Tree) -> Person {
        move |t| Person {
            typed: vec![(id(t, field), text)],
            ..Person::default()
        }
    }

    /// `required`: an empty field, an unchecked box, a select on its
    /// placeholder or with none chosen, an empty text area; a field
    /// read-only, disabled, in a `datalist` or hidden is no candidate.
    #[test]
    fn a_required_control_wants_a_value() {
        let form = |inner: &str| format!("<form id=f>{inner}</form>");
        let empty = says("a", "fill out this field");
        assert_eq!(first(&form("<input id=a required>"), none), empty);
        assert_eq!(first(&form("<input id=a required value=x>"), none), None);
        assert_eq!(
            first(&form("<input id=a required value='&#10;&#9;'>"), none),
            empty,
            "a value of what the field drops"
        );
        assert_eq!(
            first(&form("<input id=a type=email required value='  '>"), none),
            empty,
            "white space stripped"
        );
        for barred in [
            "<input required readonly>",
            "<input required disabled>",
            "<fieldset disabled><input required></fieldset>",
            "<datalist><input required></datalist>",
            "<input type=hidden required>",
            "<input type=submit required>",
        ] {
            assert_eq!(first(&form(barred), none), None, "{barred}");
        }
        let unchecked = says("c", "check this box to go on");
        assert_eq!(
            first(&form("<input type=checkbox id=c required>"), none),
            unchecked
        );
        let checked = |t: &Tree| Person {
            checked: vec![id(t, "c")],
            ..Person::default()
        };
        assert_eq!(
            first(&form("<input type=checkbox id=c required>"), checked),
            None
        );
        assert_eq!(
            first(&form("<input type=checkbox id=c required readonly>"), none),
            unchecked,
            "readonly holds no check box"
        );
        let item = says("s", "choose an item in the list");
        let select = "<select id=s required><option value=''>Choose<option id=o>One</select>";
        assert_eq!(first(&form(select), none), item);
        let chosen = |t: &Tree| Person {
            chosen: vec![(id(t, "s"), id(t, "o"))],
            ..Person::default()
        };
        assert_eq!(first(&form(select), chosen), None);
        assert_eq!(
            first(&form("<select id=s required><option>Text</select>"), none),
            None,
            "a value, so no placeholder"
        );
        assert_eq!(
            first(
                &form("<select id=s required><optgroup><option value=''>x</optgroup></select>"),
                none
            ),
            None,
            "a placeholder is the select's own child"
        );
        assert_eq!(
            first(
                &form("<select id=s required multiple><option>a</select>"),
                none
            ),
            item
        );
        assert_eq!(
            first(
                &form("<select id=s required multiple><option selected>a</select>"),
                none
            ),
            None
        );
        for disabled in [
            "<option selected disabled>a",
            "<optgroup disabled><option selected>a</optgroup>",
        ] {
            let html = format!("<select id=s required multiple>{disabled}</select>");
            assert_eq!(first(&form(&html), none), None, "{disabled}");
        }
        let area = says("t", "fill out this field");
        assert_eq!(
            first(&form("<textarea id=t required></textarea>"), none),
            area
        );
        assert_eq!(
            first(&form("<textarea id=t required>x</textarea>"), none),
            None
        );
        assert_eq!(
            first(&form("<textarea id=t required readonly></textarea>"), none),
            None
        );
    }

    /// A radio group wants a choice when one of it is required and none
    /// checked, its first candidate the one said; a radio with no name
    /// is alone; another form's radios are another group.
    #[test]
    fn a_required_radio_group_wants_a_choice() {
        let html = "<form id=f><input id=x value=1><input type=radio name=r id=r1 disabled>\
                    <input type=radio name=r id=r2><input type=radio name=r id=r3 required></form>\
                    <form><input type=radio name=r checked></form>";
        let unchosen = |radio| says(radio, "choose one of these options");
        assert_eq!(first(html, none), unchosen("r2"));
        let disabled_checked = |t: &Tree| Person {
            checked: vec![id(t, "r1")],
            ..Person::default()
        };
        assert_eq!(
            first(html, disabled_checked),
            None,
            "a disabled one checked is the group's choice"
        );
        let alone =
            "<form id=f><input type=radio id=a required><input type=radio id=b checked></form>";
        assert_eq!(first(alone, none), unchosen("a"));
        let free = "<form id=f><input type=radio name=r><input type=radio name=r></form>";
        assert_eq!(first(free, none), None, "none required");
        // The first in tree order of a field and a group.
        let after =
            "<form id=f><input type=radio name=r id=r required><input id=a required></form>";
        assert_eq!(first(after, none), unchosen("r"));
        let before =
            "<form id=f><input id=a required><input type=radio name=r id=r required></form>";
        assert_eq!(first(before, none), says("a", "fill out this field"));
    }

    /// `minlength` and `maxlength` hold on a text the person typed alone,
    /// counted in UTF-16 code units.
    #[test]
    fn lengths_hold_on_typed_text() {
        let html = "<form id=f><input id=a minlength=4 maxlength=6 value=ab>\
                    <textarea id=t minlength=3></textarea></form>";
        assert_eq!(first(html, none), None, "the markup's");
        let short = says("a", "use at least 4 characters (it has 2)");
        assert_eq!(first(html, typed_in("a", "ab")), short);
        assert_eq!(
            first(html, typed_in("a", "😀a")),
            says("a", "use at least 4 characters (it has 3)")
        );
        assert_eq!(
            first(html, typed_in("a", "abcdefg")),
            says("a", "use at most 6 characters (it has 7)")
        );
        assert_eq!(first(html, typed_in("a", "")), None, "empty is not short");
        assert_eq!(first(html, typed_in("a", "abcd")), None);
        assert_eq!(
            first(html, typed_in("t", "a\nb")),
            None,
            "three with its break"
        );
        assert_eq!(
            first(html, typed_in("t", "a")),
            says("t", "use at least 3 characters (it has 1)")
        );
        let number = "<form id=f><input type=number id=n minlength=5 value=1></form>";
        assert_eq!(
            first(number, typed_in("n", "12")),
            None,
            "no length on a number"
        );
    }

    /// A number field: a typed text that is no number, `min`, `max` and
    /// `step` from its base.
    #[test]
    fn a_number_keeps_to_its_range_and_step() {
        let with = |attributes: &str, text: &'static str| {
            let html = format!("<form id=f><input type=number id=n {attributes}></form>");
            first(&html, typed_in("n", text))
        };
        let steps = |text| says("n", text);
        assert_eq!(with("", "abc"), says("n", "enter a number"));
        assert_eq!(with("", "1."), says("n", "enter a number"));
        assert_eq!(with("required", ""), says("n", "fill out this field"));
        assert_eq!(with("", "7"), None);
        assert_eq!(
            with("min=' 10'", "5"),
            says("n", "the value must be 10 or more")
        );
        assert_eq!(with("max=3", "5"), says("n", "the value must be 3 or less"));
        assert_eq!(with("max=x", "5"), None, "no max");
        assert_eq!(
            with("", "1.5"),
            steps("the value must be a whole number of steps of 1")
        );
        assert_eq!(
            with("min=1 step=0.5", "1.25"),
            steps("the value must be a whole number of steps of 0.5 from 1")
        );
        assert_eq!(with("min=1 step=0.5", "2.5"), None);
        assert_eq!(with("step=0.1", "0.3"), None, "within rounding");
        assert_eq!(with("step=any", "1.25"), None);
        assert_eq!(with("step=-2", "3"), None, "a step not positive is 1");
        assert_eq!(
            with("value=0.5", "2"),
            steps("the value must be a whole number of steps of 1 from 0.5")
        );
        // The markup's value: a valid one checked, another empty.
        let markup = "<form id=f><input type=number id=n value=20 max=10></form>";
        assert_eq!(
            first(markup, none),
            says("n", "the value must be 10 or less")
        );
        let bad = "<form id=f><input type=number id=n value=x max=10></form>";
        assert_eq!(first(bad, none), None);
    }

    /// An email field's text an address, or a list of them with
    /// `multiple`; a URL field's an absolute URL.
    #[test]
    fn an_email_or_url_field_keeps_to_its_syntax() {
        let with = |kind: &str, value: &str| {
            let html = format!("<form id=f><input type={kind} id=e value='{value}'></form>");
            first(&html, none)
        };
        let email = says("e", "enter an email address");
        for good in ["a@b", "first.last+tag@example.org", " a@b.c ", "x@a-b.c"] {
            assert_eq!(with("email", good), None, "{good}");
        }
        for bad in ["a", "a@", "@b", "a@-b", "a@b-", "a@b..c", "a b@c", "a@b@c"] {
            assert_eq!(with("email", bad), email, "{bad}");
        }
        let long = format!("a@{}", "b".repeat(64));
        assert_eq!(with("email", &long), email, "a label past 63");
        let multiple = |value: &str| {
            let html =
                format!("<form id=f><input type=email multiple id=e value='{value}'></form>");
            first(&html, none)
        };
        assert_eq!(multiple("a@b, c@d"), None);
        assert_eq!(multiple("a@b,"), email);
        let url = says("e", "enter a URL");
        for good in [
            "http://x",
            "HTTPS://example.org/p?q#f",
            "mailto:a@b",
            "a:",
            "http:x",
            "http://[::1]:8/",
            "https:///p",
        ] {
            assert_eq!(with("url", good), None, "{good}");
        }
        for bad in ["x", "1http://x", "http://", "http://u@/", "://x"] {
            assert_eq!(with("url", bad), url, "{bad}");
        }
    }

    /// A password is checked where its text lies, never copied: its
    /// type is not among those read through a copy, and it is still
    /// checked; the copy those are read through is wiped.
    #[test]
    fn a_password_is_checked_without_a_copy() {
        assert!(!COPIED.iter().any(|k| k.eq_ignore_ascii_case("password")));
        let html = "<form id=f><input type=password id=p required minlength=4></form>";
        assert_eq!(first(html, none), says("p", "fill out this field"));
        assert_eq!(
            first(html, typed_in("p", "pw")),
            says("p", "use at least 4 characters (it has 2)")
        );
        assert_eq!(first(html, typed_in("p", "long enough")), None);
        // The copy's buffer is zeroed as its `Held` is dropped.
        let mut buffer = [7u8; MAX_FIELD];
        drop(Held(&mut buffer));
        assert!(buffer.iter().all(|&b| b == 0));
    }

    /// `novalidate` on the form, or `formnovalidate` on its submitter.
    #[test]
    fn novalidate_skips_the_constraints() {
        let tree = tree_of(
            "<form id=f novalidate><input type=submit id=s></form>\
             <form id=g><input type=submit id=t formnovalidate><input type=submit id=u></form>",
        );
        let at = |name| id(&tree, name);
        assert!(skips_validation(&tree, at("f"), None));
        assert!(skips_validation(&tree, at("g"), Some(at("t"))));
        assert!(!skips_validation(&tree, at("g"), Some(at("u"))));
        assert!(!skips_validation(&tree, at("g"), None));
    }

    /// HTML's valid floating-point numbers, and its lenient parse.
    #[test]
    fn floats_are_read_as_html_reads_them() {
        for (text, want) in [
            ("1", Some(1.0)),
            ("-1.5", Some(-1.5)),
            (".5", Some(0.5)),
            ("1e3", Some(1000.0)),
            ("1E-1", Some(0.1)),
            ("1.", None),
            ("+1", None),
            (" 1", None),
            ("1e", None),
            ("", None),
            ("-", None),
            ("1e999", None),
        ] {
            assert_eq!(valid_float(text), want, "{text:?}");
        }
        for (text, want) in [
            (" +2.5x", Some(2.5)),
            ("1.", Some(1.0)),
            ("3e", Some(3.0)),
            ("-.5", Some(-0.5)),
            ("x", None),
            (".", None),
        ] {
            assert_eq!(parse_float(text), want, "{text:?}");
        }
    }
}
